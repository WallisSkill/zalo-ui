use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};

use zalo_rust::account_manager::delete_saved_account_in;
use zalo_rust::scheduler::{
    claim_due_scheduled_messages, list_pending_scheduled, recover_stale_sending_messages,
    schedule_message, update_scheduled_message, STALE_SENDING_SECS,
};
use zalo_rust::storage_manager::{relocate_storage_dirs, write_unique_file_atomic};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ctdz-ds-it-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write_bytes(path: &Path, data: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create parent dirs");
    }
    std::fs::write(path, data).expect("write test file");
}

#[test]
fn issue233_relocate_rejects_nested_and_parent_paths_preserving_source() {
    let base = TempDirGuard::new("233-nested");
    let old_root = base.path().join("current");
    let old_photo = old_root.join("media").join("100").join("photos").join("a.jpg");
    let old_cache = old_root.join("cache").join("100").join("thumb.bin");
    write_bytes(&old_photo, b"photo-bytes");
    write_bytes(&old_cache, b"cache-bytes");

    let nested_dest = old_root.join("media").join("sub");
    let err_nested = relocate_storage_dirs(&old_root, &nested_dest)
        .expect_err("nested destination inside current root must be rejected");
    assert!(!err_nested.is_empty());
    assert_eq!(std::fs::read(&old_photo).unwrap(), b"photo-bytes");
    assert_eq!(std::fs::read(&old_cache).unwrap(), b"cache-bytes");

    let err_parent = relocate_storage_dirs(&old_root, base.path())
        .expect_err("parent destination containing current root must be rejected");
    assert!(!err_parent.is_empty());
    assert_eq!(std::fs::read(&old_photo).unwrap(), b"photo-bytes");
    assert_eq!(std::fs::read(&old_cache).unwrap(), b"cache-bytes");
}

#[test]
fn issue233_relocate_preserves_source_and_dest_on_file_conflict() {
    let base = TempDirGuard::new("233-conflict");
    let old_root = base.path().join("old");
    let new_root = base.path().join("new");

    let src_photo = old_root.join("media").join("100").join("photos").join("pic.jpg");
    let src_cache = old_root.join("cache").join("100").join("c.bin");
    let dst_photo = new_root.join("media").join("100").join("photos").join("pic.jpg");

    write_bytes(&src_photo, b"new-source-photo");
    write_bytes(&src_cache, b"source-cache");
    write_bytes(&dst_photo, b"existing-dest-photo");

    let err = relocate_storage_dirs(&old_root, &new_root)
        .expect_err("existing destination file must abort relocation");
    assert!(!err.is_empty());

    assert_eq!(std::fs::read(&src_photo).unwrap(), b"new-source-photo");
    assert_eq!(std::fs::read(&src_cache).unwrap(), b"source-cache");
    assert_eq!(std::fs::read(&dst_photo).unwrap(), b"existing-dest-photo");
}

#[test]
fn issue233_relocate_moves_media_and_cache_cleanly() {
    let base = TempDirGuard::new("233-ok");
    let old_root = base.path().join("old");
    let new_root = base.path().join("new");

    let src_photo = old_root.join("media").join("100").join("photos").join("pic.jpg");
    let src_cache = old_root.join("cache").join("100").join("c.bin");
    write_bytes(&src_photo, b"photo-payload");
    write_bytes(&src_cache, b"cache-payload");

    relocate_storage_dirs(&old_root, &new_root).expect("valid relocation succeeds");

    assert_eq!(
        std::fs::read(new_root.join("media").join("100").join("photos").join("pic.jpg")).unwrap(),
        b"photo-payload"
    );
    assert_eq!(
        std::fs::read(new_root.join("cache").join("100").join("c.bin")).unwrap(),
        b"cache-payload"
    );
    assert!(!old_root.join("media").exists());
    assert!(!old_root.join("cache").exists());
}

