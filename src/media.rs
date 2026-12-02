//! Phase 2 VoIP media: Opus encode/decode + RTP over UDP.
//!
//! v1: captures mic, encodes Opus, sends RTP to `rtp_addr`; receives RTP,
//! decodes Opus, plays to speaker. Simple blocking loop with 20 ms frames.
//! No jitter buffer / resampling / echo cancellation yet.

use anyhow::Result;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use opus::{Channels as OpusChannels, Decoder, Encoder};
use std::collections::VecDeque;
use std::net::UdpSocket;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const SAMPLE_RATE: u32 = 16000;
const FRAME_SAMPLES: usize = 320; // 20 ms @ 16 kHz

static SELECTED_MIC_DEVICE: Mutex<String> = Mutex::new(String::new());
static SELECTED_CAMERA_DEVICE: Mutex<String> = Mutex::new(String::new());
static CACHED_DEVICES: Mutex<Option<(Vec<String>, Vec<String>)>> = Mutex::new(None);
static DEVICES_SCANNING: AtomicBool = AtomicBool::new(false);
static SHARED_CAM_H264: Mutex<(u64, Vec<u8>, Vec<u8>)> = Mutex::new((0, Vec::new(), Vec::new()));
static MIC_GAIN_PERCENT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(100);
static MIC_LEVEL_PERMILLE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static REMOTE_AUDIO_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// Bumped whenever the selected microphone changes, so a running call reopens its capture stream (#170).
static MIC_DEVICE_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Set real-time microphone input gain (`0..=200` percent, `100` = unity gain).
pub fn set_mic_gain_percent(pct: u32) {
    MIC_GAIN_PERCENT.store(pct.min(200), Ordering::Relaxed);
}

/// Get current microphone input gain (`0..=200` percent).
pub fn mic_gain_percent() -> u32 {
    MIC_GAIN_PERCENT.load(Ordering::Relaxed)
}

/// Get instantaneous microphone peak level (`0..=1000` permille) for the live Call UI meter.
pub fn mic_level_permille() -> u32 {
    MIC_LEVEL_PERMILLE.load(Ordering::Relaxed)
}
/// Đặt mức mic tức thời từ peak tuyến tính (`0.0..=1.0`) — dùng cho meter khi thu voice.
pub fn set_mic_level_from_peak(peak: f32) {
    MIC_LEVEL_PERMILLE.store((peak.clamp(0.0, 1.0) * 1000.0) as u32, Ordering::Relaxed);
}


/// Whether remote peer audio is currently above the speaking threshold.
pub fn is_remote_speaking() -> bool {
    REMOTE_AUDIO_ACTIVE.load(Ordering::Relaxed)
}

/// Filter out infrared/Windows Hello depth cameras and virtual audio monitor loopbacks.
pub fn is_ignored_virtual_or_ir_device(name: &str) -> bool {
    let low = name.trim().to_lowercase();
    low.contains("ir camera")
        || low.contains("infrared")
        || low.contains("windows hello")
        || low.contains("depth camera")
        || low.starts_with("monitor of ")
}
/// Select the call microphone (`""` = system default). A running call switches to it within one
/// media-loop tick (#170: the choice used to apply only to the next call).
pub fn set_selected_mic_device(name: &str) {
    let name = name.trim().to_string();
    let changed = match SELECTED_MIC_DEVICE.lock() {
        Ok(mut g) => {
            let changed = *g != name;
            *g = name;
            changed
        }
        Err(poisoned) => {
            *poisoned.into_inner() = name;
            true
        }
    };
    if changed {
        MIC_DEVICE_GEN.fetch_add(1, Ordering::SeqCst);
    }
}

pub fn set_selected_camera_device(name: &str) {
    if let Ok(mut g) = SELECTED_CAMERA_DEVICE.lock() {
        *g = name.trim().to_string();
    }
}

