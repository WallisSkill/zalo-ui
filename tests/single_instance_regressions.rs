//! Windows single-instance lock: a second acquire on the same data folder is refused while the
//! first is held, and the lock never outlives its holder.
#![cfg(windows)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use zalo_rust::single_instance::{
    acquire, notify_running, show_window, take_show_request, Acquired, LOCK_FILE,
};

/// Fresh empty folder under the system temp dir, unique per test.
fn temp_dir(tag: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "ctdz-si-it-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn second_acquire_is_refused_when_first_is_held() {
    let dir = temp_dir("held");
    let first = acquire(&dir).unwrap();
    assert!(matches!(first, Acquired::Primary(_)));
    // The first guard keeps the lock file open without sharing, so a second open conflicts.
    assert!(matches!(acquire(&dir).unwrap(), Acquired::AlreadyRunning));
    drop(first);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn acquire_succeeds_when_previous_holder_released() {
    let dir = temp_dir("released");
    let first = acquire(&dir).unwrap();
    drop(first); // Dropping the guard closes the file, as a dead process would.
    assert!(matches!(acquire(&dir).unwrap(), Acquired::Primary(_)));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn show_request_reaches_running_instance() {
    let dir = temp_dir("show");
    let Acquired::Primary(mut guard) = acquire(&dir).unwrap() else {
        panic!("first acquire must be primary");
    };
    let (tx, rx) = mpsc::channel();
    guard.spawn_show_listener(move || {
        let _ = tx.send(());
    });
    notify_running(&dir).unwrap();
    rx.recv_timeout(Duration::from_secs(5))
        .expect("running instance must receive the show request");
    drop(guard);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn notify_fails_when_no_instance_is_running() {
    let dir = temp_dir("silent");
    assert!(notify_running(&dir).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn acquire_succeeds_when_lock_file_is_stale() {
    let dir = temp_dir("stale");
    // Leftover lock file from a crashed instance: it exists, but nobody holds it open.
    std::fs::write(dir.join(LOCK_FILE), b"").unwrap();
    assert!(matches!(acquire(&dir).unwrap(), Acquired::Primary(_)));
    let _ = std::fs::remove_dir_all(&dir);
}

/// `show_window` / `take_show_request` share one process-wide flag; serialize the tests using it.
static SHOW_FLAG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn show_window_records_consumable_tray_wake_request_once() {
    let _flag = SHOW_FLAG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _ = take_show_request();
    assert!(!take_show_request());
    let ctx = eframe::egui::Context::default();
    show_window(&ctx);
    assert!(take_show_request());
    assert!(!take_show_request());
}

#[test]
fn confirmed_notify_reports_ack_from_live_ui_loop() {
    use zalo_rust::single_instance::{notify_running_confirmed, NotifyOutcome};

    let _flag = SHOW_FLAG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = temp_dir("ack");
    let Acquired::Primary(mut guard) = acquire(&dir).unwrap() else {
        panic!("first acquire must be primary");
    };
    let ctx = eframe::egui::Context::default();
    guard.spawn_show_listener(move || show_window(&ctx));
    // Stand-in for the UI update loop: consume the show request like `gui.rs` does.
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ui_stop = stop.clone();
    let ui = std::thread::spawn(move || {
        while !ui_stop.load(Ordering::Relaxed) {
            let _ = take_show_request();
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    let outcome = notify_running_confirmed(&dir, Duration::from_secs(5)).unwrap();
    stop.store(true, Ordering::Relaxed);
    ui.join().unwrap();
    assert_eq!(outcome, NotifyOutcome::Acknowledged);
    drop(guard);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn confirmed_notify_reports_hung_ui_loop() {
    use zalo_rust::single_instance::{notify_running_confirmed, NotifyOutcome};

    let _flag = SHOW_FLAG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = temp_dir("hung");
    let Acquired::Primary(mut guard) = acquire(&dir).unwrap() else {
        panic!("first acquire must be primary");
    };
    let ctx = eframe::egui::Context::default();
    guard.spawn_show_listener(move || show_window(&ctx));
    // Nobody consumes the request: the primary's UI thread is "hung".
    let outcome = notify_running_confirmed(&dir, Duration::from_millis(400)).unwrap();
    assert_eq!(outcome, NotifyOutcome::Unresponsive);
    let _ = take_show_request();
    drop(guard);
    let _ = std::fs::remove_dir_all(&dir);
}
