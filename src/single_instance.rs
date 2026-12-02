//! One GUI process per data folder.
//!
//! The first GUI takes an exclusive `flock` on `ctdozlite.lock` and listens on the Unix socket
//! `ctdozlite.sock`, both in the data folder. A second launch finds the lock held, asks the
//! running GUI to show its window through the socket, and exits. The TUI and headless modes
//! take no lock: they are run on purpose from a terminal, so a running GUI must not stop them.
//!
//! On Windows the lock is a file opened with no share mode, so a second open fails with
//! `ERROR_SHARING_VIOLATION` while the first holds it. The show request is an auto-reset named
//! event (`Local\ctdozlite-show-<hash>`) created by the primary. On other targets this module
//! is a no-op and every launch runs.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

static SHOW_REQUESTED: AtomicBool = AtomicBool::new(false);

/// How long the listener waits for the UI thread to consume a show request before it
/// stops acknowledging it.
#[cfg(windows)]
const ACK_CONSUME_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Consume any pending show request recorded for the GUI thread.
///
/// Called from the UI update loop, so a consumed request proves the UI thread is alive;
/// on Windows the listener then acknowledges it to the launch that sent it (#198).
pub fn take_show_request() -> bool {
    SHOW_REQUESTED.swap(false, Ordering::AcqRel)
}

/// What happened to a show request sent to the running GUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotifyOutcome {
    /// The running GUI's UI thread consumed the request.
    Acknowledged,
    /// The request was delivered but the running build cannot acknowledge it.
    Delivered,
    /// The request was delivered but the UI thread did not consume it in time: the
    /// other process is alive yet unresponsive (hung, or stuck while exiting).
    Unresponsive,
}

/// File whose `flock` (Unix) or unshared open (Windows) marks the running GUI. The kernel
/// releases it when the holder exits or crashes, so a file left behind never blocks the next
/// launch.
pub const LOCK_FILE: &str = "ctdozlite.lock";
/// Unix socket the running GUI listens on for "show your window" requests.
pub const SOCKET_FILE: &str = "ctdozlite.sock";
/// Request a second launch sends to the running GUI. Unix only: Windows uses the show event.
#[cfg(unix)]
const SHOW_REQUEST: &[u8] = b"show\n";

/// Result of [`acquire`].
pub enum Acquired {
    /// This process is the only GUI for the folder; keep the guard alive until exit.
    Primary(InstanceGuard),
    /// Another process holds the lock.
    AlreadyRunning,
}

/// Holds the instance lock (and, on Unix, the bound show-request socket; on Windows, the show
/// event).
pub struct InstanceGuard {
    #[cfg(unix)]
    _lock: std::fs::File,
    #[cfg(unix)]
    listener: Option<std::os::unix::net::UnixListener>,
    /// `None` when the lock could not be taken and the launch failed open.
    #[cfg(windows)]
    _lock: Option<std::fs::File>,
    /// Raw `HANDLE` of the show event, stored as `usize` so the guard stays `Send`. `0` means
    /// none; it is taken by `spawn_show_listener` or closed on drop.
    #[cfg(windows)]
    show_event: usize,
    /// Raw `HANDLE` of the ack event (`0` = none), signalled once the UI thread consumed a
    /// show request, so a second launch can tell a live GUI from a hung one (#198).
    #[cfg(windows)]
    ack_event: usize,
}

#[cfg(windows)]
impl Drop for InstanceGuard {
    fn drop(&mut self) {
        if self.ack_event != 0 {
            // SAFETY: same ownership rule as `show_event` below.
            unsafe { windows_sys::Win32::Foundation::CloseHandle(self.ack_event as _) };
        }
        if self.show_event != 0 {
            // SAFETY: `show_event` is a handle this guard created and still owns (it is zeroed
            // once moved into the listener thread), so closing it here runs exactly once.
            unsafe { windows_sys::Win32::Foundation::CloseHandle(self.show_event as _) };
        }
    }
}