pub fn selected_mic_device() -> String {
    SELECTED_MIC_DEVICE
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

pub fn selected_camera_device() -> String {
    SELECTED_CAMERA_DEVICE
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

static VERIFIED_FFMPEG_EXE: Mutex<Option<std::path::PathBuf>> = Mutex::new(None);

#[cfg(target_os = "windows")]
const FFMPEG_BIN_NAME: &str = "ffmpeg.exe";
#[cfg(not(target_os = "windows"))]
const FFMPEG_BIN_NAME: &str = "ffmpeg";

fn is_usable_ffmpeg_file(path: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if (meta.permissions().mode() & 0o111) == 0 {
            return false;
        }
    }
    true
}

fn scan_winget_gyan_ffmpeg(local_app_data: &std::path::Path) -> Option<std::path::PathBuf> {
    let pkgs = local_app_data.join("Microsoft").join("WinGet").join("Packages");
    let entries = std::fs::read_dir(&pkgs).ok()?;
    for entry in entries.take(64).flatten() {
        let name = entry.file_name();
        let name_lossy = name.to_string_lossy();
        if !name_lossy.to_ascii_lowercase().starts_with("gyan.ffmpeg") {
            continue;
        }
        let pkg_dir = entry.path();
        let direct = pkg_dir.join("bin").join("ffmpeg.exe");
        if is_usable_ffmpeg_file(&direct) {
            return Some(direct);
        }
        if let Ok(sub_entries) = std::fs::read_dir(&pkg_dir) {
            for sub in sub_entries.take(16).flatten() {
                let candidate = sub.path().join("bin").join("ffmpeg.exe");
                if is_usable_ffmpeg_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

fn resolve_ffmpeg_exe_with(
    env_overrides: &[Option<std::ffi::OsString>],
    exe_dir: Option<&std::path::Path>,
    path_env: Option<&std::ffi::OsStr>,
    win_userprofile: Option<&std::path::Path>,
    win_localappdata: Option<&std::path::Path>,
    win_programdata: Option<&std::path::Path>,
    win_programfiles: Option<&std::path::Path>,
    win_programfiles_x86: Option<&std::path::Path>,
    include_system_fallbacks: bool,
) -> Option<std::path::PathBuf> {
    for raw_opt in env_overrides {
        if let Some(raw) = raw_opt {
            let trimmed = raw.to_string_lossy().trim().trim_matches('"').to_string();
            if !trimmed.is_empty() {
                let p = std::path::PathBuf::from(trimmed);
                if is_usable_ffmpeg_file(&p) {
                    return Some(p);
                }
            }
        }
    }

    if let Some(dir) = exe_dir {
        for cand in [dir.join(FFMPEG_BIN_NAME), dir.join("bin").join(FFMPEG_BIN_NAME)] {
            if is_usable_ffmpeg_file(&cand) {
                return Some(cand);
            }
        }
    }

    if let Some(pv) = path_env {
        for dir in std::env::split_paths(pv) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let cand = dir.join(FFMPEG_BIN_NAME);
            if is_usable_ffmpeg_file(&cand) {
                return Some(cand);
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        if let Some(up) = win_userprofile {
            for cand in [
                up.join("scoop").join("apps").join("ffmpeg").join("current").join("bin").join("ffmpeg.exe"),
                up.join("scoop").join("shims").join("ffmpeg.exe"),
            ] {
                if is_usable_ffmpeg_file(&cand) {
                    return Some(cand);
                }
            }
        }
        if let Some(la) = win_localappdata {
            let link = la.join("Microsoft").join("WinGet").join("Links").join("ffmpeg.exe");
            if is_usable_ffmpeg_file(&link) {
                return Some(link);
            }
            if let Some(found) = scan_winget_gyan_ffmpeg(la) {
                return Some(found);
            }
        }
        if let Some(pd) = win_programdata {
            let choco = pd.join("chocolatey").join("bin").join("ffmpeg.exe");
            if is_usable_ffmpeg_file(&choco) {
                return Some(choco);
            }
        }
        if let Some(pf) = win_programfiles {
            let cand = pf.join("ffmpeg").join("bin").join("ffmpeg.exe");
            if is_usable_ffmpeg_file(&cand) {
                return Some(cand);
            }
        }
        if let Some(pf86) = win_programfiles_x86 {
            let cand = pf86.join("ffmpeg").join("bin").join("ffmpeg.exe");
            if is_usable_ffmpeg_file(&cand) {
                return Some(cand);
            }
        }
        if include_system_fallbacks {
            let root_cand = std::path::Path::new(r"C:\ffmpeg\bin\ffmpeg.exe");
            if is_usable_ffmpeg_file(root_cand) {
                return Some(root_cand.to_path_buf());
            }
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = (
            win_userprofile,
            win_localappdata,
            win_programdata,
            win_programfiles,
            win_programfiles_x86,
        );
        if include_system_fallbacks {
            for cand in [
                "/opt/homebrew/bin/ffmpeg",
                "/usr/local/bin/ffmpeg",
                "/usr/bin/ffmpeg",
            ] {
                let p = std::path::Path::new(cand);
                if is_usable_ffmpeg_file(p) {
                    return Some(p.to_path_buf());
                }
            }
        }
    }

    None
}

/// Resolve the `ffmpeg` executable path from env overrides, sibling binaries, `PATH`, and OS fallbacks.
pub fn resolve_ffmpeg_exe() -> Option<std::path::PathBuf> {
    let env_overrides = [
        std::env::var_os("FFMPEG_PATH"),
        std::env::var_os("CTDOZLITE_FFMPEG"),
    ];
    let current_exe = std::env::current_exe().ok();
    let exe_dir = current_exe.as_deref().and_then(|p| p.parent());
    let path_env = std::env::var_os("PATH");
    let win_userprofile = std::env::var_os("USERPROFILE").map(std::path::PathBuf::from);
    let win_localappdata = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from);
    let win_programdata = std::env::var_os("ProgramData").map(std::path::PathBuf::from);
    let win_programfiles = std::env::var_os("ProgramFiles").map(std::path::PathBuf::from);
    let win_programfiles_x86 = std::env::var_os("ProgramFiles(x86)").map(std::path::PathBuf::from);
    resolve_ffmpeg_exe_with(
        &env_overrides,
        exe_dir,
        path_env.as_deref(),
        win_userprofile.as_deref(),
        win_localappdata.as_deref(),
        win_programdata.as_deref(),
        win_programfiles.as_deref(),
        win_programfiles_x86.as_deref(),
        true,
    )
}

/// Build a `Command` targeting the resolved `ffmpeg` binary (suppressing console flash on Windows).
pub fn ffmpeg_command() -> std::process::Command {
    let mut cmd = match resolve_ffmpeg_exe() {
        Some(path) => std::process::Command::new(path),
        None => std::process::Command::new("ffmpeg"),
    };
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd
}

/// Check whether `ffmpeg` is available and passes `-version` (caches only verified path, never poisons missing).
pub fn is_ffmpeg_available() -> bool {
    let Some(exe) = resolve_ffmpeg_exe() else {
        return false;
    };
    if let Ok(g) = VERIFIED_FFMPEG_EXE.lock() {
        if g.as_ref() == Some(&exe) {
            return true;
        }
    }
    let mut cmd = std::process::Command::new(&exe);
    cmd.arg("-version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let ok = cmd.status().map(|s| s.success()).unwrap_or(false);
    if ok {
        if let Ok(mut g) = VERIFIED_FFMPEG_EXE.lock() {
            *g = Some(exe);
        }
    }
    ok
}
/// Filter raw input device names for the mic picker (drops IR/virtual monitor devices and duplicates).
fn filter_mic_names(raw: Vec<String>) -> Vec<String> {
    let mut mics: Vec<String> = Vec::new();
    for name in raw {
        let trimmed = name.trim().to_string();
        if !trimmed.is_empty()
            && !is_ignored_virtual_or_ir_device(&trimmed)
            && !mics.contains(&trimmed)
        {
            mics.push(trimmed);
        }
    }
    mics
}

/// Re-enumerate mics (fresh OS query on the audio device owner thread) and cameras. When mic enumeration
/// fails the previously cached mic list is kept instead of collapsing the picker to an empty list (#170).
fn probe_media_devices_sync() -> (Vec<String>, Vec<String>) {
    let mics = match crate::audio::enumerate_device_names(true) {
        Some(raw) => filter_mic_names(raw),
        None => {
            crate::voip_log::line("AUDIO", "mic enumeration failed; keeping previous list");
            CACHED_DEVICES
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|(m, _)| m.clone()))
                .unwrap_or_default()
        }
    };
    let cams = enumerate_ffmpeg_cameras();
    (mics, cams)
}
/// Return cached `(mic_devices, camera_devices)` or enumerate once (with `refresh=true` to rescan).
pub fn list_media_devices(refresh: bool) -> (Vec<String>, Vec<String>) {
    if !refresh {
        if let Ok(g) = CACHED_DEVICES.lock() {
            if let Some(ref cached) = *g {
                return cached.clone();
            }
        }
    }
    let pair = probe_media_devices_sync();
    if let Ok(mut g) = CACHED_DEVICES.lock() {
        *g = Some(pair.clone());
    }
    pair
}

/// Return cached `(mics, cams, is_scanning)` immediately without blocking the UI thread.
/// Spawns a background scan on cold cache or when `refresh` is true.
pub fn list_media_devices_nonblocking(refresh: bool) -> (Vec<String>, Vec<String>, bool) {
    let cached = CACHED_DEVICES
        .lock()
        .ok()
        .and_then(|g| g.clone());
    if !refresh {
        if let Some(pair) = cached {
            return (pair.0, pair.1, DEVICES_SCANNING.load(Ordering::Acquire));
        }
    }
    let (mics, cams) = cached.unwrap_or_default();
    if DEVICES_SCANNING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        let spawned = std::thread::Builder::new()
            .name("media-device-scan".into())
            .spawn(|| {
                struct ScanResetGuard;
                impl Drop for ScanResetGuard {
                    fn drop(&mut self) {
                        DEVICES_SCANNING.store(false, Ordering::SeqCst);
                    }
                }
                let _guard = ScanResetGuard;
                let pair = probe_media_devices_sync();
                if let Ok(mut g) = CACHED_DEVICES.lock() {
                    *g = Some(pair);
                }
            });
        if spawned.is_err() {
            DEVICES_SCANNING.store(false, Ordering::SeqCst);
        }
    }
    (mics, cams, DEVICES_SCANNING.load(Ordering::Acquire))
}

fn enumerate_ffmpeg_cameras() -> Vec<String> {
    #[cfg(target_os = "windows")]
    {
        let mut cmd = ffmpeg_command();
        cmd.args([
            "-hide_banner",
            "-list_devices",
            "true",
            "-f",
            "dshow",
            "-i",
            "dummy",
        ]);
        if let Ok(out) = cmd.output() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let mut cams = Vec::new();
            for line in stderr.lines() {
                if line.contains("Alternative name") {
                    continue;
                }
                if line.contains("(video)") && line.contains('"') {
                    let parts: Vec<&str> = line.split('"').collect();
                    if parts.len() >= 2 {
                        let name = parts[1].trim().to_string();
                        if !name.is_empty()
                            && !is_ignored_virtual_or_ir_device(&name)
                            && !cams.contains(&name)
                        {
                            cams.push(name);
                        }
                    }
                }
            }
            if cams.is_empty() {
                for line in stderr.lines() {
                    if line.contains("Alternative name") {
                        continue;
                    }
                    if line.contains("(none)") && line.contains('"') {
                        let parts: Vec<&str> = line.split('"').collect();
                        if parts.len() >= 2 {
                            let name = parts[1].trim().to_string();
                            if !name.is_empty()
                                && !is_ignored_virtual_or_ir_device(&name)
                                && !cams.contains(&name)
                            {
                                cams.push(name);
                            }
                        }
                    }
                }
            }
            return cams;
        }
    }
    #[cfg(target_os = "macos")]
    {
        let mut cmd = ffmpeg_command();
        cmd.args([
            "-hide_banner",
            "-f",
            "avfoundation",
            "-list_devices",
            "true",
            "-i",
            "",
        ]);
        if let Ok(out) = cmd.output() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let mut cams = Vec::new();
            let mut in_video_section = false;
            for line in stderr.lines() {
                if line.contains("AVFoundation video devices:") {
                    in_video_section = true;
                    continue;
                }
                if line.contains("AVFoundation audio devices:") {
                    break;
                }
                if in_video_section {
                    if let Some((_, right)) = line.rsplit_once(']') {
                        let name = right.trim().to_string();
                        if !name.is_empty() && !cams.contains(&name) {
                            cams.push(name);
                        }
                    }
                }
            }
            if !cams.is_empty() {
                return cams;
            }
        }
        return vec!["0".to_string()];
    }
    #[cfg(target_os = "linux")]
    {
        let mut cams = Vec::new();
        for idx in 0..8 {
            let dev = format!("/dev/video{idx}");
            if std::path::Path::new(&dev).exists() {
                cams.push(dev);
            }
        }
        return cams;
    }
    #[allow(unreachable_code)]
    Vec::new()
}

pub struct MediaHandle {
    stop: Arc<AtomicBool>,
    mic_muted: Arc<AtomicBool>,
    cam_enabled: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}
impl MediaHandle {
    pub fn start(rtp_addr: String, local_port: u16) -> Result<Self> {
        Self::start_with_sockets(
            rtp_addr,
            String::new(),
            0,
            0,
            true,
            0,
            None,
            None,
            local_port,
            false,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_with_sockets(
        rtp_addr: String,
        rtcp_addr: String,
        from_uid_u32: u32,
        partner_uid_u32: u32,
        is_caller: bool,
        relay_token: u32,
        udp_rtp_sock: Option<Arc<tokio::net::UdpSocket>>,
        udp_rtcp_sock: Option<Arc<tokio::net::UdpSocket>>,
        local_port: u16,
        is_video: bool,
        gui_tx: Option<crate::gui::GuiTx>,
        egui_ctx: Option<eframe::egui::Context>,
    ) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let mic_muted = Arc::new(AtomicBool::new(false));
        let cam_enabled = Arc::new(AtomicBool::new(is_video));
        let mut threads = Vec::new();
        let slot_idx = if udp_rtp_sock.is_some() {
            local_port
        } else {
            0
        };
        let fallback_sock = if udp_rtp_sock.is_none() {
            let s = UdpSocket::bind(format!("0.0.0.0:{local_port}"))?;
            let _ = s.set_read_timeout(Some(Duration::from_millis(10)));
            Some(Arc::new(s))
        } else {
            None
        };

        let stop_t = stop.clone();
        let mute_t = mic_muted.clone();
        let cam_t = cam_enabled.clone();
        let t = thread::spawn(move || {
            run_media_loop(
                stop_t,
                mute_t,
                cam_t,
                udp_rtp_sock,
                udp_rtcp_sock,
                fallback_sock,
                rtp_addr,
                rtcp_addr,
                from_uid_u32,
                partner_uid_u32,
                is_caller,
                relay_token,
                slot_idx,
                is_video,
                gui_tx,
                egui_ctx,
            );
        });
        threads.push(t);

        Ok(Self {
            stop,
            mic_muted,
            cam_enabled,
            threads,
        })
    }

    pub fn set_mic_muted(&self, muted: bool) {
        self.mic_muted.store(muted, Ordering::Relaxed);
    }

    pub fn set_cam_enabled(&self, enabled: bool) {
        self.cam_enabled.store(enabled, Ordering::Relaxed);
    }
}

impl Drop for MediaHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// Unwrap a Zalo UDP relay packet (`0x00893524..0x008936D1` in `ZaloCall.exe`) into its inner RTP slice.
pub fn unwrap_zalo_relay_rtp(pkt: &[u8]) -> Option<&[u8]> {
    if pkt.len() < 12 {
        return None;
    }
    let inner = match pkt[0] {
        // 1-byte relay media header (`0x04` = incoming audio RTP, `0x07` = P2P RTP, `0x0E` = incoming video RTP)
        0x04 | 0x07 | 0x0E => pkt.get(1..)?,
        // 5-byte relay media header (`0x03` / `0x05` / `0x0D` / `0x0F` + `token: u32 LE`)
        0x03 | 0x05 | 0x0D | 0x0F => pkt.get(5..)?,
        // 9-byte `0x7F` relay media header (`0x7F, 0x00, role, call_id: u32 LE, cmd: u16 LE`)
        0x7F if pkt.len() > 9 => {
            let cmd = u16::from_le_bytes([pkt[7], pkt[8]]);
            if (6..=10).contains(&cmd) {
                pkt.get(9..)?
            } else {
                return None;
            }
        }
        // 25-byte `0x02` relay media header (`cmd == 0x0032` at `0x008937C8`)
        0x02 if pkt.len() > 25 && u16::from_le_bytes([pkt[18], pkt[19]]) == 0x0032 => {
            pkt.get(25..)?
        }
        // Standard raw RTP v2 (`V=2` in top 2 bits)
        b if (b & 0xC0) == 0x80 => pkt,
        _ => return None,
    };
    if inner.len() >= 12 && (inner[0] & 0xC0) == 0x80 {
        Some(inner)
    } else {
        None
    }
}

/// Inbox for datagrams received on the RTCP socket. The ZRTP keepalive task in `call.rs` is the
/// permanent reader of that socket; it forwards everything that is not a ZRTP init reply here so
/// `run_media_loop` never competes with it for datagrams. Single active call assumed.
static RTCP_INBOX: Mutex<VecDeque<Vec<u8>>> = Mutex::new(VecDeque::new());
const RTCP_INBOX_MAX: usize = 512;

/// Queue a raw (still relay-framed) datagram read from the RTCP socket. Bounded; oldest is dropped.
pub fn push_rtcp_inbox(pkt: &[u8]) {
    if let Ok(mut q) = RTCP_INBOX.lock() {
        if q.len() >= RTCP_INBOX_MAX {
            q.pop_front();
        }
        q.push_back(pkt.to_vec());
    }
}

fn drain_rtcp_inbox() -> Vec<Vec<u8>> {
    RTCP_INBOX
        .lock()
        .map(|mut q| q.drain(..).collect())
        .unwrap_or_default()
}

fn clear_rtcp_inbox() {
    if let Ok(mut q) = RTCP_INBOX.lock() {
        q.clear();
    }
}

/// Cross-leg audio conference bridge for multi-member group calls (up to 4 slots).
/// Decoded PCM from slot `s` is pushed into every other slot's queue and mixed into
/// each slot's outbound Opus stream so all group call participants hear one another.
static PEER_AUDIO_BRIDGE: [Mutex<VecDeque<f32>>; 4] = [
    Mutex::new(VecDeque::new()),
    Mutex::new(VecDeque::new()),
    Mutex::new(VecDeque::new()),
    Mutex::new(VecDeque::new()),
];
const PEER_BRIDGE_MAX_SAMPLES: usize = FRAME_SAMPLES * 8;

fn push_peer_bridge_audio(from_slot: u16, pcm: &[f32]) {
    let idx = from_slot as usize;
    if idx >= PEER_AUDIO_BRIDGE.len() {
        return;
    }
    for (other, q_mtx) in PEER_AUDIO_BRIDGE.iter().enumerate() {
        if other == idx {
            continue;
        }
        if let Ok(mut q) = q_mtx.lock() {
            let q_len = q.len();
            if q_len + pcm.len() > PEER_BRIDGE_MAX_SAMPLES {
                let drop_n = ((q_len + pcm.len()) - PEER_BRIDGE_MAX_SAMPLES).min(q_len);
                q.drain(..drop_n);
            }
            q.extend(pcm.iter().copied());
        }
    }
}

fn mix_peer_bridge_audio(for_slot: u16, frame: &mut [f32]) {
    let idx = for_slot as usize;
    if idx >= PEER_AUDIO_BRIDGE.len() {
        return;
    }
    if let Ok(mut q) = PEER_AUDIO_BRIDGE[idx].lock() {
        if q.len() >= frame.len() {
            for s in frame.iter_mut() {
                if let Some(p) = q.pop_front() {
                    *s = (*s + p).clamp(-1.0, 1.0);
                }
            }
        }
    }
}

/// True if a raw relay-framed datagram is RTCP (PT 200..=207) containing a PLI or FIR.

const VIDEO_PT: u8 = 97;

/// Zalo video wire format, observed in two live calls (`voip.log` 2026-10-30, peer -> us), NOT RFC 6184:
/// * Whole access unit as Annex-B (`00 00 00 01 <NAL>...`) in one RTP packet, marker = 1.
/// * Larger access units: `0x1C, flags, <chunk of the Annex-B AU>` with flags `0x80` = first, `0x40` = last,
///   `0x00` = middle (low 5 bits 0); marker only on the last fragment. The AU is split **evenly** into
///   `ceil(len / ~1200)` parts (captured: 2x1083, 3x1062 in one call, 853/853/851 in another; the largest
///   unfragmented payload was 1212 bytes).
/// * Payload type: `PT 98` was seen only on the fragments of the first keyframe (SPS/PPS/SEI/IDR); fragmented
///   P frames used `PT 97`. So "PT 98 = keyframe" is an inference from two samples; receive ignores the PT.
const VIDEO_PT_FRAG: u8 = 98;
const ZALO_FRAG_INDICATOR: u8 = 0x1C;
/// Max RTP payload per packet (2-byte fragment header included). Peer packets reached 1212; 1200 is the
/// threshold that reproduces its split sizes. Whether the relay/peer accepts it from us is unverified.
const RTP_MAX_PAYLOAD: usize = 1200;
const ZALO_FRAG_BUF_MAX: usize = 1 << 20;
const VIDEO_IDR_INTERVAL_FRAMES: u32 = 15;

/// Valid libx264-encoded H.264 Constrained Baseline (320x240, 15 fps) SPS/PPS/IDR/P-slice NAL units
const H264_SPS: &[u8] = &[
    0x67, 0x42, 0xC0, 0x1E, 0xDA, 0x05, 0x07, 0xEC, 0x04, 0x40, 0x00, 0x00, 0x03, 0x00, 0x40, 0x00,
    0x00, 0x07, 0x83, 0xC5, 0x8B, 0xA8,
];
const H264_PPS: &[u8] = &[0x68, 0xCE, 0x0F, 0x2C, 0x80];
const H264_IDR: &[u8] = &[
    0x65, 0x88, 0x84, 0x5C, 0x46, 0x28, 0x00, 0x08, 0x6C, 0xC7, 0x00, 0x02, 0x51, 0xC0, 0x19, 0x39,
    0x39, 0x39, 0x39, 0x39, 0x39, 0x39, 0x39, 0x39, 0x39, 0x39, 0x39, 0x39, 0x39, 0x39, 0x39, 0x39,
    0x39, 0x3A, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE,
    0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA,
    0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB,
    0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE,
    0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA,
    0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB,
    0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE,
    0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA,
    0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB,
    0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE,
    0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA,
    0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB,
    0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE,
    0xBA, 0xEB, 0xAE, 0xBC,
];
const H264_IDR_ALT: &[u8] = &[
    0x65, 0x88, 0x82, 0x1F, 0x11, 0x8A, 0x00, 0x02, 0x22, 0xF1, 0xC0, 0x00, 0xB4, 0x70, 0x01, 0x93,
    0x93, 0x93, 0x93, 0x93, 0x93, 0x93, 0x93, 0x93, 0x93, 0x93, 0x93, 0x93, 0x93, 0x93, 0x93, 0x93,
    0x93, 0x93, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA,
    0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB,
    0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE,
    0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA,
    0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB,
    0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE,
    0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA,
    0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB,
    0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE,
    0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA,
    0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB,
    0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE,
    0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA, 0xEB, 0xAE, 0xBA,
    0xEB, 0xAE, 0xBA, 0xEB, 0xC0,
];
const H264_PSLICES: [&[u8]; 14] = [
    &[0x41, 0x9A, 0x21, 0x70, 0x09, 0x6C],
    &[0x41, 0x9A, 0x41, 0x70, 0x09, 0x6C],
    &[0x41, 0x9A, 0x61, 0x70, 0x09, 0x6C],
    &[0x41, 0x9A, 0x81, 0x70, 0x09, 0x6C],
    &[0x41, 0x9A, 0xA1, 0x70, 0x09, 0x6C],
    &[0x41, 0x9A, 0xC1, 0x70, 0x09, 0x6C],
    &[0x41, 0x9A, 0xE1, 0x70, 0x09, 0x6C],
    &[0x41, 0x9B, 0x01, 0x70, 0x09, 0x6C],
    &[0x41, 0x9B, 0x21, 0x70, 0x09, 0x6C],
    &[0x41, 0x9B, 0x41, 0x70, 0x09, 0x6C],
    &[0x41, 0x9B, 0x61, 0x70, 0x09, 0x6C],
    &[0x41, 0x9B, 0x81, 0x70, 0x09, 0x6C],
    &[0x41, 0x9B, 0xA1, 0x70, 0x09, 0x6C],
    &[0x41, 0x9B, 0xC1, 0x70, 0x09, 0x6C],
];

/// Build a 12-byte-header RTP v2 packet.
fn build_rtp_packet(pt: u8, marker: bool, seq: u16, ts: u32, ssrc: u32, payload: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(12 + payload.len());
    p.push(0x80);
    p.push(if marker { 0x80 | pt } else { pt });
    p.extend_from_slice(&seq.to_be_bytes());
    p.extend_from_slice(&ts.to_be_bytes());
    p.extend_from_slice(&ssrc.to_be_bytes());
    p.extend_from_slice(payload);
    p
}

/// Build an RTP v2 audio packet with RFC 5285 one-byte header extensions (`0xBEDE`, 3 words = 12 bytes)
/// matching `ZaloCall.exe` group audio packets (`0x20` audio level + `0xD6` 64-bit NTP timestamp).
fn build_group_audio_rtp_packet(
    pt: u8,
    seq: u16,
    ts: u32,
    ssrc: u32,
    ntp: (u32, u32),
    payload: &[u8],
) -> Vec<u8> {
    let mut p = Vec::with_capacity(28 + payload.len());
    p.push(0x90); // V=2, P=0, X=1, CC=0
    p.push(pt);
    p.extend_from_slice(&seq.to_be_bytes());
    p.extend_from_slice(&ts.to_be_bytes());
    p.extend_from_slice(&ssrc.to_be_bytes());
    p.extend_from_slice(&[0xBE, 0xDE, 0x00, 0x03]);
    p.extend_from_slice(&[0x20, 0x4A]); // ID=2 (audio level), len=1
    p.push(0xD6); // ID=13 (Zalo NTP timestamp), len=7 (24-bitntp_sec + 32-bitntp_frac)
    let (ntp_sec, ntp_frac) = ntp;
    let sec_be = ntp_sec.to_be_bytes();
    p.extend_from_slice(&[sec_be[1], sec_be[2], sec_be[3]]);
    p.extend_from_slice(&ntp_frac.to_be_bytes());
    p.extend_from_slice(&[0x00, 0x00]); // 2 padding bytes -> 12 bytes (3 words)
    p.extend_from_slice(payload);
    p
}

/// Build an RTP v2 video packet with RFC 5285 one-byte header extensions (`0xBEDE`, 5 words = 20 bytes)
/// required by Zalo's Group Call SFU (`RtpHeaderExtensionMap` at `0x00A77943..0x00A77ED1` in `ZaloCall.exe`):
/// - Extension ID 3 (`abs-send-time`, len=3): `0x32, t2, t1, t0`
/// - Extension ID 5 (`transport-wide-cc-02`, len=2): `0x51, twcc_hi, twcc_lo`
/// - Extension ID 12 (`Zalo simulcast layer info`, len=3): `0xC2, layer_byte, pic_hi, pic_lo`
/// - Extension ID 13 (`Zalo 56-bit NTP timestamp`, len=7): `0xD6, sec24_be[0..3], frac32_be[0..4], 0x00`
fn build_group_video_rtp_packet(
    pt: u8,
    marker: bool,
    seq: u16,
    ts: u32,
    ssrc: u32,
    pic_id: u16,
    layer_byte: u8,
    ntp: (u32, u32),
    payload: &[u8],
) -> Vec<u8> {
    let mut p = Vec::with_capacity(36 + payload.len());
    p.push(0x90); // V=2, P=0, X=1 (header extension present), CC=0
    p.push(if marker { 0x80 | pt } else { pt });
    p.extend_from_slice(&seq.to_be_bytes());
    p.extend_from_slice(&ts.to_be_bytes());
    p.extend_from_slice(&ssrc.to_be_bytes());
    // RFC 5285 1-byte header extension profile 0xBEDE, length = 5 (20 bytes)
    p.extend_from_slice(&[0xBE, 0xDE, 0x00, 0x05]);
    let abs_send_24 = ((ts / 3) & 0x00FF_FFFF).to_be_bytes();
    p.extend_from_slice(&[0x32, abs_send_24[1], abs_send_24[2], abs_send_24[3]]);
    let twcc = seq.wrapping_add(1).to_be_bytes();
    p.extend_from_slice(&[0x51, twcc[0], twcc[1]]);
    let pic = pic_id.to_be_bytes();
    p.extend_from_slice(&[0xC2, layer_byte, pic[0], pic[1]]);
    p.push(0xD6);
    let (ntp_sec, ntp_frac) = ntp;
    let sec_be = ntp_sec.to_be_bytes();
    p.extend_from_slice(&[sec_be[1], sec_be[2], sec_be[3]]);
    p.extend_from_slice(&ntp_frac.to_be_bytes());
    p.push(0x00); // 1 padding byte -> 20 bytes (5 words)
    p.extend_from_slice(payload);
    p
}

/// Concatenate NAL units (no start code) into one Annex-B access unit.
fn annexb_au(nals: &[&[u8]]) -> Vec<u8> {
    let mut v = Vec::new();
    for n in nals {
        v.extend_from_slice(&[0, 0, 0, 1]);
        v.extend_from_slice(n);
    }
    v
}

fn is_annexb(p: &[u8]) -> bool {
    p.starts_with(&[0, 0, 0, 1]) || p.starts_with(&[0, 0, 1])
}

fn is_zalo_frag(p: &[u8]) -> bool {
    p.len() >= 2 && (p[0] & 0x1F) == 28 && (p[1] & 0x1F) == 0
}

/// True if the Annex-B access unit contains a NAL unit whose type is in `types`.
fn au_has_nal_type(au: &[u8], types: &[u8]) -> bool {
    let mut i = 0usize;
    while i + 3 < au.len() {
        if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            if types.contains(&(au[i + 3] & 0x1F)) {
                return true;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

/// True if the Annex-B access unit contains an IDR slice (NAL type 5).
fn au_has_idr(au: &[u8]) -> bool {
    au_has_nal_type(au, &[5])
}


/// Split one Annex-B access unit into Zalo video payloads: `(pt, payload)` per RTP packet.
/// Fits in one packet -> `(pt, au)`. Otherwise it is split evenly into `ceil(len / (max_payload - 2))` fragments;
/// keyframes (`au_has_idr`) always use `PT 98` (`0x62`) and delta frames use `PT 97` (`0x61`), matching
/// `RTPSender::SendOutgoingData` (`0x727948`) and `RTPReceiverVideo::ParseRtpPacket` (`0x7185c0`) in `libzrtc.so`.
fn packetize_zalo_au(au: &[u8], max_payload: usize) -> Vec<(u8, Vec<u8>)> {
    if au.is_empty() {
        return Vec::new();
    }
    let pt = if au_has_idr(au) {
        VIDEO_PT_FRAG
    } else {
        VIDEO_PT
    };
    if au.len() <= max_payload || max_payload < 3 {
        return vec![(pt, au.to_vec())];
    }
    let parts = au.len().div_ceil(max_payload - 2);
    let chunk = au.len().div_ceil(parts);
    let n = au.len().div_ceil(chunk); // actual number of fragments produced by `chunks(chunk)`
    au.chunks(chunk)
        .enumerate()
        .map(|(i, c)| {
            let mut flags = 0u8;
            if i == 0 {
                flags |= 0x80;
            }
            if i + 1 == n {
                flags |= 0x40;
            }
            let mut v = Vec::with_capacity(2 + c.len());
            v.push(ZALO_FRAG_INDICATOR);
            v.push(flags);
            v.extend_from_slice(c);
            (pt, v)
        })
        .collect()
}

/// Reassembly state of one incoming video stream (Zalo `0x1c` fragments / RFC 6184 FU-A).
#[derive(Default)]
struct VideoAssembler {
    buf: Vec<u8>,
    /// RTP sequence number of the last fragment appended to `buf`.
    last_seq: Option<u16>,
    /// Access units dropped because a fragment was missing.
    dropped_aus: u32,
}

/// Feed one video RTP payload to the decoder channel. Dispatch is by content (unambiguous: RFC 6184
/// never starts with byte `0x00` and never uses FU type 0): Annex-B access unit, Zalo fragment, else RFC 6184.
///
/// `seq` is the RTP sequence number when known. A gap between two fragments of the same access unit now
/// drops that access unit (feeding a frame with a hole made ffmpeg emit garbage or nothing until the next
/// keyframe). Returns `true` when an access unit was lost, so the caller can ask the peer for a keyframe.
fn depacketize_h264(
    payload: &[u8],
    seq: Option<u16>,
    asm: &mut VideoAssembler,
    h264_tx: &std::sync::mpsc::SyncSender<Vec<u8>>,
) -> bool {
    if payload.is_empty() {
        return false;
    }
    if is_annexb(payload) {
        // A pending fragmented access unit never got its last fragment.
        let lost = !asm.buf.is_empty();
        asm.buf.clear();
        asm.last_seq = None;
        let _ = h264_tx.try_send(payload.to_vec());
        if lost {
            asm.dropped_aus = asm.dropped_aus.saturating_add(1);
        }
        return lost;
    }
    if is_zalo_frag(payload) {
        let flags = payload[1];
        let body = &payload[2..];
        if flags & 0x80 != 0 {
            let lost = !asm.buf.is_empty();
            asm.buf.clear();
            asm.buf.extend_from_slice(body);
            asm.last_seq = seq;
            if lost {
                asm.dropped_aus = asm.dropped_aus.saturating_add(1);
            }
        } else if asm.buf.is_empty() {
            return true; // first fragment lost: drop the rest of this access unit
        } else {
            let contiguous = match (asm.last_seq, seq) {
                (Some(prev), Some(cur)) => cur == prev.wrapping_add(1),
                _ => true,
            };
            if !contiguous {
                asm.buf.clear();
                asm.last_seq = None;
                asm.dropped_aus = asm.dropped_aus.saturating_add(1);
                return true;
            }
            asm.buf.extend_from_slice(body);
            asm.last_seq = seq;
        }
        if asm.buf.len() > ZALO_FRAG_BUF_MAX {
            asm.buf.clear();
            asm.last_seq = None;
            asm.dropped_aus = asm.dropped_aus.saturating_add(1);
            return true;
        }
        if flags & 0x40 != 0 {
            let done = std::mem::take(&mut asm.buf);
            asm.last_seq = None;
            if !done.is_empty() {
                let _ = h264_tx.try_send(done);
            }
        }
        return false;
    }
    depacketize_rfc6184_h264(payload, &mut asm.buf, h264_tx);
    false
}

/// Video codec of an incoming stream, chosen by RTP payload type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VideoCodec {
    H264,
    H265,
}

impl VideoCodec {
    fn as_u8(self) -> u8 {
        match self {
            VideoCodec::H264 => 0,
            VideoCodec::H265 => 1,
        }
    }

    fn from_u8(v: u8) -> Self {
        if v == 1 {
            VideoCodec::H265
        } else {
            VideoCodec::H264
        }
    }

    /// `ffmpeg -f` demuxer name.
    fn ffmpeg_format(self) -> &'static str {
        match self {
            VideoCodec::H264 => "h264",
            VideoCodec::H265 => "hevc",
        }
    }

    /// Access unit delimiter written after every access unit fed to ffmpeg.
    fn aud(self) -> &'static [u8] {
        match self {
            VideoCodec::H264 => H264_AUD,
            VideoCodec::H265 => H265_AUD,
        }
    }
}

/// Payload types that carry peer video. From `libzrtc.so` (`RTPSender::SendOutgoingData` /
/// `RTPReceiverVideo::ParseRtpPacket`, see `re-notes/08_video_call.md`): H.264 key/delta = 98/97,
/// H.265 key/delta = 121/122, H.264 SVC key/delta = 126/125. `96` is kept from the original code.
/// PT 125/126 were not routed to the decoder before, so an SVC stream (OpenH264SVC is one of the
/// engine's encoders) was silently ignored (#170 part 2).
fn is_video_pt(pt: u8) -> bool {
    matches!(pt, 96 | 97 | VIDEO_PT_FRAG | 121 | 122 | 125 | 126)
}

/// Codec carried by a video payload type (H.265 for 121/122, H.264 otherwise).
fn video_codec_for_pt(pt: u8) -> VideoCodec {
    if matches!(pt, 121 | 122) {
        VideoCodec::H265
    } else {
        VideoCodec::H264
    }
}

/// HEVC access unit delimiter (`nal_unit_type = 35`, `pic_type = 2`).
const H265_AUD: &[u8] = &[0, 0, 0, 1, 0x46, 0x01, 0x50];

/// Classification of one NAL unit for decoder feeding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NalKind {
    Vps,
    Sps,
    Pps,
    /// IDR (H.264) / IRAP (H.265): decoding can start here.
    Key,
    Aud,
    Sei,
    Other,
}

fn classify_nal(codec: VideoCodec, nal: &[u8]) -> NalKind {
    let Some(&h) = nal.first() else {
        return NalKind::Other;
    };
    match codec {
        VideoCodec::H264 => match h & 0x1F {
            5 => NalKind::Key,
            6 => NalKind::Sei,
            7 => NalKind::Sps,
            8 => NalKind::Pps,
            9 => NalKind::Aud,
            _ => NalKind::Other,
        },
        VideoCodec::H265 => match (h >> 1) & 0x3F {
            16..=21 => NalKind::Key,
            32 => NalKind::Vps,
            33 => NalKind::Sps,
            34 => NalKind::Pps,
            35 => NalKind::Aud,
            39 | 40 => NalKind::Sei,
            _ => NalKind::Other,
        },
    }
}

/// Split an Annex-B buffer (3- or 4-byte start codes) into NAL units without start codes.
fn split_annexb_nals(au: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut i = 0usize;
    let mut cur_start: Option<usize> = None;
    while i + 3 <= au.len() {
        if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            if let Some(s) = cur_start {
                // A 4-byte start code (or trailing_zero_8bits) leaves zero bytes after the NAL.
                let mut e = i;
                while e > s && au[e - 1] == 0 {
                    e -= 1;
                }
                if e > s {
                    nals.push(&au[s..e]);
                }
            }
            cur_start = Some(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    if let Some(s) = cur_start {
        if au.len() > s {
            nals.push(&au[s..]);
        }
    }
    nals
}

/// Last parameter sets seen on an incoming stream. Hardware encoders (phones) may send SPS/PPS once, or
/// in a separate access unit from the IDR; when that one was missed, or after an ffmpeg restart, every
/// later IDR was fed alone and ffmpeg answered "non-existing PPS" forever (#170 part 2).
#[derive(Default)]
struct ParamSets {
    vps: Vec<Vec<u8>>,
    sps: Vec<Vec<u8>>,
    pps: Vec<Vec<u8>>,
}

impl ParamSets {
    const MAX_EACH: usize = 4;

    fn remember(&mut self, kind: NalKind, nal: &[u8]) {
        let list = match kind {
            NalKind::Vps => &mut self.vps,
            NalKind::Sps => &mut self.sps,
            NalKind::Pps => &mut self.pps,
            _ => return,
        };
        list.retain(|x| x.as_slice() != nal);
        list.push(nal.to_vec());
        if list.len() > Self::MAX_EACH {
            list.remove(0);
        }
    }

    fn complete(&self, codec: VideoCodec) -> bool {
        !self.sps.is_empty()
            && !self.pps.is_empty()
            && (codec == VideoCodec::H264 || !self.vps.is_empty())
    }

    fn clear(&mut self) {
        self.vps.clear();
        self.sps.clear();
        self.pps.clear();
    }
}

/// One access unit ready for ffmpeg.
struct PreparedAu {
    /// Annex-B with 4-byte start codes, AUD (and H.264 SEI) removed, cached parameter sets prepended
    /// to a keyframe that does not carry its own.
    data: Vec<u8>,
    is_key: bool,
}

fn prepare_video_au(codec: VideoCodec, au: &[u8], cache: &mut ParamSets) -> PreparedAu {
    let nals = split_annexb_nals(au);
    if nals.is_empty() {
        return PreparedAu {
            data: au.to_vec(),
            is_key: false,
        };
    }
    let mut body = Vec::with_capacity(au.len() + 16);
    let (mut has_vps, mut has_sps, mut has_pps, mut is_key) = (false, false, false, false);
    for nal in &nals {
        let kind = classify_nal(codec, nal);
        match kind {
            NalKind::Aud => continue,
            NalKind::Sei if codec == VideoCodec::H264 => continue,
            NalKind::Vps => has_vps = true,
            NalKind::Sps => has_sps = true,
            NalKind::Pps => has_pps = true,
            NalKind::Key => is_key = true,
            _ => {}
        }
        cache.remember(kind, nal);
        body.extend_from_slice(&[0, 0, 0, 1]);
        body.extend_from_slice(nal);
    }
    let carries_params = has_sps && has_pps && (codec == VideoCodec::H264 || has_vps);
    if is_key && !carries_params && cache.complete(codec) {
        let mut data = Vec::with_capacity(body.len() + 256);
        for ps in cache.vps.iter().chain(&cache.sps).chain(&cache.pps) {
            data.extend_from_slice(&[0, 0, 0, 1]);
            data.extend_from_slice(ps);
        }
        data.extend_from_slice(&body);
        return PreparedAu { data, is_key };
    }
    PreparedAu { data: body, is_key }
}

/// RFC 6184 packetization of one NAL unit (header byte included, no start code).
/// No longer used on the wire (the peer sends/expects the Zalo format above); kept to test the RFC 6184 receive path.
/// Returns one single-NAL payload when it fits in `max_payload`, otherwise FU-A fragments.

/// Middle 32 bits of the NTP timestamp of the first Sender Report in a (compound) RTCP packet (the `LSR`
/// value a receiver echoes back in its report block), or `None` if there is no SR.
fn sr_middle_ntp(rtcp: &[u8]) -> Option<u32> {
    let mut i = 0usize;
    while i + 4 <= rtcp.len() {
        if (rtcp[i] & 0xC0) != 0x80 {
            return None;
        }
        let words = u16::from_be_bytes([rtcp[i + 2], rtcp[i + 3]]) as usize;
        if rtcp[i + 1] == 200 {
            let b = rtcp.get(i + 10..i + 14)?;
            return Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
        }
        i += (words + 1) * 4;
    }
    None
}

/// Reception statistics of one incoming RTP stream (RFC 3550 A.1, jitter not computed).
#[derive(Default)]
struct RxStats {
    started: bool,
    base_seq: u16,
    max_seq: u16,
    cycles: u32,
    received: u32,
    expected_prior: u32,
    received_prior: u32,
}

impl RxStats {
    /// Count one received packet; returns true if it skipped ahead (at least one packet missing before it).
    fn update(&mut self, seq: u16) -> bool {
        let mut gap = false;
        if !self.started {
            self.started = true;
            self.base_seq = seq;
            self.max_seq = seq;
        } else {
            let d = seq.wrapping_sub(self.max_seq);
            if d != 0 && d < 0x8000 {
                gap = d > 1;
                if seq < self.max_seq {
                    self.cycles = self.cycles.wrapping_add(1 << 16);
                }
                self.max_seq = seq;
            }
        }
        self.received = self.received.wrapping_add(1);
        gap
    }

    /// 24-byte RTCP report block about `ssrc` (None until the first packet arrived). Advances the interval.
    fn block(&mut self, ssrc: u32, lsr: u32, dlsr: u32) -> Option<[u8; 24]> {
        if !self.started {
            return None;
        }
        let ext_max = self.cycles | self.max_seq as u32;
        let expected = ext_max.wrapping_sub(self.base_seq as u32).wrapping_add(1);
        let lost_total = expected.saturating_sub(self.received).min(0x7F_FFFF);
        let exp_int = expected.wrapping_sub(self.expected_prior);
        let rcv_int = self.received.wrapping_sub(self.received_prior);
        self.expected_prior = expected;
        self.received_prior = self.received;
        let lost_int = exp_int.saturating_sub(rcv_int);
        let fraction = if exp_int == 0 {
            0
        } else {
            ((lost_int as u64 * 256) / exp_int as u64).min(255) as u8
        };
        let mut b = [0u8; 24];
        b[0..4].copy_from_slice(&ssrc.to_be_bytes());
        b[4] = fraction;
        b[5..8].copy_from_slice(&lost_total.to_be_bytes()[1..]);
        b[8..12].copy_from_slice(&ext_max.to_be_bytes());
        // b[12..16] interarrival jitter: not computed (0)
        b[16..20].copy_from_slice(&lsr.to_be_bytes());
        b[20..24].copy_from_slice(&dlsr.to_be_bytes());
        Some(b)
    }
}

/// NTP timestamp (seconds since 1900, 2^-32 s fraction) for "now".
fn ntp_now() -> (u32, u32) {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = d.as_secs().wrapping_add(2_208_988_800) as u32;
    let frac = ((d.subsec_nanos() as u64) << 32) / 1_000_000_000;
    (secs, frac as u32)
}

/// RTCP Sender Report (PT 200) with an optional report block. Layout as captured from the peer
/// (`len=52` = 28 + one 24-byte block).
fn build_sender_report(
    ssrc: u32,
    ntp: (u32, u32),
    rtp_ts: u32,
    packets: u32,
    octets: u32,
    block: Option<[u8; 24]>,
) -> Vec<u8> {
    let rc = block.is_some() as u8;
    let words = 6 + 6 * rc as u16; // length field = total 32-bit words - 1
    let mut p = Vec::with_capacity(28 + 24);
    p.push(0x80 | rc);
    p.push(200);
    p.extend_from_slice(&words.to_be_bytes());
    p.extend_from_slice(&ssrc.to_be_bytes());
    p.extend_from_slice(&ntp.0.to_be_bytes());
    p.extend_from_slice(&ntp.1.to_be_bytes());
    p.extend_from_slice(&rtp_ts.to_be_bytes());
    p.extend_from_slice(&packets.to_be_bytes());
    p.extend_from_slice(&octets.to_be_bytes());
    if let Some(b) = block {
        p.extend_from_slice(&b);
    }
    p
}

/// Empty SDES chunk (12 bytes, as sent by the peer): one source, no items.
fn build_sdes_empty(ssrc: u32) -> Vec<u8> {
    let mut p = vec![0x81, 202, 0, 2];
    p.extend_from_slice(&ssrc.to_be_bytes());
    p.extend_from_slice(&[0, 0, 0, 0]);
    p
}

/// RTCP Picture Loss Indication (PSFB, fmt 1, 12 bytes): ask `media_ssrc` for a keyframe.
fn build_pli(sender_ssrc: u32, media_ssrc: u32) -> Vec<u8> {
    let mut p = vec![0x81, 206, 0, 2];
    p.extend_from_slice(&sender_ssrc.to_be_bytes());
    p.extend_from_slice(&media_ssrc.to_be_bytes());
    p
}
/// RTCP REMB (Payload-Specific Feedback fmt=15, PT=206, 24 bytes): advertise receiver max bitrate (`bitrate_bps`)
/// for `media_ssrc` (`RTCPSender::BuildREMB @ 0x706fb4` in `libzrtc.so`).
fn build_remb(sender_ssrc: u32, media_ssrc: u32, bitrate_bps: u32) -> Vec<u8> {
    let mut exp: u8 = 0;
    let mut mantissa: u32 = bitrate_bps;
    while mantissa > 0x3FFFF && exp < 63 {
        mantissa >>= 1;
        exp += 1;
    }
    let mut p = Vec::with_capacity(24);
    p.extend_from_slice(&[0x8F, 206, 0, 5]);
    p.extend_from_slice(&sender_ssrc.to_be_bytes());
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(b"REMB");
    p.push(1); // num_ssrc = 1
    p.push((exp << 2) | ((mantissa >> 16) as u8 & 0x03));
    p.extend_from_slice(&(mantissa as u16).to_be_bytes());
    p.extend_from_slice(&media_ssrc.to_be_bytes());
    p
}

/// Build `ZRTPPacket::initZRTPPacketIncallNegotiateInfo` (`0x4ad5a0` / `0x48c9e0` in `libzrtc.so`):
/// `cmd = 0x0020`, `sub_cmd = 0x14`, payload = `[seq: u32 BE, count=2: u8, H264DecCapacityInfo(720p,30fps), NegoNetworkInfo(1)]`.
fn build_zrtp_incall_negotiate_packet(call_id: u32, relay_token: u32, nego_seq: u32) -> Vec<u8> {
    let mut body = Vec::with_capacity(11);
    body.extend_from_slice(&nego_seq.to_be_bytes());
    body.push(2);
    body.extend_from_slice(&[0x0B, 0x02, 0xD0, 0x1E]);
    body.extend_from_slice(&[0x29, 0x01]);

    let mut pkt = Vec::with_capacity(25 + body.len());
    pkt.push(0x01); // magic
    pkt.push(0x01); // version
    pkt.extend_from_slice(&nego_seq.to_le_bytes()); // seq
    pkt.extend_from_slice(&0u32.to_le_bytes()); // sub_seq
    pkt.extend_from_slice(&call_id.to_le_bytes()); // [0x10] callId
    pkt.extend_from_slice(&relay_token.to_le_bytes()); // [0x14] token
    pkt.extend_from_slice(&0x0020u16.to_le_bytes()); // [0x18] cmd = 0x0020
    pkt.push(0x14); // [0x1A] sub_cmd = 0x14 (IncallNegotiateInfo)
    pkt.extend_from_slice(&(body.len() as u32).to_le_bytes());
    pkt.extend_from_slice(&body);
    pkt
}

/// Choose the active capture camera device, falling back to the first non-failed enumerated camera
/// when `selected` is empty or refers to a disconnected device.
pub fn resolve_capture_camera_device(
    selected: &str,
    cams: &[String],
    failed: &[String],
) -> Option<String> {
    let sel = selected.trim();
    if !sel.is_empty()
        && !failed.iter().any(|f| f == sel)
        && (cams.is_empty() || cams.iter().any(|c| c == sel))
    {
        return Some(sel.to_string());
    }
    cams.iter().find(|c| !failed.iter().any(|f| f == *c)).cloned()
}

fn spawn_ffmpeg_stderr_logger(tag: &'static str, stderr: Option<std::process::ChildStderr>) {
    let Some(mut err) = stderr else {
        return;
    };
    thread::spawn(move || {
        use std::io::Read;
        let mut buf = [0u8; 512];
        let mut chunks = 0u32;
        while let Ok(n) = err.read(&mut buf) {
            if n == 0 {
                break;
            }
            chunks += 1;
            if chunks <= 20 {
                let text = String::from_utf8_lossy(&buf[..n]).trim().to_string();
                if !text.is_empty() {
                    crate::voip_log::line(tag, format!("ffmpeg: {text}"));
                }
            }
        }
    });
}

/// Spawn a background webcam capture thread via `ffmpeg -f dshow` (on Windows) that encodes live 320x240 15fps
/// Constrained Baseline H.264 access units for RTP transmission AND decodes a local PIP preview for the call window.
fn spawn_camera_capture_thread(
    stop: Arc<AtomicBool>,
    cam_enabled: Arc<AtomicBool>,
    want_keyframe: Arc<AtomicBool>,
    cam_au_tx: std::sync::mpsc::SyncSender<Vec<u8>>,
    gui_tx: Option<crate::gui::GuiTx>,
    egui_ctx: Option<eframe::egui::Context>,
) {
    thread::spawn(move || {
        use std::io::Read;
        use std::process::Stdio;

        let mut current_dev = String::new();
        let mut child_opt: Option<std::process::Child> = None;
        let mut failed_devs: Vec<String> = Vec::new();
        let mut read_buf = [0u8; 8192];
        let mut stream_acc: Vec<u8> = Vec::with_capacity(65536);
        let mut warned_missing = false;
        let mut refreshed_empty_cams = false;

        // Optional local preview decoder (`ffmpeg` H.264 -> 240x180 RGBA)
        let (prev_tx, prev_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(15);
        if let (Some(gtx), Some(ctx)) = (gui_tx.clone(), egui_ctx.clone()) {
            let stop_p = stop.clone();
            thread::spawn(move || {
                run_local_preview_decoder(stop_p, prev_rx, gtx, ctx);
            });
        }

        while !stop.load(Ordering::Relaxed) {
            if !cam_enabled.load(Ordering::Relaxed) {
                if let Some(mut c) = child_opt.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                thread::sleep(Duration::from_millis(80));
                continue;
            }

            // Only probe for ffmpeg when a capture process has to be (re)started: this used to run on
            // every 8 KiB read of the camera stream (PATH/WinGet directory scans hundreds of times/s).
            if child_opt.is_none() && !is_ffmpeg_available() {
                if !warned_missing {
                    warned_missing = true;
                    crate::voip_log::line(
                        "VCAM",
                        "ffmpeg not found in PATH or standard install dirs; camera capture unavailable",
                    );
                    if let Some(ref gtx) = gui_tx {
                        let _ = gtx.send(crate::gui::GuiEvent::StatusUpdate(
                            "⚠️ Không tìm thấy ffmpeg trong PATH để bật Camera (cài bằng: winget install Gyan.FFmpeg)".into(),
                        ));
                    }
                    if let Some(ref ctx) = egui_ctx {
                        ctx.request_repaint();
                    }
                }
                thread::sleep(Duration::from_millis(500));
                continue;
            }

            let desired = {
                let sel = selected_camera_device();
                let (_, mut cams) = list_media_devices(false);
                if cams.is_empty() && !refreshed_empty_cams {
                    refreshed_empty_cams = true;
                    cams = list_media_devices(true).1;
                }
                resolve_capture_camera_device(&sel, &cams, &failed_devs).unwrap_or_default()
            };
            if desired.is_empty() {
                if !warned_missing {
                    warned_missing = true;
                    crate::voip_log::line("VCAM", "no available camera device found");
                    if let Some(ref gtx) = gui_tx {
                        let _ = gtx.send(crate::gui::GuiEvent::StatusUpdate(
                            "⚠️ Không tìm thấy thiết bị Camera khả dụng trên máy".into(),
                        ));
                    }
                    if let Some(ref ctx) = egui_ctx {
                        ctx.request_repaint();
                    }
                }
                thread::sleep(Duration::from_millis(250));
                continue;
            }

            if child_opt.is_none() || current_dev != desired {
                if let Some(mut c) = child_opt.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                current_dev = desired.clone();
                stream_acc.clear();

                let mut cmd = ffmpeg_command();
                cmd.args(["-hide_banner", "-loglevel", "error"]);
                #[cfg(target_os = "windows")]
                cmd.args([
                    "-f",
                    "dshow",
                    "-rtbufsize",
                    "32M",
                    "-i",
                    &format!("video={current_dev}"),
                ]);
                #[cfg(target_os = "macos")]
                cmd.args([
                    "-f",
                    "avfoundation",
                    "-framerate",
                    "30",
                    "-i",
                    &format!("{current_dev}:none"),
                ]);
                #[cfg(target_os = "linux")]
                cmd.args(["-f", "v4l2", "-i", &current_dev]);
                cmd.args([
                    "-vf",
                    "fps=15,scale=320:240:force_original_aspect_ratio=decrease,pad=320:240:(ow-iw)/2:(oh-ih)/2,format=yuv420p",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-tune",
                    "zerolatency",
                    "-profile:v",
                    "baseline",
                    "-level",
                    "3.0",
                    "-b:v",
                    "260k",
                    "-maxrate",
                    "320k",
                    "-bufsize",
                    "640k",
                    "-x264-params",
                    "keyint=10:min-keyint=1:bframes=0:ref=1:cabac=0:sliced-threads=0:scenecut=0:aud=1:repeat-headers=1",
                    "-f",
                    "h264",
                    "pipe:1",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());

                match cmd.spawn() {
                    Ok(mut c) => {
                        warned_missing = false;
                        spawn_ffmpeg_stderr_logger("VCAM", c.stderr.take());
                        crate::voip_log::line(
                            "VCAM",
                            format!("started webcam capture: {current_dev}"),
                        );
                        let _ = want_keyframe.swap(false, Ordering::Relaxed);
                        child_opt = Some(c);
                    }
                    Err(e) => {
                        crate::voip_log::line(
                            "VCAM",
                            format!("webcam spawn failed ({current_dev}): {e}"),
                        );
                        if !current_dev.is_empty() && !failed_devs.contains(&current_dev) {
                            failed_devs.push(current_dev.clone());
                        }
                        thread::sleep(Duration::from_millis(500));
                        continue;
                    }
                }
            }

            let Some(child) = &mut child_opt else {
                continue;
            };
            let Some(stdout) = &mut child.stdout else {
                child_opt = None;
                continue;
            };
            match stdout.read(&mut read_buf) {
                Ok(0) | Err(_) => {
                    let _ = child.kill();
                    let status = child.wait().ok();
                    child_opt = None;
                    if stream_acc.is_empty()
                        && !current_dev.is_empty()
                        && !failed_devs.contains(&current_dev)
                    {
                        crate::voip_log::line(
                            "VCAM",
                            format!(
                                "webcam device produced 0 bytes (exit={status:?}), marking failed: {current_dev}"
                            ),
                        );
                        failed_devs.push(current_dev.clone());
                    } else if !stop.load(Ordering::Relaxed) && cam_enabled.load(Ordering::Relaxed) {
                        crate::voip_log::line(
                            "VCAM",
                            format!("webcam ffmpeg stream closed unexpectedly (dev={current_dev}, exit={status:?})"),
                        );
                    }
                    thread::sleep(Duration::from_millis(250));
                }
                Ok(n) => {
                    stream_acc.extend_from_slice(&read_buf[..n]);
                    while let Some(pos) = find_aud_delimiter(&stream_acc, 6) {
                        let chunk = stream_acc[..pos].to_vec();
                        stream_acc.drain(..pos);
                        let clean = strip_leading_aud(&chunk);
                        if !clean.is_empty() {
                            if let Ok(mut sh) = SHARED_CAM_H264.lock() {
                                sh.0 = sh.0.wrapping_add(1);
                                if au_has_idr(&clean) {
                                    sh.2 = clean.clone();
                                }
                                sh.1 = clean.clone();
                            }
                            let _ = prev_tx.try_send(clean.clone());
                            let _ = cam_au_tx.try_send(clean);
                        }
                    }
                    if stream_acc.len() > 262_144 {
                        stream_acc.clear();
                    }
                }
            }
        }
        if let Some(mut c) = child_opt.take() {
            let _ = c.kill();
        }
    });
}

fn find_aud_delimiter(buf: &[u8], start_from: usize) -> Option<usize> {
    if buf.len() < start_from + 6 {
        return None;
    }
    for i in start_from..=buf.len() - 6 {
        if buf[i] == 0
            && buf[i + 1] == 0
            && buf[i + 2] == 0
            && buf[i + 3] == 1
            && (buf[i + 4] & 0x1F) == 9
        {
            return Some(i);
        }
    }
    None
}

fn strip_leading_aud(au: &[u8]) -> Vec<u8> {
    if au.len() >= 6 && au[0..4] == [0, 0, 0, 1] && (au[4] & 0x1F) == 9 {
        normalize_annexb_au_4byte(&au[6..])
    } else {
        normalize_annexb_au_4byte(au)
    }
}

/// Normalize an H.264 Annex-B Access Unit so that:
/// 1) Both 3-byte (`00 00 01`) and 4-byte (`00 00 00 01`) start codes are parsed.
/// 2) AUD (`nal_type == 9`) and SEI (`nal_type == 6`) NAL units are stripped.
/// 3) Every remaining NAL unit (`SPS=7`, `PPS=8`, `IDR=5`, `Slice=1`) is prefixed with a 4-byte `00 00 00 01` start code.
fn normalize_annexb_au_4byte(au: &[u8]) -> Vec<u8> {
    let mut nal_ranges: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    let mut cur_start: Option<usize> = None;
    while i + 3 <= au.len() {
        let sc_len = if i + 4 <= au.len() && au[i..i + 4] == [0, 0, 0, 1] {
            4
        } else if au[i..i + 3] == [0, 0, 1] {
            3
        } else {
            0
        };
        if sc_len > 0 {
            if let Some(s) = cur_start {
                if i > s {
                    nal_ranges.push((s, i));
                }
            }
            cur_start = Some(i + sc_len);
            i += sc_len;
        } else {
            i += 1;
        }
    }
    if let Some(s) = cur_start {
        if au.len() > s {
            nal_ranges.push((s, au.len()));
        }
    }
    if nal_ranges.is_empty() {
        return au.to_vec();
    }
    let mut out = Vec::with_capacity(au.len() + nal_ranges.len() * 2);
    for (s, e) in nal_ranges {
        let nal = &au[s..e];
        if nal.is_empty() {
            continue;
        }
        let nal_type = nal[0] & 0x1F;
        if nal_type == 6 || nal_type == 9 {
            continue;
        }
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(nal);
    }
    out
}

static GROUP_SRTP_KEY: Mutex<Option<(String, bool)>> = Mutex::new(None);

/// Set or clear the active Zavi SFU group call SRTP key (`AES_CM_128_NULL_AUTH` + `srtpNoSeq`).
pub fn set_group_srtp_key(key: Option<String>, no_seq: bool) {
    if let Ok(mut g) = GROUP_SRTP_KEY.lock() {
        *g = key.filter(|s| s.len() >= 30).map(|s| (s, no_seq));
    }
}

/// RFC 3711 AES-128-ICM SRTP context (`AES_CM_128_NULL_AUTH`) with Zalo's `srtpNoSeq` mode
/// (reverse-engineered from `ZaloCall.exe` `0x9474af` & `0x94764a`).
#[derive(Clone, Debug)]
pub struct SrtpContext {
    session_key: [u8; 16],
    session_salt: [u8; 14],
    no_seq: bool,
}

impl SrtpContext {
    /// Derive `session_key` (label `0x00`) and `session_salt` (label `0x02`) from a 30-byte ASCII `srtpKey`
    /// (`master_key = raw[0..16]`, `master_salt = raw[16..30]`).
    pub fn from_ascii_key(key_str: &str, no_seq: bool) -> Option<Self> {
        use aes::cipher::{generic_array::GenericArray, BlockEncrypt, KeyInit};
        let raw = key_str.as_bytes();
        if raw.len() < 30 {
            return None;
        }
        let master_key = GenericArray::from_slice(&raw[0..16]);
        let master_salt = &raw[16..30];
        let cipher = aes::Aes128::new(master_key);

        let mut iv0 = [0u8; 16];
        iv0[0..14].copy_from_slice(master_salt);
        iv0[7] ^= 0x00;
        let mut blk0 = GenericArray::clone_from_slice(&iv0);
        cipher.encrypt_block(&mut blk0);
        let mut session_key = [0u8; 16];
        session_key.copy_from_slice(blk0.as_slice());

        let mut iv2 = [0u8; 16];
        iv2[0..14].copy_from_slice(master_salt);
        iv2[7] ^= 0x02;
        let mut blk2 = GenericArray::clone_from_slice(&iv2);
        cipher.encrypt_block(&mut blk2);
        let mut session_salt = [0u8; 14];
        session_salt.copy_from_slice(&blk2.as_slice()[0..14]);

        Some(Self {
            session_key,
            session_salt,
            no_seq,
        })
    }

    /// Return the byte offset where the RTP payload begins (after 12-byte header, CSRCs, and RFC 5285 extension).
    pub fn rtp_payload_offset(rtp: &[u8]) -> Option<usize> {
        if rtp.len() < 12 || (rtp[0] & 0xC0) != 0x80 {
            return None;
        }
        let cc = (rtp[0] & 0x0F) as usize;
        let has_ext = (rtp[0] & 0x10) != 0;
        let mut offset = 12 + cc * 4;
        if has_ext {
            if rtp.len() < offset + 4 {
                return None;
            }
            let ext_words = u16::from_be_bytes([rtp[offset + 2], rtp[offset + 3]]) as usize;
            offset += 4 + ext_words * 4;
        }
        if offset <= rtp.len() {
            Some(offset)
        } else {
            None
        }
    }

    /// XOR the RTP payload in-place with the RFC 3711 AES-128-ICM keystream.
    pub fn crypt_rtp_packet(&self, rtp: &mut [u8]) {
        use aes::cipher::{generic_array::GenericArray, BlockEncrypt, KeyInit};
        let Some(offset) = Self::rtp_payload_offset(rtp) else {
            return;
        };
        if offset >= rtp.len() {
            return;
        }
        let mut base_iv = [0u8; 16];
        base_iv[0..14].copy_from_slice(&self.session_salt);
        base_iv[4] ^= rtp[8];
        base_iv[5] ^= rtp[9];
        base_iv[6] ^= rtp[10];
        base_iv[7] ^= rtp[11];
        if !self.no_seq {
            base_iv[12] ^= rtp[2];
            base_iv[13] ^= rtp[3];
        }
        let cipher = aes::Aes128::new(GenericArray::from_slice(&self.session_key));
        let payload = &mut rtp[offset..];
        for (blk_idx, chunk) in payload.chunks_mut(16).enumerate() {
            let mut iv = base_iv;
            let ctr = (blk_idx as u16).to_be_bytes();
            iv[14] = ctr[0];
            iv[15] = ctr[1];
            let mut ks = GenericArray::clone_from_slice(&iv);
            cipher.encrypt_block(&mut ks);
            for (b, k) in chunk.iter_mut().zip(ks.as_slice().iter()) {
                *b ^= *k;
            }
        }
    }

    /// Decrypt the payload of an incoming RTP packet (leaving already-plaintext Annex-B packets untouched).
    pub fn decrypt_rtp_payload(&self, rtp: &[u8]) -> Option<Vec<u8>> {
        let raw_payload = extract_rtp_opus_payload(rtp)?;
        // If a peer sent unencrypted Annex-B video (`00 00 00 01` or `1c 80 00 00 00 01`), keep as-is
        if (raw_payload.len() >= 4 && raw_payload[0..4] == [0x00, 0x00, 0x00, 0x01])
            || (raw_payload.len() >= 6 && raw_payload[0..6] == [0x1C, 0x80, 0x00, 0x00, 0x00, 0x01])
        {
            return Some(raw_payload.to_vec());
        }
        let offset = Self::rtp_payload_offset(rtp)?;
        let mut copy = rtp[..offset + raw_payload.len()].to_vec();
        self.crypt_rtp_packet(&mut copy);
        Some(copy[offset..].to_vec())
    }
}

pub(crate) type VideoFrameTx = crate::gui::GuiTx;

/// Decoded call video frames sent to the GUI but not yet uploaded, per texture key, with the time of the
/// last send. The GUI acknowledges each frame with [`ack_call_video_frame`].
static CALL_FRAMES_IN_FLIGHT: Mutex<Option<std::collections::HashMap<String, (u32, std::time::Instant)>>> =
    Mutex::new(None);
/// Frames per key allowed in the GUI channel at once. Anything beyond is dropped at the source.
const CALL_FRAMES_MAX_IN_FLIGHT: u32 = 2;
/// Self-heal: if the GUI has not acknowledged anything for this long, assume the frames were consumed
/// (or the window was torn down) and start sending again.
const CALL_FRAMES_STALE_AFTER: Duration = Duration::from_millis(1500);

/// Whether another frame for `key` may be queued to the GUI now; reserves a slot when it may.
fn reserve_call_frame_slot(key: &str, now: std::time::Instant) -> bool {
    let Ok(mut guard) = CALL_FRAMES_IN_FLIGHT.lock() else {
        return true;
    };
    let map = guard.get_or_insert_with(std::collections::HashMap::new);
    let entry = map.entry(key.to_string()).or_insert((0, now));
    if entry.0 >= CALL_FRAMES_MAX_IN_FLIGHT && now.duration_since(entry.1) < CALL_FRAMES_STALE_AFTER {
        return false;
    }
    if entry.0 >= CALL_FRAMES_MAX_IN_FLIGHT {
        entry.0 = 0;
    }
    entry.0 += 1;
    entry.1 = now;
    true
}

/// Called by the GUI when it has taken a call video frame (`call_*` texture key) out of its event queue.
pub fn ack_call_video_frame(key: &str) {
    if let Ok(mut guard) = CALL_FRAMES_IN_FLIGHT.lock() {
        if let Some(entry) = guard.as_mut().and_then(|m| m.get_mut(key)) {
            entry.0 = entry.0.saturating_sub(1);
        }
    }
}

fn reset_call_frame_slots() {
    if let Ok(mut guard) = CALL_FRAMES_IN_FLIGHT.lock() {
        *guard = None;
    }
}

/// Queue a decoded call video frame for the GUI.
///
/// Frames used to go into the unbounded GUI channel unconditionally: a 640x480 RGBA frame is 1.2 MB, so
/// at 15-30 fps any UI stall (busy chat view, minimized window, modal) piled up tens of MB per second and
/// then uploaded every stale frame as a texture in one go - a likely cause of the in-call crashes (#206).
/// Now at most [`CALL_FRAMES_MAX_IN_FLIGHT`] frames per key are queued; newer frames are dropped until
/// the GUI catches up (video only needs the latest frame).
fn emit_sticker_image_ready(
    gui_tx: &VideoFrameTx,
    egui_ctx: &eframe::egui::Context,
    key: String,
    image: eframe::egui::ColorImage,
) {
    if !reserve_call_frame_slot(&key, std::time::Instant::now()) {
        return;
    }
    if gui_tx
        .send(crate::gui::GuiEvent::StickerImageReady {
            key: key.clone(),
            image,
        })
        .is_err()
    {
        ack_call_video_frame(&key);
    }
    egui_ctx.request_repaint();
}

fn emit_sticker_image_failed(gui_tx: &Option<VideoFrameTx>, key: String) {
    if let Some(tx) = gui_tx {
        let _ = tx.send(crate::gui::GuiEvent::StickerImageFailed {
            key,
            permanent: false,
        });
    }
}

fn run_local_preview_decoder(
    stop: Arc<AtomicBool>,
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
    gui_tx: VideoFrameTx,
    egui_ctx: eframe::egui::Context,
) {
    use std::io::{Read, Write};
    use std::process::Stdio;

    const PREV_W: usize = 240;
    const PREV_H: usize = 180;
    const PREV_BYTES: usize = PREV_W * PREV_H * 4;

    let first_au = loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(au) => break au,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
        }
    };

    let mut cmd = ffmpeg_command();
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-flags",
        "low_delay",
        "-probesize",
        "32",
        "-analyzeduration",
        "0",
        "-f",
        "h264",
        "-i",
        "pipe:0",
        "-vf",
        "scale=240:180:force_original_aspect_ratio=decrease,pad=240:180:(ow-iw)/2:(oh-ih)/2",
        "-fps_mode",
        "passthrough",
        "-pix_fmt",
        "rgba",
        "-f",
        "rawvideo",
        "pipe:1",
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            crate::voip_log::line("LPDEC", format!("ffmpeg spawn failed: {e}"));
            return;
        }
    };
    crate::voip_log::line("LPDEC", "ffmpeg local preview decoder started");
    spawn_ffmpeg_stderr_logger("LPDEC", child.stderr.take());
    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return;
    };
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return;
    };
    let stop_w = stop.clone();
    thread::spawn(move || {
        if stdin.write_all(H264_AUD).is_err() || stdin.write_all(&first_au).is_err() {
            crate::voip_log::line("LPDEC", "ffmpeg stdin failed on first AU");
            return;
        }
        let _ = stdin.flush();
        while !stop_w.load(Ordering::Relaxed) {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(au) => {
                    if stdin.write_all(H264_AUD).is_err() || stdin.write_all(&au).is_err() {
                        crate::voip_log::line("LPDEC", "ffmpeg stdin closed while feeding AU");
                        break;
                    }
                    let _ = stdin.flush();
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    });

    let mut frame = vec![0u8; PREV_BYTES];
    while !stop.load(Ordering::Relaxed) {
        if stdout.read_exact(&mut frame).is_ok() {
            let (cw, ch, cropped) = trim_black_borders(&frame, PREV_W, PREV_H);
            let img = eframe::egui::ColorImage::from_rgba_unmultiplied([cw, ch], &cropped);
            emit_sticker_image_ready(&gui_tx, &egui_ctx, "call_local_video".to_string(), img);
        } else {
            if !stop.load(Ordering::Relaxed) {
                crate::voip_log::line("LPDEC", "ffmpeg local preview stdout closed early");
            }
            break;
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Result counters of every UDP send. They used to be dropped silently (`let _ = try_send_to`) while the
/// RTP sequence number still advanced. The peer's RTCP reported ~78% loss of our audio and video, in
/// bursts that hit both streams at once; whether any of that is a failed local send is **unknown** until
/// the `TXST` log line of the next call shows these counters.
#[derive(Default)]
struct TxStats {
    ok: u32,
    /// tokio answered `WouldBlock` (not necessarily a full OS buffer): the datagram was NOT sent.
    would_block: u32,
    short: u32,
    err: u32,
    last_err: Option<String>,
}

/// Send one datagram and record the outcome.
fn send_dgram(
    sock: &tokio::net::UdpSocket,
    data: &[u8],
    target: std::net::SocketAddr,
    st: &mut TxStats,
) {
    match sock.try_send_to(data, target) {
        Ok(n) if n == data.len() => st.ok += 1,
        Ok(_) => st.short += 1,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => st.would_block += 1,
        Err(e) => {
            st.err += 1;
            st.last_err = Some(e.to_string());
        }
    }
}

/// True if a (compound) RTCP packet contains a PLI (PSFB fmt 1) or FIR (PSFB fmt 4).

/// Extract the Opus payload slice from a standard RFC 3550 RTP v2 packet (handling CSRC & header extensions).
fn extract_rtp_opus_payload(rtp: &[u8]) -> Option<&[u8]> {
    if rtp.len() < 12 || (rtp[0] & 0xC0) != 0x80 {
        return None;
    }
    let cc = (rtp[0] & 0x0F) as usize;
    let has_ext = (rtp[0] & 0x10) != 0;
    let has_pad = (rtp[0] & 0x20) != 0;
    let mut offset = 12 + cc * 4;
    if has_ext {
        if rtp.len() < offset + 4 {
            return None;
        }
        let ext_words = u16::from_be_bytes([rtp[offset + 2], rtp[offset + 3]]) as usize;
        offset += 4 + ext_words * 4;
    }
    let mut end = rtp.len();
    if has_pad && end > offset {
        let pad_len = rtp[end - 1] as usize;
        if pad_len > 0 && pad_len <= end - offset {
            end -= pad_len;
        }
    }
    if offset < end {
        Some(&rtp[offset..end])
    } else {
        None
    }
}

/// Choose the outbound H.264 access unit for one 66ms video TX tick.
/// Returns `None` whenever `cam_enabled` is false so disabled cameras do not emit placeholder video.
fn select_outbound_video_au(
    cam_enabled: bool,
    latest_cam_au: Option<Vec<u8>>,
    has_live_cam_idr: bool,
    force_kf: bool,
    vid_gop_pos: &mut usize,
    vid_idr_parity: &mut u8,
) -> Option<Vec<u8>> {
    if !cam_enabled {
        return None;
    }
    if let Some(au) = latest_cam_au {
        return Some(au);
    }
    if has_live_cam_idr {
        return None;
    }
    let idr_nal = if (*vid_idr_parity & 1) == 0 {
        H264_IDR
    } else {
        H264_IDR_ALT
    };
    let p_nal = H264_PSLICES[(*vid_gop_pos).min(H264_PSLICES.len() - 1)];
    if force_kf {
        *vid_idr_parity = vid_idr_parity.wrapping_add(1);
        *vid_gop_pos = 0;
        Some(annexb_au(&[H264_SPS, H264_PPS, idr_nal]))
    } else {
        *vid_gop_pos += 1;
        Some(annexb_au(&[p_nal]))
    }
}

// ---------------------------------------------------------------------------------------------
// Call audio devices (#170 device switching, #160 quality, #206 robustness)
// ---------------------------------------------------------------------------------------------

/// Name of the microphone the running call actually captures from (empty when none).
static ACTIVE_MIC_NAME: Mutex<String> = Mutex::new(String::new());

/// Microphone the running call is capturing from right now (empty outside calls or without a mic).
/// The call window shows it when "system default" is selected.
pub fn active_call_mic_name() -> String {
    ACTIVE_MIC_NAME
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

fn set_active_mic_name(name: &str) {
    if let Ok(mut g) = ACTIVE_MIC_NAME.lock() {
        *g = name.to_string();
    }
}

/// How often the media loop checks whether the system default input/output device changed.
const DEFAULT_DEVICE_POLL: Duration = Duration::from_secs(2);
/// Delay before reopening a device stream that failed (avoids a tight retry loop on a dead device).
const DEVICE_RETRY_DELAY: Duration = Duration::from_millis(800);
/// Cap of the 16 kHz capture backlog (200 ms): older audio is dropped instead of adding latency.
const MIC_BACKLOG_MAX: usize = FRAME_SAMPLES * 10;

/// Build a capture stream that downmixes every callback buffer to mono f32 (device rate) into `raw`.
fn build_call_input_stream_typed<T>(
    dev: &cpal::Device,
    cfg: &cpal::StreamConfig,
    raw: Arc<Mutex<VecDeque<f32>>>,
    err_flag: Arc<AtomicBool>,
) -> std::result::Result<cpal::Stream, cpal::BuildStreamError>
where
    T: cpal::SizedSample,
    f32: cpal::FromSample<T>,
{
    let channels = (cfg.channels as usize).max(1);
    // Half a second of device-rate audio; beyond that the media loop is not keeping up.
    let cap = (cfg.sample_rate.0 as usize / 2).max(4096);
    dev.build_input_stream(
        cfg,
        move |data: &[T], _: &cpal::InputCallbackInfo| {
            let frames = data.len() / channels;
            if frames == 0 {
                return;
            }
            let Ok(mut q) = raw.lock() else {
                return;
            };
            for frame in data.chunks_exact(channels) {
                let mut sum = 0.0f32;
                for s in frame {
                    sum += s.to_sample::<f32>();
                }
                q.push_back(sum / channels as f32);
            }
            if q.len() > cap {
                let drop_n = q.len() - cap;
                q.drain(..drop_n);
            }
        },
        move |e| {
            err_flag.store(true, Ordering::Relaxed);
            crate::voip_log::line("AUDIO", format!("input stream error: {e}"));
        },
        None,
    )
}

/// Build a playback stream that pulls mono samples (device rate) from `queue` and copies them to
/// every output channel.
fn build_call_output_stream_typed<T>(
    dev: &cpal::Device,
    cfg: &cpal::StreamConfig,
    queue: Arc<Mutex<crate::audio::PlayoutQueue>>,
    err_flag: Arc<AtomicBool>,
) -> std::result::Result<cpal::Stream, cpal::BuildStreamError>
where
    T: cpal::SizedSample + cpal::FromSample<f32>,
{
    let channels = (cfg.channels as usize).max(1);
    let mut mono: Vec<f32> = Vec::with_capacity(4096);
    dev.build_output_stream(
        cfg,
        move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
            let frames = data.len() / channels;
            if mono.len() < frames {
                mono.resize(frames, 0.0);
            }
            let buf = &mut mono[..frames];
            match queue.lock() {
                Ok(mut q) => {
                    q.pull(buf);
                }
                Err(_) => buf.fill(0.0),
            }
            for (frame, v) in data.chunks_exact_mut(channels).zip(buf.iter()) {
                let s = T::from_sample(*v);
                for slot in frame {
                    *slot = s;
                }
            }
            // Trailing partial frame (never expected): silence.
            let tail = frames * channels;
            for slot in &mut data[tail..] {
                *slot = T::EQUILIBRIUM;
            }
        },
        move |e| {
            err_flag.store(true, Ordering::Relaxed);
            crate::voip_log::line("AUDIO", format!("output stream error: {e}"));
        },
        None,
    )
}

/// Open a capture stream on `dev` with its default config, whatever its sample format.
/// The old code always built an `f32` stream, so a mic whose default format is `i16` failed to open
/// and the whole media loop (audio *and* video) returned at call start.
fn open_call_input(
    dev: &cpal::Device,
    raw: Arc<Mutex<VecDeque<f32>>>,
    err_flag: Arc<AtomicBool>,
) -> std::result::Result<(cpal::Stream, u32, String), String> {
    let sup = dev.default_input_config().map_err(|e| e.to_string())?;
    let fmt = sup.sample_format();
    let cfg: cpal::StreamConfig = sup.into();
    let rate = cfg.sample_rate.0.max(1);
    let desc = format!("{rate}Hz/{}ch/{fmt:?}", cfg.channels);
    let stream = match fmt {
        cpal::SampleFormat::F32 => build_call_input_stream_typed::<f32>(dev, &cfg, raw, err_flag),
        cpal::SampleFormat::I16 => build_call_input_stream_typed::<i16>(dev, &cfg, raw, err_flag),
        cpal::SampleFormat::U16 => build_call_input_stream_typed::<u16>(dev, &cfg, raw, err_flag),
        cpal::SampleFormat::I32 => build_call_input_stream_typed::<i32>(dev, &cfg, raw, err_flag),
        cpal::SampleFormat::U8 => build_call_input_stream_typed::<u8>(dev, &cfg, raw, err_flag),
        cpal::SampleFormat::I8 => build_call_input_stream_typed::<i8>(dev, &cfg, raw, err_flag),
        cpal::SampleFormat::F64 => build_call_input_stream_typed::<f64>(dev, &cfg, raw, err_flag),
        other => return Err(format!("unsupported input sample format {other:?}")),
    }
    .map_err(|e| e.to_string())?;
    stream.play().map_err(|e| e.to_string())?;
    Ok((stream, rate, desc))
}

/// Open a playback stream on `dev` with its default config, whatever its sample format.
fn open_call_output(
    dev: &cpal::Device,
    queue: Arc<Mutex<crate::audio::PlayoutQueue>>,
    err_flag: Arc<AtomicBool>,
) -> std::result::Result<(cpal::Stream, u32, String), String> {
    let sup = dev.default_output_config().map_err(|e| e.to_string())?;
    let fmt = sup.sample_format();
    let cfg: cpal::StreamConfig = sup.into();
    let rate = cfg.sample_rate.0.max(1);
    let desc = format!("{rate}Hz/{}ch/{fmt:?}", cfg.channels);
    let stream = match fmt {
        cpal::SampleFormat::F32 => build_call_output_stream_typed::<f32>(dev, &cfg, queue, err_flag),
        cpal::SampleFormat::I16 => build_call_output_stream_typed::<i16>(dev, &cfg, queue, err_flag),
        cpal::SampleFormat::U16 => build_call_output_stream_typed::<u16>(dev, &cfg, queue, err_flag),
        cpal::SampleFormat::I32 => build_call_output_stream_typed::<i32>(dev, &cfg, queue, err_flag),
        cpal::SampleFormat::U8 => build_call_output_stream_typed::<u8>(dev, &cfg, queue, err_flag),
        cpal::SampleFormat::I8 => build_call_output_stream_typed::<i8>(dev, &cfg, queue, err_flag),
        cpal::SampleFormat::F64 => build_call_output_stream_typed::<f64>(dev, &cfg, queue, err_flag),
        other => return Err(format!("unsupported output sample format {other:?}")),
    }
    .map_err(|e| e.to_string())?;
    stream.play().map_err(|e| e.to_string())?;
    Ok((stream, rate, desc))
}

struct CallInput {
    _stream: cpal::Stream,
    name: String,
    /// Opened as the system default (no explicit pick, or the pick is unplugged).
    follows_default: bool,
    resampler: crate::audio::SincResampler,
}

struct CallOutput {
    _stream: cpal::Stream,
    name: String,
    resampler: crate::audio::SincResampler,
}

/// Mic and speaker streams of one call. Owned by the media loop thread (cpal streams are not `Send`);
/// both can be reopened at any time: when the user picks another mic, when a stream reports an error
/// (device unplugged), or when the system default device changes (headset plugged in).
struct CallAudioIo {
    input: Option<CallInput>,
    output: Option<CallOutput>,
    /// Mono capture at the input device rate, filled by the cpal callback.
    in_raw: Arc<Mutex<VecDeque<f32>>>,
    /// Playout queue at the output device rate, drained by the cpal callback.
    out_queue: Arc<Mutex<crate::audio::PlayoutQueue>>,
    in_err: Arc<AtomicBool>,
    out_err: Arc<AtomicBool>,
    /// Capture already resampled to 16 kHz, waiting to be cut into 20 ms frames.
    mic_16k: VecDeque<f32>,
    dc: crate::audio::DcBlocker,
    scratch_raw: Vec<f32>,
    scratch_rs: Vec<f32>,
    mic_gen: u64,
    retry_input_at: Option<std::time::Instant>,
    retry_output_at: Option<std::time::Instant>,
    last_default_poll: std::time::Instant,
    /// Pending asynchronous "default device names" query (input, output).
    default_query: Option<std::sync::mpsc::Receiver<(Option<String>, Option<String>)>>,
    gui_tx: Option<crate::gui::GuiTx>,
}

impl CallAudioIo {
    fn new(gui_tx: Option<crate::gui::GuiTx>) -> Self {
        Self {
            input: None,
            output: None,
            in_raw: Arc::new(Mutex::new(VecDeque::with_capacity(48_000))),
            out_queue: Arc::new(Mutex::new(crate::audio::PlayoutQueue::new(48_000))),
            in_err: Arc::new(AtomicBool::new(false)),
            out_err: Arc::new(AtomicBool::new(false)),
            mic_16k: VecDeque::with_capacity(MIC_BACKLOG_MAX + FRAME_SAMPLES),
            dc: crate::audio::DcBlocker::new(SAMPLE_RATE),
            scratch_raw: Vec::with_capacity(8192),
            scratch_rs: Vec::with_capacity(8192),
            mic_gen: MIC_DEVICE_GEN.load(Ordering::SeqCst),
            retry_input_at: None,
            retry_output_at: None,
            last_default_poll: std::time::Instant::now(),
            default_query: None,
            gui_tx,
        }
    }

    fn notify(&self, text: String) {
        if let Some(tx) = &self.gui_tx {
            let _ = tx.send(crate::gui::GuiEvent::StatusUpdate(text));
        }
    }

    /// (Re)open the capture stream on the selected mic, falling back to the system default.
    fn open_input(&mut self, announce: bool) {
        self.input = None; // stop the old stream before opening the next one
        self.in_err.store(false, Ordering::Relaxed);
        if let Ok(mut q) = self.in_raw.lock() {
            q.clear();
        }
        self.mic_16k.clear();
        let preferred = selected_mic_device();
        let mut candidates: Vec<(cpal::Device, bool)> = Vec::new();
        if let Some(found) = crate::audio::resolve_call_device(true, &preferred) {
            let is_pref = found.1;
            candidates.push(found);
            if is_pref {
                // Fallback when the picked mic exists but cannot be opened (busy, exclusive mode).
                if let Some(def) = crate::audio::resolve_call_device(true, "") {
                    candidates.push(def);
                }
            }
        }
        for (dev, is_pref) in candidates {
            let name = dev.name().map(|n| n.trim().to_string()).unwrap_or_default();
            match open_call_input(&dev, self.in_raw.clone(), self.in_err.clone()) {
                Ok((stream, rate, desc)) => {
                    crate::voip_log::line(
                        "AUDIO",
                        format!("input opened \"{name}\" {desc} preferred={is_pref} wanted=\"{preferred}\""),
                    );
                    set_active_mic_name(&name);
                    if announce {
                        self.notify(format!("🎙️ Đang dùng micro: {name}"));
                    }
                    if !preferred.is_empty() && !is_pref {
                        self.notify(format!(
                            "⚠️ Không mở được micro \"{preferred}\" — đang dùng micro mặc định"
                        ));
                    }
                    self.input = Some(CallInput {
                        _stream: stream,
                        name,
                        follows_default: !is_pref,
                        resampler: crate::audio::SincResampler::new(rate, SAMPLE_RATE),
                    });
                    self.retry_input_at = None;
                    return;
                }
                Err(e) => {
                    crate::voip_log::line("AUDIO", format!("input open failed \"{name}\": {e}"));
                }
            }
        }
        set_active_mic_name("");
        self.retry_input_at = Some(std::time::Instant::now() + DEVICE_RETRY_DELAY * 3);
    }

    /// (Re)open the playback stream on the system default output device.
    fn open_output(&mut self) {
        self.output = None;
        self.out_err.store(false, Ordering::Relaxed);
        let Some((dev, _)) = crate::audio::resolve_call_device(false, "") else {
            crate::voip_log::line("AUDIO", "no output device");
            self.retry_output_at = Some(std::time::Instant::now() + DEVICE_RETRY_DELAY * 3);
            return;
        };
        let name = dev.name().map(|n| n.trim().to_string()).unwrap_or_default();
        // Fresh queue sized for the new device rate; the callback of the old stream is gone.
        let probe_rate = dev
            .default_output_config()
            .map(|c| c.sample_rate().0)
            .unwrap_or(48_000);
        self.out_queue = Arc::new(Mutex::new(crate::audio::PlayoutQueue::new(probe_rate)));
        match open_call_output(&dev, self.out_queue.clone(), self.out_err.clone()) {
            Ok((stream, rate, desc)) => {
                crate::voip_log::line("AUDIO", format!("output opened \"{name}\" {desc}"));
                self.output = Some(CallOutput {
                    _stream: stream,
                    name,
                    resampler: crate::audio::SincResampler::new(SAMPLE_RATE, rate),
                });
                self.retry_output_at = None;
            }
            Err(e) => {
                crate::voip_log::line("AUDIO", format!("output open failed \"{name}\": {e}"));
                self.retry_output_at = Some(std::time::Instant::now() + DEVICE_RETRY_DELAY * 3);
            }
        }
    }

    /// Reopen streams when the mic selection changed, a stream died, or the default device changed.
    /// Never blocks on the default-device query (it runs on the audio device owner thread).
    fn poll_devices(&mut self) {
        let now = std::time::Instant::now();
        let gen = MIC_DEVICE_GEN.load(Ordering::SeqCst);
        if gen != self.mic_gen {
            self.mic_gen = gen;
            self.open_input(true);
        } else if self.in_err.swap(false, Ordering::Relaxed) {
            crate::voip_log::line("AUDIO", "input stream failed; reopening");
            self.input = None;
            self.retry_input_at = Some(now + DEVICE_RETRY_DELAY);
        }
        if self.out_err.swap(false, Ordering::Relaxed) {
            crate::voip_log::line("AUDIO", "output stream failed; reopening");
            self.output = None;
            self.retry_output_at = Some(now + DEVICE_RETRY_DELAY);
        }
        if self.input.is_none() && self.retry_input_at.map(|t| now >= t).unwrap_or(false) {
            self.open_input(true);
        }
        if self.output.is_none() && self.retry_output_at.map(|t| now >= t).unwrap_or(false) {
            self.open_output();
        }

        if let Some(rx) = &self.default_query {
            match rx.try_recv() {
                Ok((def_in, def_out)) => {
                    self.default_query = None;
                    let in_changed = match (&self.input, def_in.as_deref()) {
                        (Some(i), Some(d)) => i.follows_default && i.name != d,
                        _ => false,
                    };
                    let out_changed = match (&self.output, def_out.as_deref()) {
                        (Some(o), Some(d)) => o.name != d,
                        _ => false,
                    };
                    if in_changed {
                        crate::voip_log::line(
                            "AUDIO",
                            format!("default input changed to {def_in:?}; reopening"),
                        );
                        self.open_input(true);
                    }
                    if out_changed {
                        crate::voip_log::line(
                            "AUDIO",
                            format!("default output changed to {def_out:?}; reopening"),
                        );
                        self.open_output();
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.default_query = None,
            }
        } else if now.duration_since(self.last_default_poll) >= DEFAULT_DEVICE_POLL {
            self.last_default_poll = now;
            self.default_query = crate::audio::spawn_on_audio_device_thread(|| {
                (
                    crate::audio::default_device_name_here(true),
                    crate::audio::default_device_name_here(false),
                )
            });
        }
    }

    /// Move captured audio into the 16 kHz backlog (resampled, DC removed).
    fn pump_capture(&mut self) {
        self.scratch_raw.clear();
        if let Ok(mut q) = self.in_raw.lock() {
            self.scratch_raw.extend(q.drain(..));
        }
        if self.scratch_raw.is_empty() {
            return;
        }
        let Some(inp) = self.input.as_mut() else {
            return;
        };
        self.scratch_rs.clear();
        inp.resampler.process(&self.scratch_raw, &mut self.scratch_rs);
        self.dc.process(&mut self.scratch_rs);
        self.mic_16k.extend(self.scratch_rs.iter().copied());
        if self.mic_16k.len() > MIC_BACKLOG_MAX {
            let drop_n = self.mic_16k.len() - MIC_BACKLOG_MAX;
            self.mic_16k.drain(..drop_n);
        }
    }

    /// Next 20 ms microphone frame (16 kHz mono), if one is complete.
    fn take_frame(&mut self) -> Option<Vec<f32>> {
        if self.mic_16k.len() < FRAME_SAMPLES {
            return None;
        }
        Some(self.mic_16k.drain(..FRAME_SAMPLES).collect())
    }

    /// Queue decoded 16 kHz mono PCM for playback.
    fn play(&mut self, pcm_16k: &[f32]) {
        let Some(out) = self.output.as_mut() else {
            return;
        };
        self.scratch_rs.clear();
        out.resampler.process(pcm_16k, &mut self.scratch_rs);
        if let Ok(mut q) = self.out_queue.lock() {
            q.push(&self.scratch_rs);
        }
    }

    /// `(underruns, trims, queued_ms)` of the playout queue, for the `TXST` log line.
    fn playout_stats(&self) -> (u64, u64, u64) {
        let rate = self
            .output
            .as_ref()
            .map(|o| o.resampler.out_rate())
            .unwrap_or(SAMPLE_RATE)
            .max(1) as u64;
        self.out_queue
            .lock()
            .map(|q| (q.underruns, q.trims, q.len() as u64 * 1000 / rate))
            .unwrap_or((0, 0, 0))
    }
}

impl Drop for CallAudioIo {
    fn drop(&mut self) {
        set_active_mic_name("");
    }
}

// ---------------------------------------------------------------------------------------------
// Opus receive with loss concealment (#160)
// ---------------------------------------------------------------------------------------------

/// Largest Opus frame (120 ms) at 16 kHz. The peer advertises `maxFT: 60`; the old 320-sample (20 ms)
/// output buffer made `opus_decode` fail with BUFFER_TOO_SMALL for every 40/60 ms packet, which was
/// then silently dropped.
const OPUS_MAX_FRAME_16K: usize = 1920;
/// Larger sequence jumps are treated as a stream restart instead of being concealed.
const OPUS_MAX_CONCEAL_FRAMES: u16 = 5;

/// What to do with an incoming audio packet given the next expected sequence number.
#[derive(Debug, PartialEq, Eq)]
enum AudioSeqAction {
    /// In order (or first packet / resync): decode normally.
    Decode,
    /// `n` packets are missing right before this one: conceal them, then decode.
    ConcealThenDecode(u16),
    /// Duplicate or arrived after its slot was already played: drop.
    Drop,
}

fn audio_seq_action(next_expected: Option<u16>, seq: u16) -> AudioSeqAction {
    let Some(next) = next_expected else {
        return AudioSeqAction::Decode;
    };
    let diff = seq.wrapping_sub(next) as i16;
    if diff == 0 {
        AudioSeqAction::Decode
    } else if diff < 0 {
        if diff < -(i16::MAX / 2) {
            AudioSeqAction::Decode
        } else {
            AudioSeqAction::Drop
        }
    } else if (diff as u16) <= OPUS_MAX_CONCEAL_FRAMES {
        AudioSeqAction::ConcealThenDecode(diff as u16)
    } else {
        AudioSeqAction::Decode
    }
}

/// Opus decoder for the peer's audio with packet-loss concealment and in-band FEC recovery.
struct OpusRx {
    dec: Decoder,
    ssrc: u32,
    next_seq: Option<u16>,
    /// Duration (samples) of the last decoded packet, used as the size of concealed frames.
    last_frame: usize,
    pcm: Vec<f32>,
    concealed: u64,
    fec_recovered: u64,
    decode_errors: u64,
}

impl OpusRx {
    fn new() -> Option<Self> {
        let dec = Decoder::new(SAMPLE_RATE, OpusChannels::Mono).ok()?;
        Some(Self {
            dec,
            ssrc: 0,
            next_seq: None,
            last_frame: FRAME_SAMPLES,
            pcm: vec![0f32; OPUS_MAX_FRAME_16K],
            concealed: 0,
            fec_recovered: 0,
            decode_errors: 0,
        })
    }

    /// Decode one packet (`header` = `(ssrc, seq)` when the RTP header parsed) and hand every resulting
    /// PCM block (16 kHz mono, in play order) to `sink`.
    fn on_packet(&mut self, header: Option<(u32, u16)>, payload: &[u8], mut sink: impl FnMut(&[f32])) {
        if let Some((ssrc, seq)) = header {
            if ssrc != self.ssrc {
                self.ssrc = ssrc;
                self.next_seq = None;
            }
            match audio_seq_action(self.next_seq, seq) {
                AudioSeqAction::Drop => return,
                AudioSeqAction::Decode => {}
                AudioSeqAction::ConcealThenDecode(missing) => {
                    let frame = self.last_frame.clamp(FRAME_SAMPLES / 4, OPUS_MAX_FRAME_16K);
                    for _ in 1..missing {
                        if let Ok(n) = self.dec.decode_float(&[], &mut self.pcm[..frame], false) {
                            self.concealed += 1;
                            sink(&self.pcm[..n.min(frame)]);
                        }
                    }
                    // The packet right before this one may be inside this packet's in-band FEC.
                    match self.dec.decode_float(payload, &mut self.pcm[..frame], true) {
                        Ok(n) => {
                            self.fec_recovered += 1;
                            sink(&self.pcm[..n.min(frame)]);
                        }
                        Err(_) => {
                            if let Ok(n) = self.dec.decode_float(&[], &mut self.pcm[..frame], false) {
                                self.concealed += 1;
                                sink(&self.pcm[..n.min(frame)]);
                            }
                        }
                    }
                }
            }
            self.next_seq = Some(seq.wrapping_add(1));
        }
        match self.dec.decode_float(payload, &mut self.pcm[..], false) {
            Ok(n) if n > 0 => {
                let n = n.min(self.pcm.len());
                self.last_frame = n;
                sink(&self.pcm[..n]);
            }
            Ok(_) => {}
            Err(_) => self.decode_errors += 1,
        }
    }
}

/// Opus encoder for our microphone. Settings chosen for speech within what the call negotiates
/// (`opus/16000/1`, 20 ms, PT 112 - none of these change): explicit 32 kb/s VBR instead of libopus'
/// ~19 kb/s default for 16 kHz mono, maximum complexity, voice signal hint, and in-band FEC so the peer
/// can rebuild a lost packet from the next one (#160). Opus packets are self-describing, so the peer's
/// decoder needs no signalling for any of this.
fn new_call_opus_encoder() -> Option<Encoder> {
    let mut enc = Encoder::new(SAMPLE_RATE, OpusChannels::Mono, opus::Application::Voip).ok()?;
    let _ = enc.set_bitrate(opus::Bitrate::Bits(32_000));
    let _ = enc.set_vbr(true);
    let _ = enc.set_complexity(10);
    let _ = enc.set_signal(opus::Signal::Voice);
    let _ = enc.set_max_bandwidth(opus::Bandwidth::Wideband);
    let _ = enc.set_inband_fec(true);
    let _ = enc.set_packet_loss_perc(10);
    Some(enc)
}

#[allow(clippy::too_many_arguments)]
fn run_media_loop(
    stop: Arc<AtomicBool>,
    mic_muted: Arc<AtomicBool>,
    cam_enabled: Arc<AtomicBool>,
    udp_rtp_sock: Option<Arc<tokio::net::UdpSocket>>,
    udp_rtcp_sock: Option<Arc<tokio::net::UdpSocket>>,
    fallback_sock: Option<Arc<UdpSocket>>,
    rtp_addr: String,
    rtcp_addr: String,
    from_uid_u32: u32,
    partner_uid_u32: u32,
    is_caller: bool,
    relay_token: u32,
    slot_idx: u16,
    is_video: bool,
    gui_tx: Option<crate::gui::GuiTx>,
    egui_ctx: Option<eframe::egui::Context>,
) {
    let (h264_tx, h264_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(120);
    let (cam_au_tx, cam_au_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(4);
    let video_synced = Arc::new(AtomicBool::new(false));
    let want_keyframe = Arc::new(AtomicBool::new(false));
    let mut decoder_active = false;
    let tex_key = if slot_idx == 0 {
        "call_remote_video".to_string()
    } else {
        format!("call_remote_video_{slot_idx}")
    };
    if slot_idx == 0 {
        reset_call_frame_slots();
    }
    let primary_codec = Arc::new(std::sync::atomic::AtomicU8::new(VideoCodec::H264.as_u8()));
    if let (Some(tx), Some(ctx)) = (gui_tx.clone(), egui_ctx.clone()) {
        let stop_v = stop.clone();
        let synced_v = video_synced.clone();
        let codec_v = primary_codec.clone();
        decoder_active = true;
        thread::spawn(move || {
            run_h264_ffmpeg_decoder(stop_v, h264_rx, tx, ctx, synced_v, tex_key, codec_v);
        });
    }
    let gui_tx_extra = gui_tx.clone();
    let egui_ctx_extra = egui_ctx.clone();
    if slot_idx == 0 {
        spawn_camera_capture_thread(
            stop.clone(),
            cam_enabled.clone(),
            want_keyframe.clone(),
            cam_au_tx,
            gui_tx,
            egui_ctx,
        );
    }
    let mut primary_asm = VideoAssembler::default();
    // Audio failures (no mic, unsupported format, device busy) no longer end the media loop: video and
    // RTCP keep running and the streams are retried / reopened by `CallAudioIo::poll_devices`.
    crate::audio::ensure_audio_device_owner();
    // Only the primary leg reports device switches in the status bar (group calls run one loop per leg).
    let mut audio_io = CallAudioIo::new(if slot_idx == 0 { gui_tx_extra.clone() } else { None });
    audio_io.open_input(false);
    audio_io.open_output();
    let mut encoder = new_call_opus_encoder();
    if encoder.is_none() {
        crate::voip_log::line("AUDIO", "opus encoder init failed; sending no audio");
    }
    let mut opus_rx = OpusRx::new();
    if opus_rx.is_none() {
        crate::voip_log::line("AUDIO", "opus decoder init failed; remote audio muted");
    }
    let mut enc_out = vec![0u8; 4000];

    let mut seq: u16 = 0;
    let mut ts: u32 = 0;
    let ssrc = if from_uid_u32 != 0 {
        from_uid_u32
    } else {
        0x5A41_4C4F
    };
    let rtp_sock_addr = rtp_addr.parse::<std::net::SocketAddr>().ok();
    let rtcp_sock_addr = rtcp_addr.parse::<std::net::SocketAddr>().ok();
    let mut last_rtcp = std::time::Instant::now() - Duration::from_secs(2);
    let mut last_rtp_tx = std::time::Instant::now();
    let mut last_video_tx = std::time::Instant::now();
    let mut vid_seq: u16 = 0;
    let mut vid_ts: u32 = 0;
    let mut vid_frame_no: u32 = 0;
    let mut vid_gop_pos: usize = 0;
    let mut vid_idr_parity: u8 = 0;
    clear_rtcp_inbox();
    // Reception stats for the peer's audio/video streams (they share one SSRC but have separate seq spaces),
    // and the last Sender Report seen (for LSR/DLSR in our report blocks).
    let mut rx_audio = RxStats::default();
    let mut rx_video = RxStats::default();
    let mut peer_ssrc: u32 = 0;
    let mut last_peer_sr: Option<(u32, std::time::Instant)> = None;
    let mut vid_pkts_tx: u32 = 0;
    let mut vid_octets_tx: u32 = 0;
    let mut wl = crate::voip_log::WireLog::new();
    // Send outcome counters + longest main-loop stall, reported as `TXST` every 5 s.
    let mut txs = TxStats::default();
    let mut last_txst = std::time::Instant::now();
    let mut last_iter = std::time::Instant::now();
    let mut max_loop_gap = Duration::ZERO;
    // Peer video that cannot be decoded yet (no SPS/IDR seen) or has a hole -> we ask for a keyframe (PLI).
    // `video_synced` is set by the decoder feeder when the first SPS/IDR access unit arrives.
    let mut pli_gap = false;
    let mut pli_sent: u32 = 0;
    let mut last_pli = std::time::Instant::now() - Duration::from_secs(10);
    crate::voip_log::line(
        "CALL",
        format!(
            "media start rtp={rtp_addr} rtcp={rtcp_addr} video={is_video} caller={is_caller} relay_token={} tx_video_pt={VIDEO_PT} tx_frag_pt={VIDEO_PT_FRAG} video_format=annexb-au tx_audio_pt=112 max_payload={RTP_MAX_PAYLOAD}",
            relay_token != 0
        ),
    );
    let vid_ssrc = ssrc;
    let srtp_ctx: Option<SrtpContext> = GROUP_SRTP_KEY
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .and_then(|(k, no_seq)| SrtpContext::from_ascii_key(&k, no_seq));
    let mut recent_vid_seqs: std::collections::VecDeque<(u32, u16)> =
        std::collections::VecDeque::with_capacity(64);
    let mut nego_seq: u32 = 1;
    let mut last_cam_idr: Option<Vec<u8>> = None;
    let mut last_shared_cam_seq: u64 = 0;
    let mut primary_video_ssrc: u32 = 0;
    let mut last_primary_vid_rx: Option<std::time::Instant> = None;
    let mut extra_vid_streams: Vec<ExtraVideoStream> = Vec::new();
    let mut room_partners: Vec<u32> = Vec::new();
    let mut tx_layer_byte: u8 = 0x00;
    if partner_uid_u32 != 0 && partner_uid_u32 != from_uid_u32 {
        room_partners.push(partner_uid_u32);
    }

    while !stop.load(Ordering::Relaxed) {
        audio_io.poll_devices();
        audio_io.pump_capture();
        let mut frame: Vec<f32> = audio_io.take_frame().unwrap_or_default();
        // Keep the RTP clock running with silence only when the mic is missing or stalled. With a live mic
        // the old 20 ms threshold fired on ordinary callback jitter and spliced zero frames (clicks) into
        // the voice stream.
        let silence_after = if audio_io.input.is_some() {
            Duration::from_millis(60)
        } else {
            Duration::from_millis(20)
        };
        if frame.is_empty() && last_rtp_tx.elapsed() >= silence_after {
            frame = vec![0.0_f32; FRAME_SAMPLES];
        }
        if frame.len() == FRAME_SAMPLES {
            last_rtp_tx = std::time::Instant::now();
            let gain = (MIC_GAIN_PERCENT.load(Ordering::Relaxed) as f32 / 100.0).clamp(0.0, 2.0);
            let mut peak = 0.0_f32;
            if mic_muted.load(Ordering::Relaxed) || gain <= 0.001 {
                frame.fill(0.0);
            } else {
                for s in &mut frame {
                    *s = (*s * gain).clamp(-1.0, 1.0);
                    peak = peak.max(s.abs());
                }
            }
            MIC_LEVEL_PERMILLE.store((peak * 1000.0).clamp(0.0, 1000.0) as u32, Ordering::Relaxed);
            mix_peer_bridge_audio(slot_idx, &mut frame);
            let enc_res = match encoder.as_mut() {
                Some(enc) => enc.encode_float(&frame, &mut enc_out).map_err(|e| e.to_string()),
                None => Err(String::new()),
            };
            let out = &enc_out;
            match enc_res {
                Ok(n) => {
                    let is_group_sfu = rtp_addr.ends_with(":3000") || rtcp_addr.ends_with(":3500");
                    let mut rtp_pkt = if is_group_sfu {
                        build_group_audio_rtp_packet(112, seq, ts, ssrc, ntp_now(), &out[..n])
                    } else {
                        let mut p = Vec::with_capacity(12 + n);
                        p.push(0x80); // V=2, P=0, X=0, CC=0
                        p.push(112); // payload type 112 (opus/16000/1)
                        p.extend_from_slice(&seq.to_be_bytes());
                        p.extend_from_slice(&ts.to_be_bytes());
                        p.extend_from_slice(&ssrc.to_be_bytes());
                        p.extend_from_slice(&out[..n]);
                        p
                    };
                    if is_group_sfu {
                        if let Some(ref srtp) = srtp_ctx {
                            srtp.crypt_rtp_packet(&mut rtp_pkt);
                        }
                    }

                    if let (Some(tsock), Some(target)) = (&udp_rtp_sock, rtp_sock_addr) {
                        if relay_token != 0 {
                            let type_byte: u8 = 0x03; // `ZRTPPacket::initZRTPPacketAudio` (`isRtcp=false`)
                            let mut wire = Vec::with_capacity(5 + rtp_pkt.len());
                            wire.push(type_byte);
                            wire.extend_from_slice(&relay_token.to_le_bytes());
                            wire.extend_from_slice(&rtp_pkt);
                            send_dgram(tsock, &wire, target, &mut txs);
                            wl.rtp(">", type_byte, wire.len(), &rtp_addr, &rtp_pkt);
                        } else {
                            send_dgram(tsock, &rtp_pkt, target, &mut txs);
                            wl.rtp(">", rtp_pkt[0], rtp_pkt.len(), &rtp_addr, &rtp_pkt);
                        }
                    } else if let Some(fsock) = &fallback_sock {
                        let _ = fsock.send_to(&rtp_pkt, &rtp_addr);
                    }
                    seq = seq.wrapping_add(1);
                    ts = ts.wrapping_add(FRAME_SAMPLES as u32);
                }
                Err(e) => {
                    if !e.is_empty() {
                        crate::voip_log::line("AUDIO", format!("opus encode error: {e}"));
                    }
                }
            }
        }

        // One Annex-B access unit per frame: `PT 97` when it fits `RTP_MAX_PAYLOAD`, else `PT 98` fragments
        // (see `packetize_zalo_au`); marker bit only on the last packet of the frame.
        // A PLI/FIR from the peer (RTCP inbox, or RTP socket if the relay mixes them) forces an immediate SPS+PPS+IDR.
        if (is_video || cam_enabled.load(Ordering::Relaxed))
            && last_video_tx.elapsed() >= Duration::from_millis(66)
        {
            last_video_tx = std::time::Instant::now();
            let cam_on = cam_enabled.load(Ordering::Relaxed);
            let force_kf = vid_frame_no == 0
                || vid_gop_pos >= H264_PSLICES.len()
                || vid_frame_no % VIDEO_IDR_INTERVAL_FRAMES == 0
                || want_keyframe.swap(false, Ordering::Relaxed);

            // Drain latest live webcam access unit if available (or read shared webcam stream for extra legs)
            let mut latest_cam_au: Option<Vec<u8>> = None;
            while let Ok(au) = cam_au_rx.try_recv() {
                if cam_on {
                    if au_has_idr(&au) {
                        last_cam_idr = Some(au.clone());
                    }
                    latest_cam_au = Some(au);
                }
            }
            if !cam_on {
                last_cam_idr = None;
            } else if latest_cam_au.is_none() && slot_idx > 0 {
                if let Ok(sh) = SHARED_CAM_H264.lock() {
                    if !sh.2.is_empty() {
                        last_cam_idr = Some(sh.2.clone());
                    }
                    if sh.0 != last_shared_cam_seq && !sh.1.is_empty() {
                        last_shared_cam_seq = sh.0;
                        latest_cam_au = Some(sh.1.clone());
                    }
                }
            }
            let au_opt = select_outbound_video_au(
                cam_on,
                latest_cam_au,
                last_cam_idr.is_some(),
                force_kf,
                &mut vid_gop_pos,
                &mut vid_idr_parity,
            );

            if let Some(au_bytes) = au_opt {
                let is_group_sfu = rtp_addr.ends_with(":3000") || rtcp_addr.ends_with(":3500");
                let payloads = packetize_zalo_au(&au_bytes, RTP_MAX_PAYLOAD);
                let last = payloads.len().saturating_sub(1);
                let pic_id = (vid_frame_no as u16).wrapping_add(1);
                let cur_ntp = ntp_now();
                for (i, (vpt, payload)) in payloads.iter().enumerate() {
                    let mut vpkt = if is_group_sfu {
                        build_group_video_rtp_packet(
                            *vpt,
                            i == last,
                            vid_seq,
                            vid_ts,
                            vid_ssrc,
                            pic_id,
                            tx_layer_byte,
                            cur_ntp,
                            payload,
                        )
                    } else {
                        build_rtp_packet(*vpt, i == last, vid_seq, vid_ts, vid_ssrc, payload)
                    };
                    if is_group_sfu {
                        if let Some(ref srtp) = srtp_ctx {
                            srtp.crypt_rtp_packet(&mut vpkt);
                        }
                    }
                    vid_seq = vid_seq.wrapping_add(1);
                    vid_pkts_tx = vid_pkts_tx.wrapping_add(1);
                    vid_octets_tx = vid_octets_tx.wrapping_add(payload.len() as u32);
                    if let (Some(tsock), Some(target)) = (&udp_rtp_sock, rtp_sock_addr) {
                        if relay_token != 0 {
                            let type_byte: u8 = 0x0D; // `ZRTPPacket::initZRTPPacketVideo` (`isRtcp=false`)
                            let mut wire = Vec::with_capacity(5 + vpkt.len());
                            wire.push(type_byte);
                            wire.extend_from_slice(&relay_token.to_le_bytes());
                            wire.extend_from_slice(&vpkt);
                            send_dgram(tsock, &wire, target, &mut txs);
                            wl.rtp(">", type_byte, wire.len(), &rtp_addr, &vpkt);
                        } else {
                            send_dgram(tsock, &vpkt, target, &mut txs);
                            wl.rtp(">", vpkt[0], vpkt.len(), &rtp_addr, &vpkt);
                        }
                    }
                }
                vid_frame_no = vid_frame_no.wrapping_add(1);
                vid_ts = vid_ts.wrapping_add(6000); // 90000 Hz / 15 fps
            }
        }
        if last_rtcp.elapsed() >= Duration::from_secs(2) {
            last_rtcp = std::time::Instant::now();
            if let (Some(ref rtcp_s), Some(target)) = (&udp_rtcp_sock, rtcp_sock_addr) {
                // LSR/DLSR of the peer's last SR (RFC 3550 6.4.1); DLSR is in 1/65536 s.
                let (lsr, dlsr) = match last_peer_sr {
                    Some((m, at)) => (m, (at.elapsed().as_secs_f64() * 65536.0) as u32),
                    None => (0, 0),
                };
                let mut pkts: Vec<(u8, Vec<u8>)> = Vec::new();
                // Audio: RR (`0x05` = `initZRTPPacketAudio` with `isRtcp=true`) from our audio SSRC.
                let mut rr = vec![0x80u8, 201, 0, 1];
                rr.extend_from_slice(&ssrc.to_be_bytes());
                if let Some(b) = rx_audio.block(peer_ssrc, lsr, dlsr) {
                    rr[0] = 0x81;
                    rr[2..4].copy_from_slice(&7u16.to_be_bytes());
                    rr.extend_from_slice(&b);
                }
                pkts.push((0x05, rr));
                // Video: SR + SDES + REMB (`0x0F` = `initZRTPPacketVideo` with `isRtcp=true`) from our video SSRC.
                if is_video || cam_enabled.load(Ordering::Relaxed) {
                    let sr = build_sender_report(
                        vid_ssrc,
                        ntp_now(),
                        vid_ts,
                        vid_pkts_tx,
                        vid_octets_tx,
                        rx_video.block(peer_ssrc, lsr, dlsr),
                    );
                    let mut c = sr;
                    c.extend_from_slice(&build_sdes_empty(vid_ssrc));
                    if peer_ssrc != 0 {
                        c.extend_from_slice(&build_remb(vid_ssrc, peer_ssrc, 1_500_000));
                    }
                    pkts.push((0x0F, c));
                }
                // Also send ZRTP IncallNegotiateInfo (`H264DecCapacityInfo(720, 30)`) on RTP socket
                if (is_video || cam_enabled.load(Ordering::Relaxed)) && relay_token != 0 {
                    if let (Some(tsock), Some(rtarget)) = (&udp_rtp_sock, rtp_sock_addr) {
                        let nego_pkt = build_zrtp_incall_negotiate_packet(
                            partner_uid_u32,
                            relay_token,
                            nego_seq,
                        );
                        nego_seq = nego_seq.wrapping_add(1);
                        send_dgram(tsock, &nego_pkt, rtarget, &mut txs);
                        if rtp_addr.ends_with(":3000") || rtcp_addr.ends_with(":3500") {
                            let lay_pkt = crate::call::build_zrtp_group_video_layers_packet(
                                from_uid_u32,
                                relay_token,
                                nego_seq,
                            );
                            nego_seq = nego_seq.wrapping_add(1);
                            send_dgram(tsock, &lay_pkt, rtarget, &mut txs);
                            if !room_partners.is_empty() {
                                let sub_pkt = crate::call::build_zrtp_group_subscribe_video_packet(
                                    from_uid_u32,
                                    relay_token,
                                    nego_seq,
                                    &room_partners,
                                );
                                nego_seq = nego_seq.wrapping_add(1);
                                send_dgram(tsock, &sub_pkt, rtarget, &mut txs);
                            }
                        }
                    }
                }
                let rtcp_sender = udp_rtp_sock.as_ref().unwrap_or(rtcp_s);
                for (rtcp_type, rtcp_pkt) in pkts {
                    if relay_token != 0 {
                        let mut wire = Vec::with_capacity(5 + rtcp_pkt.len());
                        wire.push(rtcp_type);
                        wire.extend_from_slice(&relay_token.to_le_bytes());
                        wire.extend_from_slice(&rtcp_pkt);
                        send_dgram(rtcp_sender, &wire, target, &mut txs);
                        if let Some(rtarget) = rtp_sock_addr {
                            if rtarget != target {
                                send_dgram(rtcp_sender, &wire, rtarget, &mut txs);
                            }
                        }
                        wl.rtcp(
                            ">",
                            crate::voip_log::Via::RtcpSock,
                            rtcp_type,
                            wire.len(),
                            &rtcp_addr,
                            &rtcp_pkt,
                        );
                    } else {
                        send_dgram(rtcp_sender, &rtcp_pkt, target, &mut txs);
                        wl.rtcp(
                            ">",
                            crate::voip_log::Via::RtcpSock,
                            rtcp_pkt[0],
                            rtcp_pkt.len(),
                            &rtcp_addr,
                            &rtcp_pkt,
                        );
                    }
                }
            }
        }

        let mut incoming_dgrams: Vec<(crate::voip_log::Via, String, Vec<u8>)> = drain_rtcp_inbox()
            .into_iter()
            .map(|w| (crate::voip_log::Via::RtcpSock, rtcp_addr.clone(), w))
            .collect();
        let mut buf = [0u8; 4000];
        for _ in 0..64 {
            let recv_info = if let Some(tsock) = &udp_rtp_sock {
                tsock.try_recv_from(&mut buf).ok()
            } else if let Some(fsock) = &fallback_sock {
                fsock.recv_from(&mut buf).ok()
            } else {
                None
            };
            let Some((n, peer)) = recv_info else {
                break;
            };
            incoming_dgrams.push((
                crate::voip_log::Via::RtpSock,
                peer.to_string(),
                buf[..n].to_vec(),
            ));
        }
        for (via, peer_s, raw_pkt) in incoming_dgrams {
            let n = raw_pkt.len();
            // Parse `CMD_ZAVI_ROOM_UPDATED` (`0x02 0x7E ... cmd=0x0032` at `0x0092B922` in `ZaloCall.exe`)
            if n >= 29
                && matches!(raw_pkt[0], 0x01 | 0x02)
                && matches!(raw_pkt[1], 0x00 | 0x7E)
                && u16::from_le_bytes([raw_pkt[18], raw_pkt[19]]) == 0x0032
            {
                let res_code =
                    i32::from_le_bytes([raw_pkt[21], raw_pkt[22], raw_pkt[23], raw_pkt[24]]);
                if res_code == 0 {
                    let mut idx = 25usize;
                    let mut added = false;
                    while idx + 4 <= n {
                        let p_uid = u32::from_le_bytes([
                            raw_pkt[idx],
                            raw_pkt[idx + 1],
                            raw_pkt[idx + 2],
                            raw_pkt[idx + 3],
                        ]);
                        idx += 4;
                        if p_uid != 0 && p_uid != from_uid_u32 && !room_partners.contains(&p_uid) {
                            room_partners.push(p_uid);
                            added = true;
                        }
                    }
                    crate::call::trace_line(
                        "ZRTP",
                        format!("CMD_ZAVI_ROOM_UPDATED partners={room_partners:?}"),
                    );
                    if (added || !room_partners.is_empty()) && relay_token != 0 {
                        if let (Some(tsock), Some(rtarget)) = (&udp_rtp_sock, rtp_sock_addr) {
                            let sub_pkt = crate::call::build_zrtp_group_subscribe_video_packet(
                                from_uid_u32,
                                relay_token,
                                nego_seq,
                                &room_partners,
                            );
                            nego_seq = nego_seq.wrapping_add(1);
                            send_dgram(tsock, &sub_pkt, rtarget, &mut txs);
                        }
                        want_keyframe.store(true, Ordering::Relaxed);
                    }
                }
                continue;
            }
            // Parse group SFU `cmd = 0x0020` control packets (`0x00924325` in `ZaloCall.exe`):
            // - `sub_cmd = 0x0C` (spatial layers announcement from a partner or our own echo)
            // - `sub_cmd = 0x0D` (video subscription request from a partner or our own echo)
            if n >= 21
                && matches!(raw_pkt[0], 0x01 | 0x02)
                && raw_pkt[1] == 0x01
                && u16::from_le_bytes([raw_pkt[18], raw_pkt[19]]) == 0x0020
            {
                let sub_cmd_20 = raw_pkt[20];
                let sender_uid =
                    u32::from_le_bytes([raw_pkt[10], raw_pkt[11], raw_pkt[12], raw_pkt[13]]);
                if sender_uid != 0
                    && sender_uid != from_uid_u32
                    && !room_partners.contains(&sender_uid)
                {
                    room_partners.push(sender_uid);
                }
                if sub_cmd_20 == 0x0C
                    && sender_uid != 0
                    && sender_uid != from_uid_u32
                    && relay_token != 0
                {
                    // Partner just announced video spatial layers: immediately subscribe to their video!
                    if let (Some(tsock), Some(rtarget)) = (&udp_rtp_sock, rtp_sock_addr) {
                        let sub_pkt = crate::call::build_zrtp_group_subscribe_video_packet(
                            from_uid_u32,
                            relay_token,
                            nego_seq,
                            &room_partners,
                        );
                        nego_seq = nego_seq.wrapping_add(1);
                        send_dgram(tsock, &sub_pkt, rtarget, &mut txs);
                    }
                } else if sub_cmd_20 == 0x0D && sender_uid != from_uid_u32 {
                    // Parse requested quality_id for our UID (`0x009246DD` in `ZaloCall.exe`):
                    // payload @ 21: `[u16_len][count: u8]([uid: u32 LE][quality_id: u8])*`
                    if n >= 24 {
                        let cnt = raw_pkt[23] as usize;
                        let mut off = 24usize;
                        for _ in 0..cnt {
                            if off + 5 <= n {
                                let req_uid = u32::from_le_bytes([
                                    raw_pkt[off],
                                    raw_pkt[off + 1],
                                    raw_pkt[off + 2],
                                    raw_pkt[off + 3],
                                ]);
                                let req_q = raw_pkt[off + 4];
                                off += 5;
                                if (req_uid == from_uid_u32 || cnt == 1) && req_q != 0xFF {
                                    tx_layer_byte = (req_q << 4) | (req_q & 0x0F);
                                }
                            }
                        }
                    }
                    // A partner subscribed to our video stream: force an immediate IDR keyframe!
                    want_keyframe.store(true, Ordering::Relaxed);
                }
                continue;
            }
            if unwrap_zalo_relay_rtp(&raw_pkt).is_none() {
                wl.unknown(via, n, &peer_s, &raw_pkt);
            }
            if let Some(inner_rtp) = unwrap_zalo_relay_rtp(&raw_pkt) {
                // RTCP (RFC 5761 range 200..=207): react to PLI / FIR by forcing a keyframe.
                if matches!(inner_rtp.get(1), Some(b) if (200..=207).contains(b)) {
                    if let Some(m) = sr_middle_ntp(inner_rtp) {
                        last_peer_sr = Some((m, std::time::Instant::now()));
                    }
                    if wl.rtcp("<", via, raw_pkt[0], n, &peer_s, inner_rtp) {
                        want_keyframe.store(true, Ordering::Relaxed);
                        crate::call::trace_line(
                            "RTCP<",
                            format!("from={peer_s} PLI/FIR -> force IDR"),
                        );
                    }
                    continue;
                }
                let pt = inner_rtp.get(1).map(|b| b & 0x7F).unwrap_or(0);
                wl.rtp("<", raw_pkt[0], n, &peer_s, inner_rtp);
                let parsed_h = crate::voip_log::parse_rtp(inner_rtp);
                if is_video_pt(pt) || raw_pkt[0] == 0x0E {
                    if let Some(ref h) = parsed_h {
                        let key = (h.ssrc, h.seq);
                        if recent_vid_seqs.contains(&key) {
                            continue;
                        }
                        if recent_vid_seqs.len() >= 64 {
                            recent_vid_seqs.pop_front();
                        }
                        recent_vid_seqs.push_back(key);
                    }
                }
                if let Some(ref h) = parsed_h {
                    if pt == 112 {
                        rx_audio.update(h.seq);
                        peer_ssrc = h.ssrc;
                    } else if is_video_pt(pt) {
                        if rx_video.update(h.seq) {
                            pli_gap = true; // hole in the peer's video: ask for a keyframe
                        }
                        peer_ssrc = h.ssrc;
                    }
                }
                static LOGGED_RX: std::sync::atomic::AtomicUsize =
                    std::sync::atomic::AtomicUsize::new(0);
                let cnt = LOGGED_RX.fetch_add(1, Ordering::Relaxed);
                if cnt < 16 || cnt % 100 == 0 {
                    crate::call::trace_line(
                        "RTP<",
                        format!("from={peer_s} len={n} outer=0x{:02x} pt={pt}", raw_pkt[0]),
                    );
                }
                let is_group_sfu = rtp_addr.ends_with(":3000") || rtcp_addr.ends_with(":3500");
                if pt == 112 {
                    let dec_payload: Option<Vec<u8>> = if is_group_sfu {
                        if let Some(ref srtp) = srtp_ctx {
                            srtp.decrypt_rtp_payload(inner_rtp)
                        } else {
                            extract_rtp_opus_payload(inner_rtp).map(|s| s.to_vec())
                        }
                    } else {
                        extract_rtp_opus_payload(inner_rtp).map(|s| s.to_vec())
                    };
                    if let (Some(payload), Some(rx)) = (dec_payload.as_deref(), opus_rx.as_mut()) {
                        let hdr = parsed_h.as_ref().map(|h| (h.ssrc, h.seq));
                        let mut r_peak = 0.0_f32;
                        rx.on_packet(hdr, payload, |pcm| {
                            r_peak = pcm.iter().fold(r_peak, |m, v| m.max(v.abs()));
                            push_peer_bridge_audio(slot_idx, pcm);
                            audio_io.play(pcm);
                        });
                        REMOTE_AUDIO_ACTIVE.store(r_peak > 0.025, Ordering::Relaxed);
                    }
                } else if is_video_pt(pt) || raw_pkt[0] == 0x0E {
                    let pkt_ssrc = parsed_h.as_ref().map(|h| h.ssrc).unwrap_or(0);
                    let dec_vid_payload: Option<Vec<u8>> = if is_group_sfu {
                        if let Some(ref srtp) = srtp_ctx {
                            srtp.decrypt_rtp_payload(inner_rtp)
                        } else {
                            extract_rtp_opus_payload(inner_rtp).map(|s| s.to_vec())
                        }
                    } else {
                        extract_rtp_opus_payload(inner_rtp).map(|s| s.to_vec())
                    };
                    if primary_video_ssrc == 0 || pkt_ssrc == 0 || pkt_ssrc == primary_video_ssrc {
                        if pkt_ssrc != 0 {
                            primary_video_ssrc = pkt_ssrc;
                        }
                        last_primary_vid_rx = Some(std::time::Instant::now());
                        let codec_now = video_codec_for_pt(pt).as_u8();
                        if primary_codec.swap(codec_now, Ordering::Relaxed) != codec_now {
                            primary_asm = VideoAssembler::default();
                        }
                        if let Some(payload) = dec_vid_payload.as_deref() {
                            let seq = parsed_h.as_ref().map(|h| h.seq);
                            if depacketize_h264(payload, seq, &mut primary_asm, &h264_tx) {
                                pli_gap = true;
                            }
                        }
                    } else if slot_idx == 0 {
                        let stream_pos = extra_vid_streams.iter().position(|v| v.ssrc == pkt_ssrc);
                        let idx = if let Some(pos) = stream_pos {
                            Some(pos)
                        } else if extra_vid_streams.len() < 5 {
                            if let (Some(tx), Some(ctx)) =
                                (gui_tx_extra.clone(), egui_ctx_extra.clone())
                            {
                                let stream_num = extra_vid_streams.len() + 1;
                                let tex_key = format!("call_remote_video_{stream_num}");
                                let tex_key_cl = tex_key.clone();
                                let (tx_n, rx_n) = std::sync::mpsc::sync_channel::<Vec<u8>>(64);
                                let stop_vn = stop.clone();
                                let synced_vn = Arc::new(AtomicBool::new(false));
                                let codec_n = Arc::new(std::sync::atomic::AtomicU8::new(
                                    video_codec_for_pt(pt).as_u8(),
                                ));
                                let codec_vn = codec_n.clone();
                                thread::spawn(move || {
                                    run_h264_ffmpeg_decoder(
                                        stop_vn, rx_n, tx, ctx, synced_vn, tex_key_cl, codec_vn,
                                    );
                                });
                                extra_vid_streams.push(ExtraVideoStream {
                                    ssrc: pkt_ssrc,
                                    tex_key,
                                    asm: VideoAssembler::default(),
                                    tx: tx_n,
                                    codec: codec_n,
                                    last_rx: None,
                                });
                                Some(extra_vid_streams.len() - 1)
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        if let Some(stream) = idx.and_then(|i| extra_vid_streams.get_mut(i)) {
                            if let Some(payload) = dec_vid_payload.as_deref() {
                                stream.last_rx = Some(std::time::Instant::now());
                                stream
                                    .codec
                                    .store(video_codec_for_pt(pt).as_u8(), Ordering::Relaxed);
                                let seq = parsed_h.as_ref().map(|h| h.seq);
                                depacketize_h264(payload, seq, &mut stream.asm, &stream.tx);
                            }
                        }
                    }
                }
            }
        }
        // Clear frozen remote video texture if a peer stops sending video RTP for > 1.8s (camera turned off)
        if let Some(t) = last_primary_vid_rx {
            if t.elapsed() >= Duration::from_millis(1800) {
                last_primary_vid_rx = None;
                let pri_key = if slot_idx == 0 {
                    "call_remote_video".to_string()
                } else {
                    format!("call_remote_video_{slot_idx}")
                };
                emit_sticker_image_failed(&gui_tx_extra, pri_key);
            }
        }
        for stream in &mut extra_vid_streams {
            if let Some(t) = stream.last_rx {
                if t.elapsed() >= Duration::from_millis(1800) {
                    stream.last_rx = None;
                    emit_sticker_image_failed(&gui_tx_extra, stream.tex_key.clone());
                }
            }
        }
        wl.tick();
        // Live log (call at 18:28 UTC): the peer sent only P frames, no SPS/IDR ever arrived, ffmpeg printed
        // "non-existing PPS 0 referenced" for all of them and decoded 0 frames; we never sent a PLI back.
        // Also when our side is audio-only or our camera is off: the peer may turn its camera on at any
        // time and its video is undecodable until a keyframe arrives (#170 part 2).
        if (is_video || cam_enabled.load(Ordering::Relaxed) || rx_video.started)
            && decoder_active
            && (rx_video.started || rx_audio.started)
            && peer_ssrc != 0
            && (!video_synced.load(Ordering::Relaxed) || pli_gap)
            && last_pli.elapsed() >= Duration::from_millis(500)
        {
            last_pli = std::time::Instant::now();
            pli_gap = false;
            if let (Some(ref rtcp_s), Some(target)) = (&udp_rtcp_sock, rtcp_sock_addr) {
                let rtcp_sender = udp_rtp_sock.as_ref().unwrap_or(rtcp_s);
                // Compound packet: empty RR first (RFC 3550 6.1), then the PLI.
                let mut pkt = vec![0x80u8, 201, 0, 1];
                pkt.extend_from_slice(&ssrc.to_be_bytes());
                pkt.extend_from_slice(&build_pli(ssrc, peer_ssrc));
                if relay_token != 0 {
                    let rtcp_type: u8 = 0x0F; // `ZRTPPacket::initZRTPPacketVideo` (`isRtcp=true`)
                    let mut wire = Vec::with_capacity(5 + pkt.len());
                    wire.push(rtcp_type);
                    wire.extend_from_slice(&relay_token.to_le_bytes());
                    wire.extend_from_slice(&pkt);
                    send_dgram(rtcp_sender, &wire, target, &mut txs);
                    if let Some(rtarget) = rtp_sock_addr {
                        if rtarget != target {
                            send_dgram(rtcp_sender, &wire, rtarget, &mut txs);
                        }
                    }
                    wl.rtcp(
                        ">",
                        crate::voip_log::Via::RtcpSock,
                        rtcp_type,
                        wire.len(),
                        &rtcp_addr,
                        &pkt,
                    );
                } else {
                    send_dgram(rtcp_sender, &pkt, target, &mut txs);
                    wl.rtcp(
                        ">",
                        crate::voip_log::Via::RtcpSock,
                        pkt[0],
                        pkt.len(),
                        &rtcp_addr,
                        &pkt,
                    );
                }
                pli_sent += 1;
            }
        }
        let gap = last_iter.elapsed();
        last_iter = std::time::Instant::now();
        if gap > max_loop_gap {
            max_loop_gap = gap;
        }
        if last_txst.elapsed() >= Duration::from_secs(5) {
            last_txst = std::time::Instant::now();
            let (underruns, trims, queued_ms) = audio_io.playout_stats();
            let (concealed, fec, dec_err) = opus_rx
                .as_ref()
                .map(|r| (r.concealed, r.fec_recovered, r.decode_errors))
                .unwrap_or((0, 0, 0));
            crate::voip_log::line(
                "TXST",
                format!(
                    "sent_ok={} would_block={} short={} err={} last_err={} max_loop_gap_ms={} pli_sent={} video_synced={} vid_au_dropped={} playout_underruns={underruns} playout_trims={trims} playout_ms={queued_ms} opus_plc={concealed} opus_fec={fec} opus_dec_err={dec_err} mic={}",
                    txs.ok,
                    txs.would_block,
                    txs.short,
                    txs.err,
                    txs.last_err.as_deref().unwrap_or("-"),
                    max_loop_gap.as_millis(),
                    pli_sent,
                    video_synced.load(Ordering::Relaxed),
                    primary_asm.dropped_aus,
                    audio_io.input.as_ref().map(|i| i.name.as_str()).unwrap_or("-")
                ),
            );
            max_loop_gap = Duration::ZERO;
        }
        thread::sleep(Duration::from_millis(5));
    }
    crate::voip_log::line("CALL", "media stop");
    drop(audio_io);
}

/// Additional remote video stream (group calls, or a second SSRC in a 1:1 call).
struct ExtraVideoStream {
    ssrc: u32,
    tex_key: String,
    asm: VideoAssembler,
    tx: std::sync::mpsc::SyncSender<Vec<u8>>,
    codec: Arc<std::sync::atomic::AtomicU8>,
    last_rx: Option<std::time::Instant>,
}

/// Reassemble RFC 6184 H.264 RTP payloads (Single NAL 1..23, STAP-A 24, FU-A 28) into Annex-B (`00 00 00 01`) byte stream.
fn depacketize_rfc6184_h264(
    payload: &[u8],
    fu_a_buf: &mut Vec<u8>,
    h264_tx: &std::sync::mpsc::SyncSender<Vec<u8>>,
) {
    if payload.is_empty() {
        return;
    }
    let nal_type = payload[0] & 0x1F;
    match nal_type {
        1..=23 => {
            let mut annexb = Vec::with_capacity(4 + payload.len());
            annexb.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            annexb.extend_from_slice(payload);
            let _ = h264_tx.try_send(annexb);
        }
        24 => {
            // STAP-A: multiple NAL units prefixed by u16 BE length
            let mut idx = 1usize;
            let mut annexb = Vec::new();
            while idx + 2 <= payload.len() {
                let sz = u16::from_be_bytes([payload[idx], payload[idx + 1]]) as usize;
                idx += 2;
                if sz > 0 && idx + sz <= payload.len() {
                    annexb.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
                    annexb.extend_from_slice(&payload[idx..idx + sz]);
                    idx += sz;
                } else {
                    break;
                }
            }
            if !annexb.is_empty() {
                let _ = h264_tx.try_send(annexb);
            }
        }
        28 if payload.len() >= 2 => {
            let fu_ind = payload[0];
            let fu_hdr = payload[1];
            let start_bit = (fu_hdr & 0x80) != 0;
            let end_bit = (fu_hdr & 0x40) != 0;
            let orig_nal_hdr = (fu_ind & 0xE0) | (fu_hdr & 0x1F);
            if start_bit {
                fu_a_buf.clear();
                fu_a_buf.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, orig_nal_hdr]);
                fu_a_buf.extend_from_slice(&payload[2..]);
            } else if !fu_a_buf.is_empty() {
                fu_a_buf.extend_from_slice(&payload[2..]);
                if end_bit {
                    let completed = std::mem::take(fu_a_buf);
                    let _ = h264_tx.try_send(completed);
                }
            }
        }
        _ => {}
    }
}

/// Access Unit Delimiter NAL (`primary_pic_type=7`), written before every access unit sent to ffmpeg.
const H264_AUD: &[u8] = &[0, 0, 0, 1, 0x09, 0xf0];

/// Spawn a headless `ffmpeg` pipe to decode incoming H.264 Annex-B NAL units into `480×360` RGBA frames.
/// Trim black letterbox/pillarbox borders added by `ffmpeg pad` so the returned RGBA buffer
/// has the exact aspect ratio of the active video content with zero black bars.
fn trim_black_borders(rgba: &[u8], w: usize, h: usize) -> (usize, usize, Vec<u8>) {
    if rgba.len() < w * h * 4 || w < 16 || h < 16 {
        return (w, h, rgba.to_vec());
    }
    let is_non_black = |x: usize, y: usize| -> bool {
        let idx = (y * w + x) * 4;
        rgba[idx] > 4 || rgba[idx + 1] > 4 || rgba[idx + 2] > 4
    };
    let mid_y = h / 2;
    let y1 = h / 4;
    let y2 = (h * 3) / 4;
    let mut left = 0usize;
    while left < w / 2
        && !is_non_black(left, mid_y)
        && !is_non_black(left, y1)
        && !is_non_black(left, y2)
    {
        left += 1;
    }
    let mut right = w;
    while right > w / 2
        && !is_non_black(right - 1, mid_y)
        && !is_non_black(right - 1, y1)
        && !is_non_black(right - 1, y2)
    {
        right -= 1;
    }
    let mid_x = w / 2;
    let x1 = w / 4;
    let x2 = (w * 3) / 4;
    let mut top = 0usize;
    while top < h / 2
        && !is_non_black(mid_x, top)
        && !is_non_black(x1, top)
        && !is_non_black(x2, top)
    {
        top += 1;
    }
    let mut bottom = h;
    while bottom > h / 2
        && !is_non_black(mid_x, bottom - 1)
        && !is_non_black(x1, bottom - 1)
        && !is_non_black(x2, bottom - 1)
    {
        bottom -= 1;
    }
    let sym_x = left.min(w.saturating_sub(right));
    let sym_y = top.min(h.saturating_sub(bottom));
    if sym_x < 4 && sym_y < 4 {
        return (w, h, rgba.to_vec());
    }
    let cw = w.saturating_sub(sym_x * 2).max(16);
    let ch = h.saturating_sub(sym_y * 2).max(16);
    let mut out = Vec::with_capacity(cw * ch * 4);
    for y in sym_y..(sym_y + ch) {
        let row_start = (y * w + sym_x) * 4;
        let row_end = row_start + cw * 4;
        out.extend_from_slice(&rgba[row_start..row_end]);
    }
    (cw, ch, out)
}

/// Access units dropped while waiting for a keyframe after which decoding is attempted anyway (the stream
/// may use intra refresh / non-IDR I frames that never carry NAL type 5), provided parameter sets are known.
const VDEC_FORCE_SYNC_AFTER: u64 = 90;

/// Decode one incoming video stream through a headless `ffmpeg` child (`-f h264|hevc` on stdin,
/// 640x480 RGBA on stdout) and publish frames as texture `tex_key`.
///
/// `codec` is set by the media loop from the payload type; a change restarts ffmpeg with the matching
/// demuxer. `synced` is cleared while no decodable keyframe has been fed (the media loop sends PLI then).
fn run_h264_ffmpeg_decoder(
    stop: Arc<AtomicBool>,
    h264_rx: std::sync::mpsc::Receiver<Vec<u8>>,
    gui_tx: VideoFrameTx,
    egui_ctx: eframe::egui::Context,
    synced: Arc<AtomicBool>,
    tex_key: String,
    codec: Arc<std::sync::atomic::AtomicU8>,
) {
    use std::io::{Read, Write};
    use std::process::{Child, Stdio};
    use std::sync::atomic::AtomicU64;

    const VID_W: usize = 640;
    const VID_H: usize = 480;
    const FRAME_BYTES: usize = VID_W * VID_H * 4;

    fn spawn_ffmpeg_video_child(codec: VideoCodec) -> Option<Child> {
        let mut cmd = ffmpeg_command();
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "warning",
            "-flags",
            "low_delay",
            "-probesize",
            "32",
            "-analyzeduration",
            "0",
            "-f",
            codec.ffmpeg_format(),
            "-i",
            "pipe:0",
            "-vf",
            "scale=640:480:force_original_aspect_ratio=decrease:flags=lanczos,pad=640:480:(ow-iw)/2:(oh-ih)/2:black",
            "-fps_mode",
            "passthrough",
            "-pix_fmt",
            "rgba",
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

        match cmd.spawn() {
            Ok(c) => Some(c),
            Err(e) => {
                crate::voip_log::line("VDEC", format!("ffmpeg spawn failed: {e}"));
                None
            }
        }
    }

    let decoded_counter = Arc::new(AtomicU64::new(0));
    let mut params = ParamSets::default();
    let mut spawn_failures = 0u32;
    // Access unit that triggered a restart (codec switch); fed first to the new child.
    let mut carry: Option<Vec<u8>> = None;
    while !stop.load(Ordering::Relaxed) {
        synced.store(false, Ordering::Relaxed);
        let cur_codec = VideoCodec::from_u8(codec.load(Ordering::Relaxed));
        let Some(mut child) = spawn_ffmpeg_video_child(cur_codec) else {
            // ffmpeg missing or transient spawn failure: retry a few times instead of giving up on
            // remote video for the rest of the call.
            spawn_failures += 1;
            if spawn_failures > 5 {
                return;
            }
            thread::sleep(Duration::from_secs(2));
            continue;
        };
        crate::voip_log::line(
            "VDEC",
            format!("ffmpeg decoder started codec={cur_codec:?} key={tex_key}"),
        );
        let Some(mut stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return;
        };
        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return;
        };
        spawn_ffmpeg_stderr_logger("VDEC", child.stderr.take());

        let stop_reader = stop.clone();
        let gui_tx_r = gui_tx.clone();
        let egui_ctx_r = egui_ctx.clone();
        let tex_key_r = tex_key.clone();
        let dec_cnt_r = decoded_counter.clone();
        let reader_handle = thread::spawn(move || {
            let mut raw_frame = vec![0u8; FRAME_BYTES];
            while !stop_reader.load(Ordering::Relaxed) {
                if stdout.read_exact(&mut raw_frame).is_ok() {
                    let total_dec = dec_cnt_r.fetch_add(1, Ordering::Relaxed) + 1;
                    if total_dec == 1 || total_dec % 100 == 0 {
                        crate::voip_log::line("VDEC", format!("decoded frame #{total_dec}"));
                    }
                    let (cw, ch, cropped) = trim_black_borders(&raw_frame, VID_W, VID_H);
                    if cropped.len() < cw * ch * 4 {
                        continue;
                    }
                    let color_img =
                        eframe::egui::ColorImage::from_rgba_unmultiplied([cw, ch], &cropped);
                    emit_sticker_image_ready(
                        &gui_tx_r,
                        &egui_ctx_r,
                        tex_key_r.clone(),
                        color_img,
                    );
                } else {
                    break;
                }
            }
        });

        let mut fed = 0u64;
        let mut dropped = 0u64;
        let mut last_seen_dec = decoded_counter.load(Ordering::Relaxed);
        let mut fed_without_decode = 0u64;
        let mut restart_decoder = false;

        while !stop.load(Ordering::Relaxed) {
            let nal = if let Some(au) = carry.take() {
                au
            } else {
                match h264_rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(nal) => nal,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        restart_decoder = false;
                        break;
                    }
                }
            };
            let want_codec = VideoCodec::from_u8(codec.load(Ordering::Relaxed));
            if want_codec != cur_codec {
                crate::voip_log::line(
                    "VDEC",
                    format!("codec changed {cur_codec:?} -> {want_codec:?}, restarting ffmpeg"),
                );
                params.clear();
                carry = Some(nal);
                restart_decoder = true;
                break;
            }
            let prepared = prepare_video_au(cur_codec, &nal, &mut params);
            if !synced.load(Ordering::Relaxed) {
                let can_start = prepared.is_key && params.complete(cur_codec);
                let forced = !can_start
                    && dropped >= VDEC_FORCE_SYNC_AFTER
                    && params.complete(cur_codec);
                if can_start || forced {
                    synced.store(true, Ordering::Relaxed);
                    last_seen_dec = decoded_counter.load(Ordering::Relaxed);
                    fed_without_decode = 0;
                    crate::voip_log::line(
                        "VDEC",
                        format!(
                            "first {} access unit after {dropped} undecodable ones ({} bytes)",
                            if forced { "non-keyframe (forced)" } else { "keyframe" },
                            prepared.data.len()
                        ),
                    );
                    dropped = 0;
                } else {
                    dropped += 1;
                    if dropped == 1 || dropped % 100 == 0 {
                        crate::voip_log::line(
                            "VDEC",
                            format!(
                                "waiting for keyframe + parameter sets, dropped {dropped} access units (params_known={})",
                                params.complete(cur_codec)
                            ),
                        );
                    }
                    continue;
                }
            }

            let cur_dec = decoded_counter.load(Ordering::Relaxed);
            if cur_dec > last_seen_dec {
                last_seen_dec = cur_dec;
                fed_without_decode = 0;
            } else {
                fed_without_decode += 1;
                if fed_without_decode >= 22 {
                    crate::voip_log::line(
                        "VDEC",
                        format!("decoder stalled ({fed_without_decode} AUs with 0 output frames), requesting PLI & restarting ffmpeg"),
                    );
                    synced.store(false, Ordering::Relaxed);
                    restart_decoder = true;
                    break;
                }
            }

            // Write the access unit followed by an AUD so ffmpeg's parser knows the access unit is
            // complete and emits the frame immediately.
            if stdin.write_all(&prepared.data).is_err() || stdin.write_all(cur_codec.aud()).is_err() {
                crate::voip_log::line(
                    "VDEC",
                    format!("ffmpeg stdin closed after {fed} access units"),
                );
                restart_decoder = true;
                break;
            }
            let _ = stdin.flush();
            fed += 1;
            if fed == 1 || fed % 100 == 0 {
                crate::voip_log::line("VDEC", format!("fed {fed} access units to ffmpeg"));
            }
        }

        drop(stdin);
        let _ = child.kill();
        let _ = child.wait();
        let _ = reader_handle.join();
        if !restart_decoder || stop.load(Ordering::Relaxed) {
            break;
        }
    }
    crate::voip_log::line(
        "VDEC",
        format!(
            "decoder stop, {} frames decoded",
            decoded_counter.load(Ordering::Relaxed)
        ),
    );
}

/// Play a pleasant, zero-latency Zalo-style two-tone notification chime (`E5` -> `B5`) via a warm background thread.
pub fn play_notification_chime() {
    static CHIME_TX: std::sync::OnceLock<std::sync::mpsc::SyncSender<()>> =
        std::sync::OnceLock::new();
    let tx = CHIME_TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<()>(1);
        thread::spawn(move || {
            crate::audio::ensure_audio_device_owner();
            let host = cpal::default_host();
            while rx.recv().is_ok() {
                let Some(out_dev) = host.default_output_device() else {
                    continue;
                };
                let Ok(cfg) = out_dev.default_output_config() else {
                    continue;
                };
                let sr = cfg.sample_rate().0 as f32;
                let ch = cfg.channels() as usize;
                let stream_cfg: cpal::StreamConfig = cfg.into();
                let sample_idx = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let idx_cl = sample_idx.clone();
                let total_samples = (sr * 0.21) as usize;
                let split_sample = (sr * 0.075) as usize;

                if let Ok(stream) = out_dev.build_output_stream(
                    &stream_cfg,
                    move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                        for frame in data.chunks_mut(ch) {
                            let i = idx_cl.fetch_add(1, Ordering::Relaxed);
                            let val = if i < total_samples {
                                let t = i as f32 / sr;
                                let (freq, local_t, dur) = if i < split_sample {
                                    (659.25_f32, t, 0.075_f32)
                                } else {
                                    (987.77_f32, (i - split_sample) as f32 / sr, 0.135_f32)
                                };
                                let env = ((local_t / 0.005).min(1.0))
                                    * (1.0 - (local_t / dur).clamp(0.0, 1.0)).powi(2);
                                let fundamental = (2.0 * std::f32::consts::PI * freq * t).sin();
                                let harmonic =
                                    (2.0 * std::f32::consts::PI * (freq * 2.0) * t).sin() * 0.25;
                                (fundamental + harmonic) * 0.20 * env
                            } else {
                                0.0
                            };
                            for s in frame.iter_mut() {
                                *s = val;
                            }
                        }
                    },
                    |_| {},
                    None,
                ) {
                    if stream.play().is_ok() {
                        thread::sleep(Duration::from_millis(220));
                    }
                }
            }
        });
        tx
    });
    let _ = tx.try_send(());
}

#[cfg(test)]
mod call_media_tests {
    use super::*;

    fn opus_packets(n: usize, frame: usize) -> Vec<Vec<u8>> {
        let mut enc = new_call_opus_encoder().expect("encoder");
        (0..n)
            .map(|k| {
                let pcm: Vec<f32> = (0..frame)
                    .map(|i| {
                        let t = (k * frame + i) as f32 / SAMPLE_RATE as f32;
                        (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.3
                    })
                    .collect();
                let mut out = vec![0u8; 4000];
                let len = enc.encode_float(&pcm, &mut out).expect("encode");
                out.truncate(len);
                out
            })
            .collect()
    }

    #[test]
    fn audio_seq_action_cases() {
        assert_eq!(audio_seq_action(None, 7), AudioSeqAction::Decode);
        assert_eq!(audio_seq_action(Some(7), 7), AudioSeqAction::Decode);
        assert_eq!(audio_seq_action(Some(7), 6), AudioSeqAction::Drop);
        assert_eq!(audio_seq_action(Some(7), 9), AudioSeqAction::ConcealThenDecode(2));
        assert_eq!(audio_seq_action(Some(65535), 1), AudioSeqAction::ConcealThenDecode(2));
        assert_eq!(audio_seq_action(Some(7), 500), AudioSeqAction::Decode);
        assert_eq!(audio_seq_action(Some(40000), 7), AudioSeqAction::Decode);
    }

    #[test]
    fn opus_rx_decodes_40ms_packets() {
        // The old fixed 320-sample buffer rejected every packet longer than 20 ms.
        let pkts = opus_packets(3, FRAME_SAMPLES * 2);
        let mut rx = OpusRx::new().expect("decoder");
        let mut total = 0usize;
        for (i, p) in pkts.iter().enumerate() {
            rx.on_packet(Some((1, i as u16)), p, |pcm| total += pcm.len());
        }
        assert_eq!(total, 3 * FRAME_SAMPLES * 2);
        assert_eq!(rx.decode_errors, 0);
    }

    #[test]
    fn opus_rx_conceals_lost_packets_and_drops_late_ones() {
        let pkts = opus_packets(6, FRAME_SAMPLES);
        let mut rx = OpusRx::new().expect("decoder");
        let mut total = 0usize;
        // seq 0, 1, then 4 (2 and 3 lost), then the late 3, then 5.
        for seq in [0u16, 1, 4, 3, 5] {
            rx.on_packet(Some((9, seq)), &pkts[seq as usize], |pcm| total += pcm.len());
        }
        // 0, 1 + (2 concealed, 3 via FEC/PLC) + 4 + 5; the late 3 is dropped.
        assert_eq!(total, 6 * FRAME_SAMPLES);
        assert_eq!(rx.concealed + rx.fec_recovered, 2);
    }

    #[test]
    fn opus_rx_resyncs_on_new_ssrc() {
        let pkts = opus_packets(2, FRAME_SAMPLES);
        let mut rx = OpusRx::new().expect("decoder");
        let mut total = 0usize;
        rx.on_packet(Some((1, 100)), &pkts[0], |pcm| total += pcm.len());
        rx.on_packet(Some((2, 5)), &pkts[1], |pcm| total += pcm.len());
        assert_eq!(total, 2 * FRAME_SAMPLES);
        assert_eq!(rx.concealed, 0);
    }

    #[test]
    fn video_pt_routing() {
        for pt in [96u8, 97, 98, 121, 122, 125, 126] {
            assert!(is_video_pt(pt), "pt {pt}");
        }
        assert!(!is_video_pt(112));
        assert_eq!(video_codec_for_pt(98), VideoCodec::H264);
        assert_eq!(video_codec_for_pt(126), VideoCodec::H264);
        assert_eq!(video_codec_for_pt(121), VideoCodec::H265);
        assert_eq!(VideoCodec::from_u8(VideoCodec::H265.as_u8()), VideoCodec::H265);
    }

    #[test]
    fn split_nals_handles_3_and_4_byte_start_codes() {
        let au = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 4, 5];
        let nals = split_annexb_nals(&au);
        assert_eq!(nals, vec![&[0x67, 1, 2][..], &[0x68, 3][..], &[0x65, 4, 5][..]]);
    }

    #[test]
    fn idr_without_parameter_sets_gets_cached_ones() {
        let mut cache = ParamSets::default();
        // SPS + PPS arrive alone (hardware encoder style), then a bare IDR.
        let first = prepare_video_au(
            VideoCodec::H264,
            &[0, 0, 0, 1, 0x67, 0xAA, 0, 0, 0, 1, 0x68, 0xBB],
            &mut cache,
        );
        assert!(!first.is_key);
        assert!(cache.complete(VideoCodec::H264));
        let idr = prepare_video_au(
            VideoCodec::H264,
            &[0, 0, 0, 1, 0x09, 0xF0, 0, 0, 0, 1, 0x65, 0x11],
            &mut cache,
        );
        assert!(idr.is_key);
        assert_eq!(
            idr.data,
            vec![0, 0, 0, 1, 0x67, 0xAA, 0, 0, 0, 1, 0x68, 0xBB, 0, 0, 0, 1, 0x65, 0x11]
        );
        // A P frame passes through with a 4-byte start code.
        let p = prepare_video_au(VideoCodec::H264, &[0, 0, 1, 0x41, 0x22], &mut cache);
        assert!(!p.is_key);
        assert_eq!(p.data, vec![0, 0, 0, 1, 0x41, 0x22]);
    }

    #[test]
    fn keyframe_with_own_parameter_sets_is_not_duplicated() {
        let mut cache = ParamSets::default();
        let au = [0, 0, 0, 1, 0x67, 0xAA, 0, 0, 0, 1, 0x68, 0xBB, 0, 0, 0, 1, 0x65, 0x11];
        let out = prepare_video_au(VideoCodec::H264, &au, &mut cache);
        assert!(out.is_key);
        assert_eq!(out.data, au.to_vec());
    }

    #[test]
    fn hevc_nal_classification_and_param_cache() {
        assert_eq!(classify_nal(VideoCodec::H265, &[0x40, 0x01]), NalKind::Vps);
        assert_eq!(classify_nal(VideoCodec::H265, &[0x42, 0x01]), NalKind::Sps);
        assert_eq!(classify_nal(VideoCodec::H265, &[0x44, 0x01]), NalKind::Pps);
        assert_eq!(classify_nal(VideoCodec::H265, &[0x26, 0x01]), NalKind::Key);
        assert_eq!(classify_nal(VideoCodec::H265, &[0x2A, 0x01]), NalKind::Key);
        assert_eq!(classify_nal(VideoCodec::H265, &[0x02, 0x01]), NalKind::Other);
        let mut cache = ParamSets::default();
        let ps = [
            0, 0, 0, 1, 0x40, 0x01, 0xA, 0, 0, 0, 1, 0x42, 0x01, 0xB, 0, 0, 0, 1, 0x44, 0x01, 0xC,
        ];
        prepare_video_au(VideoCodec::H265, &ps, &mut cache);
        assert!(cache.complete(VideoCodec::H265));
        let idr = prepare_video_au(VideoCodec::H265, &[0, 0, 0, 1, 0x26, 0x01, 0xD], &mut cache);
        assert!(idr.is_key);
        assert!(idr.data.starts_with(&[0, 0, 0, 1, 0x40, 0x01, 0xA]));
        assert!(idr.data.ends_with(&[0, 0, 0, 1, 0x26, 0x01, 0xD]));
    }

    #[test]
    fn zalo_fragments_with_hole_are_dropped() {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(8);
        let mut asm = VideoAssembler::default();
        let au: Vec<u8> = [0u8, 0, 0, 1, 0x65]
            .iter()
            .copied()
            .chain(std::iter::repeat(7).take(3000))
            .collect();
        let frags = packetize_zalo_au(&au, RTP_MAX_PAYLOAD);
        assert!(frags.len() >= 3);
        for (i, (_, p)) in frags.iter().enumerate() {
            assert!(!depacketize_h264(p, Some(100 + i as u16), &mut asm, &tx));
        }
        assert_eq!(rx.try_recv().expect("au"), au);
        // Missing middle fragment: the access unit is dropped and reported.
        let mut lost = false;
        for (i, (_, p)) in frags.iter().enumerate() {
            if i == 1 {
                continue;
            }
            lost |= depacketize_h264(p, Some(200 + i as u16), &mut asm, &tx);
        }
        assert!(lost);
        assert!(rx.try_recv().is_err());
        assert_eq!(asm.dropped_aus, 1);
    }

    #[test]
    fn call_frame_slots_are_bounded_and_acked() {
        let key = "call_test_slots";
        let t0 = std::time::Instant::now();
        assert!(reserve_call_frame_slot(key, t0));
        assert!(reserve_call_frame_slot(key, t0));
        assert!(!reserve_call_frame_slot(key, t0));
        ack_call_video_frame(key);
        assert!(reserve_call_frame_slot(key, t0));
        // A GUI that never acknowledges does not block video forever.
        assert!(reserve_call_frame_slot(
            key,
            t0 + CALL_FRAMES_STALE_AFTER + Duration::from_millis(1)
        ));
    }

    #[test]
    fn mic_selection_bumps_generation_only_on_change() {
        let before = MIC_DEVICE_GEN.load(Ordering::SeqCst);
        set_selected_mic_device("  Test Mic A ");
        let after_a = MIC_DEVICE_GEN.load(Ordering::SeqCst);
        assert!(after_a > before);
        assert_eq!(selected_mic_device(), "Test Mic A");
        set_selected_mic_device("Test Mic A");
        assert_eq!(MIC_DEVICE_GEN.load(Ordering::SeqCst), after_a);
        set_selected_mic_device("");
        assert!(MIC_DEVICE_GEN.load(Ordering::SeqCst) > after_a);
    }

    #[test]
    fn mic_name_filter_drops_virtual_and_duplicates() {
        let out = filter_mic_names(vec![
            "Headset Mic".into(),
            " Headset Mic ".into(),
            "Monitor of Speakers".into(),
            "".into(),
            "USB Mic".into(),
        ]);
        assert_eq!(out, vec!["Headset Mic".to_string(), "USB Mic".to_string()]);
    }
}