#[test]
fn issue230_write_unique_file_atomic_handles_concurrent_same_name() {
    let base = TempDirGuard::new("230-concurrent");
    let target = base.path().join("files");
    std::fs::create_dir_all(&target).unwrap();

    const THREADS: usize = 10;
    let barrier = Arc::new(Barrier::new(THREADS));
    let mut handles = Vec::with_capacity(THREADS);

    for idx in 0..THREADS {
        let dir = target.clone();
        let bar = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let payload = format!("payload-from-thread-{idx}").into_bytes();
            bar.wait();
            let (name, path) = write_unique_file_atomic(&dir, "report.pdf", &payload)
                .expect("atomic write must succeed");
            (name, path, payload)
        }));
    }

    let mut seen_names = HashSet::new();
    let mut seen_paths = HashSet::new();
    for handle in handles {
        let (name, path, payload) = handle.join().expect("thread join");
        assert!(seen_names.insert(name), "duplicate filename produced");
        assert!(seen_paths.insert(path.clone()), "duplicate file path produced");
        assert_eq!(std::fs::read(&path).unwrap(), payload);
    }
    assert_eq!(seen_names.len(), THREADS);
    assert_eq!(seen_paths.len(), THREADS);
}

#[test]
fn issue235_delete_saved_account_in_handles_absent_and_unlocked_accounts() {
    let base = TempDirGuard::new("235-unlocked");
    delete_saved_account_in(base.path(), "123456").expect("absent account returns Ok");

    let acc_dir = base.path().join("accounts");
    write_bytes(&acc_dir.join("123456.json"), b"{}");
    write_bytes(&acc_dir.join("123456_threads.json"), b"[]");
    write_bytes(&acc_dir.join("123456_history.db"), b"db");
    write_bytes(&acc_dir.join("123456_history.db-wal"), b"wal");
    write_bytes(&acc_dir.join("123456_history.db-shm"), b"shm");
    write_bytes(&acc_dir.join("123456").join("sync_identity.json"), b"key");

    delete_saved_account_in(base.path(), "123456").expect("unlocked delete succeeds");

    assert!(!acc_dir.join("123456.json").exists());
    assert!(!acc_dir.join("123456_threads.json").exists());
    assert!(!acc_dir.join("123456_history.db").exists());
    assert!(!acc_dir.join("123456_history.db-wal").exists());
    assert!(!acc_dir.join("123456_history.db-shm").exists());
    assert!(!acc_dir.join("123456").exists());
}

#[cfg(windows)]
#[test]
fn issue235_delete_saved_account_in_returns_err_when_history_db_locked() {
    use std::os::windows::fs::OpenOptionsExt;

    let base = TempDirGuard::new("235-locked");
    let acc_dir = base.path().join("accounts");
    let json_path = acc_dir.join("999888.json");
    let db_path = acc_dir.join("999888_history.db");
    write_bytes(&json_path, b"{}");
    write_bytes(&acc_dir.join("999888_threads.json"), b"[]");
    write_bytes(&db_path, b"locked-db");
    write_bytes(&acc_dir.join("999888").join("sync_identity.json"), b"key");

    let lock_handle = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(&db_path)
        .expect("open history db exclusively");

    let err = delete_saved_account_in(base.path(), "999888")
        .expect_err("locked history db must surface deletion error");
    assert!(err.to_string().contains("999888"));
    assert!(!json_path.exists(), "credential snapshot must be removed first");
    assert!(db_path.exists());

    drop(lock_handle);
    delete_saved_account_in(base.path(), "999888")
        .expect("cleanup succeeds once lock is released");
    assert!(!db_path.exists());
}

#[test]
fn issue234_recover_stale_sending_messages_marks_failed_and_allows_edit() {
    let base = TempDirGuard::new("234-sched");
    let db_path = base.path().join("sched.db");
    let db_str = db_path.to_str().expect("utf8 db path");

    let msg = schedule_message(db_str, "thread-42", "Alice", false, "ping later", 2_000, 1_000)
        .expect("schedule message");
    assert_eq!(msg.status, "pending");

    let claimed = claim_due_scheduled_messages(db_str, 2_500).expect("claim due");
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].id, msg.id);

    let recovered = recover_stale_sending_messages(db_str).expect("recover stale sending");
    assert_eq!(recovered, 1);

    let items = list_pending_scheduled(db_str, None).expect("list pending/failed");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].status, "failed");
    assert!(!items[0].error_msg.is_empty());

    let claimed_again = claim_due_scheduled_messages(db_str, 3_000).expect("claim after recovery");
    assert!(claimed_again.is_empty(), "failed message must not be auto-claimed");

    let updated = update_scheduled_message(db_str, msg.id, "ping updated", 4_000)
        .expect("update failed scheduled message");
    assert!(updated);

    let after_edit = list_pending_scheduled(db_str, None).expect("list after edit");
    assert_eq!(after_edit.len(), 1);
    assert_eq!(after_edit[0].status, "pending");
    assert!(after_edit[0].error_msg.is_empty());
    assert_eq!(after_edit[0].text, "ping updated");
}