/// Try to become the only GUI process for `dir`. Never blocks.
///
/// # Errors
/// Returns an error when the lock file cannot be opened or `flock` fails for a reason other
/// than another holder. Callers should fail open and start anyway.
#[cfg(unix)]
pub fn acquire(dir: &Path) -> std::io::Result<Acquired> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join(LOCK_FILE))?;
    // SAFETY: `lock` owns a valid open descriptor for the duration of the call.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let err = std::io::Error::last_os_error();
        return if err.kind() == std::io::ErrorKind::WouldBlock {
            Ok(Acquired::AlreadyRunning)
        } else {
            Err(err)
        };
    }
    // We hold the lock, so any socket file is left over from a dead instance.
    let socket = dir.join(SOCKET_FILE);
    let _ = std::fs::remove_file(&socket);
    // Fail open: without the socket a second launch cannot raise this window, but it is still
    // refused by the lock above.
    let listener = match std::os::unix::net::UnixListener::bind(&socket) {
        Ok(listener) => Some(listener),
        Err(err) => {
            crate::logger::log_error("single_instance::acquire", &err.to_string());
            None
        }
    };
    Ok(Acquired::Primary(InstanceGuard {
        _lock: lock,
        listener,
    }))
}

/// Try to become the only GUI process for `dir`. Never blocks.
///
/// # Errors
/// Returns an error when the lock file cannot be opened for a reason other than another holder.
#[cfg(windows)]
pub fn acquire(dir: &Path) -> std::io::Result<Acquired> {
    use std::os::windows::fs::OpenOptionsExt;

    /// `ERROR_SHARING_VIOLATION`: the file is already open by the running GUI.
    const ERROR_SHARING_VIOLATION: i32 = 32;

    // share_mode(0): no other open of this file is allowed while we hold it.
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .open(dir.join(LOCK_FILE))
    {
        Ok(file) => Ok(Acquired::Primary(InstanceGuard {
            _lock: Some(file),
            show_event: create_show_event(dir),
            ack_event: create_named_event(dir, "ack"),
        })),
        Err(err) if err.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => {
            // Any process can hold the file open (antivirus, search indexer, sync tools), so the
            // lock alone does not prove a GUI is running. Only a published show event does; the
            // wait covers the gap between the primary taking the lock and creating the event.
            if show_event_exists(dir, std::time::Duration::from_millis(500)) {
                Ok(Acquired::AlreadyRunning)
            } else {
                crate::logger::log_error(
                    "single_instance::acquire",
                    "lock file held by another process; starting without the instance lock",
                );
                Ok(Acquired::Primary(InstanceGuard {
                    _lock: None,
                    show_event: 0,
                    ack_event: 0,
                }))
            }
        }
        Err(err) => Err(err),
    }
}

/// Open the show event of `dir` with `EVENT_MODIFY_STATE`. The caller owns the returned handle.
#[cfg(windows)]
fn open_show_event(dir: &Path) -> std::io::Result<windows_sys::Win32::Foundation::HANDLE> {
    open_named_event(dir, "show", windows_sys::Win32::System::Threading::EVENT_MODIFY_STATE)
}

/// Open the `kind` event of `dir` with `access`. The caller owns the returned handle.
#[cfg(windows)]
fn open_named_event(
    dir: &Path,
    kind: &str,
    access: u32,
) -> std::io::Result<windows_sys::Win32::Foundation::HANDLE> {
    use windows_sys::Win32::System::Threading::OpenEventW;

    let name = event_name(dir, kind);
    // SAFETY: `name` is a nul-terminated UTF-16 buffer valid for the call; handle inheritance is
    // not requested.
    let handle = unsafe { OpenEventW(access, 0, name.as_ptr()) };
    if handle.is_null() {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(handle)
    }
}

