//! Paged history sync for groups, "Cloud của tôi", and mobile message sync (`Đồng bộ tin nhắn từ điện thoại`, #19, #23, #68).
//!
//! - Group & Cloud history walks `/api/cm/getoldv2` backwards 50 messages at a time from the oldest
//!   message already in `zalo_history.db`, so a second run resumes where the first stopped.
//! - Phone message sync (`sync_phone_messages`, #68) triggers Zalo's mobile pull endpoints
//!   (`/api/message/pull_mobile_msg` cmd `12000` & `/api/transfer-sync-v2/request-sync` cmd `12888`),
//!   drains `lp_chat` multi-batch queues (`getChatFromPolling`), batch-queries `/api/preloadconvers/get-last-msgs`
//!   across all 1-1 and group threads in 25-thread chunks, and syncs recent cloud/group history into `zalo_history.db`.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::Result;

use crate::chat::{self, Thread};
use crate::session::Session;
use crate::store::{self, MessageStore};

const PAGE: u32 = 50;
/// Pages per thread per run (1 000 messages); run again to go further back.
const MAX_PAGES: usize = 20;
const PAUSE: Duration = Duration::from_millis(400);

/// Set by the GUI's "Dừng" button; checked between pages.
pub static CANCEL: AtomicBool = AtomicBool::new(false);
/// True while a Cloud/Group sync runs, so a second click doesn't start a parallel one.
pub static RUNNING: AtomicBool = AtomicBool::new(false);

/// Set by the GUI's "Dừng đồng bộ điện thoại" button (#68).
pub static PHONE_SYNC_CANCEL: AtomicBool = AtomicBool::new(false);
/// True while a phone message sync (`sync_phone_messages`) is active (#68).
pub static PHONE_SYNC_RUNNING: AtomicBool = AtomicBool::new(false);
pub(crate) static PHONE_SYNC_V1_REQUESTED: AtomicBool = AtomicBool::new(false);

struct PhoneSyncV1Request;

impl Drop for PhoneSyncV1Request {
    fn drop(&mut self) {
        PHONE_SYNC_V1_REQUESTED.store(false, Ordering::Release);
    }
}

async fn persist_thread_snapshot(db_path: &str, snapshot: Thread) -> Result<usize> {
    let acc_db = db_path.to_string();
    tokio::task::spawn_blocking(move || {
        let n = store::persist_threads(
            &mut MessageStore::open(&acc_db)?,
            std::slice::from_ref(&snapshot),
        )?;
        Ok(n)
    })
    .await?
}

/// Fetch older pages for `t` until the server has nothing older, `MAX_PAGES` is hit, or the user
/// cancels. Each page is committed immediately so a crash or cancel loses nothing. SQLite work
/// runs on the blocking pool; no connection is held across an await.
/// Returns how many messages were new to the database.
pub async fn sync_thread(s: &Session, t: &mut Thread) -> Result<usize> {
    let id = t.id.clone();
    let uin = s
        .login
        .as_ref()
        .map(|l| l.uin.as_str())
        .unwrap_or_default()
        .to_string();
    let db_path = store::db_path_for_account(&uin);

    let db_for_load = db_path.clone();
    let id_for_load = id.clone();
    let mut loaded_vec = vec![t.clone()];
    let (loaded_thread, oldest_db) = tokio::task::spawn_blocking(move || {
        store::load_history_into_threads(&db_for_load, &mut loaded_vec, 1000);
        let oldest = MessageStore::open(&db_for_load)
            .ok()
            .and_then(|st| st.oldest_msg_id(&id_for_load));
        let loaded = loaded_vec.into_iter().next().unwrap_or_default();
        (loaded, oldest)
    })
    .await?;
    *t = loaded_thread;

    let mut added = 0;
    let mut is_old = false;
    let mut cursor = oldest_db.unwrap_or_default();

    if t.messages.is_empty() {
        let resp = match chat::get_cloud_messages(s, &t.id, "0", false, PAGE).await {
            Ok(r) => r,
            Err(e) if chat::is_cloud_stop_retry(&e) => return Ok(0),
            Err(e) => return Err(e),
        };
        let before = t.messages.len();
        chat::merge_group_history(t, &resp);
        if t.messages.len() > before {
            added += persist_thread_snapshot(&db_path, t.clone()).await?;
        }
        let (has_more, next_is_old, resp_cursor) = chat::parse_cloud_page_meta(&resp);
        if !has_more {
            return Ok(added);
        }
        is_old = next_is_old;
        cursor = require_next_cursor(resp_cursor.or_else(|| next_cursor(t, "")), "")?;
        tokio::time::sleep(PAUSE).await;
    } else if cursor.is_empty() {
        cursor = next_cursor(t, "").unwrap_or_else(|| "0".to_string());
    }

    for _ in 0..MAX_PAGES {
        if CANCEL.load(Ordering::Relaxed) {
            break;
        }
        let resp = match chat::get_cloud_messages(s, &t.id, &cursor, is_old, PAGE).await {
            Ok(r) => r,
            Err(e) if chat::is_cloud_stop_retry(&e) => break,
            Err(e) => return Err(e),
        };
        let (has_more, next_is_old, resp_cursor) = chat::parse_cloud_page_meta(&resp);
        let before = t.messages.len();
        chat::merge_group_history(t, &resp);
        if t.messages.len() > before {
            added += persist_thread_snapshot(&db_path, t.clone()).await?;
        }
        if t.messages.len() == before && !is_old && next_is_old && has_more {
            // Server signaled cold-storage pagination (`isOld = 1`) for this cursor; retry page once via getoldv2.
            is_old = true;
            tokio::time::sleep(PAUSE).await;
            continue;
        }
        is_old = next_is_old;
        if !has_more {
            break;
        }
        cursor = require_next_cursor(resp_cursor.or_else(|| next_cursor(t, &cursor)), &cursor)?;
        tokio::time::sleep(PAUSE).await;
    }
    Ok(added)
}

fn sync_error_summary(error: &anyhow::Error) -> String {
    if let Some(error) = error.downcast_ref::<crate::session::SessionError>() {
        format!("Zalo trả mã lỗi {}", error.code)
    } else if let Some(error) = error.downcast_ref::<reqwest::Error>() {
        if error.is_timeout() {
            "hết thời gian chờ kết nối".into()
        } else {
            "lỗi kết nối đến Zalo".into()
        }
    } else {
        "lỗi đồng bộ; xem log --dev".into()
    }
}

/// The oldest server message id after a merge, or `None` when the page didn't move the cursor
/// back (the server returned only messages we already had); continuing would loop forever.
/// Local echoes (`out_*`) are not valid cursors, hence the digits-only filter.
fn next_cursor(t: &Thread, current: &str) -> Option<String> {
    let oldest = t
        .messages
        .iter()
        .map(|m| m.id.as_str())
        .find(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))?;
    (oldest != current).then(|| oldest.to_string())
}

fn require_next_cursor(candidate: Option<String>, current: &str) -> Result<String> {
    candidate
        .filter(|cursor| !cursor.is_empty() && cursor != current)
        .ok_or_else(|| {
            anyhow::anyhow!("server indicated more history but the cursor did not advance")
        })
}

/// Phone-issued sync `temp_key` per account uin (session-scoped secret; never log the value).
///
/// The phone sends it once via `transfer_after_login` right after a QR login. It is persisted
/// in `session.json` (`SavedSession::mobile_temp_key`) so a restart with a saved session can
/// still address sync requests (`cmd 590` / `cmd 12000`) to the phone (#236).
static MOBILE_TEMP_KEYS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, String>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Record the `temp_key` for `uin`; an empty value forgets it.
pub fn set_mobile_temp_key_for(uin: &str, temp_key: &str) {
    let uin = uin.trim();
    if uin.is_empty() {
        return;
    }
    if let Ok(mut g) = MOBILE_TEMP_KEYS.lock() {
        let key = temp_key.trim();
        if key.is_empty() {
            g.remove(uin);
        } else {
            g.insert(uin.to_string(), key.to_string());
        }
    }
}

/// The `temp_key` known for `uin`, or an empty string.
pub fn mobile_temp_key_for(uin: &str) -> String {
    MOBILE_TEMP_KEYS
        .lock()
        .ok()
        .and_then(|g| g.get(uin.trim()).cloned())
        .unwrap_or_default()
}

/// Record a fresh `temp_key` received from a `transfer_after_login` control event
/// for the active account.
pub fn set_latest_mobile_temp_key(temp_key: &str) {
    set_mobile_temp_key_for(&crate::account_manager::active_uin(), temp_key);
}

/// Return the `temp_key` issued by the active account's phone on login (if any).
pub fn latest_mobile_temp_key() -> String {
    mobile_temp_key_for(&crate::account_manager::active_uin())
}

/// True when the active account has a phone-issued `temp_key` (cheap; safe on the UI thread).
pub fn has_mobile_temp_key() -> bool {
    !latest_mobile_temp_key().is_empty()
}

/// Vietnamese hint shown when no `temp_key` is available for phone sync.
pub const MISSING_TEMP_KEY_HINT: &str = "Chưa có khoá đồng bộ do điện thoại cấp (tempKey) — cần đăng xuất rồi đăng nhập lại bằng QR để đồng bộ từ điện thoại.";

/// Log only whether a `temp_key` is present and its length, never its value.
pub(crate) fn log_temp_key_presence(context: &str, temp_key_len: usize) {
    crate::logger::log_sync(&format!(
        "{context}: tempKey {} (len={temp_key_len})",
        if temp_key_len == 0 { "RỖNG" } else { "có" },
    ));
}
static LAST_MOBILE_SYNC_STATUS: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Record the latest status returned by the user's phone (`WaitingConfirmOnPhone`, `MobileBusyRestoring`, etc.).
pub fn set_last_mobile_sync_status(status: Option<String>) {
    if let Ok(mut g) = LAST_MOBILE_SYNC_STATUS.lock() {
        *g = status;
    }
}

static LAST_PHONE_SYNC_ERROR: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn set_last_phone_sync_error(error: Option<String>) {
    if let Ok(mut g) = LAST_PHONE_SYNC_ERROR.lock() {
        *g = error;
    }
}

/// Why the phone (Sync V2) step of the last `sync_phone_messages` run could not start,
/// e.g. no Zalo PC WASM on this machine. `None` when it started or was not attempted.
pub fn last_phone_sync_error() -> Option<String> {
    LAST_PHONE_SYNC_ERROR.lock().ok().and_then(|g| g.clone())
}

/// Read the latest status returned by the user's phone during `sync_phone_messages`.
pub fn last_mobile_sync_status() -> Option<String> {
    LAST_MOBILE_SYNC_STATUS.lock().ok().and_then(|g| g.clone())
}


static CURRENT_SYNC_KEYS: std::sync::Mutex<Option<(rsa::RsaPrivateKey, String)>> =
    std::sync::Mutex::new(None);

/// Retrieve the active RSA 2048 keys used for mobile sync decryption without consuming them.
pub fn get_sync_keys() -> Option<(rsa::RsaPrivateKey, String)> {
    CURRENT_SYNC_KEYS.lock().ok().and_then(|g| g.clone())
}

/// Retrieve the active RSA 2048 public key.
pub fn get_sync_public_key() -> Option<String> {
    CURRENT_SYNC_KEYS.lock().ok().and_then(|g| g.as_ref().map(|(_, pub_k)| pub_k.clone()))
}
/// Clear the active sync keys once sync is finalized.
pub fn clear_sync_keys() {
    if let Ok(mut g) = CURRENT_SYNC_KEYS.lock() {
        *g = None;
    }
}

/// Load (hoặc gen 1 lần + lưu `accounts/<uin>/sync_rsa_identity.json`) RSA-2048 key cố định của
/// tài khoản cho V1 `pullMobileMsg` (`cmd 12000`). Đúng Zalo PC: phone match
/// `pc_name`+`public_key` khi gửi `user_confirm` về — key mới mỗi lần khiến
/// phone thấy thiết bị lạ, bấm vào thông báo không mở được.
pub fn generate_sync_public_key_for(uin: &str) -> String {
    use rsa::pkcs8::{DecodePrivateKey, EncodePrivateKey, EncodePublicKey};
    use rsa::{RsaPrivateKey, RsaPublicKey};
    use base64::Engine;

    let path = crate::account_manager::sync_rsa_path_for(uin);
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(raw) = std::fs::read_to_string(&path) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(pem) = v.get("private_pem").and_then(|x| x.as_str()) {
                if let Ok(priv_key) = RsaPrivateKey::from_pkcs8_pem(pem) {
                    let pub_key = RsaPublicKey::from(&priv_key);
                    if let Ok(der) = pub_key.to_public_key_der() {
                        let b64 = base64::engine::general_purpose::STANDARD.encode(der.as_bytes());
                        if let Ok(mut g) = CURRENT_SYNC_KEYS.lock() {
                            *g = Some((priv_key, b64.clone()));
                        }
                        crate::logger::log_sync("rsa: dùng key đã lưu");
                        return b64;
                    }
                }
            }
        }
    }
    let mut rng = rsa::rand_core::OsRng;
    if let Ok(priv_key) = RsaPrivateKey::new(&mut rng, 2048) {
        let pub_key = RsaPublicKey::from(&priv_key);
        if let Ok(der) = pub_key.to_public_key_der() {
            let b64 = base64::engine::general_purpose::STANDARD.encode(der.as_bytes());
            if let Ok(pem) = priv_key.to_pkcs8_pem(rsa::pkcs8::LineEnding::LF) {
                let doc = serde_json::json!({ "private_pem": pem.as_str() });
                let text = serde_json::to_string_pretty(&doc).unwrap_or_default();
                let _ = crate::data_dir::write_private_atomic(&path, text.as_bytes());
            }
            if let Ok(mut g) = CURRENT_SYNC_KEYS.lock() {
                *g = Some((priv_key, b64.clone()));
            }
            crate::logger::log_sync("rsa: đã gen key mới + lưu");
            return b64;
        }
    }
    String::new()
}

/// Wrapper giữ tương thích chữ ký cũ, tự đọc theo `active_uin()`.
pub fn generate_sync_public_key() -> String {
    let uin = crate::account_manager::active_uin();
    generate_sync_public_key_for(&uin)
}
/// Synchronize 1-1 and group messages from the user's phone and Zalo cloud (`Đồng bộ tin nhắn từ điện thoại`, #68).
///
/// Workflow:
/// 1. Sends mobile pull signal (tries Sync V2 `cmd 590` first for iOS, and automatically falls back
///    to Sync V1 `/api/message/pull_mobile_msg` `cmd 12000` for Android if V2 receives no response).
/// 2. Drains `lp_chat` (`get_chat_from_polling`) across multiple batches to collect queued 1-1 & group messages.
/// 3. Queries `/api/preloadconvers/get-last-msgs` (`get_last_msgs`) in 25-thread batches across all
///    1-1 and group conversations and merges messages into `threads`.
/// 4. Fetches recent & older pages via `/api/cm/getrecentv2` and `/api/cm/getoldv2` for Cloud & groups.
/// 5. Persists all merged messages to per-account SQLite (`accounts/<uin>_history.db`) and cache.
///
/// Returns `(added_messages, synced_threads_count)`.
pub async fn sync_phone_messages<F>(
    s: &Session,
    poll_state: &tokio::sync::Mutex<chat::PollState>,
    threads: &mut Vec<Thread>,
    on_progress: F,
) -> Result<(usize, usize)>
where
    F: FnMut(f32, String),
{
    sync_phone_messages_opts(s, poll_state, threads, true, on_progress).await
}

/// Detailed result for the GUI so partial fetch failures are not reported as success.
#[derive(Debug, Default)]
pub(crate) struct PhoneSyncReport {
    pub(crate) added: usize,
    pub(crate) active_threads: usize,
    pub(crate) warnings: Vec<String>,
}

/// Synchronize messages with explicit control over whether to send a wake-up/pull prompt
/// (`send_phone_prompt`) to the user's phone or only drain server/cloud queues.
pub async fn sync_phone_messages_opts<F>(
    s: &Session,
    poll_state: &tokio::sync::Mutex<chat::PollState>,
    threads: &mut Vec<Thread>,
    send_phone_prompt: bool,
    on_progress: F,
) -> Result<(usize, usize)>
where
    F: FnMut(f32, String),
{
    let report =
        sync_phone_messages_with_report(s, poll_state, threads, send_phone_prompt, on_progress)
            .await?;
    Ok((report.added, report.active_threads))
}

/// Outcome of trying to open a Sync V2 session.
#[derive(Debug)]
enum V2Start {
    /// The request reached the server. `acked` is true once the server confirmed it
    /// (`cmd 590` ack with `err == 0`, or HTTP `cmd 12888` `error_code == 0`).
    Sent { sync_id: String, acked: bool },
    /// Failed on this machine before anything was sent (zproto WASM missing, key
    /// generation, payload build). Not a phone/Android signal.
    LocalError(String),
    /// The server refused the request or the transport failed.
    RemoteError(String),
}

/// How long Zalo PC waits for the `cmd 590` ack (`shared-worker.js` `connectTimeout`).
const V2_ACK_TIMEOUT: Duration = Duration::from_secs(10);
/// Conversations per Sync V2 session. Zalo PC asks the phone for at most 30 conversations
/// per `cmd 590`; one request carrying every local conversation (~300 partitions) is never
/// acked by the server and the phone never sees it (#222, field logs).
const V2_MAX_PARTITIONS_PER_SESSION: usize = 30;
/// Wait for the server to ack a follow-up 590 before giving up on the remaining chunks.
const V2_NEXT_CHUNK_START_WAIT: Duration = Duration::from_secs(10);
/// A V2 session only counts as finished after this long without a new batch or status: the
/// phone may flag `isLast` (or a partition error) before its real uploads arrive.
const V2_FINISH_QUIET: Duration = Duration::from_secs(6);

/// Tries to open a follow-up V2 session: the server sometimes stops acking `cmd 590` for a
/// while after several sessions (#222).
const V2_NEXT_CHUNK_ATTEMPTS: usize = 3;
const V2_NEXT_CHUNK_RETRY_DELAY: Duration = Duration::from_secs(15);
/// Conversations fully synced within this window are skipped by the next phone sync.
const V2_DONE_PARTITION_TTL_SECS: i64 = 7 * 24 * 3600;

fn done_partitions_path(uin: &str) -> Option<std::path::PathBuf> {
    let uin = uin.trim();
    if uin.is_empty() || !uin.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    Some(crate::account_manager::account_dir(uin).join("sync_v2_done_partitions.json"))
}