#[test]
fn issue234_claim_fails_rows_stuck_in_sending_past_threshold() {
    let base = TempDirGuard::new("234-stale");
    let db_path = base.path().join("sched.db");
    let db_str = db_path.to_str().expect("utf8 db path");

    let msg = schedule_message(db_str, "thread-7", "Bob", false, "hello", 2_000, 1_000)
        .expect("schedule message");
    let claimed = claim_due_scheduled_messages(db_str, 2_000).expect("claim due");
    assert_eq!(claimed.len(), 1);
    // Simulate a lost `mark_scheduled_sent`/`failed` write: the row stays `sending`.

    // Within the in-flight window the row is neither re-claimed nor failed.
    let again = claim_due_scheduled_messages(db_str, 2_060).expect("claim within window");
    assert!(again.is_empty(), "sending row must never be claimed twice");
    let items = list_pending_scheduled(db_str, None).unwrap();
    assert_eq!(items[0].status, "sending");

    // Past the threshold the row surfaces as failed (visible, never auto-resent).
    let later = claim_due_scheduled_messages(db_str, 2_000 + STALE_SENDING_SECS + 1)
        .expect("claim after threshold");
    assert!(later.is_empty(), "stale row must not be auto-resent");
    let items = list_pending_scheduled(db_str, None).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id, msg.id);
    assert_eq!(items[0].status, "failed");
    assert!(!items[0].error_msg.is_empty());
}

#[test]
fn issue234_schema_migration_adds_sending_column_to_legacy_table() {
    let base = TempDirGuard::new("234-legacy");
    let db_path = base.path().join("legacy.db");
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE scheduled_messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                thread_id TEXT NOT NULL,
                thread_name TEXT NOT NULL DEFAULT '',
                is_group INTEGER NOT NULL DEFAULT 0,
                text TEXT NOT NULL,
                deliver_at INTEGER NOT NULL,
                created_at INTEGER NOT NULL,
                status TEXT NOT NULL DEFAULT 'pending',
                error_msg TEXT NOT NULL DEFAULT ''
            );
            INSERT INTO scheduled_messages (thread_id, text, deliver_at, created_at, status)
            VALUES ('t', 'legacy stuck', 10, 1, 'sending');",
        )
        .unwrap();
    }
    let db_str = db_path.to_str().unwrap();
    // Legacy rows have no start time (0), so they are already past the threshold.
    let claimed = claim_due_scheduled_messages(db_str, 100_000).expect("claim on legacy db");
    assert!(claimed.is_empty());
    let items = list_pending_scheduled(db_str, None).unwrap();
    assert_eq!(items[0].status, "failed");
}

#[test]
fn issue233_failed_relocation_rolls_back_partial_destination_copy() {
    let base = TempDirGuard::new("233-rollback");
    let old_root = base.path().join("old");
    let new_root = base.path().join("new");

    let src_photo = old_root.join("media").join("100").join("photos").join("a.jpg");
    let src_video = old_root.join("media").join("100").join("videos").join("b.mp4");
    let src_cache = old_root.join("cache").join("100").join("c.bin");
    write_bytes(&src_photo, b"photo");
    write_bytes(&src_video, &vec![7u8; 256 * 1024]);
    write_bytes(&src_cache, b"src-cache");
    // `media` copies fine, then `cache` hits a conflict: the media copy must be undone.
    let dst_cache = new_root.join("cache").join("100").join("c.bin");
    write_bytes(&dst_cache, b"dest-cache");

    let err = relocate_storage_dirs(&old_root, &new_root).expect_err("conflict aborts");
    assert!(!err.is_empty());

    assert_eq!(std::fs::read(&src_photo).unwrap(), b"photo");
    assert_eq!(std::fs::read(&src_video).unwrap().len(), 256 * 1024);
    assert_eq!(std::fs::read(&src_cache).unwrap(), b"src-cache");
    assert_eq!(std::fs::read(&dst_cache).unwrap(), b"dest-cache");
    assert!(
        !new_root.join("media").exists(),
        "partially copied media tree must be rolled back"
    );
}