/// Poll for the show event of `dir` until it appears or `wait` runs out.
#[cfg(windows)]
fn show_event_exists(dir: &Path, wait: std::time::Duration) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;

    let deadline = std::time::Instant::now() + wait;
    loop {
        if let Ok(handle) = open_show_event(dir) {
            // SAFETY: `handle` was just opened and is not used after this call.
            unsafe { CloseHandle(handle) };
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// No-op on targets without a lock: every launch is primary.
///
/// # Errors
/// Never fails.
#[cfg(not(any(unix, windows)))]
pub fn acquire(_dir: &Path) -> std::io::Result<Acquired> {
    Ok(Acquired::Primary(InstanceGuard {}))
}

/// Named auto-reset event for "show your window", scoped to `dir` so two data folders do not
/// signal each other. Fails open: `0` means no event, and a second launch then gets an error
/// from [`notify_running`].
#[cfg(windows)]
fn create_show_event(dir: &Path) -> usize {
    create_named_event(dir, "show")
}

/// Create the auto-reset `kind` event of `dir`; `0` on failure (logged, fail open).
#[cfg(windows)]
fn create_named_event(dir: &Path, kind: &str) -> usize {
    use windows_sys::Win32::System::Threading::CreateEventW;

    let name = event_name(dir, kind);
    // SAFETY: null attributes select the default security descriptor. `name` is a nul-terminated
    // UTF-16 buffer that lives across the call. Manual-reset FALSE makes it auto-reset.
    let handle = unsafe { CreateEventW(std::ptr::null(), 0, 0, name.as_ptr()) };
    if handle.is_null() {
        crate::logger::log_error(
            "single_instance::create_show_event",
            &std::io::Error::last_os_error().to_string(),
        );
        0
    } else {
        handle as usize
    }
}

/// `Local\ctdozlite-<kind>-<hash>` as a nul-terminated UTF-16 buffer. The hash covers the
/// canonical folder path, so every launch of the same data folder computes the same name.
#[cfg(windows)]
fn event_name(dir: &Path, kind: &str) -> Vec<u16> {
    let canonical = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    format!(
        "Local\\ctdozlite-{kind}-{:016x}",
        fnv1a(canonical.to_string_lossy().as_bytes())
    )
    .encode_utf16()
    .chain(std::iter::once(0))
    .collect()
}

/// FNV-1a, 64-bit. Unlike `DefaultHasher`, its output is fixed across Rust releases, so an old
/// and a new build of the app agree on the event name.
#[cfg(windows)]
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Ask the GUI that holds the lock for `dir` to show its window.
///
/// # Errors
/// Returns an error when the running GUI is not listening (older build, or its socket failed).
#[cfg(unix)]
pub fn notify_running(dir: &Path) -> std::io::Result<()> {
    use std::io::Write;
    let mut stream = std::os::unix::net::UnixStream::connect(dir.join(SOCKET_FILE))?;
    stream.write_all(SHOW_REQUEST)
}

/// Signal the show event of the GUI that holds the lock for `dir`.
///
/// # Errors
/// Returns an error when the event does not exist (no running GUI, or it failed to create it).
#[cfg(windows)]
pub fn notify_running(dir: &Path) -> std::io::Result<()> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::SetEvent;

    let handle = open_show_event(dir)?;
    // SAFETY: `handle` was just opened successfully with EVENT_MODIFY_STATE.
    let result = if unsafe { SetEvent(handle) } == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    };
    // SAFETY: `handle` is the valid handle opened above and is not used after this call.
    unsafe { CloseHandle(handle) };
    result
}