fn load_done_partitions(uin: &str) -> std::collections::HashMap<String, i64> {
    done_partitions_path(uin)
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

/// Remember that every conversation of a finished V2 session is synced, so an interrupted or
/// repeated phone sync resumes with the conversations still missing.
fn mark_sync_v2_partitions_done(uin: &str, partitions: &[String]) {
    let Some(path) = done_partitions_path(uin) else {
        return;
    };
    let now = crate::login::unix_now();
    let mut done = load_done_partitions(uin);
    done.retain(|_, ts| now - *ts < V2_DONE_PARTITION_TTL_SECS);
    for p in partitions {
        done.insert(p.clone(), now);
    }
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(raw) = serde_json::to_string(&done) {
        let _ = std::fs::write(path, raw);
    }
}

/// Conversations not synced recently first; recently synced ones are dropped while any are
/// still missing (all are synced again once everything is done).
fn order_partitions_for_resume(uin: &str, partitions: Vec<String>) -> Vec<String> {
    let done = load_done_partitions(uin);
    let now = crate::login::unix_now();
    let (pending, recent) = split_pending_partitions(partitions, |p| {
        done.get(p).is_some_and(|ts| now - *ts < V2_DONE_PARTITION_TTL_SECS)
    });
    crate::logger::log_sync(&format!(
        "Sync V2: {} hội thoại chưa đồng bộ, {} đã đồng bộ gần đây",
        pending.len(),
        recent.len()
    ));
    if pending.is_empty() {
        recent
    } else {
        pending
    }
}

fn split_pending_partitions(
    partitions: Vec<String>,
    recently_done: impl Fn(&str) -> bool,
) -> (Vec<String>, Vec<String>) {
    partitions.into_iter().partition(|p| !recently_done(p))
}

/// Split partitions into per-session chunks, newest conversations first (input order).
fn sync_v2_partition_chunks(partitions: &[String]) -> Vec<Vec<String>> {
    partitions
        .chunks(V2_MAX_PARTITIONS_PER_SESSION)
        .map(<[String]>::to_vec)
        .collect()
}

/// How long to wait for the phone's first reply once the server acked `cmd 590`. The user
/// may need to unlock the phone and open Zalo, so 5–10s is far too short (#236).
const V2_PHONE_REPLY_WAIT: Duration = Duration::from_secs(75);
/// Probe window when the `cmd 590` ack never arrived.
const V2_UNACKED_PROBE_WAIT: Duration = Duration::from_secs(10);
/// Gap between disposing the V2 session and sending V1, so the phone does not see the
/// `cmd 591` and `cmd 12000` in the same instant (#236).
const V2_TO_V1_GAP: Duration = Duration::from_secs(2);
/// How long to wait for the user to confirm on the phone after the first reply / V1 send.
const PHONE_CONFIRM_WAIT: Duration = Duration::from_secs(90);
/// Abort the transfer after this long without any new batch or status change.
const PHONE_TRANSFER_IDLE_TIMEOUT: Duration = Duration::from_secs(180);
/// Hard cap on one transfer, however busy it stays.
const PHONE_TRANSFER_MAX: Duration = Duration::from_secs(30 * 60);

/// Open a Sync V2 session and dispatch the request over WebSocket (cmd 590) or HTTP (cmd 12888).
async fn start_sync_v2_session(s: &Session, partitions: &[String]) -> V2Start {
    let sync_id = match chat::wake_phone_sync_v2(s).await {
        Ok(sync_id) => sync_id,
        Err(e) => {
            set_active_v2_sync_id(None);
            crate::logger::log_sync(&format!("V2 mở session FAIL (lỗi cục bộ trên máy): {e}"));
            return V2Start::LocalError(e.to_string());
        }
    };
    let after_seq = sync_ws_ack_seq();
    match chat::send_sync_v2_request_with_queries_id(s, &sync_id, partitions) {
        Ok(Some(req_id)) => {
            remember_open_sync_v2_session(&sync_id);
            match wait_sync_ws_ack(crate::socket::CMD_SYNC_REQUEST, &req_id, after_seq, V2_ACK_TIMEOUT)
                .await
            {
                Some(None | Some(0)) => {
                    crate::logger::log_sync("590 đã được máy chủ ack (err=0)");
                    V2Start::Sent { sync_id, acked: true }
                }
                Some(Some(err)) => {
                    crate::logger::log_sync(&format!("590 bị máy chủ từ chối: err={err}"));
                    release_sync_v2_session(Some(&sync_id), crate::socket::SYNC_DISPOSE_ERROR)
                        .await;
                    V2Start::RemoteError(format!("máy chủ từ chối yêu cầu đồng bộ V2 (mã {err})"))
                }
                None => {
                    crate::logger::log_sync(&format!(
                        "590 chưa được ack sau {}s",
                        V2_ACK_TIMEOUT.as_secs()
                    ));
                    V2Start::Sent { sync_id, acked: false }
                }
            }
        }
        Ok(None) => {
            let req_id = format!("req_12888_{}", crate::login::unix_now());
            match chat::build_sync_v2_payload(s, &sync_id, partitions) {
                Ok(payload) => match chat::request_phone_sync_v2_http(s, &req_id, &payload).await {
                    Ok(resp)
                        if resp.get("error_code").and_then(serde_json::Value::as_i64)
                            == Some(0) =>
                    {
                        crate::logger::log_sync(
                            "V2 WS chưa mở -> gửi HTTP cmd 12888 thành công",
                        );
                        remember_open_sync_v2_session(&sync_id);
                        V2Start::Sent { sync_id, acked: true }
                    }
                    Ok(resp) => {
                        set_active_v2_sync_id(None);
                        crate::logger::log_sync(&format!(
                            "V2 HTTP cmd 12888 bị từ chối: {}",
                            chat::redact_sync_v2_payload_for_log(&resp)
                                .chars()
                                .take(400)
                                .collect::<String>()
                        ));
                        V2Start::RemoteError("máy chủ từ chối yêu cầu đồng bộ V2".to_string())
                    }
                    Err(e) => {
                        set_active_v2_sync_id(None);
                        crate::logger::log_sync(&format!(
                            "V2 WS chưa mở & HTTP cmd 12888 FAIL: {e}"
                        ));
                        V2Start::RemoteError(format!("không gửi được yêu cầu đồng bộ V2: {e}"))
                    }
                },
                Err(e) => {
                    set_active_v2_sync_id(None);
                    crate::logger::log_sync(&format!("V2 build payload HTTP 12888 FAIL: {e}"));
                    V2Start::LocalError(e.to_string())
                }
            }
        }
        Err(e) => {
            set_active_v2_sync_id(None);
            crate::logger::log_sync(&format!("V2 tạo gói cmd 590 FAIL: {e}"));
            V2Start::LocalError(e.to_string())
        }
    }
}

/// How long a "no name found" lookup is trusted before asking the server again.
const SENDER_NAME_NEGATIVE_TTL_SECS: i64 = 7 * 24 * 3600;

/// Load remembered `global_id -> uid` mappings into the in-memory partition map so senders
/// of newly imported messages resolve without any request.
pub(crate) fn preload_global_id_map(uin: &str) {
    let db_path = crate::store::db_path_for_account(uin);
    if let Ok(store) = crate::store::MessageStore::open(&db_path) {
        if let Ok(pairs) = store.load_global_id_map() {
            let entries: Vec<(String, String, bool)> =
                pairs.into_iter().map(|(g, u)| (g, u, false)).collect();
            record_sync_v2_partition_map(&entries);
        }
    }
}

/// Whether a cached message's sender label is still a raw id (noised token or bare uid).
pub(crate) fn is_raw_sender_label(sender: &str) -> bool {
    let noised = (20..=40).contains(&sender.len())
        && sender.bytes().any(|b| b.is_ascii_uppercase())
        && sender.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
    let uid = sender.len() >= 12 && sender.bytes().all(|b| b.is_ascii_digit());
    noised || uid
}

/// Rewrite sender labels in the saved thread list. Its messages were built when they were
/// imported, so labels resolved later in the DB never reached them. Returns labels changed.
pub(crate) fn refresh_cached_sender_labels(uin: &str) -> Result<usize> {
    let store = crate::store::MessageStore::open(&crate::store::db_path_for_account(uin))?;
    let mut threads = crate::chat::load_threads_cache_for(uin);
    let mut changed = 0usize;
    for t in &mut threads {
        for m in &mut t.messages {
            if m.is_outgoing || !is_raw_sender_label(&m.sender) {
                continue;
            }
            if let Some(label) = store.current_sender_label(&t.id, &m.id, &m.sender) {
                if label != m.sender {
                    m.sender = label;
                    changed += 1;
                }
            }
        }
    }
    if changed > 0 {
        crate::chat::save_threads_cache_for(uin, &threads);
    }
    Ok(changed)
}

/// Resolve Sync V2 noised sender ids to real uids (`/api/gid/decrypt`, falling back to the
/// current group members) and fill missing sender names (`/api/social/group/members`), for
/// rows stored by this and earlier syncs. Results are cached in the account DB so later runs
/// only ask the server about ids/uids never seen before. Returns rows updated.
pub(crate) async fn resolve_noised_group_senders(s: &Session, uin: &str) -> Result<usize> {
    let db_path = crate::store::db_path_for_account(uin);
    let now = crate::login::unix_now() as i64;
    let (noised, groups, known_map, cached_names, unnamed) = {
        let store = crate::store::MessageStore::open(&db_path)?;
        let groups: Vec<String> = store
            .noised_sender_threads()?
            .into_iter()
            .filter(|t| t.bytes().all(|b| b.is_ascii_digit()))
            .collect();
        (
            store.noised_sender_ids()?,
            groups,
            store.load_global_id_map()?,
            store.cached_sender_names(now - SENDER_NAME_NEGATIVE_TTL_SECS)?,
            store.unnamed_sender_ids()?,
        )
    };
    let known: std::collections::HashMap<String, String> = known_map.into_iter().collect();
    let mut names: std::collections::HashMap<String, String> = cached_names
        .iter()
        .filter(|(_, n)| !n.is_empty())
        .cloned()
        .collect();
    let checked: std::collections::HashSet<String> =
        cached_names.into_iter().map(|(u, _)| u).collect();
    let mut changed = 0usize;

    if !noised.is_empty() {
        let mut uid_of: std::collections::HashMap<String, String> = noised
            .iter()
            .filter_map(|g| known.get(g).map(|u| (g.clone(), u.clone())))
            .collect();
        let unknown: Vec<String> = noised
            .iter()
            .filter(|g| !uid_of.contains_key(*g))
            .cloned()
            .collect();
        let mut fresh: Vec<(String, String)> = Vec::new();
        if !unknown.is_empty() {
            let decrypted = chat::decrypt_global_ids(s, &unknown).await;
            fresh.extend(decrypted.iter().map(|(g, u)| (g.clone(), u.clone())));
            uid_of.extend(decrypted);
            let still_unknown = unknown.iter().filter(|g| !uid_of.contains_key(*g)).count();
            if still_unknown > 0 && !groups.is_empty() {
                for (gid, (uid, name)) in chat::resolve_group_member_global_ids(s, &groups).await {
                    if !name.is_empty() {
                        names.insert(uid.clone(), name);
                    }
                    if !uid_of.contains_key(&gid) {
                        fresh.push((gid.clone(), uid.clone()));
                        uid_of.insert(gid, uid);
                    }
                }
            }
        }
        crate::logger::log_sync(&format!(
            "người gửi mã hoá: {} id ({} đã nhớ), giải mã mới {}",
            noised.len(),
            noised.len() - unknown.len(),
            fresh.len()
        ));
        if !uid_of.is_empty() {
            let entries: Vec<(String, String, bool)> = uid_of
                .iter()
                .map(|(gid, uid)| (gid.clone(), uid.clone(), false))
                .collect();
            record_sync_v2_partition_map(&entries);
            let map: Vec<(String, String, String)> = uid_of
                .into_iter()
                .map(|(gid, uid)| {
                    let name = names.get(&uid).cloned().unwrap_or_default();
                    (gid, uid, name)
                })
                .collect();
            let db = db_path.clone();
            changed += tokio::task::spawn_blocking(move || -> Result<usize> {
                let mut store = crate::store::MessageStore::open(&db)?;
                if !fresh.is_empty() {
                    store.save_global_id_map(&fresh)?;
                }
                store.remap_sender_ids(&map)
            })
            .await??;
        }
    }

    let unnamed = if noised.is_empty() {
        unnamed
    } else {
        crate::store::MessageStore::open(&db_path)?.unnamed_sender_ids()?
    };
    if !unnamed.is_empty() {
        let to_ask: Vec<String> = unnamed
            .iter()
            .filter(|u| !checked.contains(*u))
            .cloned()
            .collect();
        let (found, answered) = if to_ask.is_empty() {
            Default::default()
        } else {
            chat::lookup_display_names(s, &to_ask).await
        };
        crate::logger::log_sync(&format!(
            "tên người gửi: {} uid chưa có tên, hỏi máy chủ {}, tra được {}",
            unnamed.len(),
            to_ask.len(),
            found.len()
        ));
        // Only cache "no name" for uids the server answered; refused batches are asked again.
        let record: Vec<(String, String)> = to_ask
            .iter()
            .filter(|u| answered.contains(*u))
            .map(|u| (u.clone(), found.get(u).cloned().unwrap_or_default()))
            .collect();
        names.extend(found);
        let pairs: Vec<(String, String)> = unnamed
            .iter()
            .filter_map(|u| names.get(u).map(|n| (u.clone(), n.clone())))
            .collect();
        let db = db_path.clone();
        changed += tokio::task::spawn_blocking(move || -> Result<usize> {
            let mut store = crate::store::MessageStore::open(&db)?;
            if !record.is_empty() {
                store.save_sender_names(&record, now)?;
            }
            if pairs.is_empty() {
                Ok(0)
            } else {
                store.fill_sender_names(&pairs)
            }
        })
        .await??;
    }
    let uin_owned = uin.to_string();
    changed += tokio::task::spawn_blocking(move || refresh_cached_sender_labels(&uin_owned))
        .await??;
    Ok(changed)
}

/// Append the context that explains a phone-sync failure: a missing phone-issued `temp_key`
/// and/or a local Sync V2 failure (e.g. no zproto WASM), each with its remediation.
fn compose_phone_sync_error(
    base: &str,
    temp_key_missing: bool,
    v2_local_error: Option<&str>,
) -> String {
    let mut out = base.trim().to_string();
    if let Some(e) = v2_local_error {
        if !out.contains(e) {
            out.push_str(&format!(
                " · Không mở được đồng bộ V2 (dùng cho iPhone) trên máy này: {e}"
            ));
        }
    }
    if temp_key_missing && !out.contains(MISSING_TEMP_KEY_HINT) {
        out.push_str(" · ");
        out.push_str(MISSING_TEMP_KEY_HINT);
    }
    out
}

/// Synchronize messages and retain non-fatal endpoint failures for the completion event.
///
/// # Errors
/// Returns an error when there is no active login or required local persistence fails.
/// iOS uses Sync V2 (`cmd 590`), Android only Sync V1 (`cmd 12000` -> `.db.crypt`). V2 is sent first alone (two sessions collide on iOS); after a timeout it is released with `cmd 591` and V1 is tried.
/// Sessions left open by earlier attempts are closed sequentially first, so old `syncId`s stop pushing batches (#202/#236).
/// Any new batch or status change extends the idle timeout, so a large transfer is not aborted mid-way.
pub(crate) async fn sync_phone_messages_with_report<F>(
    s: &Session,
    poll_state: &tokio::sync::Mutex<chat::PollState>,
    threads: &mut Vec<Thread>,
    send_phone_prompt: bool,
    mut on_progress: F,
) -> Result<PhoneSyncReport>
where
    F: FnMut(f32, String),
{
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let uin = s
        .login
        .as_ref()
        .map(|l| l.uin.as_str())
        .unwrap_or_default()
        .to_string();
    let pub_key = generate_sync_public_key_for(&uin);
    let before_total: usize = threads.iter().map(|t| t.messages.len()).sum();
    let mut warnings = Vec::new();

    if send_phone_prompt {
        set_last_mobile_sync_status(None);
        set_last_phone_sync_error(None);
        reset_sync_v2_imported_count();

        // Phase 1 — Dual Sync (iOS V2 -> Android V1 fallback):
        let temp_key = mobile_temp_key_for(&uin);
        let temp_key_missing = temp_key.is_empty();
        log_temp_key_presence("đồng bộ điện thoại", temp_key.len());
        if temp_key_missing {
            on_progress(0.06, format!("⚠️ {MISSING_TEMP_KEY_HINT} Vẫn thử gửi yêu cầu…"));
        }

        let leftovers_acked = dispose_leftover_sync_v2_sessions(&uin).await;
        if leftovers_acked > 0 {
            crate::logger::log_sync(&format!("đã đóng {leftovers_acked} phiên Sync V2 cũ"));
        }

        on_progress(
            0.10,
            "📲 Đang gửi yêu cầu đồng bộ tới Zalo trên điện thoại (hãy mở Zalo trên điện thoại và bấm 'Đồng bộ ngay')…".to_string(),
        );
        preload_global_id_map(&uin);
        let partitions = chat::resolve_thread_partitions(s, threads).await;
        crate::logger::log_sync(&format!("Tìm được {} partitions cho sync", partitions.len()));
        let partitions = order_partitions_for_resume(&uin, partitions);
        let v2_chunks = sync_v2_partition_chunks(&partitions);
        let mut v2_chunk_idx = 0usize;
        if v2_chunks.len() > 1 {
            crate::logger::log_sync(&format!(
                "Sync V2: chia {} partitions thành {} phiên (tối đa {} hội thoại/phiên)",
                partitions.len(),
                v2_chunks.len(),
                V2_MAX_PARTITIONS_PER_SESSION
            ));
        }
        let first_chunk: &[String] = v2_chunks.first().map_or(&[][..], Vec::as_slice);

        let mut v2_sync_id = None;
        let mut v2_acked = false;
        let mut v2_local_error: Option<String> = None;
        match start_sync_v2_session(s, first_chunk).await {
            V2Start::Sent { sync_id, acked } => {
                v2_sync_id = Some(sync_id);
                v2_acked = acked;
            }
            V2Start::LocalError(e) => {
                on_progress(
                    0.12,
                    format!("⚠️ Không mở được đồng bộ V2 (dùng cho iPhone) trên máy này: {e} — đang thử đồng bộ V1 (Android)…"),
                );
                v2_local_error = Some(e);
            }
            V2Start::RemoteError(e) => {
                crate::logger::log_sync(&format!("V2 không gửi được tới điện thoại: {e}"));
                warnings.push(format!("Đồng bộ V2: {e}"));
            }
        }

        let mut v2_got_response = false;
        if v2_sync_id.is_some() {
            let probe_window = if v2_acked {
                V2_PHONE_REPLY_WAIT
            } else {
                V2_UNACKED_PROBE_WAIT
            };
            let probe_start = std::time::Instant::now();
            let mut last_shown_secs = u64::MAX;
            while probe_start.elapsed() < probe_window {
                if PHONE_SYNC_CANCEL.load(Ordering::Relaxed) {
                    release_sync_v2_session(
                        v2_sync_id.as_deref(),
                        crate::socket::SYNC_DISPOSE_USER_CANCEL,
                    )
                    .await;
                    return Ok(PhoneSyncReport::default());
                }
                if last_mobile_sync_status().is_some() {
                    v2_got_response = true;
                    break;
                }
                let left = probe_window.saturating_sub(probe_start.elapsed()).as_secs();
                if v2_acked && left / 5 != last_shown_secs / 5 {
                    last_shown_secs = left;
                    on_progress(
                        0.12,
                        format!("📲 Máy chủ đã nhận yêu cầu — đang chờ Zalo trên điện thoại phản hồi (còn {left} giây). Hãy mở khoá điện thoại, mở Zalo và bấm 'Đồng bộ'…"),
                    );
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }

        let mut v1_request = None;
        if !v2_got_response {
            if let Some(sid) = v2_sync_id.take() {
                crate::logger::log_sync(&format!(
                    "Điện thoại chưa phản hồi V2 (590 ack={v2_acked}) — có thể là Android hoặc chưa mở Zalo; dọn phiên rồi chuyển sang V1"
                ));
                // Wait for the 591 ack, then leave a gap before V1 (#236).
                release_sync_v2_session(Some(&sid), crate::socket::SYNC_DISPOSE_OUTDATED).await;
                tokio::time::sleep(V2_TO_V1_GAP).await;
            } else if v2_local_error.is_some() {
                crate::logger::log_sync("V2 lỗi cục bộ (không liên quan điện thoại); chuyển sang V1");
            } else {
                crate::logger::log_sync("V2 không gửi được yêu cầu; chuyển sang V1");
            }
            set_active_v2_sync_id(None);
            set_last_phone_sync_error(None);
            set_last_mobile_sync_status(None);
            if PHONE_SYNC_CANCEL.load(Ordering::Relaxed) {
                return Ok(PhoneSyncReport::default());
            }
            if !pub_key.is_empty() {
                PHONE_SYNC_V1_REQUESTED.store(true, Ordering::Release);
                let request = PhoneSyncV1Request;
                match chat::request_phone_sync(s, &pub_key).await {
                    Ok(resp) => {
                        let ec = resp
                            .get("error_code")
                            .and_then(serde_json::Value::as_i64);
                        let code = ec.map_or_else(|| "missing".to_owned(), |code| code.to_string());
                        crate::logger::log_sync(&format!(
                            "V1 pull_mobile_msg response: error_code={code}"
                        ));
                        if ec == Some(0) {
                            v1_request = Some(request);
                            on_progress(
                                0.15,
                                "📲 Đã gửi yêu cầu đồng bộ tới Zalo trên điện thoại — hãy mở Zalo trên điện thoại và bấm 'Đồng bộ'…".to_string(),
                            );
                        } else {
                            let em = resp
                                .get("error_message")
                                .and_then(|v| v.as_str())
                                .unwrap_or("máy chủ từ chối yêu cầu đồng bộ V1");
                            let err = format!("⚠️ Yêu cầu đồng bộ V1 thất bại (code {code}): {em}");
                            set_last_phone_sync_error(Some(err.clone()));
                            on_progress(0.15, err);
                        }
                    }
                    Err(e) => {
                        crate::logger::log_sync(&format!("V1 pull_mobile_msg FAIL: {e}"));
                        let err = format!("⚠️ Không gửi được yêu cầu đồng bộ tới điện thoại: {e}");
                        set_last_phone_sync_error(Some(err.clone()));
                        on_progress(0.15, err);
                    }
                }
            } else {
                let err = "⚠️ Không tạo được khoá RSA đồng bộ cho điện thoại".to_string();
                set_last_phone_sync_error(Some(err.clone()));
                on_progress(0.15, err);
            }
        }

        let v1_active = v1_request.is_some();
        let confirm_window = if v2_sync_id.is_some() || v1_active {
            PHONE_CONFIRM_WAIT
        } else {
            Duration::ZERO
        };
        let confirm_start = std::time::Instant::now();
        let deadline = confirm_start + confirm_window;
        let mut confirmed = false;
        let mut rejected = false;
        let mut had_error = false;
        let mut saw_phone_status = v2_got_response;
        let mut last_shown_secs = u64::MAX;
        while std::time::Instant::now() < deadline {
            if PHONE_SYNC_CANCEL.load(Ordering::Relaxed) {
                release_sync_v2_session(
                    v2_sync_id.as_deref(),
                    crate::socket::SYNC_DISPOSE_USER_CANCEL,
                )
                .await;
                if v1_active {
                    let _ = chat::cancel_phone_sync(s, &pub_key).await;
                }
                return Ok(PhoneSyncReport::default());
            }
            if let Some(st) = last_mobile_sync_status().as_deref() {
                saw_phone_status = true;
                let is_error = st.contains("Lỗi") || st.contains("Không thể") || st.contains("thất bại");
                if is_error {
                    had_error = true;
                    set_last_phone_sync_error(Some(st.to_string()));
                    on_progress(1.0, st.to_string());
                    break;
                } else if st.contains("từ chối") {
                    rejected = true;
                    set_last_phone_sync_error(Some(st.to_string()));
                    on_progress(1.0, st.to_string());
                    break;
                } else if st.contains("đã xác nhận")
                    || st.contains("đang nén")
                    || st.contains("giải mã")
                    || st.contains("Đang tải và giải mã")
                    || st.contains("bỏ qua 1 phân vùng")
                    || st.contains("chờ gói khóa phiên")
                    || st.contains("Đã nhận gói đồng bộ")
                    || st.contains("thành công")
                {
                    confirmed = true;
                    on_progress(0.40, st.to_string());
                    break;
                } else {
                    on_progress(0.20, st.to_string());
                }
            } else {
                let left = deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .as_secs();
                if left / 5 != last_shown_secs / 5 {
                    last_shown_secs = left;
                    on_progress(
                        0.15,
                        format!("📲 Đã gửi yêu cầu đồng bộ — đang chờ điện thoại phản hồi (còn {left} giây). Hãy mở Zalo trên điện thoại và bấm 'Đồng bộ'…"),
                    );
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        if rejected {
            release_sync_v2_session(v2_sync_id.as_deref(), crate::socket::SYNC_DISPOSE_USER_CANCEL)
                .await;
            if v1_active {
                let _ = chat::cancel_phone_sync(s, &pub_key).await;
            }
            return Ok(PhoneSyncReport::default());
        }

        if confirmed {
            on_progress(0.50, "📲 Đã xác nhận — chờ điện thoại nén & gửi gói tin…".to_string());
            let transfer_start = std::time::Instant::now();
            let hard_deadline = transfer_start + PHONE_TRANSFER_MAX;
            let mut finish_deadline = transfer_start + PHONE_TRANSFER_IDLE_TIMEOUT;
            let mut last_activity = (sync_v2_imported_count(), last_mobile_sync_status());
            let mut last_activity_at = std::time::Instant::now();
            let mut v2_meta_retry_used = false;
            let mut ok = false;
            while std::time::Instant::now() < finish_deadline.min(hard_deadline) {
                if PHONE_SYNC_CANCEL.load(Ordering::Relaxed) {
                    break;
                }
                let activity = (sync_v2_imported_count(), last_mobile_sync_status());
                if activity != last_activity {
                    last_activity = activity;
                    last_activity_at = std::time::Instant::now();
                    finish_deadline = std::time::Instant::now() + PHONE_TRANSFER_IDLE_TIMEOUT;
                }
                let quiet = last_activity_at.elapsed() >= V2_FINISH_QUIET;
                let v2_done = quiet
                    && v2_sync_id.is_some()
                    && is_sync_v2_last_seen()
                    && sync_v2_inflight_count() == 0
                    && v2_sync_id
                        .as_deref()
                        .is_none_or(|sid| pending_sync_v2_batch_count(sid) == 0);
                if v2_done && v2_chunk_idx + 1 < v2_chunks.len() {
                    // Chunk done: release it (591 Success) and request the next 30 conversations.
                    let _ = sync_v2_batch_lock().lock().await;
                    mark_sync_v2_partitions_done(&uin, &v2_chunks[v2_chunk_idx]);
                    release_sync_v2_session(v2_sync_id.as_deref(), crate::socket::SYNC_DISPOSE_SUCCESS)
                        .await;
                    v2_sync_id = None;
                    v2_chunk_idx += 1;
                    let imported_so_far = sync_v2_imported_count();
                    on_progress(
                        0.50 + 0.40 * (v2_chunk_idx as f32 / v2_chunks.len() as f32),
                        format!(
                            "📲 Đã nhập {imported_so_far} tin — đang lấy nhóm hội thoại {}/{} từ điện thoại…",
                            v2_chunk_idx + 1,
                            v2_chunks.len()
                        ),
                    );
                    SYNC_V2_LAST_SEEN.store(false, Ordering::SeqCst);
                    set_last_mobile_sync_status(None);
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    let mut next_open = None;
                    for attempt in 0..V2_NEXT_CHUNK_ATTEMPTS {
                        if attempt > 0 {
                            on_progress(
                                0.50 + 0.40 * (v2_chunk_idx as f32 / v2_chunks.len() as f32),
                                format!(
                                    "⏳ Máy chủ tạm chưa nhận phiên {}/{} — thử lại sau {} giây…",
                                    v2_chunk_idx + 1,
                                    v2_chunks.len(),
                                    V2_NEXT_CHUNK_RETRY_DELAY.as_secs()
                                ),
                            );
                            tokio::time::sleep(V2_NEXT_CHUNK_RETRY_DELAY).await;
                            if PHONE_SYNC_CANCEL.load(Ordering::Relaxed) {
                                break;
                            }
                        }
                        match tokio::time::timeout(
                            V2_ACK_TIMEOUT + V2_NEXT_CHUNK_START_WAIT,
                            start_sync_v2_session(s, &v2_chunks[v2_chunk_idx]),
                        )
                        .await
                        {
                            Ok(V2Start::Sent { sync_id: next, acked: true }) => {
                                next_open = Some(next);
                                break;
                            }
                            Ok(V2Start::Sent { sync_id: next, acked: false }) => {
                                crate::logger::log_sync(&format!(
                                    "Sync V2: phiên {}/{} không được ack (lần {})",
                                    v2_chunk_idx + 1,
                                    v2_chunks.len(),
                                    attempt + 1
                                ));
                                release_sync_v2_session(Some(&next), crate::socket::SYNC_DISPOSE_OUTDATED)
                                    .await;
                            }
                            other => {
                                let why = match other {
                                    Ok(V2Start::LocalError(e) | V2Start::RemoteError(e)) => e,
                                    _ => "hết thời gian mở phiên".to_string(),
                                };
                                crate::logger::log_sync(&format!(
                                    "Sync V2: không mở được phiên {}/{} (lần {}): {why}",
                                    v2_chunk_idx + 1,
                                    v2_chunks.len(),
                                    attempt + 1
                                ));
                            }
                        }
                    }
                    if let Some(next) = next_open {
                        v2_sync_id = Some(next);
                        finish_deadline = std::time::Instant::now() + PHONE_TRANSFER_IDLE_TIMEOUT;
                        last_activity = (sync_v2_imported_count(), last_mobile_sync_status());
                        last_activity_at = std::time::Instant::now();
                        continue;
                    }
                    ok = true;
                    let partial = format!(
                        "✅ Đã đồng bộ {} tin từ {}/{} nhóm hội thoại. Bấm đồng bộ lại để lấy tiếp phần còn lại (phần đã xong sẽ được bỏ qua).",
                        sync_v2_imported_count(),
                        v2_chunk_idx,
                        v2_chunks.len()
                    );
                    on_progress(0.95, partial);
                    break;
                }
                if v2_done {
                    if let Some(chunk) = v2_chunks.get(v2_chunk_idx) {
                        mark_sync_v2_partitions_done(&uin, chunk);
                    }
                    let done_msg = last_mobile_sync_status()
                        .filter(|s| s.contains("thành công"))
                        .unwrap_or_else(|| {
                            format!(
                                "🎉 Đã giải mã & đồng bộ thành công {} tin nhắn từ điện thoại vào ứng dụng!",
                                sync_v2_imported_count()
                            )
                        });
                    ok = true;
                    on_progress(0.95, done_msg);
                    tokio::time::sleep(Duration::from_millis(1200)).await;
                    let _ = sync_v2_batch_lock().lock().await;
                    break;
                }
                let missing_meta_stalled = v2_sync_id.as_deref().is_some_and(|sid| {
                    !has_sync_v2_session(sid)
                        && pending_sync_v2_batch_count(sid) > 0
                        && pending_sync_v2_last_elapsed_secs().is_some_and(|secs| secs >= 12)
                });
                if missing_meta_stalled {
                    if !v2_meta_retry_used {
                        v2_meta_retry_used = true;
                        let old_sid = v2_sync_id.take();
                        release_sync_v2_session(
                            old_sid.as_deref(),
                            crate::socket::SYNC_DISPOSE_ERROR,
                        )
                        .await;
                        reset_sync_v2_imported_count();
                        set_last_mobile_sync_status(None);
                        crate::logger::log_sync(
                            "V2 thiếu metadata sau isLast=1 (12s) -> dọn phiên cũ & tự động yêu cầu phiên Sync V2 mới",
                        );
                        on_progress(
                            0.55,
                            "🔄 Điện thoại thiếu gói khóa phiên (metadata) — đang tự động thử lại phiên đồng bộ…".to_string(),
                        );
                        if let V2Start::Sent { sync_id: new_sid, .. } =
                            start_sync_v2_session(s, &v2_chunks[v2_chunk_idx.min(v2_chunks.len().saturating_sub(1))]).await
                        {
                            v2_sync_id = Some(new_sid);
                            finish_deadline = std::time::Instant::now() + Duration::from_secs(120);
                            last_activity = (sync_v2_imported_count(), last_mobile_sync_status());
                            tokio::time::sleep(Duration::from_millis(500)).await;
                            continue;
                        } else {
                            let err = "⚠️ Đồng bộ thất bại: điện thoại không gửi gói khóa phiên (metadata) và không thể mở phiên mới — vui lòng thử lại.".to_string();
                            set_last_phone_sync_error(Some(err.clone()));
                            on_progress(1.0, err);
                            break;
                        }
                    } else {
                        let err = "⚠️ Đồng bộ thất bại: điện thoại không gửi gói khóa phiên (metadata) — hãy mở lại Zalo trên điện thoại rồi thử đồng bộ lại.".to_string();
                        set_last_phone_sync_error(Some(err.clone()));
                        on_progress(1.0, err);
                        break;
                    }
                }
                let more_v2_chunks = v2_sync_id.is_some() && v2_chunk_idx + 1 < v2_chunks.len();
                let v2_still_busy = v2_sync_id.is_some() && !quiet;
                if let Some(st) = last_mobile_sync_status().as_deref() {
                    if st.contains("thành công") && !more_v2_chunks && !v2_still_busy {
                        ok = true;
                        on_progress(0.95, st.to_string());
                        if v2_sync_id.is_some() {
                            // Let batches arriving after `isLast=1` land before `cmd 591`.
                            tokio::time::sleep(Duration::from_millis(1200)).await;
                            let _ = sync_v2_batch_lock().lock().await;
                        }
                        break;
                    } else if st.contains("Lỗi") || st.contains("Không thể") || st.contains("thất bại") {
                        set_last_phone_sync_error(Some(st.to_string()));
                        on_progress(1.0, st.to_string());
                        break;
                    } else {
                        on_progress(0.70, st.to_string());
                    }
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            let cancelled = PHONE_SYNC_CANCEL.load(Ordering::Relaxed);
            if v1_active && !ok && !cancelled && last_phone_sync_error().is_none() {
                let error = "⚠️ Hết thời gian chờ dữ liệu đồng bộ V1 từ điện thoại (hãy giữ Zalo trên điện thoại mở rồi thử lại)".to_string();
                set_last_phone_sync_error(Some(error.clone()));
                on_progress(1.0, error);
            }
            if !ok && !cancelled && last_phone_sync_error().is_none() {
                set_last_phone_sync_error(Some(
                    "⚠️ Hết thời gian chờ gói tin nhắn từ điện thoại (hãy giữ Zalo trên điện thoại mở)".to_string(),
                ));
            }
            let reason = if ok {
                crate::socket::SYNC_DISPOSE_SUCCESS
            } else if cancelled {
                crate::socket::SYNC_DISPOSE_USER_CANCEL
            } else {
                crate::socket::SYNC_DISPOSE_ERROR
            };
            release_sync_v2_session(v2_sync_id.as_deref(), reason).await;
            if cancelled && v1_active {
                let _ = chat::cancel_phone_sync(s, &pub_key).await;
            } else if let Some(pub_k) = get_sync_public_key() {
                let _ = crate::chat::clean_sync(s, &pub_k).await;
            }
            clear_sync_keys();
        } else if v2_sync_id.is_some() || v1_active {
            if !had_error && last_phone_sync_error().is_none() {
                let err = if saw_phone_status {
                    "⚠️ Hết thời gian chờ xác nhận đồng bộ trên điện thoại".to_string()
                } else {
                    format!(
                        "⚠️ Điện thoại không phản hồi yêu cầu đồng bộ sau {} giây (máy chủ đã nhận yêu cầu nhưng không có phản hồi nào từ điện thoại). Hãy mở Zalo trên điện thoại rồi thử lại.",
                        confirm_window.as_secs()
                    )
                };
                on_progress(0.18, err.clone());
                set_last_phone_sync_error(Some(err));
            }
            release_sync_v2_session(v2_sync_id.as_deref(), crate::socket::SYNC_DISPOSE_ERROR).await;
            if v1_active {
                let _ = chat::cancel_phone_sync(s, &pub_key).await;
            }
        } else if last_phone_sync_error().is_none() {
            set_last_phone_sync_error(Some(
                "⚠️ Không gửi được yêu cầu đồng bộ tới điện thoại".to_string(),
            ));
        }

        // Attach the tempKey / local-WASM context to whatever went wrong (#236).
        if let Some(err) = last_phone_sync_error() {
            let composed =
                compose_phone_sync_error(&err, temp_key_missing, v2_local_error.as_deref());
            set_last_phone_sync_error(Some(composed));
        }
    }
    if send_phone_prompt && !PHONE_SYNC_CANCEL.load(Ordering::Relaxed) {
        on_progress(0.17, "👥 Đang nhận diện người gửi trong các nhóm…".to_string());
        match resolve_noised_group_senders(s, &uin).await {
            Ok(0) => {}
            Ok(n) => crate::logger::log_sync(&format!("đã nhận diện người gửi cho {n} tin nhắn nhóm")),
            Err(e) => crate::logger::log_sync(&format!("nhận diện người gửi nhóm lỗi: {e}")),
        }
    }

    // Phase 1b: Synchronize pinned conversations from server (/api/pinconvers/list, #87)
    on_progress(
        0.18,
        "📌 Đang đồng bộ danh sách hội thoại đã ghim từ máy chủ Zalo…".to_string(),
    );
    if let Ok(pinned_val) = chat::get_pinned(s).await {
        let pinned_ids = chat::parse_pinned_conversations(&pinned_val);
        chat::apply_pinned_threads(threads, &pinned_ids);
    }

    if PHONE_SYNC_CANCEL.load(Ordering::Relaxed) {
        let _ = chat::cancel_phone_sync(s, &pub_key).await;
        return Ok(PhoneSyncReport::default());
    }

    // Phase 2: Drain `lp_chat` only when native WebSocket is offline (matches Zalo PC,
    // which relies on WS 510/511 pull instead of web HTTP long-polling when socket is open).
    if !crate::socket::is_connected() {
        on_progress(
            0.22,
            "📥 WebSocket ngoại tuyến — nhận hàng đợi tin nhắn dự phòng qua HTTP…".to_string(),
        );
        for batch_idx in 0..5 {
            if PHONE_SYNC_CANCEL.load(Ordering::Relaxed) {
                let _ = chat::cancel_phone_sync(s, &pub_key).await;
                return Ok(PhoneSyncReport {
                    warnings,
                    ..PhoneSyncReport::default()
                });
            }
            let lp_res = {
                let mut ps = poll_state.lock().await;
                chat::get_chat_from_polling(s, &mut ps).await
            };
            let lp_resp = match lp_res {
                Ok(response) => response,
                Err(error) => {
                    warnings.push(format!("Hàng đợi tin nhắn: {}", sync_error_summary(&error)));
                    break;
                }
            };
            chat::merge_previews(threads, &lp_resp);
            if let Some(data_node) = lp_resp.get("data") {
                crate::unread::merge_read_points(threads, data_node);
            }
            let data_node = lp_resp.get("data").unwrap_or(&lp_resp);
            let more = data_node
                .get("more")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0);
            let has_reset = data_node
                .get("resetLastActionId")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|r| !r.is_empty() && r != "0");
            on_progress(
                0.22 + (batch_idx as f32 + 1.0) * 0.04,
                format!("📥 Đã nhận lô hàng đợi #{} từ điện thoại…", batch_idx + 1),
            );
            if more == 0 && !has_reset {
                break;
            }
        }
    }

    // Phase 3: Batch-query `/api/preloadconvers/get-last-msgs` across all 1-1 and group conversations
    on_progress(
        0.45,
        "🔄 Đang đồng bộ tin nhắn các cuộc trò chuyện 1-1 & nhóm…".to_string(),
    );
    match chat::get_last_msgs(s, &[]).await {
        Ok(response) => chat::merge_previews(threads, &response),
        Err(error) => warnings.push(format!(
            "Tải danh sách hội thoại: {}",
            sync_error_summary(&error)
        )),
    }
    let known_ids: Vec<String> = threads
        .iter()
        .filter(|t| !t.id.is_empty())
        .map(|t| {
            if t.is_group && !t.id.starts_with('g') && !t.id.starts_with("group_") {
                format!("g{}", t.id)
            } else {
                t.id.clone()
            }
        })
        .collect();
    let chunks: Vec<&[String]> = known_ids.chunks(25).collect();
    let total_chunks = chunks.len().max(1);
    for (idx, chunk) in chunks.into_iter().enumerate() {
        if PHONE_SYNC_CANCEL.load(Ordering::Relaxed) {
            let _ = chat::cancel_phone_sync(s, &pub_key).await;
            break;
        }
        match chat::get_last_msgs(s, chunk).await {
            Ok(response) => chat::merge_previews(threads, &response),
            Err(error) => warnings.push(format!(
                "Tải tin nhắn xem trước lô {}: {}",
                idx + 1,
                sync_error_summary(&error)
            )),
        }
        let frac = 0.45 + 0.25 * ((idx + 1) as f32 / total_chunks as f32);
        on_progress(
            frac,
            format!(
                "🔄 Đang đồng bộ hội thoại 1-1 & nhóm ({}/{total_chunks} nhóm lô)…",
                idx + 1
            ),
        );
        tokio::time::sleep(Duration::from_millis(120)).await;
    }

    // Phase 4: Sync Cloud & group conversations via `/api/cm/getrecentv2` + `/api/cm/getoldv2`
    let send2me_id = s
        .login
        .as_ref()
        .map(|l| l.send2me_id.clone())
        .unwrap_or_default();
    let cm_targets: Vec<usize> = threads
        .iter()
        .enumerate()
        .filter(|(_, t)| {
            !t.id.is_empty()
                && (t.is_group
                    || t.name.contains("Cloud của tôi")
                    || (!send2me_id.is_empty() && t.id == send2me_id))
        })
        .map(|(i, _)| i)
        .collect();
    let total_cm = cm_targets.len().max(1);
    for (pos, tidx) in cm_targets.into_iter().enumerate() {
        if PHONE_SYNC_CANCEL.load(Ordering::Relaxed) {
            let _ = chat::cancel_phone_sync(s, &pub_key).await;
            break;
        }
        let (tid, tname) = {
            let t = &threads[tidx];
            (t.id.clone(), t.name.clone())
        };
        let frac = 0.70 + 0.25 * ((pos + 1) as f32 / total_cm as f32);
        on_progress(
            frac,
            format!("☁️ Đang đồng bộ lịch sử: {tname} ({}/{total_cm})…", pos + 1),
        );
        match chat::get_cloud_messages(s, &tid, "0", false, PAGE).await {
            Ok(response) => {
                chat::merge_group_history(&mut threads[tidx], &response);
                let (has_more, is_old, last_msg_id) = chat::parse_cloud_page_meta(&response);
                if has_more {
                    if let Some(oldest) = last_msg_id.or_else(|| next_cursor(&threads[tidx], "")) {
                        match chat::get_cloud_messages(s, &tid, &oldest, is_old, PAGE).await {
                            Ok(old_response) => {
                                chat::merge_group_history(&mut threads[tidx], &old_response);
                            }
                            Err(error) if chat::is_cloud_stop_retry(&error) => {}
                            Err(error) => warnings.push(format!(
                                "Tải trang lịch sử Cloud/Nhóm: {}",
                                sync_error_summary(&error)
                            )),
                        }
                    } else {
                        warnings.push(
                            "Cloud/Nhóm: máy chủ báo còn lịch sử nhưng không có mốc phân trang"
                                .into(),
                        );
                    }
                }
            }
            Err(error) if chat::is_cloud_stop_retry(&error) => {}
            Err(error) => warnings.push(format!(
                "Tải lịch sử Cloud/Nhóm: {}",
                sync_error_summary(&error)
            )),
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    // Phase 5: Resolve contact/group display names, deduplicate, and persist to per-account SQLite & cache
    let uin_str = s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default();
    let db_path = store::db_path_for_account(&uin_str);
    on_progress(
        0.96,
        format!("💾 Đang lưu tin nhắn đã đồng bộ vào cơ sở dữ liệu {db_path}…"),
    );
    chat::resolve_thread_names(s, threads).await;
    chat::deduplicate_threads(threads, None);

    let mut snapshot = threads.clone();
    let db_path_clone = db_path.clone();
    let uin_for_cache = uin_str.clone();
    let (db_added, hydrated_threads) = tokio::task::spawn_blocking(move || -> Result<(usize, Vec<Thread>)> {
        let mut st = MessageStore::open(&db_path_clone)?;
        let n = store::persist_threads(&mut st, &snapshot)?;
        // Hydrate ngược từ SQLite để nạp toàn bộ tin nhắn 1-1 & nhóm vừa giải mã
        // từ Sync V2/V1 trước khi ghi `accounts/<uin>_threads.json`.
        let _ = st.hydrate_threads(&mut snapshot, 100);
        chat::save_threads_cache_for(&uin_for_cache, &snapshot);
        Ok((n, snapshot))
    })
    .await??;
    *threads = hydrated_threads;
    chat::resolve_thread_names(s, threads).await;
    chat::deduplicate_threads(threads, None);
    chat::save_threads_cache_for(&uin_str, threads);
    let after_total: usize = threads.iter().map(|t| t.messages.len()).sum();
    let mobile_added = sync_v2_imported_count();
    let added = (db_added + mobile_added).max(after_total.saturating_sub(before_total));
    let active_threads = threads.iter().filter(|t| !t.messages.is_empty()).count();
    let final_msg = if !warnings.is_empty() {
        format!(
            "⚠️ Đồng bộ chưa đầy đủ: +{added} tin nhắn ({active_threads} hội thoại), {} lỗi tải dữ liệu (vd. {})",
            warnings.len(),
            warnings[0]
        )
    } else if let Some(phone_err) = last_phone_sync_error().filter(|_| send_phone_prompt) {
        // Never report the phone step as successful when it failed (#236).
        format!(
            "{phone_err} · Đã đồng bộ Cloud/Nhóm: +{added} tin nhắn ({active_threads} hội thoại)"
        )
    } else if let Some(phone_note) = last_mobile_sync_status() {
        format!(
            "{phone_note} · Đã đồng bộ Cloud/Nhóm: +{added} tin nhắn ({active_threads} hội thoại)"
        )
    } else {
        format!("✅ Đã gửi yêu cầu tới điện thoại & đồng bộ Cloud/Nhóm: +{added} tin nhắn ({active_threads} hội thoại). Hãy mở Zalo trên điện thoại để xác nhận nếu muốn kéo tin nhắn 1-1 cũ.")
    };
    on_progress(1.0, final_msg);
    Ok(PhoneSyncReport {
        added,
        active_threads,
        warnings,
    })
}

/// Download, decrypt, decompress and ingest a mobile backup container (.db.crypt)
/// into `accounts/<uin>_history.db` and hydrate `accounts/<uin>_threads.json`.
pub async fn import_mobile_backup_container(
    s: &Session,
    url: &str,
    encrypted_key: &str,
) -> Result<usize> {
    use aes::cipher::{BlockDecryptMut, KeyIvInit};
    use base64::Engine;
    use rsa::Pkcs1v15Encrypt;
    use rusqlite::Connection;
    use serde_json::json;
    use std::collections::{HashMap, HashSet};
    use std::io::Cursor;
    use crate::store::StoredMessage;

    if url.is_empty() {
        anyhow::bail!("empty backup url");
    }

    let (priv_key, pub_key_b64) = get_sync_keys()
        .ok_or_else(|| anyhow::anyhow!("Không tìm thấy khoá RSA phiên đồng bộ hiện tại"))?;

    let raw_key = if !encrypted_key.is_empty() {
        let enc_bytes = base64::engine::general_purpose::STANDARD.decode(encrypted_key)?;
        priv_key.decrypt(Pkcs1v15Encrypt, &enc_bytes)?
    } else {
        anyhow::bail!("encrypted_key is empty");
    };

    let uin = s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default();
    let sek = s.zpw_sek.clone().unwrap_or_default();
    let cookie_hdr = format!("zpw_sek={sek}; zpw_uin={uin}");

    let resp = s
        .http
        .get(url)
        .header("Cookie", cookie_hdr)
        .header("User-Agent", "ZaloPC-win32-26.11.12")
        .send()
        .await?;

    if !resp.status().is_success() {
        anyhow::bail!("failed to download backup: HTTP {}", resp.status());
    }

    let crypt_data = resp.bytes().await?;
    if crypt_data.len() < 48 {
        anyhow::bail!("backup file too small: {} bytes", crypt_data.len());
    }

    let hex_key: String = raw_key.iter().map(|b| format!("{:02X}", b)).collect();
    let key_32 = &hex_key.as_bytes()[..32];
    type Aes256CbcDec = cbc::Decryptor<aes::Aes256>;

    let chunk_size = 65536;
    let iv_zero = [0u8; 16];
    let mut decrypted = Vec::with_capacity(crypt_data.len());

    for chunk in crypt_data.chunks(chunk_size) {
        let rem = chunk.len() % 16;
        let aligned_len = chunk.len() - rem;
        let mut buf = chunk[..aligned_len].to_vec();

        let dec = Aes256CbcDec::new(key_32.into(), &iv_zero.into());
        dec.decrypt_padded_mut::<cipher::block_padding::NoPadding>(&mut buf)
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;

        decrypted.extend_from_slice(&buf);
        if rem > 0 {
            decrypted.extend_from_slice(&chunk[aligned_len..]);
        }
    }

    let magic = decrypted.get(..7).unwrap_or_default();
    if magic != b"ZDB4.0\0" {
        anyhow::bail!("invalid backup container magic: {:?}", magic);
    }

    let mut offset = 14;
    if offset + 4 > decrypted.len() {
        anyhow::bail!("truncated container header");
    }
    let n_files = u32::from_be_bytes(decrypted[offset..offset + 4].try_into()?) as usize;
    offset += 4;

    let mut toc = Vec::new();
    let mut fids = Vec::new();
    let mut gids = Vec::new();

    for _ in 0..n_files {
        if offset + 4 > decrypted.len() {
            break;
        }
        let name_len = u32::from_be_bytes(decrypted[offset..offset + 4].try_into()?) as usize;
        offset += 4;
        if offset + name_len > decrypted.len() {
            break;
        }
        let raw_name = String::from_utf8_lossy(&decrypted[offset..offset + name_len]).to_string();
        offset += name_len;
        if offset + 4 > decrypted.len() {
            break;
        }
        let size = u32::from_be_bytes(decrypted[offset..offset + 4].try_into()?) as usize;
        offset += 4;

        let safe_name = std::path::Path::new(&raw_name)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        if safe_name.is_empty() {
            toc.push((String::new(), size));
            continue;
        }
        let stem = safe_name.trim_end_matches(".db");
        if stem.starts_with("group_") {
            if let Ok(gid) = stem[6..].parse::<i64>() {
                gids.push(gid);
            }
        } else if let Ok(fid) = stem.parse::<i64>() {
            fids.push(fid);
        }

        toc.push((safe_name, size));
    }
    let toc_end = offset;

    if toc_end >= decrypted.len() {
        anyhow::bail!("corrupted container: toc extends beyond payload");
    }
    let xz_slice = &decrypted[toc_end..];
    let end_pos = xz_slice
        .windows(2)
        .rposition(|w| w == b"YZ")
        .ok_or_else(|| anyhow::anyhow!("XZ footer not found"))?
        + 2;

    let mut cursor = Cursor::new(&xz_slice[..end_pos]);
    let mut payload = Vec::new();
    lzma_rs::xz_decompress(&mut cursor, &mut payload)?;

    let temp_dir = std::env::temp_dir().join(format!(
        "ctdozlite_sync_{}",
        crate::param_cipher::random_hex(8)
    ));
    let _ = std::fs::create_dir_all(&temp_dir);

    let mut curr_offset = 0;
    let mut extracted_files: Vec<(String, std::path::PathBuf, Option<i64>, bool)> = Vec::new();
    let mut seen_fids: HashSet<i64> = fids.iter().copied().collect();
    let mut all_fids: Vec<i64> = fids.clone();

    for (name, size) in &toc {
        if curr_offset + size > payload.len() {
            break;
        }
        let db_bytes = &payload[curr_offset..curr_offset + size];
        curr_offset += size;
        if name.is_empty() {
            continue;
        }
        let stem = name.trim_end_matches(".db");
        let is_group_db = stem.starts_with("group_");
        let file_fid = if is_group_db {
            None
        } else {
            stem.parse::<i64>().ok()
        };
        let temp_db_path = temp_dir.join(name);
        if std::fs::write(&temp_db_path, db_bytes).is_err() {
            continue;
        }
        if let Ok(conn) = Connection::open(&temp_db_path) {
            if let Ok(mut stmt) =
                conn.prepare("SELECT DISTINCT SenderId FROM ChatContent WHERE SenderId > 0")
            {
                if let Ok(rows) = stmt.query_map([], |row| row.get::<_, i64>(0)) {
                    for sid in rows.flatten() {
                        if sid > 0 && seen_fids.insert(sid) {
                            all_fids.push(sid);
                        }
                    }
                }
            }
        }
        extracted_files.push((name.clone(), temp_db_path, file_fid, is_group_db));
    }

    let mut fid_to_uid: HashMap<i64, String> = HashMap::new();
    let mut id_map: HashMap<String, String> = HashMap::new();
    let fid_chunks: Vec<&[i64]> = if all_fids.is_empty() {
        Vec::new()
    } else {
        all_fids.chunks(200).collect()
    };
    let gid_chunks: Vec<&[i64]> = if gids.is_empty() {
        Vec::new()
    } else {
        gids.chunks(200).collect()
    };
    let n_calls = fid_chunks.len().max(gid_chunks.len());
    for i in 0..n_calls {
        let f_slice = fid_chunks.get(i).copied().unwrap_or(&[]);
        let g_slice = gid_chunks.get(i).copied().unwrap_or(&[]);
        let noise_body = json!({
            "fids": f_slice,
            "gids": g_slice
        });
        let enc_params = s.encoded_params(&noise_body)?;
        let znoise_url = format!("https://zwid.api.zalo.me/api/znoise?{}", s.common_params());
        let resp = s.post_form(&znoise_url, format!("params={enc_params}")).await?;
        let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
        if let Some(data) = dec.get("data") {
            if let Some(arr) = data.get("fids").and_then(|v| v.as_array()) {
                for (fid, thread_id_val) in f_slice.iter().zip(arr.iter()) {
                    if let Some(tid) = thread_id_val.as_str() {
                        let tid_str = tid.trim().to_string();
                        if !tid_str.is_empty() {
                            fid_to_uid.insert(*fid, tid_str.clone());
                            if fids.contains(fid) {
                                id_map.insert(format!("{fid}.db"), tid_str);
                            }
                        }
                    }
                }
            }
            if let Some(arr) = data.get("gids").and_then(|v| v.as_array()) {
                for (gid, thread_id_val) in g_slice.iter().zip(arr.iter()) {
                    if let Some(tid) = thread_id_val.as_str() {
                        let tid_str = tid.trim().to_string();
                        if !tid_str.is_empty() {
                            id_map.insert(format!("group_{gid}.db"), tid_str);
                        }
                    }
                }
            }
        }
    }

    let db_path = crate::store::db_path_for_account(&uin);
    let mut store = crate::store::MessageStore::open(&db_path)?;

    let my_uid = s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default();
    let my_name = s.login.as_ref().map(|l| l.display_name.clone()).unwrap_or_else(|| "Tôi".into());
    let mut cached_threads = crate::chat::load_threads_cache_for(&uin);
    let mut total_imported = 0;

    for (name, temp_db_path, file_fid, is_group_db) in extracted_files {
        let Some(thread_id) = id_map.get(&name).cloned() else {
            continue;
        };

        if !thread_id.is_empty() && !cached_threads.iter().any(|t| t.id == thread_id) {
            let short: String = thread_id.chars().take(8).collect();
            cached_threads.push(Thread {
                id: thread_id.clone(),
                name: format!("Hội thoại {short}"),
                is_group: is_group_db,
                ..Default::default()
            });
        }

        let Ok(conn) = Connection::open(&temp_db_path) else {
            continue;
        };

        let Ok(mut stmt) = conn.prepare(
            "SELECT SenderId, CliMsgId, GlbMsgId, MsgStatus, MsgType, TimeStamp, MsgContent, BinNet 
             FROM ChatContent ORDER BY TimeStamp ASC",
        ) else {
            continue;
        };

        let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<Vec<u8>>>(7)?,
            ))
        }) else {
            continue;
        };

        for r in rows.flatten() {
            let (sender_id_num, cli_msg_id, glb_msg_id, _status, msg_type_num, ts, content_opt, bin_net_opt) = r;
            let mapped_sender = fid_to_uid.get(&sender_id_num);
            let is_outgoing = mapped_sender.is_some_and(|u| !my_uid.is_empty() && u == &my_uid)
                || (!is_group_db && file_fid.is_some_and(|f| sender_id_num > 0 && sender_id_num != f));
            let sender_id = if is_outgoing {
                my_uid.clone()
            } else if let Some(u) = mapped_sender {
                u.clone()
            } else if !is_group_db {
                thread_id.clone()
            } else {
                sender_id_num.to_string()
            };
            let sender_name = if is_outgoing { my_name.clone() } else { String::new() };

            let msg_id = if glb_msg_id > 0 {
                glb_msg_id.to_string()
            } else {
                cli_msg_id.to_string()
            };

            let mut text = content_opt.unwrap_or_default().trim().to_string();
            let mut msg_type = "webchat".to_string();

            if text.is_empty() {
                if let Some(bn) = &bin_net_opt {
                    let s_latin = String::from_utf8_lossy(bn);
                    if let Some(pos) = s_latin.find("maps.app.goo.gl") {
                        msg_type = "chat.link".to_string();
                        let sub = &s_latin[pos..];
                        let end_url = sub.find(['"', '}', '\\', ' ']).unwrap_or(sub.len());
                        let url = format!("https://{}", &sub[..end_url]);
                        text = format!("Tôi đang trên đường tới. Bạn có thể xem tiến độ đi đường và thời gian đến của tôi trên Maps: {url}");
                    } else if msg_type_num == 10 {
                        msg_type = "chat.sticker".to_string();
                        text = "[Nhãn dán]".to_string();
                    } else if msg_type_num == 3 {
                        msg_type = "chat.photo".to_string();
                        text = "[Hình ảnh]".to_string();
                    } else if msg_type_num == 12 {
                        msg_type = "chat.link".to_string();
                        text = "[Liên kết]".to_string();
                    }
                }
            }

            if text.is_empty() {
                if msg_type_num == 10 {
                    text = "[Nhãn dán]".to_string();
                } else if msg_type_num == 3 {
                    text = "[Hình ảnh]".to_string();
                } else if msg_type_num == 12 {
                    text = "[Liên kết]".to_string();
                }
            }

            let sm = StoredMessage {
                msg_id,
                thread_id: thread_id.clone(),
                sender_id,
                sender_name,
                text,
                msg_type,
                ts,
                is_outgoing,
                raw_json: String::new(),
            };

            if store.upsert_message(&sm).unwrap_or(false) {
                total_imported += 1;
            }
        }
    }

    let _ = std::fs::remove_dir_all(&temp_dir);

    let _ = store.hydrate_threads(&mut cached_threads, 50);
    crate::chat::save_threads_cache_for(&uin, &cached_threads);

    // Notify Zalo server and phone that snapshot is downloaded, dismissing mobile spinner
    let _ = crate::chat::clean_sync(s, &pub_key_b64).await;
    clear_sync_keys();

    Ok(total_imported)
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct SyncV2Keys {
    pub ik_pub: String,
    pub ik_priv: String,
    pub ek_pub: String,
    pub ek_priv: String,
}

#[derive(Debug, Clone)]
struct SyncV2KeysRaw {
    ik_pub: Vec<u8>,
    ik_priv: Vec<u8>,
    ek_pub: Vec<u8>,
    ek_priv: Vec<u8>,
}

/// Khóa Sync V2 ed25519 của phiên hiện tại (raw bytes, giữ trong bộ nhớ).
static CURRENT_V2_KEYS: std::sync::Mutex<Option<SyncV2KeysRaw>> = std::sync::Mutex::new(None);

pub fn generate_sync_v2_keys_for(uin: &str) -> Result<SyncV2Keys> {
    // wasmtime host (không cần Node.js). scripts/sync_v2_helper.js chỉ còn
    // là tài liệu tham khảo cho luồng JS gốc (deprecated path).
    // QUAN TRỌNG (đúng Zalo PC `genSyncKeyPair`): ik là IDENTITY key cố định
    // của tài khoản (lưu `accounts/<uin>/sync_identity.json`, gen 1 lần duy nhất),
    // chỉ ek là ephemeral (gen mới mỗi lần sync). Gen ik mới mỗi lần khiến điện
    // thoại thấy key lạ → văng app khi bấm vào thông báo đồng bộ.
    let host = crate::zproto_host::ZprotoHost::load()?;
    let (ik_pub, ik_priv) = load_or_create_identity_key(&host, uin)?;
    let (ek_pub, ek_priv) = host.generate_keypair()?;
    use base64::Engine;
    let keys = SyncV2Keys {
        ik_pub: base64::engine::general_purpose::STANDARD.encode(&ik_pub),
        ik_priv: hex_encode(&ik_priv),
        ek_pub: base64::engine::general_purpose::STANDARD.encode(&ek_pub),
        ek_priv: hex_encode(&ek_priv),
    };
    if let Ok(mut g) = CURRENT_V2_KEYS.lock() {
        *g = Some(SyncV2KeysRaw { ik_pub, ik_priv, ek_pub: ek_pub.clone(), ek_priv });
    }
    Ok(keys)
}

pub fn generate_sync_v2_keys() -> Result<SyncV2Keys> {
    let uin = crate::account_manager::active_uin();
    generate_sync_v2_keys_for(&uin)
}

fn hex_encode(bytes: &[u8]) -> String {
    const H: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(H[(b >> 4) as usize] as char);
        s.push(H[(b & 15) as usize] as char);
    }
    s
}

/// Đọc identity key từ `accounts/<uin>/sync_identity.json`, gen mới + lưu nếu chưa có.
fn load_or_create_identity_key(
    host: &crate::zproto_host::ZprotoHost,
    uin: &str,
) -> Result<(Vec<u8>, Vec<u8>)> {
    use base64::Engine;
    let path = crate::account_manager::sync_identity_path_for(uin);
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(raw) = std::fs::read_to_string(&path) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            let dec = |k: &str| {
                v.get(k)
                    .and_then(|x| x.as_str())
                    .and_then(|s| base64::engine::general_purpose::STANDARD.decode(s).ok())
            };
            if let (Some(pubk), Some(privk)) = (dec("public_key"), dec("private_key")) {
                if pubk.len() == 33 && privk.len() == 32 {
                    crate::logger::log_sync("ik: dùng identity key đã lưu");
                    return Ok((pubk, privk));
                }
            }
        }
    }
    let (pubk, privk) = host.generate_keypair()?;
    let doc = serde_json::json!({
        "public_key": base64::engine::general_purpose::STANDARD.encode(&pubk),
        "private_key": base64::engine::general_purpose::STANDARD.encode(&privk),
    });
    let text = serde_json::to_string_pretty(&doc).unwrap_or_default();
    let _ = crate::data_dir::write_private_atomic(&path, text.as_bytes());
    crate::logger::log_sync("ik: đã gen identity key mới + lưu");
    Ok((pubk, privk))
}
/// Kết quả giải mã metadata Sync V2: session id để đối chiếu với event batch.
#[derive(Debug, Default)]
pub struct SyncV2Meta {
    pub session_id: String,
    pub sender_identity: String,
}

pub async fn import_sync_v2_meta(s: &Session, url: &str) -> Result<SyncV2Meta> {
    let uin = s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default();
    let sek = s.zpw_sek.clone().unwrap_or_default();
    let cookie_hdr = format!("zpw_sek={sek}; zpw_uin={uin}");

    let resp = s
        .http
        .get(url)
        .header("Cookie", cookie_hdr)
        .header("User-Agent", "ZaloPC-win32-26.11.12")
        .send()
        .await?;

    if !resp.status().is_success() {
        anyhow::bail!("failed to download v2 meta: HTTP {}", resp.status());
    }

    let bytes = resp.bytes().await?;
    // wasmtime host (không cần Node.js). Keys phải tồn tại trong bộ nhớ tiến
    // trình (generate_sync_v2_keys đã chạy trước khi request sync).
    let keys = current_v2_keys_raw()?;
    let host = crate::zproto_host::ZprotoHost::load()?;
    let mut session_record: Option<Vec<u8>> = None;
    let mut last: Option<crate::zproto_host::DecryptedMeta> = None;
    for chunk in crate::zproto_host::split_frames(&bytes)? {
        let m = host.decrypt_metadata(&chunk, &keys.ik_pub, &keys.ik_priv, &keys.ek_priv, session_record.as_deref())?;
        session_record = Some(m.session_record.clone());
        last = Some(m);
    }
    let m = last.ok_or_else(|| anyhow::anyhow!("metadata rỗng"))?;
    store_v2_session(&m.session_record);
    Ok(SyncV2Meta {
        session_id: m.session_id,
        sender_identity: m.sender_identity,
    })
}


pub fn current_v2_keys() -> Result<SyncV2Keys> {
    use base64::Engine;
    let raw = current_v2_keys_raw()?;
    Ok(SyncV2Keys {
        ik_pub: base64::engine::general_purpose::STANDARD.encode(&raw.ik_pub),
        ik_priv: hex_encode(&raw.ik_priv),
        ek_pub: base64::engine::general_purpose::STANDARD.encode(&raw.ek_pub),
        ek_priv: hex_encode(&raw.ek_priv),
    })
}

fn current_v2_keys_raw() -> Result<SyncV2KeysRaw> {
    CURRENT_V2_KEYS
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .ok_or_else(|| anyhow::anyhow!("chưa có khóa Sync V2 — gọi generate_sync_v2_keys trước"))
}

/// Session record của metadata gần nhất (raw bytes, giữ trong bộ nhớ).
static CURRENT_V2_SESSION: std::sync::Mutex<Option<Vec<u8>>> = std::sync::Mutex::new(None);

fn store_v2_session(session_record: &[u8]) {
    if let Ok(mut g) = CURRENT_V2_SESSION.lock() {
        *g = Some(session_record.to_vec());
    }
}

fn current_v2_session() -> Result<Vec<u8>> {
    CURRENT_V2_SESSION
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .ok_or_else(|| anyhow::anyhow!("chưa giải mã metadata — gọi import_sync_v2_meta trước"))
}
/// Đăng ký session Sync V2 đã giải mã xong metadata, key theo sync_id của event.
/// Batch message chỉ được giải mã khi sync_id của nó đã có metadata — tránh
/// dùng nhầm session của phiên cũ (#116).
static SYNC_V2_SESSIONS: std::sync::Mutex<Vec<(String, String)>> =
    std::sync::Mutex::new(Vec::new());

static ACTIVE_V2_SYNC_ID: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
static SYNC_V2_IMPORTED_COUNT: AtomicUsize = AtomicUsize::new(0);
static SYNC_V2_LAST_SEEN: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static SYNC_V2_INFLIGHT: AtomicUsize = AtomicUsize::new(0);
static PENDING_V2_BATCHES: std::sync::Mutex<Vec<(String, String, bool)>> =
    std::sync::Mutex::new(Vec::new());
static SYNC_V2_PENDING_LAST_AT_SECS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

pub struct SyncV2InflightGuard;

impl SyncV2InflightGuard {
    pub fn enter() -> Self {
        SYNC_V2_INFLIGHT.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for SyncV2InflightGuard {
    fn drop(&mut self) {
        let _ = SYNC_V2_INFLIGHT.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
            Some(v.saturating_sub(1))
        });
    }
}

pub fn mark_sync_v2_last_seen() {
    SYNC_V2_LAST_SEEN.store(true, Ordering::SeqCst);
}

pub fn is_sync_v2_last_seen() -> bool {
    SYNC_V2_LAST_SEEN.load(Ordering::SeqCst)
}

pub fn sync_v2_inflight_count() -> usize {
    SYNC_V2_INFLIGHT.load(Ordering::SeqCst)
}

pub fn reset_sync_v2_imported_count() {
    SYNC_V2_IMPORTED_COUNT.store(0, Ordering::Relaxed);
    SYNC_V2_LAST_SEEN.store(false, Ordering::SeqCst);
    SYNC_V2_INFLIGHT.store(0, Ordering::SeqCst);
    clear_pending_sync_v2_batches(None);
}

/// Queue an out-of-order Sync V2 message batch (`batchType=1`) waiting for `batchType=2` metadata.
pub fn enqueue_pending_sync_v2_batch(sync_id: &str, url: &str, is_last: bool) -> usize {
    let mut count = 0usize;
    if let Ok(mut q) = PENDING_V2_BATCHES.lock() {
        if q.len() >= 512 {
            let drop_n = q.len() - 511;
            q.drain(..drop_n);
        }
        if let Some(existing) = q.iter_mut().find(|(sid, u, _)| sid == sync_id && u == url) {
            if is_last {
                existing.2 = true;
            }
        } else {
            q.push((sync_id.to_string(), url.to_string(), is_last));
        }
        count = q.iter().filter(|(sid, _, _)| sid == sync_id).count();
    }
    if is_last {
        let now = u64::try_from(crate::login::unix_now()).unwrap_or(0);
        let _ = SYNC_V2_PENDING_LAST_AT_SECS.compare_exchange(
            0,
            now,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
    }
    count
}

/// Drain all queued out-of-order message batches for `sync_id` in insertion order.
pub fn drain_pending_sync_v2_batches(sync_id: &str) -> Vec<(String, bool)> {
    let mut drained = Vec::new();
    let mut has_remaining_last = false;
    if let Ok(mut q) = PENDING_V2_BATCHES.lock() {
        let mut kept = Vec::with_capacity(q.len());
        for (sid, url, is_last) in q.drain(..) {
            if sid == sync_id {
                drained.push((url, is_last));
            } else {
                if is_last {
                    has_remaining_last = true;
                }
                kept.push((sid, url, is_last));
            }
        }
        *q = kept;
    }
    if !has_remaining_last {
        SYNC_V2_PENDING_LAST_AT_SECS.store(0, Ordering::SeqCst);
    }
    drained
}

/// Count how many out-of-order message batches are currently queued for `sync_id`.
pub fn pending_sync_v2_batch_count(sync_id: &str) -> usize {
    PENDING_V2_BATCHES
        .lock()
        .map(|q| q.iter().filter(|(sid, _, _)| sid == sync_id).count())
        .unwrap_or(0)
}

/// Elapsed seconds since a queued `is_last` Sync V2 batch arrived without metadata, if any.
pub fn pending_sync_v2_last_elapsed_secs() -> Option<u64> {
    let ts = SYNC_V2_PENDING_LAST_AT_SECS.load(Ordering::SeqCst);
    if ts == 0 {
        None
    } else {
        let now = u64::try_from(crate::login::unix_now()).unwrap_or(0);
        Some(now.saturating_sub(ts))
    }
}

/// Remove pending Sync V2 batches for `sync_id` (or all sessions when `None`).
pub fn clear_pending_sync_v2_batches(sync_id: Option<&str>) {
    let mut has_remaining_last = false;
    if let Ok(mut q) = PENDING_V2_BATCHES.lock() {
        match sync_id {
            Some(sid) => {
                q.retain(|(k, _, _)| k != sid);
                has_remaining_last = q.iter().any(|(_, _, is_last)| *is_last);
            }
            None => q.clear(),
        }
    }
    if !has_remaining_last {
        SYNC_V2_PENDING_LAST_AT_SECS.store(0, Ordering::SeqCst);
    }
}

pub fn add_sync_v2_imported_count(n: usize) -> usize {
    SYNC_V2_IMPORTED_COUNT.fetch_add(n, Ordering::Relaxed) + n
}

pub fn sync_v2_imported_count() -> usize {
    SYNC_V2_IMPORTED_COUNT.load(Ordering::Relaxed)
}

pub fn set_active_v2_sync_id(sync_id: Option<String>) {
    if let Ok(mut guard) = ACTIVE_V2_SYNC_ID.lock() {
        *guard = sync_id;
    }
}

pub fn active_v2_sync_id() -> Option<String> {
    ACTIVE_V2_SYNC_ID.lock().ok().and_then(|g| g.clone())
}

static SYNC_V2_BATCH_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

static PROCESSED_SYNC_V2_URLS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

static PROCESSED_BACKUP_URLS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

static NOISED_TO_THREAD_ID: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, (String, bool)>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Xóa toàn bộ state/key đồng bộ điện thoại trong bộ nhớ khi chuyển/đăng xuất tài khoản.
/// `MOBILE_TEMP_KEYS` is keyed by uin, so it is kept.
pub fn reset_for_account_switch() {
    set_last_mobile_sync_status(None);
    set_last_phone_sync_error(None);
    clear_sync_keys();
    if let Ok(mut g) = CURRENT_V2_KEYS.lock() {
        *g = None;
    }
    if let Ok(mut g) = CURRENT_V2_SESSION.lock() {
        *g = None;
    }
    if let Ok(mut m) = SYNC_V2_SESSIONS.lock() {
        m.clear();
    }
    clear_pending_sync_v2_batches(None);
    set_active_v2_sync_id(None);
    reset_sync_v2_imported_count();
    if let Ok(mut m) = NOISED_TO_THREAD_ID.lock() {
        m.clear();
    }
    if let Ok(mut s) = PROCESSED_SYNC_V2_URLS.lock() {
        s.clear();
    }
    if let Ok(mut s) = PROCESSED_BACKUP_URLS.lock() {
        s.clear();
    }
}

/// Kiểm tra + đánh dấu URL gói backup V1 đã tải/giải mã chưa (chống trùng giữa WS và `lp_control`).
pub fn mark_backup_url_seen(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return false;
    }
    if let Ok(mut set) = PROCESSED_BACKUP_URLS.lock() {
        if set.len() > 256 {
            set.clear();
        }
        return set.insert(trimmed.to_string());
    }
    true
}

pub fn sync_v2_batch_lock() -> &'static tokio::sync::Mutex<()> {
    &SYNC_V2_BATCH_LOCK
}

/// Ghi nhận ánh xạ `noised_id` <-> `real_thread_id` trả về từ `/api/znoise`.
pub fn record_sync_v2_partition_map(entries: &[(String, String, bool)]) {
    if let Ok(mut map) = NOISED_TO_THREAD_ID.lock() {
        for (noised_id, real_id, is_group) in entries {
            let nid = noised_id.trim();
            let rid = real_id.trim();
            if nid.is_empty() || rid.is_empty() {
                continue;
            }
            let prefix = if *is_group { "group/" } else { "oneone/" };
            map.insert(nid.to_string(), (rid.to_string(), *is_group));
            map.insert(format!("{prefix}{nid}"), (rid.to_string(), *is_group));
        }
    }
}

/// Ánh xạ `part.id` (`oneone/<noised_id>`, `group/<noised_id>`, hoặc `<noised_id>`)
/// về `(real_thread_id, is_group_hint)`.
pub fn map_sync_v2_partition_id(raw_part_id: &str) -> (String, Option<bool>) {
    let trimmed = raw_part_id.trim();
    let is_group_hint = if trimmed.starts_with("group/") {
        Some(true)
    } else if trimmed.starts_with("oneone/") {
        Some(false)
    } else {
        None
    };
    let bare = trimmed
        .strip_prefix("group/")
        .or_else(|| trimmed.strip_prefix("oneone/"))
        .unwrap_or(trimmed);
    if let Ok(map) = NOISED_TO_THREAD_ID.lock() {
        if let Some((real_id, is_grp)) = map.get(trimmed).or_else(|| map.get(bare)) {
            return (real_id.clone(), Some(*is_grp));
        }
    }
    (bare.to_string(), is_group_hint)
}

/// Kiểm tra + đánh dấu `(sync_id, batch_type, url)` đã xử lý chưa (tránh xử lý
/// trùng giữa WebSocket và `lp_ctl`, vốn sẽ làm hỏng ratchet giải mã).
pub fn mark_sync_v2_batch_seen(sync_id: &str, batch_type: u8, url: &str) -> bool {
    let key = format!("{sync_id}:{batch_type}:{url}");
    if let Ok(mut set) = PROCESSED_SYNC_V2_URLS.lock() {
        if set.len() > 2048 {
            set.clear();
        }
        return set.insert(key);
    }
    true
}

/// Record a stale `sync_id` as already disposed so `cmd 591` (`OutDated`) is sent at most once
/// per outdated session instead of once per replayed batch.
pub fn mark_stale_sync_v2_disposed(sync_id: &str) -> bool {
    // Reuses PROCESSED_SYNC_V2_URLS under a distinct prefix to keep lock count bounded.
    let key = format!("disposed:{sync_id}");
    if let Ok(mut set) = PROCESSED_SYNC_V2_URLS.lock() {
        if set.len() > 2048 {
            set.clear();
        }
        return set.insert(key);
    }
    true
}

pub fn record_sync_v2_session(sync_id: &str, session_id: &str) {
    if let Ok(mut m) = SYNC_V2_SESSIONS.lock() {
        m.retain(|(k, _)| k != sync_id);
        m.push((sync_id.to_string(), session_id.to_string()));
    }
    SYNC_V2_PENDING_LAST_AT_SECS.store(0, Ordering::SeqCst);
}

pub fn has_sync_v2_session(sync_id: &str) -> bool {
    SYNC_V2_SESSIONS
        .lock()
        .map(|m| m.iter().any(|(k, _)| k == sync_id))
        .unwrap_or(false)
}

pub fn remove_sync_v2_session(sync_id: &str) {
    if let Ok(mut m) = SYNC_V2_SESSIONS.lock() {
        m.retain(|(k, _)| k != sync_id);
    }
    clear_pending_sync_v2_batches(Some(sync_id));
}

/// Server ack (`cmd 590` / `591` / `592` response) observed on the WebSocket.
#[derive(Debug, Clone)]
struct SyncWsAck {
    seq: u64,
    cmd: u16,
    req_id: Option<String>,
    err: Option<i64>,
}

/// Bounded ring of recent sync acks; filled by the socket loop via [`record_sync_ws_ack`].
static SYNC_WS_ACKS: std::sync::Mutex<std::collections::VecDeque<SyncWsAck>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());
static SYNC_WS_ACK_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const SYNC_WS_ACK_CAP: usize = 64;