/// No-op on targets without the show signal.
///
/// # Errors
/// Never fails.
#[cfg(not(any(unix, windows)))]
pub fn notify_running(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Like [`notify_running`], but on Windows also waits up to `wait` for the running GUI's UI
/// thread to acknowledge, so a hung instance is reported instead of a silent exit (#198).
///
/// # Errors
/// Same as [`notify_running`].
#[cfg(windows)]
pub fn notify_running_confirmed(
    dir: &Path,
    wait: std::time::Duration,
) -> std::io::Result<NotifyOutcome> {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::WaitForSingleObject;
    /// Standard `SYNCHRONIZE` access right (lives behind an extra windows-sys feature).
    const SYNCHRONIZE: u32 = 0x0010_0000;

    // Open the ack event first so its signal cannot be missed. Older builds have none.
    let ack = open_named_event(dir, "ack", SYNCHRONIZE).ok();
    if let Some(ack) = ack {
        // Drain an ack left signalled by an earlier launch (auto-reset: a zero wait consumes it).
        // SAFETY: `ack` was just opened with SYNCHRONIZE.
        unsafe { WaitForSingleObject(ack, 0) };
    }
    let sent = notify_running(dir);
    let Some(ack) = ack else {
        return sent.map(|()| NotifyOutcome::Delivered);
    };
    let outcome = sent.map(|()| {
        let ms = u32::try_from(wait.as_millis()).unwrap_or(u32::MAX);
        // SAFETY: `ack` was opened above with SYNCHRONIZE and is closed only below.
        if unsafe { WaitForSingleObject(ack, ms) } == WAIT_OBJECT_0 {
            NotifyOutcome::Acknowledged
        } else {
            NotifyOutcome::Unresponsive
        }
    });
    // SAFETY: `ack` is the valid handle opened above and is not used after this call.
    unsafe { CloseHandle(ack) };
    outcome
}

/// Non-Windows targets have no acknowledgement channel: delivery is the best signal.
///
/// # Errors
/// Same as [`notify_running`].
#[cfg(not(windows))]
pub fn notify_running_confirmed(
    dir: &Path,
    _wait: std::time::Duration,
) -> std::io::Result<NotifyOutcome> {
    notify_running(dir).map(|()| NotifyOutcome::Delivered)
}

impl InstanceGuard {
    /// Serve show requests on a dedicated thread, calling `on_show` for each one. The thread
    /// blocks on `accept`, never on the UI thread (INV-3), and lives until the process exits.
    /// Requests sent before this call wait in the socket backlog.
    pub fn spawn_show_listener(&mut self, on_show: impl Fn() + Send + 'static) {
        #[cfg(unix)]
        if let Some(listener) = self.listener.take() {
            let spawned = std::thread::Builder::new()
                .name("ctdozlite-instance".into())
                .spawn(move || serve(listener, on_show));
            if let Err(err) = spawned {
                crate::logger::log_error("single_instance::spawn_show_listener", &err.to_string());
            }
        }
        #[cfg(windows)]
        if self.show_event != 0 {
            let event = std::mem::take(&mut self.show_event);
            let ack = std::mem::take(&mut self.ack_event);
            let spawned = std::thread::Builder::new()
                .name("ctdozlite-instance".into())
                .spawn(move || serve_events(event, ack, on_show));
            if let Err(err) = spawned {
                crate::logger::log_error("single_instance::spawn_show_listener", &err.to_string());
                // SAFETY: the thread never started, so this function still owns both handles.
                unsafe {
                    windows_sys::Win32::Foundation::CloseHandle(event as _);
                    if ack != 0 {
                        windows_sys::Win32::Foundation::CloseHandle(ack as _);
                    }
                }
            }
        }
        #[cfg(not(any(unix, windows)))]
        let _ = on_show;
    }
}

/// Wait on the show event and call `on_show` for each signal. Once the UI thread consumed
/// the request ([`take_show_request`]), signal `ack` (when non-zero). Exits and closes the
/// handles when the wait fails.
#[cfg(windows)]
fn serve_events(event: usize, ack: usize, on_show: impl Fn()) {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{SetEvent, WaitForSingleObject, INFINITE};

    loop {
        // SAFETY: `event` is the handle moved into this thread by `spawn_show_listener`, which
        // zeroed its copy in the guard, so this thread is its only user until the close below.
        let status = unsafe { WaitForSingleObject(event as _, INFINITE) };
        if status != WAIT_OBJECT_0 {
            break;
        }
        on_show();
        if ack != 0 {
            // A live UI loop clears the flag within a frame or two; a hung one never does.
            let deadline = std::time::Instant::now() + ACK_CONSUME_WAIT;
            while SHOW_REQUESTED.load(Ordering::Acquire) && std::time::Instant::now() < deadline
            {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            if !SHOW_REQUESTED.load(Ordering::Acquire) {
                // SAFETY: `ack` was moved into this thread together with `event`.
                unsafe { SetEvent(ack as _) };
            }
        }
    }
    // SAFETY: same ownership as above; no wait is pending once the loop has exited.
    unsafe {
        CloseHandle(event as _);
        if ack != 0 {
            CloseHandle(ack as _);
        }
    }
}

#[cfg(unix)]
fn serve(listener: std::os::unix::net::UnixListener, on_show: impl Fn()) {
    use std::io::Read;
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        // A client that connects and never writes must not stall the loop.
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(1)));
        let mut buf = [0u8; 16];
        let mut len = 0;
        while len < buf.len() {
            match stream.read(&mut buf[len..]) {
                Ok(0) | Err(_) => break,
                Ok(n) => len += n,
            }
            if buf[..len].ends_with(b"\n") {
                break;
            }
        }
        if &buf[..len] == SHOW_REQUEST {
            on_show();
        }
    }
}