/// Extract `(reqId, err)` from a sync ack payload (`data.reqId` or top-level `reqId`;
/// `data.err`, falling back to `error_code`).
fn parse_sync_ws_ack(payload: &serde_json::Value) -> (Option<String>, Option<i64>) {
    let num = |v: &serde_json::Value| v.as_i64().or_else(|| v.as_str()?.parse().ok());
    let req_id = payload
        .pointer("/data/reqId")
        .or_else(|| payload.get("reqId"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .filter(|r| !r.is_empty());
    let err = payload
        .pointer("/data/err")
        .and_then(num)
        .or_else(|| payload.get("error_code").and_then(num));
    (req_id, err)
}

/// Called by the socket read loop for every `cmd 590/591/592` response.
pub fn record_sync_ws_ack(cmd: u16, payload: &serde_json::Value) {
    let (req_id, err) = parse_sync_ws_ack(payload);
    let seq = SYNC_WS_ACK_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
    if let Ok(mut q) = SYNC_WS_ACKS.lock() {
        if q.len() >= SYNC_WS_ACK_CAP {
            q.pop_front();
        }
        q.push_back(SyncWsAck { seq, cmd, req_id, err });
    }
}

/// Current ack sequence number; read it before sending and pass it to [`wait_sync_ws_ack`].
pub fn sync_ws_ack_seq() -> u64 {
    SYNC_WS_ACK_SEQ.load(Ordering::Acquire)
}

/// Find (and consume) the ack for `req_id` in `q`. An ack without any `reqId` is matched to
/// the oldest ack of the same `cmd` received after `after_seq`; this is safe because the
/// caller never has two requests of one `cmd` in flight (see [`dispose_sync_v2_session`]).
fn take_sync_ws_ack_from(
    q: &mut std::collections::VecDeque<SyncWsAck>,
    cmd: u16,
    req_id: &str,
    after_seq: u64,
) -> Option<Option<i64>> {
    let pos = q
        .iter()
        .position(|a| a.cmd == cmd && a.req_id.as_deref() == Some(req_id))
        .or_else(|| {
            q.iter()
                .position(|a| a.cmd == cmd && a.req_id.is_none() && a.seq > after_seq)
        })?;
    q.remove(pos).map(|a| a.err)
}

/// Wait up to `timeout` for the server ack of `req_id`. Returns `Some(err)` when acked
/// (`err` is the reported error code, `Some(0)` = OK) or `None` on timeout.
pub async fn wait_sync_ws_ack(
    cmd: u16,
    req_id: &str,
    after_seq: u64,
    timeout: Duration,
) -> Option<Option<i64>> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let hit = SYNC_WS_ACKS
            .lock()
            .ok()
            .and_then(|mut q| take_sync_ws_ack_from(&mut q, cmd, req_id, after_seq));
        if hit.is_some() {
            return hit;
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Serializes every `cmd 591` so frames never go out in a burst: the server only acks the
/// first of several back-to-back 591s and the phone stays in "syncing" (#222 item 2).
static SYNC_DISPOSE_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

/// How long to wait for a `cmd 591` ack before moving on to the next one.
const SYNC_DISPOSE_ACK_TIMEOUT: Duration = Duration::from_secs(5);

/// Release a Sync V2 session (`cmd 591`) and wait for the matching server ack.
///
/// Calls are serialized process-wide: the next 591 is sent only after the previous one was
/// acked or timed out. Returns `true` when the server acked the dispose.
pub async fn dispose_sync_v2_session(sync_id: &str, reason: u8) -> bool {
    let _guard = SYNC_DISPOSE_LOCK.lock().await;
    let after_seq = sync_ws_ack_seq();
    let Some(req_id) = crate::socket::send_sync_ack_delete_with_id(sync_id, reason) else {
        return false;
    };
    let acked = wait_sync_ws_ack(
        crate::socket::CMD_SYNC_ACK_DELETE,
        &req_id,
        after_seq,
        SYNC_DISPOSE_ACK_TIMEOUT,
    )
    .await;
    match acked {
        Some(err) => {
            crate::logger::log_sync(&format!("591 ack: sync={sync_id} req={req_id} err={err:?}"));
            forget_open_sync_v2_session(sync_id);
            true
        }
        None => {
            crate::logger::log_sync(&format!(
                "591 chưa được ack sau {}s: sync={sync_id} req={req_id}",
                SYNC_DISPOSE_ACK_TIMEOUT.as_secs()
            ));
            false
        }
    }
}

/// Dispose `sync_id` (if any) and forget its local state.
async fn release_sync_v2_session(sync_id: Option<&str>, reason: u8) {
    if let Some(sid) = sync_id {
        mark_stale_sync_v2_disposed(sid);
        dispose_sync_v2_session(sid, reason).await;
        remove_sync_v2_session(sid);
    }
    set_active_v2_sync_id(None);
}

/// Upper bound on remembered not-yet-disposed Sync V2 sessions per account.
const OPEN_SYNC_V2_SESSIONS_CAP: usize = 16;

/// Sessions opened with `cmd 590` whose `cmd 591` has not been acked yet, persisted in
/// `accounts/<uin>/sync_v2_open_sessions.json` so a later run can close them before opening a
/// new one (otherwise the phone keeps pushing batches for old `syncId`s, #202/#236).
fn open_sync_v2_sessions_path(uin: &str) -> Option<std::path::PathBuf> {
    let uin = uin.trim();
    if uin.is_empty() || !uin.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    Some(crate::account_manager::account_dir(uin).join("sync_v2_open_sessions.json"))
}

fn load_open_sync_v2_sessions(uin: &str) -> Vec<String> {
    open_sync_v2_sessions_path(uin)
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
        .unwrap_or_default()
}

fn save_open_sync_v2_sessions(uin: &str, ids: &[String]) {
    let Some(path) = open_sync_v2_sessions_path(uin) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string(ids) {
        let _ = crate::data_dir::write_private_atomic(&path, text.as_bytes());
    }
}

/// Add `sync_id` to `ids` (deduplicated), keeping only the newest `cap` entries.
fn push_open_session_id(ids: &mut Vec<String>, sync_id: &str, cap: usize) {
    ids.retain(|s| s != sync_id);
    ids.push(sync_id.to_string());
    if ids.len() > cap {
        let drop_n = ids.len() - cap;
        ids.drain(..drop_n);
    }
}

/// Remember a just-opened Sync V2 session for the active account.
fn remember_open_sync_v2_session(sync_id: &str) {
    let uin = crate::account_manager::active_uin();
    let mut ids = load_open_sync_v2_sessions(&uin);
    push_open_session_id(&mut ids, sync_id, OPEN_SYNC_V2_SESSIONS_CAP);
    save_open_sync_v2_sessions(&uin, &ids);
}

/// Drop a session from the persisted open list once its `cmd 591` was acked.
fn forget_open_sync_v2_session(sync_id: &str) {
    let uin = crate::account_manager::active_uin();
    let mut ids = load_open_sync_v2_sessions(&uin);
    let before = ids.len();
    ids.retain(|s| s != sync_id);
    if ids.len() != before {
        save_open_sync_v2_sessions(&uin, &ids);
    }
}

/// Close every Sync V2 session left open by earlier attempts, one `cmd 591` at a time,
/// before a new session is opened. Returns how many were acked.
/// One dispose attempt per leftover id; batches still pushed for it are disposed again on arrival.
async fn dispose_leftover_sync_v2_sessions(uin: &str) -> usize {
    let leftovers = load_open_sync_v2_sessions(uin);
    if leftovers.is_empty() {
        return 0;
    }
    crate::logger::log_sync(&format!(
        "dọn {} phiên Sync V2 cũ còn mở trước khi mở phiên mới",
        leftovers.len()
    ));
    let mut acked = 0;
    for sid in leftovers {
        if PHONE_SYNC_CANCEL.load(Ordering::Relaxed) {
            break;
        }
        mark_stale_sync_v2_disposed(&sid);
        if dispose_sync_v2_session(&sid, crate::socket::SYNC_DISPOSE_OUTDATED).await {
            acked += 1;
        }
        forget_open_sync_v2_session(&sid);
    }
    acked
}

#[derive(Debug, Default, Clone)]
pub struct ParsedProtoAttach {
    pub attach_type: Option<String>,
    pub ext_info: Option<String>,
    pub action: Option<String>,
    pub params: Option<String>,
    pub title: Option<String>,
    pub href: Option<String>,
    pub thumb: Option<String>,
    pub description: Option<String>,
    pub cat_id: Option<i32>,
    pub id: Option<i32>,
    pub child_number: Option<i32>,
    pub remains: Option<String>,
}

#[derive(Debug, Default, Clone)]
pub struct ParsedProtoQuote {
    pub owner_id: String,
    pub from_d: String,
    pub cli_msg_id: u64,
    pub global_msg_id: String,
    pub msg: String,
}

#[derive(Debug, Default)]
pub struct ParsedProtoMsg {
    pub sender_id: String,
    pub client_id: u64,
    pub msg_status: i32,
    pub msg_type: i32,
    pub timestamp: u64,
    pub global_id: String,
    pub content: String,
    pub attaches: Vec<ParsedProtoAttach>,
    pub quote: Option<ParsedProtoQuote>,
}

#[derive(Debug, Default)]
pub struct ParsedProtoPartition {
    pub id: String,
    pub messages: Vec<ParsedProtoMsg>,
}

fn parse_vli(buf: &[u8], mut offset: usize) -> Option<(u64, usize)> {
    let mut result: u64 = 0;
    let mut shift = 0;
    while offset < buf.len() {
        let b = buf[offset];
        offset += 1;
        result |= ((b & 0x7F) as u64) << shift;
        if (b & 0x80) == 0 {
            return Some((result, offset));
        }
        shift += 7;
        if shift >= 64 { return None; }
    }
    None
}

fn parse_proto_attach(buf: &[u8]) -> Option<ParsedProtoAttach> {
    let mut att = ParsedProtoAttach::default();
    let mut offset = 0;
    while offset < buf.len() {
        let (tag, next) = parse_vli(buf, offset)?;
        offset = next;
        let field_num = tag >> 3;
        let wire_type = tag & 0x07;
        match wire_type {
            0 => {
                let (val, next) = parse_vli(buf, offset)?;
                offset = next;
                match field_num {
                    9 => att.cat_id = Some(val as i32),
                    10 => att.id = Some(val as i32),
                    11 => att.child_number = Some(val as i32),
                    _ => {}
                }
            }
            2 => {
                let (len, next) = parse_vli(buf, offset)?;
                offset = next;
                let len = len as usize;
                if offset + len > buf.len() { return None; }
                let s = String::from_utf8_lossy(&buf[offset..offset + len]).into_owned();
                offset += len;
                match field_num {
                    1 => att.attach_type = Some(s),
                    2 => att.ext_info = Some(s),
                    3 => att.action = Some(s),
                    4 => att.params = Some(s),
                    5 => att.title = Some(s),
                    6 => att.href = Some(s),
                    7 => att.thumb = Some(s),
                    8 => att.description = Some(s),
                    12 => att.remains = Some(s),
                    _ => {}
                }
            }
            1 => offset += 8,
            5 => offset += 4,
            _ => return None,
        }
    }
    Some(att)
}

fn parse_proto_quote(buf: &[u8]) -> Option<ParsedProtoQuote> {
    let mut q = ParsedProtoQuote::default();
    let mut offset = 0;
    while offset < buf.len() {
        let (tag, next) = parse_vli(buf, offset)?;
        offset = next;
        let field_num = tag >> 3;
        let wire_type = tag & 0x07;
        match wire_type {
            0 => {
                let (val, next) = parse_vli(buf, offset)?;
                offset = next;
                if field_num == 5 {
                    q.cli_msg_id = val;
                }
            }
            2 => {
                let (len, next) = parse_vli(buf, offset)?;
                offset = next;
                let len = len as usize;
                if offset + len > buf.len() {
                    return None;
                }
                let s = String::from_utf8_lossy(&buf[offset..offset + len]).into_owned();
                offset += len;
                match field_num {
                    2 => q.owner_id = s,
                    4 => q.from_d = s,
                    6 => q.global_msg_id = s,
                    7 => q.msg = s,
                    _ => {}
                }
            }
            1 => offset += 8,
            5 => offset += 4,
            _ => return None,
        }
    }
    Some(q)
}

fn parse_proto_metadata(buf: &[u8]) -> Option<(Vec<ParsedProtoAttach>, Option<ParsedProtoQuote>)> {
    let mut attaches = Vec::new();
    let mut quote = None;
    let mut offset = 0;
    while offset < buf.len() {
        let (tag, next) = parse_vli(buf, offset)?;
        offset = next;
        let field_num = tag >> 3;
        let wire_type = tag & 0x07;
        match wire_type {
            0 => {
                let (_, next) = parse_vli(buf, offset)?;
                offset = next;
            }
            2 => {
                let (len, next) = parse_vli(buf, offset)?;
                offset = next;
                let len = len as usize;
                if offset + len > buf.len() { return None; }
                if field_num == 1 {
                    if let Some(att) = parse_proto_attach(&buf[offset..offset + len]) {
                        attaches.push(att);
                    }
                } else if field_num == 4 {
                    if let Some(q) = parse_proto_quote(&buf[offset..offset + len]) {
                        quote = Some(q);
                    }
                }
                offset += len;
            }
            1 => offset += 8,
            5 => offset += 4,
            _ => return None,
        }
    }
    Some((attaches, quote))
}

fn parse_message(buf: &[u8]) -> Option<ParsedProtoMsg> {
    let mut msg = ParsedProtoMsg::default();
    let mut offset = 0;
    while offset < buf.len() {
        let (tag, next) = parse_vli(buf, offset)?;
        offset = next;
        let field_num = tag >> 3;
        let wire_type = tag & 0x07;
        match wire_type {
            0 => {
                let (val, next) = parse_vli(buf, offset)?;
                offset = next;
                match field_num {
                    2 => msg.client_id = val,
                    3 => msg.msg_status = val as i32,
                    4 => msg.msg_type = val as i32,
                    5 => msg.timestamp = val,
                    _ => {}
                }
            }
            2 => {
                let (len, next) = parse_vli(buf, offset)?;
                offset = next;
                let len = len as usize;
                if offset + len > buf.len() { return None; }
                let bytes = &buf[offset..offset + len];
                offset += len;
                match field_num {
                    1 => msg.sender_id = String::from_utf8_lossy(bytes).into_owned(),
                    6 => msg.global_id = String::from_utf8_lossy(bytes).into_owned(),
                    7 => msg.content = String::from_utf8_lossy(bytes).into_owned(),
                    8 => {
                        if let Some((atts, q)) = parse_proto_metadata(bytes) {
                            msg.attaches.extend(atts);
                            if q.is_some() {
                                msg.quote = q;
                            }
                        }
                    }
                    _ => {}
                }
            }
            1 => offset += 8,
            5 => offset += 4,
            _ => return None,
        }
    }
    Some(msg)
}

fn parse_partition(buf: &[u8]) -> Option<ParsedProtoPartition> {
    let mut part = ParsedProtoPartition::default();
    let mut offset = 0;
    while offset < buf.len() {
        let (tag, next) = parse_vli(buf, offset)?;
        offset = next;
        let field_num = tag >> 3;
        let wire_type = tag & 0x07;
        match (field_num, wire_type) {
            (1, 2) => {
                let (len, next) = parse_vli(buf, offset)?;
                offset = next;
                let len = len as usize;
                if offset + len > buf.len() { return None; }
                part.id = String::from_utf8_lossy(&buf[offset..offset + len]).into_owned();
                offset += len;
            }
            (2, 2) => {
                let (len, next) = parse_vli(buf, offset)?;
                offset = next;
                let len = len as usize;
                if offset + len > buf.len() { return None; }
                if let Some(m) = parse_message(&buf[offset..offset + len]) {
                    part.messages.push(m);
                }
                offset += len;
            }
            (_, 0) => {
                let (_, next) = parse_vli(buf, offset)?;
                offset = next;
            }
            (_, 2) => {
                let (len, next) = parse_vli(buf, offset)?;
                offset = next + len as usize;
            }
            _ => return None,
        }
    }
    Some(part)
}

/// Upper bound for one decompressed Sync V2 payload (and for one downloaded batch). A
/// corrupt or hostile stream must fail with an error instead of exhausting memory (#229).
pub const MAX_SYNC_PAYLOAD_BYTES: u64 = 512 * 1024 * 1024;

/// Decompressed sync payload exceeded its size cap.
#[derive(Debug)]
pub struct SyncPayloadTooLarge {
    pub cap: u64,
}

impl std::fmt::Display for SyncPayloadTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "gói đồng bộ giải nén vượt giới hạn {} MiB", self.cap / (1024 * 1024))
    }
}

impl std::error::Error for SyncPayloadTooLarge {}

/// Read `reader` to the end, failing once more than `cap` bytes come out.
fn read_capped<R: std::io::Read>(reader: R, cap: u64) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut out = Vec::new();
    reader.take(cap.saturating_add(1)).read_to_end(&mut out)?;
    if out.len() as u64 > cap {
        return Err(SyncPayloadTooLarge { cap }.into());
    }
    Ok(out)
}

/// Auto-detect and decompress a Sync V2 payload: zstd (28 b5 2f fd) / gzip (1f 8b) /
/// zlib (78 xx) / raw. Unrecognised or undecodable input is returned unchanged.
///
/// # Errors
/// Returns an error only when the decompressed output exceeds [`MAX_SYNC_PAYLOAD_BYTES`].
pub fn decompress_sync_payload(buf: &[u8]) -> Result<Vec<u8>> {
    decompress_sync_payload_capped(buf, MAX_SYNC_PAYLOAD_BYTES)
}

/// [`decompress_sync_payload`] with an explicit output cap (used by tests).
pub fn decompress_sync_payload_capped(buf: &[u8], cap: u64) -> Result<Vec<u8>> {
    let attempt = if buf.len() >= 4 && buf[..4] == [0x28, 0xb5, 0x2f, 0xfd] {
        zstd::stream::read::Decoder::new(std::io::Cursor::new(buf))
            .map_err(anyhow::Error::from)
            .and_then(|d| read_capped(d, cap))
    } else if buf.len() >= 2 && buf[0] == 0x1f && buf[1] == 0x8b {
        read_capped(flate2::read::GzDecoder::new(buf), cap)
    } else if buf.len() >= 2 && buf[0] == 0x78 {
        read_capped(flate2::read::ZlibDecoder::new(buf), cap)
    } else {
        return Ok(buf.to_vec());
    };
    match attempt {
        Ok(out) => Ok(out),
        Err(e) if e.is::<SyncPayloadTooLarge>() => Err(e),
        Err(_) => Ok(buf.to_vec()),
    }
}