/// Bring the GUI window back from the tray, a minimized state, or behind other windows.
pub fn show_window(ctx: &eframe::egui::Context) {
    #[cfg(windows)]
    {
        SHOW_REQUESTED.store(true, Ordering::Release);
    }
    #[cfg(not(windows))]
    {
        use eframe::egui::ViewportCommand;
        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(ViewportCommand::Focus);
    }
    ctx.request_repaint();
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    /// Fresh empty folder under the system temp dir; short enough for a Unix socket path.
    fn temp_dir(tag: &str) -> std::path::PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ctdz-si-{tag}-{}-{}",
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
        // flock is per open file description, so a second open in this process conflicts
        // exactly like another process would.
        assert!(matches!(acquire(&dir).unwrap(), Acquired::AlreadyRunning));
        drop(first);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn acquire_succeeds_when_lock_and_socket_files_are_stale() {
        let dir = temp_dir("stale");
        // Leftovers of a crashed instance: the files exist, but nobody holds the lock.
        std::fs::write(dir.join(LOCK_FILE), b"").unwrap();
        std::fs::write(dir.join(SOCKET_FILE), b"").unwrap();
        let guard = acquire(&dir).unwrap();
        let Acquired::Primary(guard) = guard else {
            panic!("stale files must not block a new instance");
        };
        assert!(
            guard.listener.is_some(),
            "stale socket file must be replaced"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn acquire_succeeds_when_previous_holder_released() {
        let dir = temp_dir("released");
        let first = acquire(&dir).unwrap();
        drop(first); // Closing the descriptor is what the kernel does when the holder dies.
        assert!(matches!(acquire(&dir).unwrap(), Acquired::Primary(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn notify_running_triggers_show_when_primary_listens() {
        let dir = temp_dir("notify");
        let Acquired::Primary(mut guard) = acquire(&dir).unwrap() else {
            panic!("first acquire must be primary");
        };
        let (tx, rx) = mpsc::channel();
        guard.spawn_show_listener(move || {
            let _ = tx.send(());
        });
        assert!(matches!(acquire(&dir).unwrap(), Acquired::AlreadyRunning));
        notify_running(&dir).unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("running instance must receive the show request");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn notify_running_fails_when_nobody_listens() {
        let dir = temp_dir("silent");
        assert!(notify_running(&dir).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