/// Download a sync batch body, refusing anything larger than [`MAX_SYNC_PAYLOAD_BYTES`].
async fn download_sync_body_capped(mut resp: reqwest::Response) -> Result<Vec<u8>> {
    let cap = MAX_SYNC_PAYLOAD_BYTES;
    if resp.content_length().is_some_and(|len| len > cap) {
        anyhow::bail!("gói đồng bộ quá lớn (> {} MiB)", cap / (1024 * 1024));
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if (out.len() + chunk.len()) as u64 > cap {
            anyhow::bail!("gói đồng bộ quá lớn (> {} MiB)", cap / (1024 * 1024));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

pub fn parse_sync_chunk(buf: &[u8]) -> Option<Vec<ParsedProtoPartition>> {
    let mut parts = Vec::new();
    let mut offset = 0;
    while offset < buf.len() {
        let (tag, next) = parse_vli(buf, offset)?;
        offset = next;
        let field_num = tag >> 3;
        let wire_type = tag & 0x07;
        match (field_num, wire_type) {
            (2, 2) => {
                let (len, next) = parse_vli(buf, offset)?;
                offset = next;
                let len = len as usize;
                if offset + len > buf.len() { return None; }
                if let Some(p) = parse_partition(&buf[offset..offset + len]) {
                    parts.push(p);
                }
                offset += len;
            }
            (_, 0) => {
                let (_, next) = parse_vli(buf, offset)?;
                offset = next;
            }
            (_, 2) => {
                let (len, next) = parse_vli(buf, offset)?;
                offset = next + len as usize;
            }
            _ => return None,
        }
    }
    Some(parts)
}

/// Parse bare Sync V2 call duration strings like `"0:18"`, `"0:2"`, `"1:14"`, or `"1:02:03"`.
pub(crate) fn parse_colon_duration_secs(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() || !s.contains(':') {
        return None;
    }
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() != 2 && parts.len() != 3 {
        return None;
    }
    if !parts
        .iter()
        .all(|p| !p.is_empty() && p.len() <= 3 && p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    if parts.len() == 2 {
        let mins: u64 = parts[0].parse().ok()?;
        let secs: u64 = parts[1].parse().ok()?;
        if secs >= 60 {
            return None;
        }
        Some(mins * 60 + secs)
    } else {
        let hrs: u64 = parts[0].parse().ok()?;
        let mins: u64 = parts[1].parse().ok()?;
        let secs: u64 = parts[2].parse().ok()?;
        if mins >= 60 || secs >= 60 {
            return None;
        }
        Some(hrs * 3600 + mins * 60 + secs)
    }
}

pub(crate) fn is_raw_call_duration_text(raw: &str) -> bool {
    parse_colon_duration_secs(raw).is_some()
}

fn parse_json_obj(raw: Option<&str>) -> Option<serde_json::Map<String, serde_json::Value>> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    match serde_json::from_str::<serde_json::Value>(s).ok()? {
        serde_json::Value::Object(map) => Some(map),
        _ => None,
    }
}

fn format_highlight_msg(obj: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    let msg_obj = obj.get("msg")?.as_object()?;
    let base = msg_obj
        .get("vi")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| msg_obj.get("en").and_then(|v| v.as_str()).filter(|s| !s.is_empty()))?;
    let mut out = base.to_string();
    if let Some(arr) = obj
        .get("highLightsV2")
        .or_else(|| obj.get("highLights"))
        .and_then(|v| v.as_array())
    {
        for (idx, item) in arr.iter().enumerate() {
            if let Some(dpn) = item
                .as_object()
                .and_then(|m| m.get("dpn"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                out = out.replace(&format!("%{}$s", idx + 1), dpn);
            }
        }
    }
    Some(out)
}

/// Format canonical call bubble text (`📞 Cuộc gọi thoại ...` / `📹 Cuộc gọi video ...`)
/// from Sync V2 `Attach` metadata (`action`, `params`, `description`, and `m.content` like `"0:18"` or `""`).
pub(crate) fn format_sync_v2_call_text(
    content: &str,
    action: Option<&str>,
    params_raw: Option<&str>,
    description: Option<&str>,
    is_outgoing: bool,
) -> (String, bool, Option<u64>) {
    let params = parse_json_obj(params_raw);
    let param_u64 = |keys: &[&str]| -> Option<u64> {
        let p = params.as_ref()?;
        for k in keys {
            if let Some(v) = p.get(*k) {
                if let Some(n) = v.as_u64() {
                    return Some(n);
                }
                if let Some(i) = v.as_i64() {
                    if i >= 0 {
                        return Some(i as u64);
                    }
                }
                if let Some(s) = v.as_str().and_then(|s| s.trim().parse::<u64>().ok()) {
                    return Some(s);
                }
            }
        }
        None
    };

    let is_video = param_u64(&["calltype", "callType"]) == Some(1)
        || description.is_some_and(|d| d.to_lowercase().contains("video"))
        || content.to_lowercase().contains("video");

    let is_caller = params
        .as_ref()
        .and_then(|p| p.get("isCaller"))
        .and_then(|v| match v {
            serde_json::Value::Bool(b) => Some(*b),
            serde_json::Value::Number(n) => n.as_i64().map(|i| i != 0),
            serde_json::Value::String(s) => match s.trim() {
                "1" | "true" => Some(true),
                "0" | "false" => Some(false),
                _ => None,
            },
            _ => None,
        })
        .unwrap_or_else(|| match action {
            Some("recommened.calling") | Some("recommended.calling") => true,
            Some("recommened.receivecall") | Some("recommended.receivecall") => false,
            _ => is_outgoing,
        });

    let colon_secs = parse_colon_duration_secs(content);
    let dur_secs = param_u64(&["duration", "dur"]).or(colon_secs);
    let action_missed = action.is_some_and(|a| a.contains("misscall"));
    let reason_code = param_u64(&["reason"]);

    let is_missed = action_missed
        || matches!(dur_secs, Some(0))
        || (dur_secs.is_none() && content.trim().is_empty());

    let icon = if is_video { "📹" } else { "📞" };
    let kind_lbl = if is_video {
        "Cuộc gọi video"
    } else {
        "Cuộc gọi thoại"
    };
    let dir_lbl = if is_caller { "đi" } else { "đến" };

    let text = if is_missed {
        let reason_str = match reason_code {
            Some(1) => "Người nhận đang bận",
            Some(2) => {
                if is_caller {
                    "Người nhận không nghe máy"
                } else {
                    "Bạn bị nhỡ"
                }
            }
            Some(3) => {
                if is_caller {
                    "Người nhận từ chối"
                } else {
                    "Bạn đã từ chối"
                }
            }
            Some(4 | 5) => {
                if is_caller {
                    "Bạn đã hủy"
                } else {
                    "Bạn bị nhỡ"
                }
            }
            _ => {
                if is_caller {
                    "Bạn đã hủy"
                } else {
                    "Bạn bị nhỡ"
                }
            }
        };
        format!("{icon} {kind_lbl} {dir_lbl} (0s) — {reason_str}")
    } else if let Some(secs) = dur_secs {
        format!("{icon} {kind_lbl} {dir_lbl} ({secs}s)")
    } else {
        format!("{icon} {kind_lbl} {dir_lbl}")
    };

    (text, is_video, dur_secs)
}

fn is_sync_v2_call_attach(att: &ParsedProtoAttach, content: &str) -> bool {
    if let Some(act) = att.action.as_deref().map(str::trim) {
        if matches!(
            act,
            "recommened.calltime"
                | "recommened.misscall"
                | "recommened.calling"
                | "recommened.receivecall"
                | "recommended.calltime"
                | "recommended.misscall"
                | "recommended.calling"
                | "recommended.receivecall"
        ) {
            return true;
        }
    }
    if att.title.as_deref().map(str::trim) == Some("sendBubbleMessage") {
        return true;
    }
    if att
        .description
        .as_deref()
        .is_some_and(|d| d.trim().starts_with("Cuộc gọi"))
        && (content.trim().is_empty() || parse_colon_duration_secs(content).is_some())
    {
        return true;
    }
    false
}

/// Convert a decoded Sync V2 protobuf `ParsedProtoMsg` into a `StoredMessage` using Zalo's
/// verified archive `xi` message-type table (`0=Text`, `2=Doodle`, `3|4|31=Photo`, `6=Voice`,
/// `10=Sticker`, `12=Contact/Call/Link`, `15=OA`, `18=Location`, `19|25=Video`, `20=ChatInfo`,
/// `21=ECard`, `22=File`, `23=Gif`, `24|53=Webcontent`, `26=Poll`, `33=Delete`, `36=Undo`).
pub(crate) fn proto_attach_to_json(att: &ParsedProtoAttach) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    if let Some(ref t) = att.attach_type {
        if !t.is_empty() {
            obj.insert("type".into(), serde_json::json!(t));
        }
    }
    if let Some(ref a) = att.action {
        if !a.is_empty() {
            obj.insert("action".into(), serde_json::json!(a));
        }
    }
    if let Some(ref t) = att.title {
        if !t.is_empty() {
            obj.insert("title".into(), serde_json::json!(t));
        }
    }
    if let Some(ref d) = att.description {
        if !d.is_empty() {
            obj.insert("description".into(), serde_json::json!(d));
        }
    }
    if let Some(ref th) = att.thumb {
        if !th.is_empty() {
            obj.insert("thumb".into(), serde_json::json!(th));
        }
    }
    if let Some(ref hr) = att.href {
        if !hr.is_empty() {
            obj.insert("href".into(), serde_json::json!(hr));
        }
    }
    if let Some(ref p) = att.params {
        if !p.is_empty() {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(p) {
                obj.insert("params".into(), v);
            } else {
                obj.insert("params".into(), serde_json::json!(p));
            }
        }
    }
    if let Some(ref ext) = att.ext_info {
        if !ext.is_empty() {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(ext) {
                if v.get("zinstant_msg").is_some() {
                    if let Some(zm) = v.get("zinstant_msg") {
                        obj.insert("zinstant_msg".into(), zm.clone());
                    }
                } else {
                    obj.insert("extInfo".into(), v);
                }
            }
        }
    }
    if let Some(ref rem) = att.remains {
        if !rem.is_empty() {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(rem) {
                if v.get("zinstant_msg").is_some() && !obj.contains_key("zinstant_msg") {
                    if let Some(zm) = v.get("zinstant_msg") {
                        obj.insert("zinstant_msg".into(), zm.clone());
                    }
                }
                obj.insert("remains".into(), v);
            } else {
                obj.insert("remains".into(), serde_json::json!(rem));
            }
        }
    }
    serde_json::Value::Object(obj)
}

fn extract_sync_v2_oa_card(
    msg_type: i32,
    msg_type_str: &str,
    raw_content: &str,
    attaches: &[ParsedProtoAttach],
) -> Option<crate::chat::OaRichCard> {
    if matches!(
        msg_type,
        2 | 3 | 4 | 6 | 10 | 18 | 19 | 20 | 22 | 23 | 25 | 26 | 31 | 33 | 36
    ) {
        return None;
    }
    let trimmed = raw_content.trim();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
            if let Some(card) = crate::chat::extract_oa_rich_card(msg_type_str, Some(&v)) {
                return Some(card);
            }
        }
    }
    if attaches.is_empty() {
        return None;
    }
    if msg_type == 15 || attaches.len() > 1 {
        let arr = serde_json::Value::Array(attaches.iter().map(proto_attach_to_json).collect());
        if let Some(card) = crate::chat::extract_oa_rich_card(msg_type_str, Some(&arr)) {
            return Some(card);
        }
    }
    let single = proto_attach_to_json(&attaches[0]);
    crate::chat::extract_oa_rich_card(msg_type_str, Some(&single))
}

fn decode_sync_v2_proto_message(
    m: ParsedProtoMsg,
    thread_id: &str,
    uin: &str,
    my_name: &str,
    peer_thread_name: &str,
) -> crate::store::StoredMessage {
    let (mapped_sender, _) = map_sync_v2_partition_id(&m.sender_id);
    let is_outgoing = (!uin.is_empty()) && (mapped_sender == uin || m.sender_id == uin);
    let sender_name = if is_outgoing {
        my_name.to_string()
    } else {
        peer_thread_name.to_string()
    };
    let real_sender_id = if is_outgoing {
        uin.to_string()
    } else if !mapped_sender.trim().is_empty() {
        mapped_sender
    } else {
        thread_id.to_string()
    };
    let msg_id = if !m.global_id.is_empty() && m.global_id != "0" {
        m.global_id
    } else {
        m.client_id.to_string()
    };

    let mut msg_type_str = match m.msg_type {
        0 | 1 => "chat.text",
        2 => "chat.doodle",
        3 | 4 | 31 => "chat.photo",
        6 => "chat.voice",
        10 => "chat.sticker",
        12 => "chat.recommended",
        15 => "chat.list.action",
        18 => "chat.location.new",
        19 => "chat.video.msg",
        20 => "chat.system",
        21 | 24 => "chat.webcontent",
        22 => "share.file",
        23 => "chat.gif",
        25 => "chat.video.live.msg",
        26 => "group.poll",
        33 => "chat.delete",
        36 => "chat.undo",
        53 => "chat.webcontent.v2",
        _ => "chat.text",
    };

    let mut text = m.content;
    let attaches = m.attaches;
    let raw_content_snapshot = text.clone();
    let mut raw_meta = serde_json::Map::new();
    let att_opt = attaches.first().cloned();
    let mut is_call_bubble = false;

    if let Some(ref att) = att_opt {
        if is_sync_v2_call_attach(att, &text) {
            is_call_bubble = true;
            let (call_txt, is_video, dur_opt) = format_sync_v2_call_text(
                &text,
                att.action.as_deref(),
                att.params.as_deref(),
                att.description.as_deref(),
                is_outgoing,
            );
            text = call_txt;
            msg_type_str = "chat.ecall";
            raw_meta.insert("call_bubble".into(), serde_json::json!(true));
            raw_meta.insert("is_video".into(), serde_json::json!(is_video));
            if let Some(dur) = dur_opt {
                raw_meta.insert("duration".into(), serde_json::json!(dur));
            }
        } else {
            let params_obj = parse_json_obj(att.params.as_deref());
            if let Some(href) = att.href.as_deref().filter(|h| !h.is_empty()) {
                raw_meta.insert("link_url".into(), serde_json::json!(href));
            }
            if let Some(title) = att
                .title
                .as_deref()
                .filter(|t| !t.is_empty() && *t != "sendBubbleMessage")
            {
                raw_meta.insert("link_title".into(), serde_json::json!(title));
            }
            if let Some(thumb) = att.thumb.as_deref().filter(|t| !t.is_empty()) {
                raw_meta.insert("link_thumb".into(), serde_json::json!(thumb));
            }
            if let Some(desc) = att.description.as_deref().filter(|d| !d.is_empty()) {
                raw_meta.insert("link_desc".into(), serde_json::json!(desc));
            }
            if let Some(sid) = att.id {
                raw_meta.insert("stickerId".into(), serde_json::json!(sid));
                if let Some(cid) = att.cat_id {
                    raw_meta.insert("cateId".into(), serde_json::json!(cid));
                }
                let st_type = att
                    .attach_type
                    .as_deref()
                    .and_then(|t| t.trim().parse::<u32>().ok())
                    .unwrap_or(7);
                raw_meta.insert("type".into(), serde_json::json!(st_type));
            }

            if att.action.as_deref() == Some("rtf") && text.trim().is_empty() {
                if let Some(t) = att.title.as_deref().filter(|s| !s.is_empty()) {
                    text = t.to_string();
                }
            }

            match m.msg_type {
                2 | 3 | 4 | 23 | 31 => {
                    raw_meta.insert("link_src".into(), serde_json::json!("Hình ảnh Zalo"));
                    if let Some(hd) = params_obj
                        .as_ref()
                        .and_then(|p| p.get("hd"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                    {
                        if let Some(original) = att.href.as_deref().filter(|u| {
                            *u != hd
                                && att.thumb.as_deref().is_some_and(|thumb| {
                                    !thumb.is_empty() && thumb != *u
                                })
                                && crate::chat::is_safe_external_image_url(u)
                        }) {
                            raw_meta.insert("photo_original_url".into(), serde_json::json!(original));
                        }
                        if !raw_meta.contains_key("link_thumb") {
                            if let Some(orig) = raw_meta.get("link_url").cloned() {
                                raw_meta.insert("link_thumb".into(), orig);
                            }
                        }
                        raw_meta.insert("link_url".into(), serde_json::json!(hd));
                    }
                    if text.trim().is_empty()
                        || (text.len() > 20 && !text.contains(' ') && !text.starts_with('['))
                    {
                        text = "[Hình ảnh]".into();
                    }
                }
                6 => {
                    raw_meta.insert("link_src".into(), serde_json::json!("Thoại Zalo"));
                    if !raw_meta.contains_key("link_url") {
                        if let Some(m4a) = params_obj
                            .as_ref()
                            .and_then(|p| p.get("m4a").or_else(|| p.get("voice")))
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                        {
                            raw_meta.insert("link_url".into(), serde_json::json!(m4a));
                        }
                    }
                    if let Some(dur) = params_obj.as_ref().and_then(|p| p.get("duration")) {
                        raw_meta.insert("duration".into(), dur.clone());
                    }
                    text = "[Tin nhắn thoại]".into();
                }
                10 => {
                    text = match (att.cat_id, att.id) {
                        (Some(cid), Some(sid)) => format!("[^{cid},{sid}^]"),
                        _ => "[Nhãn dán]".into(),
                    };
                }
                12 => {
                    let act = att.action.as_deref().unwrap_or("");
                    if act == "recommened.user" || act == "recommended.user" {
                        msg_type_str = "chat.contact";
                        let name = att
                            .title
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .or_else(|| att.description.as_deref().filter(|s| !s.is_empty()))
                            .unwrap_or(text.trim());
                        text = if name.is_empty() {
                            "[Danh thiếp]".into()
                        } else {
                            format!("[Danh thiếp] {name}")
                        };
                    } else if text.trim().is_empty() {
                        if let Some(u) = raw_meta
                            .get("link_url")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                        {
                            text = u.to_string();
                        } else if let Some(t) = raw_meta
                            .get("link_title")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                        {
                            text = t.to_string();
                        }
                    }
                }
                18 => {
                    let loc_desc = att
                        .title
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .or_else(|| att.description.as_deref().filter(|s| !s.is_empty()))
                        .unwrap_or(text.trim());
                    if !text.trim().starts_with("[Vị trí]") {
                        text = if loc_desc.is_empty() {
                            "[Vị trí]".into()
                        } else {
                            format!("[Vị trí] {loc_desc}")
                        };
                    }
                }
                19 | 25 => {
                    raw_meta.insert("link_src".into(), serde_json::json!("Video Zalo"));
                    raw_meta.insert("link_title".into(), serde_json::json!("Video"));
                    text = "[Video]".into();
                }
                20 => {
                    if text.trim().is_empty() {
                        text = params_obj
                            .as_ref()
                            .and_then(format_highlight_msg)
                            .or_else(|| {
                                att.title
                                    .as_deref()
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_string)
                            })
                            .or_else(|| {
                                att.description
                                    .as_deref()
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_string)
                            })
                            .unwrap_or_default();
                    }
                    // System notifications should not carry link_title as a clickable card.
                    raw_meta.remove("link_title");
                }
                21 | 24 | 53 => {
                    if text.trim().is_empty() {
                        let preview = params_obj
                            .as_ref()
                            .and_then(|p| {
                                p.get("previewTxt")
                                    .and_then(|v| v.as_str())
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_string)
                                    .or_else(|| {
                                        p.get("customMsg")
                                            .and_then(|v| v.as_object())
                                            .and_then(format_highlight_msg)
                                    })
                            })
                            .or_else(|| {
                                att.title
                                    .as_deref()
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_string)
                            })
                            .or_else(|| {
                                att.description
                                    .as_deref()
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_string)
                            });
                        if let Some(p) = preview {
                            text = p;
                        }
                    }
                }
                22 => {
                    raw_meta.insert("link_src".into(), serde_json::json!("Tập tin Zalo"));
                    let title = raw_meta
                        .get("link_title")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or(text.trim());
                    text = if title.is_empty() {
                        "[Tập tin]".into()
                    } else if title.starts_with("[Tập tin]") {
                        title.to_string()
                    } else {
                        format!("[Tập tin] {title}")
                    };
                }
                26 => {
                    let q = params_obj
                        .as_ref()
                        .and_then(|p| p.get("question"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .or_else(|| att.title.as_deref().filter(|s| !s.is_empty()))
                        .unwrap_or(text.trim());
                    text = if q.is_empty() {
                        "[Bình chọn]".into()
                    } else if q.starts_with("[Bình chọn]") || q.starts_with("[Khảo sát]") {
                        q.to_string()
                    } else {
                        format!("[Bình chọn] {q}")
                    };
                }
                36 => {
                    text = "[Tin nhắn đã thu hồi]".into();
                }
                _ => {}
            }
        }
    } else {
        match m.msg_type {
            3 | 4 | 31 | 2 | 23 if text.trim().is_empty() => text = "[Hình ảnh]".into(),
            6 => text = "[Tin nhắn thoại]".into(),
            10 if text.trim().is_empty() => text = "[Nhãn dán]".into(),
            19 | 25 => text = "[Video]".into(),
            22 if text.trim().is_empty() => text = "[Tập tin]".into(),
            36 => text = "[Tin nhắn đã thu hồi]".into(),
            _ => {}
        }
    }

    // Fallback URL-based video detection for non-call messages
    if msg_type_str != "chat.ecall"
        && raw_meta
            .get("link_url")
            .and_then(|v| v.as_str())
            .is_some_and(|u| {
                let l = u.to_ascii_lowercase();
                l.contains("video-") || l.contains(".dlmd.me") || l.ends_with(".mp4")
            })
    {
        msg_type_str = "chat.video.msg";
        raw_meta.insert("link_src".into(), serde_json::json!("Video Zalo"));
        raw_meta.insert("link_title".into(), serde_json::json!("Video"));
        text = "[Video]".into();
    }

    if !is_call_bubble && msg_type_str != "chat.ecall" {
        if let Some(card) = extract_sync_v2_oa_card(
            m.msg_type,
            msg_type_str,
            &raw_content_snapshot,
            &attaches,
        ) {
            if let Ok(val) = serde_json::to_value(&card) {
                raw_meta.insert("oa_card".into(), val);
            }
            let t_trim = text.trim();
            if t_trim.is_empty() || t_trim.starts_with('[') || t_trim.starts_with('{') {
                if let Some(fallback_title) = card
                    .title
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        card.items
                            .first()
                            .map(|i| i.title.as_str())
                            .filter(|s| !s.is_empty())
                    })
                    .or_else(|| card.description.as_deref().filter(|s| !s.is_empty()))
                {
                    text = fallback_title.to_string();
                }
            }
        }
    }

    if let Some(q) = m.quote {
        let q_id = if !q.global_msg_id.is_empty() && q.global_msg_id != "0" {
            Some(q.global_msg_id)
        } else if q.cli_msg_id > 0 {
            Some(q.cli_msg_id.to_string())
        } else {
            None
        };
        if let Some(id) = q_id {
            raw_meta.insert("reply_to_id".into(), serde_json::json!(id));
        }
        if !q.from_d.is_empty() {
            raw_meta.insert("reply_to_sender".into(), serde_json::json!(q.from_d));
        }
        if let Some(clean_q) = crate::chat::normalize_quote_raw_msg(&q.msg) {
            raw_meta.insert("reply_to_text".into(), serde_json::json!(clean_q));
        }
    }

    let raw_json = if raw_meta.is_empty() {
        String::new()
    } else {
        serde_json::Value::Object(raw_meta).to_string()
    };

    crate::store::StoredMessage {
        msg_id,
        thread_id: thread_id.to_string(),
        sender_id: real_sender_id,
        sender_name,
        text,
        msg_type: msg_type_str.into(),
        ts: m.timestamp as i64,
        is_outgoing,
        raw_json,
    }
}

/// Resolve empty/missing `reply_to_text` on Sync V2 rows using target messages in the same partition or cached thread.
pub(crate) fn backfill_sync_v2_partition_quotes(
    decoded: &mut [(crate::store::StoredMessage, u64)],
    cached_thread: Option<&Thread>,
) {
    let mut id_to_text: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    if let Some(th) = cached_thread {
        for m in &th.messages {
            let preview = crate::chat::quote_preview_text(m);
            let trimmed = preview.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !m.id.is_empty() && m.id != "0" {
                id_to_text.insert(m.id.clone(), preview.clone());
            }
            if !m.client_message_id.is_empty() && m.client_message_id != "0" {
                id_to_text.insert(m.client_message_id.clone(), preview.clone());
            }
        }
    }
    for (sm, cli_id) in decoded.iter() {
        let trimmed = sm.text.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !sm.msg_id.is_empty() && sm.msg_id != "0" {
            id_to_text.insert(sm.msg_id.clone(), sm.text.clone());
        }
        if *cli_id > 0 {
            id_to_text.insert(cli_id.to_string(), sm.text.clone());
        }
    }
    for (sm, _) in decoded.iter_mut() {
        if !sm.raw_json.contains("reply_to_id") {
            continue;
        }
        let Ok(mut val) = serde_json::from_str::<serde_json::Value>(&sm.raw_json) else {
            continue;
        };
        let Some(obj) = val.as_object_mut() else {
            continue;
        };
        let existing_rtext = obj.get("reply_to_text").and_then(|v| v.as_str());
        if !crate::chat::is_missing_or_raw_quote_text(existing_rtext) {
            continue;
        }
        let Some(rid) = obj
            .get("reply_to_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty() && !s.bytes().all(|b| b == b'0'))
        else {
            continue;
        };
        if let Some(resolved) = id_to_text.get(rid) {
            obj.insert("reply_to_text".into(), serde_json::json!(resolved));
            sm.raw_json = val.to_string();
        }
    }
}

pub async fn import_sync_v2_messages(s: &Session, url: &str, is_last: bool) -> Result<usize> {
    import_sync_v2_messages_inner(s, url, None, is_last).await
}

/// Whether the thread cache should be refreshed now (at most once every 5 s during a sync).
fn sync_v2_cache_refresh_due() -> bool {
    static LAST: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
    let Ok(mut last) = LAST.lock() else {
        return true;
    };
    let due = last.is_none_or(|t| t.elapsed() >= Duration::from_secs(5));
    if due {
        *last = Some(std::time::Instant::now());
    }
    due
}

/// Each batch is written in one transaction (upsert errors are ignored per row), and the thread cache is only refreshed when a thread was added, on the last batch, or every few seconds.
pub(crate) async fn import_sync_v2_messages_inner(
    s: &Session,
    url: &str,
    sync_id: Option<&str>,
    is_last: bool,
) -> Result<usize> {
    let uin = s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default();
    let sek = s.zpw_sek.clone().unwrap_or_default();
    let cookie_hdr = format!("zpw_sek={sek}; zpw_uin={uin}");

    let resp = s
        .http
        .get(url)
        .header("Cookie", cookie_hdr)
        .header("User-Agent", "ZaloPC-win32-26.11.12")
        .send()
        .await?;

    if !resp.status().is_success() {
        anyhow::bail!("failed to download v2 messages: HTTP {}", resp.status());
    }

    let bytes = download_sync_body_capped(resp).await?;
    // wasmtime host (không cần Node.js). Multi-chunk: decrypt + unpack từng
    // chunk, nối protobuf bytes lại (đúng luồng HistoryCodec mẫu).
    let host = crate::zproto_host::ZprotoHost::load()?;
    let session_record = current_v2_session()?;
    let frames = crate::zproto_host::split_frames(&bytes)?;
    if frames.is_empty() {
        anyhow::bail!("gói sync rỗng (không có frame nào)");
    }
    let mut parts: Vec<u8> = Vec::new();
    for chunk in frames {
        let res = host.decrypt_message(&chunk, &session_record)?;
        if res.plaintext.is_empty() {
            anyhow::bail!("giải mã sync trả về rỗng (payload lỗi)");
        }
        parts.extend_from_slice(&decompress_sync_payload(&res.plaintext)?);
        if parts.len() as u64 > MAX_SYNC_PAYLOAD_BYTES {
            return Err(SyncPayloadTooLarge { cap: MAX_SYNC_PAYLOAD_BYTES }.into());
        }
    }
    let decrypted_bytes = parts;
    // Nếu batch trả raw còn nén thì Rust tự nhận dạng thêm
    // (zstd/zlib/gzip — Zalo dùng cả 3 theo HistoryCodec mẫu).
    let decompressed = decompress_sync_payload(&decrypted_bytes)?;

    let partitions = parse_sync_chunk(&decompressed).ok_or_else(|| {
        anyhow::anyhow!(
            "payload sync hỏng ({} bytes sau giải mã, parse thất bại)",
            decompressed.len()
        )
    })?;
    let db_path = crate::store::db_path_for_account(&uin);
    let mut store = crate::store::MessageStore::open(&db_path)?;
    let my_name = s.login.as_ref().map(|l| l.display_name.clone()).unwrap_or_else(|| "Tôi".into());
    let mut cached_threads = crate::chat::load_threads_cache_for(&uin);
    let threads_before = cached_threads.len();

    let _ = store.conn.execute_batch("BEGIN");
    let mut imported = 0;
    for part in partitions {
        let part_msg_count = part.messages.len();
        let mut part_oa_cards = 0usize;
        let (mut thread_id, is_group_hint) = map_sync_v2_partition_id(&part.id);
        let thread_known = cached_threads.iter().any(|t| t.id == thread_id);
        if !thread_known && is_group_hint != Some(true) {
            if let Some(peer_uid) = part.messages.iter().find_map(|m| {
                let sid = m.sender_id.trim();
                (!sid.is_empty() && sid != uin && sid.bytes().all(|b| b.is_ascii_digit()))
                    .then(|| sid.to_string())
            }) {
                thread_id = peer_uid;
            }
        }
        if !thread_id.is_empty() && !cached_threads.iter().any(|t| t.id == thread_id) {
            let short: String = thread_id.chars().take(8).collect();
            cached_threads.push(Thread {
                id: thread_id.clone(),
                name: format!("Hội thoại {short}"),
                is_group: is_group_hint.unwrap_or(false),
                ..Default::default()
            });
        }
        let peer_thread_name = cached_threads
            .iter()
            .find(|t| t.id == thread_id && !t.is_group)
            .map(|t| t.name.clone())
            .unwrap_or_default();
        let mut decoded_batch: Vec<(crate::store::StoredMessage, u64)> =
            Vec::with_capacity(part.messages.len());
        for m in part.messages {
            let cli_id = m.client_id;
            let mt_num = m.msg_type;
            let att_len = m.attaches.len();
            let content_len = m.content.len();
            let att0_diag = m
                .attaches
                .first()
                .map(|a| {
                    format!(
                        "t={:?} act={:?} p={} e={} r={}",
                        a.attach_type,
                        a.action,
                        a.params.as_ref().map_or(0, String::len),
                        a.ext_info.as_ref().map_or(0, String::len),
                        a.remains.as_ref().map_or(0, String::len)
                    )
                })
                .unwrap_or_default();
            let sm = decode_sync_v2_proto_message(
                m,
                &thread_id,
                &uin,
                &my_name,
                &peer_thread_name,
            );
            if sm.raw_json.contains("oa_card") {
                part_oa_cards += 1;
            } else if sm.raw_json.is_empty() && sm.text.trim().is_empty() && (mt_num != 0 || att_len > 0) {
                crate::logger::log_sync(&format!(
                    "v2_empty_raw tid={} mid={} mt={} clen={} atts={} {}",
                    thread_id, sm.msg_id, mt_num, content_len, att_len, att0_diag
                ));
            }
            decoded_batch.push((sm, cli_id));
        }
        let cached_ref = cached_threads.iter().find(|t| t.id == thread_id);
        backfill_sync_v2_partition_quotes(&mut decoded_batch, cached_ref);
        for (sm, _) in decoded_batch {
            if store.upsert_message(&sm).unwrap_or(false) {
                imported += 1;
            }
        }
        crate::logger::log_sync(&format!(
            "v2_part part={} -> tid={} msgs={} oa_cards={}",
            part.id, thread_id, part_msg_count, part_oa_cards
        ));
    }

    let _ = store.conn.execute_batch("COMMIT");

    let new_threads = cached_threads.len() != threads_before;
    if new_threads || is_last || sync_v2_cache_refresh_due() {
        let _ = store.hydrate_threads(&mut cached_threads, 50);
        crate::chat::save_threads_cache_for(&uin, &cached_threads);
    }

    // Không xoá `SYNC_V2_SESSIONS` ngay tại `is_last == true` vì các gói upload
    // song song có thể tới trễ hơn gói `isLast=1` vài trăm ms; việc dọn session
    // được thực hiện tập trung ở cuối Phase 1 sau khi gửi `cmd 591`.
    let _ = (sync_id, is_last);

    // Keys/session giữ trong bộ nhớ tiến trình (CURRENT_V2_KEYS/_SESSION),
    // không còn file temp sync_v2_*.bin/json của helper JS.

    Ok(imported)
}

#[cfg(test)]
mod sync_robustness_tests {
    use super::*;

    #[test]
    fn decompress_rejects_output_over_cap() {
        let raw = vec![b'a'; 64 * 1024];
        let packed = zstd::encode_all(std::io::Cursor::new(&raw), 3).unwrap();
        let err = decompress_sync_payload_capped(&packed, 1024).unwrap_err();
        assert!(err.is::<SyncPayloadTooLarge>());
        let ok = decompress_sync_payload_capped(&packed, 128 * 1024).unwrap();
        assert_eq!(ok, raw);
    }

    #[test]
    fn decompress_keeps_raw_bytes_for_unknown_or_corrupt_input() {
        let plain = b"\x0aplain-protobuf".to_vec();
        assert_eq!(decompress_sync_payload(&plain).unwrap(), plain);
        let corrupt = vec![0x28, 0xb5, 0x2f, 0xfd, 0, 1, 2];
        assert_eq!(decompress_sync_payload(&corrupt).unwrap(), corrupt);
    }

    #[test]
    fn sync_ack_matches_req_id_then_falls_back_to_order() {
        let (rid, err) = parse_sync_ws_ack(&serde_json::json!({
            "data": {"err": 0, "reqId": "req_591_1"}, "error_code": 0
        }));
        assert_eq!(rid.as_deref(), Some("req_591_1"));
        assert_eq!(err, Some(0));

        let mut q = std::collections::VecDeque::new();
        q.push_back(SyncWsAck { seq: 1, cmd: 591, req_id: Some("req_591_a".into()), err: Some(0) });
        q.push_back(SyncWsAck { seq: 2, cmd: 591, req_id: None, err: Some(3) });
        // A different request never consumes another request's ack by id.
        assert_eq!(take_sync_ws_ack_from(&mut q, 591, "req_591_b", 1), Some(Some(3)));
        assert_eq!(take_sync_ws_ack_from(&mut q, 591, "req_591_a", 0), Some(Some(0)));
        assert!(take_sync_ws_ack_from(&mut q, 591, "req_591_c", 0).is_none());
        // Anonymous acks older than the send are ignored.
        q.push_back(SyncWsAck { seq: 5, cmd: 590, req_id: None, err: Some(0) });
        assert!(take_sync_ws_ack_from(&mut q, 590, "req_590_x", 5).is_none());
    }

    #[test]
    fn open_session_list_dedups_and_keeps_newest() {
        let mut ids = Vec::new();
        for i in 0..5 {
            push_open_session_id(&mut ids, &format!("s{i}"), 3);
        }
        push_open_session_id(&mut ids, "s3", 3);
        assert_eq!(ids, vec!["s2", "s4", "s3"]);
    }

    #[test]
    fn phone_error_carries_temp_key_and_wasm_remediation() {
        let out = compose_phone_sync_error("⚠️ Hết giờ", true, Some("thiếu WASM"));
        assert!(out.contains("thiếu WASM"));
        assert!(out.contains(MISSING_TEMP_KEY_HINT));
        // Idempotent when composed twice.
        assert_eq!(compose_phone_sync_error(&out, true, Some("thiếu WASM")), out);
        assert_eq!(compose_phone_sync_error("x", false, None), "x");
    }

    #[test]
    fn temp_key_is_scoped_per_account() {
        set_mobile_temp_key_for("900000000000000001", " tk-a ");
        set_mobile_temp_key_for("900000000000000002", "tk-b");
        assert_eq!(mobile_temp_key_for("900000000000000001"), "tk-a");
        assert_eq!(mobile_temp_key_for("900000000000000002"), "tk-b");
        set_mobile_temp_key_for("900000000000000001", "");
        assert!(mobile_temp_key_for("900000000000000001").is_empty());
    }
}

#[cfg(test)]
mod sync_v2_chunk_tests {
    use super::*;

    #[test]
    fn partitions_split_into_sessions_of_at_most_30_in_order() {
        let parts: Vec<String> = (0..314).map(|i| format!("oneone/{i}")).collect();
        let chunks = sync_v2_partition_chunks(&parts);
        assert_eq!(chunks.len(), 11);
        assert!(chunks.iter().all(|c| c.len() <= V2_MAX_PARTITIONS_PER_SESSION));
        assert_eq!(chunks[0][0], "oneone/0");
        assert_eq!(chunks[10].len(), 14);
        assert_eq!(chunks.concat(), parts);
        assert!(sync_v2_partition_chunks(&[]).is_empty());
    }

    #[test]
    fn raw_sender_labels_are_ids_not_names() {
        assert!(is_raw_sender_label("H68T6S3LDGO4UTQG52DUGE195OET5S00"));
        assert!(is_raw_sender_label("4350371896734770589"));
        assert!(!is_raw_sender_label("Văn"));
        assert!(!is_raw_sender_label("Quang Huy"));
        assert!(!is_raw_sender_label("Người dùng Zalo"));
    }

    #[test]
    fn resume_puts_missing_partitions_first_and_keeps_order() {
        let parts: Vec<String> = ["a", "b", "c", "d"].iter().map(|s| s.to_string()).collect();
        let (pending, recent) = split_pending_partitions(parts, |p| p == "a" || p == "c");
        assert_eq!(pending, vec!["b".to_string(), "d".to_string()]);
        assert_eq!(recent, vec!["a".to_string(), "c".to_string()]);
    }
}
