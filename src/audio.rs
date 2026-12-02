//! Audio I/O for VoIP calls.
//!
//! Phase 1 (this file): device enumeration + mic->speaker pass-through on a
//! dedicated thread (Send-safe handle).
//! Phase 2 (planned): Opus encode/decode + RTP packetization over the call's UDP socket.
//! Phase 3 (planned): jitter buffer, echo cancellation, mixing, device selection.

use anyhow::Result;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread::{self, JoinHandle};

/// Send-safe handle to a running audio session. Dropping it stops the thread.
pub struct AudioHandle {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl AudioHandle {
    /// Start mic->speaker pass-through on a dedicated thread.
    pub fn start() -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let thread = thread::spawn(move || {
            if let Err(e) = run_pass_through(stop_thread.clone()) {
                eprintln!("audio thread error: {e}");
            }
        });
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for AudioHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
/// Kết quả một lần thu tin nhắn thoại: file audio đã encode + thời lượng (giây).
/// `dir` (khi có) là thư mục tạm owner-only chứa `path`; caller nên gọi
/// [`VoiceRecord::cleanup`] sau khi upload xong (cả khi gửi thất bại).
pub struct VoiceRecord {
    /// Đường dẫn file audio tạm trong thư mục riêng (xem [`voice_temp_dir`]).
    pub path: std::path::PathBuf,
    /// MIME để upload (`audio/aac` cho AAC, `audio/mpeg` cho MP3 fallback).
    pub mime: String,
    /// Thời lượng thu, làm tròn lên giây.
    pub duration_secs: u64,
    /// Số mẫu PCM 16 kHz đã thu (để test/unit tính duration).
    pub samples: u64,
    /// Thư mục tạm owner-only chứa `path` (xoá cùng file khi cleanup).
    pub dir: Option<std::path::PathBuf>,
}

impl VoiceRecord {
    /// Xoá file audio tạm và thư mục chứa nó (nếu còn). Không bao giờ panic.
    pub fn cleanup(&self) {
        let _ = std::fs::remove_file(&self.path);
        if let Some(d) = self.dir.as_ref() {
            let _ = std::fs::remove_dir(d);
        }
    }
}

/// Tạo thư mục tạm owner-only `ctdozlite-voice-<pid>-<tag>[-n]/` dưới `temp_dir()`.
///
/// `create_dir` là atomic (fail nếu đã tồn tại) nên chống TOCTOU; từ chối
/// symlink gài sẵn; trên Unix đặt mode `0o700` ngay sau khi tạo để umask
/// thoáng cũng không làm lộ file voice trong `/tmp` chia sẻ.
pub(crate) fn voice_temp_dir(tag: i64) -> Result<std::path::PathBuf> {
    let base = std::env::temp_dir();
    for attempt in 0..17u32 {
        let suffix = if attempt == 0 {
            format!("{tag}")
        } else {
            format!("{tag}-{attempt}")
        };
        let dir = base.join(format!(
            "ctdozlite-voice-{}-{suffix}",
            std::process::id()
        ));
        // Từ chối symlink có sẵn (kẻ khác gài sẵn link trỏ ra ngoài).
        if let Ok(meta) = std::fs::symlink_metadata(&dir) {
            if meta.file_type().is_symlink() {
                anyhow::bail!("Thư mục tạm voice không an toàn (symlink)");
            }
            continue; // tên đã có thật → thử suffix khác
        }
        match std::fs::create_dir(&dir) {
            Ok(()) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
                }
                // Kiểm tra lại sau khi tạo: phải là dir thật, không symlink.
                let meta = std::fs::symlink_metadata(&dir)
                    .map_err(|e| anyhow::anyhow!("Không stat được thư mục tạm voice ({e})"))?;
                if !meta.is_dir() || meta.file_type().is_symlink() {
                    let _ = std::fs::remove_dir(&dir);
                    anyhow::bail!("Thư mục tạm voice không an toàn");
                }
                return Ok(dir);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => anyhow::bail!("Không tạo được thư mục tạm voice ({e})"),
        }
    }
    anyhow::bail!("Không tạo được thư mục tạm voice (trùng tên)")
}

/// Thu mic thành file MP3 (Zalo voice: `voicemp3`/`sendmp3` nhận `audio/mpeg`).
///
/// Luồng thu tái dùng pattern `media.rs`: cpal default input → downmix mono →
/// resample về 16 kHz → cập nhật `MIC_LEVEL_PERMILLE` cho meter. Encode MP3 bằng
/// `rusty_mp3` (pure-Rust, không thêm C-FFI); không dùng `ffmpeg` ngoài để khỏi
/// phụ thuộc máy user.
/// Đích resample của voice: mọi mic đều về mono 16 kHz trước khi encode.
const VOICE_TARGET_RATE: u32 = 16_000;
/// Giữ tối đa 10 phút thu (16 kHz mono).
const VOICE_MAX_SAMPLES: usize = 16000 * 600;

/// Resampler tuyến tính có nhớ phase, dùng chung cho callback mic (gọi nhiều
/// lần, mỗi lần một buffer) và cho test thuần.
struct RecResampler {
    /// Số frame input cho mỗi mẫu 16 kHz (`in_rate/16000`; < 1 khi upsample).
    ratio: f64,
    /// Frame mono input chưa tiêu thụ (đuôi carried qua callbacks).
    buf: Vec<f32>,
    /// Vị trí nguồn kế tiếp (tính theo `buf`), giữ phần lẻ qua callbacks.
    src: f64,
}

impl RecResampler {
    fn new(in_rate: u32) -> Self {
        Self {
            ratio: in_rate.max(1) as f64 / VOICE_TARGET_RATE as f64,
            buf: Vec::new(),
            src: 0.0,
        }
    }

    /// Đẩy thêm frame mono input, trả các mẫu 16 kHz hoàn chỉnh.
    fn push_frames(&mut self, frames: &[f32]) -> Vec<f32> {
        self.buf.extend_from_slice(frames);
        let len = self.buf.len();
        let mut out = Vec::with_capacity((frames.len() as f64 / self.ratio).ceil() as usize + 1);
        while self.src + 1.0 < len as f64 {
            let i0 = self.src as usize;
            let frac = (self.src - i0 as f64) as f32;
            let a = self.buf[i0];
            out.push(a + (self.buf[i0 + 1] - a) * frac);
            self.src += self.ratio;
        }
        let consumed = (self.src as usize).min(self.buf.len());
        self.buf.drain(..consumed);
        self.src -= consumed as f64;
        out
    }

    /// Xả đuôi còn lại khi dừng thu (không mất mẫu cuối).
    fn flush(&mut self) -> Vec<f32> {
        let mut out = Vec::new();
        let len = self.buf.len();
        while self.src < len as f64 {
            out.push(self.buf[(self.src as usize).min(len.saturating_sub(1))]);
            self.src += self.ratio;
        }
        self.buf.clear();
        self.src = 0.0;
        out
    }
}

/// Hàm thuần để test: mono `input` ở `in_rate` → mono 16 kHz.

/// State chia sẻ giữa `VoiceRecorder` và callback mic (`'static`).
#[derive(Clone)]
struct RecIngest {
    pcm: Arc<Mutex<Vec<f32>>>,
    resamp: Arc<Mutex<RecResampler>>,
    stop: Arc<AtomicBool>,
    last_peak: Arc<Mutex<f32>>,
}

/// Downmix interleaved `data` (mỗi frame `channels` mẫu) về mono, resample về
/// 16 kHz, append vào `pcm`, cập nhật meter. `sample` convert 1 mẫu về f32.
fn ingest_interleaved<S: Copy>(
    st: &RecIngest,
    data: &[S],
    channels: usize,
    sample: fn(S) -> f32,
) {
    if st.stop.load(Ordering::Relaxed) {
        return;
    }
    let ch = channels.max(1);
    let total_frames = data.len() / ch;
    if total_frames == 0 {
        return;
    }
    // Downmix về mono trước để resampler chỉ làm việc trên 1 kênh.
    let mut mono = Vec::with_capacity(total_frames);
    for f in 0..total_frames {
        let mut sum = 0.0f32;
        for c in 0..ch {
            sum += sample(data[f * ch + c]);
        }
        mono.push(sum / ch as f32);
    }
    let mut peak = 0.0f32;
    if let (Ok(mut resamp), Ok(mut pcm)) = (st.resamp.lock(), st.pcm.lock()) {
        for v in resamp.push_frames(&mono) {
            let a = v.abs();
            if a > peak {
                peak = a;
            }
            pcm.push(v);
        }
        if pcm.len() > VOICE_MAX_SAMPLES {
            let drop_n = pcm.len() - VOICE_MAX_SAMPLES;
            pcm.drain(..drop_n);
        }
    }
    crate::media::set_mic_level_from_peak(peak);
    if let Ok(mut g) = st.last_peak.lock() {
        *g = peak;
    }
}

/// Xóa meter của recorder, nhưng không đè level của call đang active: chỉ xóa
/// khi mức hiện tại đúng là mức recorder đã đặt (so sánh sau lượng tử hóa
/// permille — call active ghi giá trị khác sẽ không khớp nên được giữ nguyên).
fn clear_recorder_meter(last_peak: &Arc<Mutex<f32>>) {
    let ours = last_peak
        .lock()
        .map(|g| (g.clamp(0.0, 1.0) * 1000.0) as u32)
        .unwrap_or(u32::MAX);
    if crate::media::mic_level_permille() == ours {
        crate::media::set_mic_level_from_peak(0.0);
    }
}
pub struct VoiceRecorder {
    stop: Arc<AtomicBool>,
    // Giữ `Stream` trực tiếp: cpal::Stream không Send nên không spawn thread giữ
    // được — callback mic sống chừng nào struct còn sống (GUI giữ tới lúc gửi/huỷ).
    _stream: Option<cpal::Stream>,
    pcm: Arc<Mutex<Vec<f32>>>,
    resamp: Arc<Mutex<RecResampler>>,
    last_peak: Arc<Mutex<f32>>,
    error: Arc<Mutex<Option<String>>>,
    started_at: std::time::Instant,
}

impl Drop for VoiceRecorder {
    /// Mọi đường dừng (cancel / stop_and_encode Ok+Err / rớt giữa chừng) đều
    /// tắt callback và xóa meter của recorder (không đè call đang active).
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        clear_recorder_meter(&self.last_peak);
    }
}

impl VoiceRecorder {
    /// Mở mic mặc định và bắt đầu thu. Lỗi (không mic / không quyền macOS /
    /// thiết bị bận) trả `Err` message thân thiện để GUI toast — không panic.
    pub fn start() -> Result<Self> {
        use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
        ensure_audio_device_owner();
        let host = cpal::default_host();
        let input_dev = host.default_input_device().ok_or_else(|| {
            anyhow::anyhow!("Không tìm thấy micro trên máy. Hãy cắm micro rồi thử lại.")
        })?;
        let in_cfg = input_dev
            .default_input_config()
            .map_err(|e| mic_friendly_error("Không mở được micro", &e.to_string()))?;
        let in_rate = in_cfg.sample_rate().0.max(1);
        let in_channels = (in_cfg.channels() as usize).max(1);
        let sample_format = in_cfg.sample_format();
        let in_cfg_std: cpal::StreamConfig = in_cfg.into();
        let pcm: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::with_capacity(16000 * 8)));
        let resamp: Arc<Mutex<RecResampler>> =
            Arc::new(Mutex::new(RecResampler::new(in_rate)));
        let last_peak: Arc<Mutex<f32>> = Arc::new(Mutex::new(0.0));
        let stop = Arc::new(AtomicBool::new(false));
        let st = RecIngest {
            pcm: pcm.clone(),
            resamp: resamp.clone(),
            stop: stop.clone(),
            last_peak: last_peak.clone(),
        };
        let error = Arc::new(Mutex::new(None::<String>));
        // Mỗi nhánh match cần err-callback riêng (closure không Copy).
        let mk_err = |err_cb: Arc<Mutex<Option<String>>>| {
            move |e: cpal::StreamError| {
                if let Ok(mut g) = err_cb.lock() {
                    if g.is_none() {
                        *g = Some(
                            mic_friendly_error("Lỗi micro khi đang thu", &e.to_string()).to_string(),
                        );
                    }
                }
            }
        };
        // Build theo đúng sample format thiết bị quảng cáo (mic chỉ nhận
        // integer sẽ fail nếu ép f32), convert về f32 rồi xử lý chung.
        let stream = match sample_format {
            cpal::SampleFormat::F32 => {
                let st = st.clone();
                input_dev.build_input_stream(
                    &in_cfg_std,
                    move |data: &[f32], _| ingest_interleaved(&st, data, in_channels, |v| v),
                    mk_err(error.clone()),
                    None,
                )
            }
            cpal::SampleFormat::I16 => {
                let st = st.clone();
                input_dev.build_input_stream(
                    &in_cfg_std,
                    move |data: &[i16], _| {
                        ingest_interleaved(&st, data, in_channels, |v| v as f32 / 32768.0)
                    },
                    mk_err(error.clone()),
                    None,
                )
            }
            cpal::SampleFormat::U16 => {
                let st = st.clone();
                input_dev.build_input_stream(
                    &in_cfg_std,
                    move |data: &[u16], _| {
                        ingest_interleaved(&st, data, in_channels, |v| {
                            (v as f32 - 32768.0) / 32768.0
                        })
                    },
                    mk_err(error.clone()),
                    None,
                )
            }
            fmt => {
                return Err(mic_friendly_error(
                    "Không mở được micro để thu",
                    &format!("định dạng mẫu không hỗ trợ ({fmt:?})"),
                ));
            }
        }
        .map_err(|e| mic_friendly_error("Không mở được micro để thu", &e.to_string()))?;
        stream.play().map_err(|e| {
            anyhow::anyhow!("Không bắt đầu thu được ({e}). Kiểm tra quyền Micro trong System Settings → Privacy & Security → Microphone.")
        })?;
        Ok(Self {
            stop,
            _stream: Some(stream),
            pcm,
            resamp,
            last_peak,
            error,
            started_at: std::time::Instant::now(),
        })
    }

    /// Số mẫu 16 kHz đã thu (để render timer).
    pub fn samples(&self) -> u64 {
        self.pcm.lock().map(|b| b.len() as u64).unwrap_or(0)
    }

    /// Thời gian đã thu (để render timer).
    pub fn elapsed(&self) -> std::time::Duration {
        self.started_at.elapsed()
    }

    /// Lỗi bất đồng bộ từ mic callback (nếu có).
    pub fn take_error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|mut g| g.take())
    }

    /// Hủy thu, bỏ dữ liệu (nút X). `Drop` xóa meter của recorder.
    pub fn cancel(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        drop(self._stream.take());
    }

    /// Dừng thu, encode PCM → AAC (ffmpeg) hoặc MP3 fallback, ghi vào thư
    /// mục tạm owner-only. Trả `Err` thân thiện khi chưa thu được mẫu nào.
    /// Caller (worker) MUST gọi [`VoiceRecord::cleanup`] sau upload, cả khi lỗi.
    /// `Drop` xóa meter của recorder trên mọi đường về (Ok lẫn Err).
    pub fn stop_and_encode(mut self) -> Result<VoiceRecord> {
        self.stop.store(true, Ordering::Relaxed);
        // Drop stream: callback mic dừng ngay, không cần join thread.
        drop(self._stream.take());
        // Xả đuôi resampler (không mất mẫu cuối dở dang giữa callback).
        if let (Ok(mut resamp), Ok(mut pcm)) = (self.resamp.lock(), self.pcm.lock()) {
            pcm.extend(resamp.flush());
        }
        let samples_vec: Vec<f32> = self.pcm.lock().map(|b| b.clone()).unwrap_or_default();
        if samples_vec.is_empty() {
            anyhow::bail!("Chưa thu được âm thanh nào — hãy giữ micro và nói to hơn.");
        }
        let duration_secs = (samples_vec.len() as u64).div_ceil(16000).max(1);
        let tag = crate::login::unix_now();
        let samples_n = samples_vec.len() as u64;
        // Ưu tiên AAC/M4A đúng chuẩn Zalo; không có ffmpeg thì MP3 fallback.
        // Encode vào thư mục riêng owner-only; M4A fail giữa chừng → dọn dir.
        match encode_mono_aac_16k(&samples_vec, tag) {
            Ok((path, dir)) => {
                return Ok(VoiceRecord {
                    path,
                    mime: "audio/aac".into(),
                    duration_secs,
                    samples: samples_n,
                    dir: Some(dir),
                });
            }
            Err(_) => {
                // fallback MP3 bên dưới (dir của lần M4A fail đã tự dọn).
            }
        }
        let dir = voice_temp_dir(tag)?;
        let mp3_bytes = encode_mono_mp3_16k(&samples_vec).inspect_err(|_| {
            let _ = std::fs::remove_dir(&dir);
        })?;
        let path = dir.join(format!("ctdozlite_voice_{tag}.mp3"));
        if let Err(e) = std::fs::write(&path, &mp3_bytes) {
            let _ = std::fs::remove_dir(&dir);
            anyhow::bail!("Không ghi được file thoại tạm ({e})");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(VoiceRecord {
            path,
            mime: "audio/mpeg".into(),
            duration_secs,
            samples: samples_n,
            dir: Some(dir),
        })
    }
}

/// Message lỗi mic thân thiện, đặc biệt khi macOS từ chối quyền (không crash).
fn mic_friendly_error(ctx: &str, raw: &str) -> anyhow::Error {
    if raw.contains("Permission") || raw.contains("permission") || raw.contains("NotAllowed") {
        anyhow::anyhow!(
            "{ctx}: Zalo Lite chưa được cấp quyền Micro. Mở System Settings → Privacy & Security → Microphone và bật cho ứng dụng, rồi thử lại."
        )
    } else {
        anyhow::anyhow!("{ctx} ({raw}). Kiểm tra micro có bị app khác giữ không.")
    }
}

/// Encode PCM mono 16 kHz float `[-1, 1]` → MP3 bytes (pure-Rust `rusty_mp3`,
/// CBR 64 kbps mono — đủ cho voice, file nhẹ).
pub fn encode_mono_mp3_16k(pcm_mono_16k: &[f32]) -> Result<Vec<u8>> {
    if pcm_mono_16k.is_empty() {
        anyhow::bail!("Không có mẫu âm thanh để encode");
    }
    let mut enc = rusty_mp3::Mp3Encoder::new(rusty_mp3::Mp3EncoderConfig {
        bitrate_kbps: 64,
        vbr_quality: None,
    });
    enc.push_pcm_f32(pcm_mono_16k, 1, 16000)
        .map_err(|e| anyhow::anyhow!("encode MP3 thất bại ({e:?})"))?;
    enc.finish();
    let mut out = Vec::new();
    loop {
        match enc.next_packet() {
            Ok(pkt) => out.extend_from_slice(&pkt),
            Err(rusty_mp3::Error::Eof) => break,
            Err(rusty_mp3::Error::Again) => {
                anyhow::bail!("encode MP3 thất bại (Again sau finish)")
            }
            Err(e) => anyhow::bail!("encode MP3 thất bại ({e:?})"),
        }
    }
    if out.is_empty() {
        anyhow::bail!("encode MP3 cho ra 0 byte");
    }
    Ok(out)
}

/// Encode PCM mono 16 kHz float → file AAC (.aac ADTS) qua ffmpeg (stdin raw f32le).
/// Trả `(file, dir)`: file nằm trong thư mục tạm owner-only mới tạo.
/// Err khi không có ffmpeg hoặc ffmpeg fail → caller fallback MP3.
/// Luôn dọn dir khi fail (không để lại file mồ côi trong `/tmp` chia sẻ).
pub fn encode_mono_aac_16k(
    pcm_mono_16k: &[f32],
    tag: i64,
) -> Result<(std::path::PathBuf, std::path::PathBuf)> {
    use std::io::Write;
    if pcm_mono_16k.is_empty() {
        anyhow::bail!("Không có mẫu âm thanh để encode");
    }
    let dir = voice_temp_dir(tag)?;
    let path = dir.join(format!("ctdozlite_voice_{tag}.aac"));
    let spawn_r = std::process::Command::new("ffmpeg")
        .args([
            "-y", "-loglevel", "error",
            "-f", "f32le", "-ar", "16000", "-ac", "1", "-i", "pipe:0",
            "-c:a", "aac", "-b:a", "64k", "-f", "adts",
            path.to_string_lossy().as_ref(),
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    let mut child = match spawn_r {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::remove_dir(&dir);
            anyhow::bail!("Không chạy được ffmpeg ({e})");
        }
    };
    let mut pcm_bytes = Vec::with_capacity(pcm_mono_16k.len() * 4);
    for s in pcm_mono_16k {
        pcm_bytes.extend_from_slice(&s.to_le_bytes());
    }
    let write_r = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("Không mở được stdin của ffmpeg"))
        .and_then(|mut stdin| {
            stdin
                .write_all(&pcm_bytes)
                .map_err(|e| anyhow::anyhow!("Ghi PCM vào ffmpeg thất bại ({e})"))
        });
    if let Err(e) = write_r {
        let _ = child.wait();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
        return Err(e);
    }
    let status = child.wait().map_err(|e| anyhow::anyhow!("ffmpeg lỗi ({e})"))?;
    if !status.success() || path.metadata().map(|m| m.len()).unwrap_or(0) == 0 {
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
        anyhow::bail!("ffmpeg encode AAC thất bại");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok((path, dir))
}

fn run_pass_through(stop: Arc<AtomicBool>) -> Result<()> {
    ensure_audio_device_owner();
    let host = cpal::default_host();
    let input_dev = host
        .default_input_device()
        .ok_or_else(|| anyhow::anyhow!("no default input device"))?;
    let output_dev = host
        .default_output_device()
        .ok_or_else(|| anyhow::anyhow!("no default output device"))?;

    let in_cfg = input_dev.default_input_config()?;
    let out_cfg = output_dev.default_output_config()?;

    let channels = in_cfg.channels() as usize;

    let ring: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::with_capacity(48000)));
    let ring_in = ring.clone();
    let ring_out = ring.clone();

    let input_stream = input_dev.build_input_stream(
        &in_cfg.into(),
        move |data: &[f32], _| {
            if let Ok(mut buf) = ring_in.lock() {
                buf.extend_from_slice(data);
                if buf.len() > 48000 * channels {
                    let drop = buf.len() - 48000 * channels;
                    buf.drain(0..drop);
                }
            }
        },
        |e| eprintln!("input stream error: {e}"),
        None,
    )?;
    input_stream.play()?;

    let output_stream = output_dev.build_output_stream(
        &out_cfg.into(),
        move |data: &mut [f32], _| {
            if let Ok(mut buf) = ring_out.lock() {
                let n = data.len().min(buf.len());
                for (i, slot) in data.iter_mut().enumerate() {
                    *slot = if i < n { buf[i] } else { 0.0 };
                }
                if n > 0 {
                    buf.drain(0..n);
                }
            } else {
                for s in data.iter_mut() {
                    *s = 0.0;
                }
            }
        },
        |e| eprintln!("output stream error: {e}"),
        None,
    )?;
    output_stream.play()?;

    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    drop(input_stream);
    drop(output_stream);
    Ok(())
}

/// List available input (microphone) device names.
pub fn list_input_devices() -> Result<Vec<String>> {
    enumerate_device_names(true).ok_or_else(|| anyhow::anyhow!("audio device enumeration failed"))
}

/// List available output (speaker) device names.
pub fn list_output_devices() -> Result<Vec<String>> {
    enumerate_device_names(false).ok_or_else(|| anyhow::anyhow!("audio device enumeration failed"))
}

// ---------------------------------------------------------------------------------------------
// Audio device owner thread (#170)
// ---------------------------------------------------------------------------------------------

/// Job executed on the audio device owner thread.
type DeviceJob = Box<dyn FnOnce() + Send + 'static>;

static AUDIO_DEVICE_THREAD: std::sync::OnceLock<Option<std::sync::mpsc::Sender<DeviceJob>>> =
    std::sync::OnceLock::new();

/// Returns the job queue of the process-lifetime audio device owner thread, spawning it once.
///
/// cpal's WASAPI backend creates its `IMMDeviceEnumerator` once per process (a `OnceLock`) inside the
/// single-threaded COM apartment of whichever thread asks first, and that thread's apartment is torn
/// down (`CoUninitialize`) when the thread exits. Before this owner thread existed, the first thread to
/// touch cpal was a short-lived device scan or the call media thread, so after the first scan/call the
/// enumerator belonged to a dead apartment: refreshes could fail or return nothing and newly plugged
/// headsets did not appear until the app restarted (#170). This thread touches cpal first, never exits,
/// and runs every enumeration, so device queries always go through a live apartment.
fn audio_device_thread() -> Option<&'static std::sync::mpsc::Sender<DeviceJob>> {
    AUDIO_DEVICE_THREAD
        .get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel::<DeviceJob>();
            let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<()>(1);
            let spawned = thread::Builder::new()
                .name("audio-device-owner".into())
                .spawn(move || {
                    let _ = std::panic::catch_unwind(|| {
                        // Forces cpal to create its device enumerator on this thread.
                        let host = cpal::default_host();
                        let _ = host.default_input_device();
                        let _ = host.default_output_device();
                    });
                    let _ = ready_tx.send(());
                    while let Ok(job) = rx.recv() {
                        // cpal unwraps COM results inside its device iterator; a panicking job must
                        // not kill this thread (and with it the enumerator's apartment).
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                    }
                });
            match spawned {
                Ok(_) => {
                    let _ = ready_rx.recv_timeout(std::time::Duration::from_secs(5));
                    Some(tx)
                }
                Err(_) => None,
            }
        })
        .as_ref()
}

/// Make sure the audio device owner thread exists before any other thread touches cpal.
/// Every cpal entry point in `audio.rs` / `media.rs` calls this first.
pub(crate) fn ensure_audio_device_owner() {
    let _ = audio_device_thread();
}

/// Run `f` on the audio device owner thread and wait up to `timeout` for its result.
/// Returns `None` on timeout, on a panic inside `f`, or when the owner thread could not be spawned
/// (then `f` runs inline).
pub(crate) fn run_on_audio_device_thread<R, F>(timeout: std::time::Duration, f: F) -> Option<R>
where
    R: Send + 'static,
    F: FnOnce() -> R + Send + 'static,
{
    let Some(jobs) = audio_device_thread() else {
        return std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).ok();
    };
    let (res_tx, res_rx) = std::sync::mpsc::sync_channel::<R>(1);
    let job: DeviceJob = Box::new(move || {
        let _ = res_tx.send(f());
    });
    jobs.send(job).ok()?;
    res_rx.recv_timeout(timeout).ok()
}

/// Fresh list of input (`true`) or output (`false`) device names, re-queried from the OS on every call.
/// `None` when enumeration failed, so callers can keep their previous list instead of showing nothing.
pub(crate) fn enumerate_device_names(input: bool) -> Option<Vec<String>> {
    run_on_audio_device_thread(std::time::Duration::from_secs(4), move || {
        let host = cpal::default_host();
        let devs = if input {
            host.input_devices().ok()?
        } else {
            host.output_devices().ok()?
        };
        let mut out: Vec<String> = Vec::new();
        for d in devs {
            if let Ok(name) = d.name() {
                let name = name.trim().to_string();
                if !name.is_empty() && !out.contains(&name) {
                    out.push(name);
                }
            }
        }
        Some(out)
    })
    .flatten()
}

/// Resolve the cpal device for a call stream: the device named `preferred` (trimmed) when present,
/// otherwise the system default. The bool is `true` when the preferred device was found.
pub(crate) fn resolve_call_device(input: bool, preferred: &str) -> Option<(cpal::Device, bool)> {
    let preferred = preferred.trim().to_string();
    run_on_audio_device_thread(std::time::Duration::from_secs(4), move || {
        let host = cpal::default_host();
        if !preferred.is_empty() {
            let matches = |d: &cpal::Device| d.name().map(|n| n.trim() == preferred).unwrap_or(false);
            let found = if input {
                host.input_devices().ok().and_then(|mut ds| ds.find(matches))
            } else {
                host.output_devices().ok().and_then(|mut ds| ds.find(matches))
            };
            if let Some(d) = found {
                return Some((d, true));
            }
        }
        let d = if input {
            host.default_input_device()
        } else {
            host.default_output_device()
        };
        d.map(|d| (d, false))
    })
    .flatten()
}

/// Run `f` on the audio device owner thread without waiting; the result arrives on the returned channel.
pub(crate) fn spawn_on_audio_device_thread<R, F>(f: F) -> Option<std::sync::mpsc::Receiver<R>>
where
    R: Send + 'static,
    F: FnOnce() -> R + Send + 'static,
{
    let jobs = audio_device_thread()?;
    let (res_tx, res_rx) = std::sync::mpsc::sync_channel::<R>(1);
    let job: DeviceJob = Box::new(move || {
        let _ = res_tx.send(f());
    });
    jobs.send(job).ok()?;
    Some(res_rx)
}

/// Name of the system default input (`true`) or output (`false`) device, queried on the calling thread.
/// Only call this from a job running on the audio device owner thread.
pub(crate) fn default_device_name_here(input: bool) -> Option<String> {
    let host = cpal::default_host();
    let d = if input {
        host.default_input_device()
    } else {
        host.default_output_device()
    };
    d.and_then(|d| d.name().ok()).map(|n| n.trim().to_string())
}


// ---------------------------------------------------------------------------------------------
// Band-limited resampler (#160)
// ---------------------------------------------------------------------------------------------

/// Zero crossings of the sinc kernel on each side, measured at the filter cutoff.
const SINC_ZERO_CROSSINGS: f64 = 12.0;
/// Sub-sample phases in the precomputed kernel table (linearly interpolated in between).
const SINC_PHASES: usize = 256;
/// Passband edge as a fraction of the lower Nyquist frequency (the rest is the transition band).
const SINC_PASSBAND: f64 = 0.92;

/// Streaming windowed-sinc resampler with a polyphase kernel table.
///
/// Replaces the call path's nearest-neighbour decimation (48 kHz -> 16 kHz without an anti-alias
/// filter folded everything between 8 and 24 kHz back into the voice band) and zero-order-hold
/// upsampling (which left images of the 16 kHz signal in the speaker output). Phase is carried across
/// calls, so arbitrary chunk sizes (cpal callback buffers) give one continuous signal.
pub(crate) struct SincResampler {
    in_rate: u32,
    out_rate: u32,
    /// Input samples advanced per output sample (`in_rate / out_rate`).
    step: f64,
    /// Kernel half-length in input samples.
    half: usize,
    /// `SINC_PHASES + 1` rows of `2 * half` taps.
    table: Vec<f32>,
    /// Pending input, starting with `half - 1` history samples.
    buf: Vec<f32>,
    /// Position of the next output sample in `buf` coordinates.
    pos: f64,
}

impl SincResampler {
    pub(crate) fn new(in_rate: u32, out_rate: u32) -> Self {
        let in_rate = in_rate.max(1);
        let out_rate = out_rate.max(1);
        let ratio = out_rate as f64 / in_rate as f64;
        // Cutoff relative to the input Nyquist frequency.
        let cutoff = ratio.min(1.0) * SINC_PASSBAND;
        let half = ((SINC_ZERO_CROSSINGS / cutoff).ceil() as usize).clamp(4, 256);
        let taps = 2 * half;
        let mut table = vec![0f32; (SINC_PHASES + 1) * taps];
        let mut vals = vec![0f64; taps];
        for p in 0..=SINC_PHASES {
            let frac = p as f64 / SINC_PHASES as f64;
            let mut sum = 0.0f64;
            for (j, v) in vals.iter_mut().enumerate() {
                // Distance from the output instant to input sample `i0 - (half - 1) + j`.
                let x = (half as f64 - 1.0) - j as f64 + frac;
                let u = x / half as f64;
                let w = if u.abs() >= 1.0 {
                    0.0
                } else {
                    // Blackman window.
                    0.42 + 0.5 * (std::f64::consts::PI * u).cos()
                        + 0.08 * (2.0 * std::f64::consts::PI * u).cos()
                };
                let arg = cutoff * x;
                let sinc = if arg.abs() < 1e-12 {
                    1.0
                } else {
                    (std::f64::consts::PI * arg).sin() / (std::f64::consts::PI * arg)
                };
                *v = cutoff * sinc * w;
                sum += *v;
            }
            // Unity DC gain for every phase.
            let norm = if sum.abs() > 1e-12 { 1.0 / sum } else { 1.0 };
            for (dst, v) in table[p * taps..(p + 1) * taps].iter_mut().zip(vals.iter()) {
                *dst = (v * norm) as f32;
            }
        }
        Self {
            in_rate,
            out_rate,
            step: in_rate as f64 / out_rate as f64,
            half,
            table,
            buf: vec![0f32; half - 1],
            pos: (half - 1) as f64,
        }
    }

    pub(crate) fn out_rate(&self) -> u32 {
        self.out_rate
    }

    /// Drop pending input and history.
    #[cfg(test)]
    pub(crate) fn reset(&mut self) {
        self.buf.clear();
        self.buf.resize(self.half - 1, 0.0);
        self.pos = (self.half - 1) as f64;
    }

    /// Push mono `input` at `in_rate`; append every complete output sample at `out_rate` to `out`.
    pub(crate) fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if self.in_rate == self.out_rate {
            out.extend_from_slice(input);
            return;
        }
        self.buf.extend_from_slice(input);
        let taps = 2 * self.half;
        let len = self.buf.len();
        out.reserve((input.len() as f64 / self.step) as usize + 2);
        loop {
            let i0 = self.pos as usize;
            if i0 + self.half >= len {
                break;
            }
            let frac = self.pos - i0 as f64;
            let phase_f = frac * SINC_PHASES as f64;
            let p = (phase_f as usize).min(SINC_PHASES - 1);
            let a = (phase_f - p as f64) as f32;
            let start = i0 + 1 - self.half;
            let src = &self.buf[start..start + taps];
            let row0 = &self.table[p * taps..(p + 1) * taps];
            let row1 = &self.table[(p + 1) * taps..(p + 2) * taps];
            let mut acc0 = 0f32;
            let mut acc1 = 0f32;
            for ((s, k0), k1) in src.iter().zip(row0).zip(row1) {
                acc0 += s * k0;
                acc1 += s * k1;
            }
            out.push(acc0 + (acc1 - acc0) * a);
            self.pos += self.step;
        }
        // Keep `half - 1` samples of history before the next output position.
        let keep_from = (self.pos as usize)
            .saturating_sub(self.half - 1)
            .min(self.buf.len());
        if keep_from > 0 {
            self.buf.drain(..keep_from);
            self.pos -= keep_from as f64;
        }
    }
}

/// First-order DC blocker (high-pass around 60 Hz) for the call microphone path. Cheap headset and
/// laptop mics often carry a DC offset or rumble that Opus would otherwise spend bits on.
pub(crate) struct DcBlocker {
    x1: f32,
    y1: f32,
    r: f32,
}

impl DcBlocker {
    pub(crate) fn new(sample_rate: u32) -> Self {
        let fc = 60.0f32;
        let r = (1.0 - 2.0 * std::f32::consts::PI * fc / sample_rate.max(1) as f32).clamp(0.9, 0.9999);
        Self { x1: 0.0, y1: 0.0, r }
    }

    pub(crate) fn process(&mut self, buf: &mut [f32]) {
        for s in buf.iter_mut() {
            let y = *s - self.x1 + self.r * self.y1;
            self.x1 = *s;
            self.y1 = if y.is_finite() { y } else { 0.0 };
            *s = self.y1;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Playout buffer (#160 underruns, #206 unbounded growth)
// ---------------------------------------------------------------------------------------------

/// Mono playout queue between the decoder (media thread) and the speaker callback.
///
/// The old output path appended decoded PCM to an unbounded `Vec` (latency and memory grew without limit
/// whenever the speaker clock ran slower than the sender) and played from the very first sample, so each
/// small network hiccup was an audible gap/click. This queue waits for `prebuffer` samples before
/// (re)starting playback, fades out on underrun and trims back to `trim_to` past `max_len`.
pub(crate) struct PlayoutQueue {
    q: std::collections::VecDeque<f32>,
    prebuffer: usize,
    max_len: usize,
    trim_to: usize,
    playing: bool,
    /// Underruns (queue ran dry while playing).
    pub(crate) underruns: u64,
    /// Trims (queue grew past `max_len`).
    pub(crate) trims: u64,
}

impl PlayoutQueue {
    /// Queue for a device running at `rate` Hz: 60 ms prebuffer, 120 ms trim target, 300 ms cap.
    pub(crate) fn new(rate: u32) -> Self {
        let ms = |v: usize| (rate.max(1) as usize * v) / 1000;
        Self::with_limits(ms(60), ms(120), ms(300))
    }

    pub(crate) fn with_limits(prebuffer: usize, trim_to: usize, max_len: usize) -> Self {
        let max_len = max_len.max(1);
        Self {
            q: std::collections::VecDeque::with_capacity(max_len + 1024),
            prebuffer: prebuffer.min(max_len),
            max_len,
            trim_to: trim_to.min(max_len),
            playing: false,
            underruns: 0,
            trims: 0,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.q.len()
    }

    pub(crate) fn push(&mut self, samples: &[f32]) {
        self.q.extend(
            samples
                .iter()
                .map(|s| if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 }),
        );
        if self.q.len() > self.max_len {
            let drop_n = self.q.len() - self.trim_to;
            self.q.drain(..drop_n);
            self.trims += 1;
        }
    }

    /// Fill `out` (mono) for playback; returns how many queued (non-silence) samples were written.
    pub(crate) fn pull(&mut self, out: &mut [f32]) -> usize {
        if !self.playing {
            if self.q.len() >= self.prebuffer.max(1) {
                self.playing = true;
            } else {
                out.fill(0.0);
                return 0;
            }
        }
        let n = out.len().min(self.q.len());
        for slot in out.iter_mut().take(n) {
            *slot = self.q.pop_front().unwrap_or(0.0);
        }
        if n < out.len() {
            // Underrun: short fade from the last sample instead of a hard step to zero.
            let last = if n > 0 { out[n - 1] } else { 0.0 };
            let fade = (out.len() - n).min(48);
            for (i, slot) in out[n..].iter_mut().enumerate() {
                *slot = if i < fade {
                    last * (1.0 - (i + 1) as f32 / fade as f32)
                } else {
                    0.0
                };
            }
            self.playing = false;
            self.underruns += 1;
        }
        n
    }
}

/// Open the default mic and speaker and run pass-through for `seconds` (smoke test).
pub fn run_loopback(seconds: u64) -> Result<()> {
    let session = AudioHandle::start()?;
    std::thread::sleep(std::time::Duration::from_secs(seconds));
    drop(session);
    Ok(())
}

#[cfg(test)]
mod call_dsp_tests {
    use super::{DcBlocker, PlayoutQueue, SincResampler};

    fn sine(rate: u32, freq: f32, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| (2.0 * std::f32::consts::PI * freq * i as f32 / rate as f32).sin() * 0.5)
            .collect()
    }

    fn rms(v: &[f32]) -> f32 {
        if v.is_empty() {
            return 0.0;
        }
        (v.iter().map(|s| s * s).sum::<f32>() / v.len() as f32).sqrt()
    }

    #[test]
    fn resampler_output_length_tracks_ratio() {
        for (inr, outr) in [(48_000u32, 16_000u32), (16_000, 48_000), (44_100, 16_000), (16_000, 44_100)] {
            let mut r = SincResampler::new(inr, outr);
            let mut out = Vec::new();
            r.process(&vec![0.0; inr as usize], &mut out);
            let expect = outr as f64;
            let got = out.len() as f64;
            // Only the kernel look-ahead (< 1% of a second) may still be pending.
            assert!((expect - got).abs() / expect < 0.01, "{inr}->{outr}: {got} vs {expect}");
        }
    }

    #[test]
    fn resampler_same_rate_is_passthrough() {
        let mut r = SincResampler::new(16_000, 16_000);
        let input = sine(16_000, 440.0, 500);
        let mut out = Vec::new();
        r.process(&input, &mut out);
        assert_eq!(out, input);
    }

    #[test]
    fn downsample_keeps_voice_band_tone() {
        let input = sine(48_000, 1_000.0, 48_000);
        let mut r = SincResampler::new(48_000, 16_000);
        let mut out = Vec::new();
        r.process(&input, &mut out);
        let ideal = sine(16_000, 1_000.0, out.len());
        // Skip the start-up transient (zero history) and compare sample by sample.
        let err: Vec<f32> = out[200..]
            .iter()
            .zip(&ideal[200..])
            .map(|(a, b)| a - b)
            .collect();
        assert!(rms(&err) < 0.01, "rms error {}", rms(&err));
    }

    #[test]
    fn downsample_rejects_out_of_band_tone() {
        // 10 kHz is above the 8 kHz Nyquist of 16 kHz output: nearest-neighbour decimation aliased it to
        // 6 kHz at full level, the band-limited resampler must remove it.
        let input = sine(48_000, 10_000.0, 48_000);
        let mut r = SincResampler::new(48_000, 16_000);
        let mut out = Vec::new();
        r.process(&input, &mut out);
        let level = rms(&out[200..]);
        assert!(level < 0.005, "alias level {level}");
    }

    #[test]
    fn upsample_reconstructs_tone() {
        let input = sine(16_000, 1_000.0, 16_000);
        let mut r = SincResampler::new(16_000, 48_000);
        let mut out = Vec::new();
        r.process(&input, &mut out);
        let ideal = sine(48_000, 1_000.0, out.len());
        let err: Vec<f32> = out[600..]
            .iter()
            .zip(&ideal[600..])
            .map(|(a, b)| a - b)
            .collect();
        assert!(rms(&err) < 0.01, "rms error {}", rms(&err));
    }

    #[test]
    fn chunked_processing_matches_one_shot() {
        let input = sine(44_100, 700.0, 9_000);
        let mut one = SincResampler::new(44_100, 16_000);
        let mut a = Vec::new();
        one.process(&input, &mut a);
        let mut chunked = SincResampler::new(44_100, 16_000);
        let mut b = Vec::new();
        let mut off = 0usize;
        for (i, size) in [441usize, 7, 1000, 13, 2205].iter().cycle().enumerate() {
            if off >= input.len() || i > 1000 {
                break;
            }
            let end = (off + size).min(input.len());
            chunked.process(&input[off..end], &mut b);
            off = end;
        }
        assert_eq!(a.len(), b.len());
        for (x, y) in a.iter().zip(&b) {
            assert!((x - y).abs() < 1e-5);
        }
    }

    #[test]
    fn resampler_reset_clears_history() {
        let mut r = SincResampler::new(48_000, 16_000);
        let mut out = Vec::new();
        r.process(&vec![1.0; 4_800], &mut out);
        r.reset();
        out.clear();
        r.process(&vec![0.0; 4_800], &mut out);
        assert!(out.iter().all(|s| s.abs() < 1e-6));
    }

    #[test]
    fn playout_waits_for_prebuffer_then_plays() {
        let mut q = PlayoutQueue::with_limits(100, 200, 400);
        let mut out = vec![1.0f32; 50];
        q.push(&[0.5; 60]);
        assert_eq!(q.pull(&mut out), 0);
        assert!(out.iter().all(|s| *s == 0.0));
        q.push(&[0.5; 60]);
        assert_eq!(q.pull(&mut out), 50);
        assert!(out.iter().all(|s| (*s - 0.5).abs() < 1e-6));
        assert_eq!(q.len(), 70);
    }

    #[test]
    fn playout_underrun_fades_and_rebuffers() {
        let mut q = PlayoutQueue::with_limits(10, 20, 40);
        q.push(&[0.8; 12]);
        let mut out = vec![0.0f32; 30];
        assert_eq!(q.pull(&mut out), 12);
        assert_eq!(q.underruns, 1);
        // Fade: monotonically decreasing magnitude after the last real sample, ending at silence.
        assert!(out[12] < 0.8 && out[12] > 0.0);
        assert_eq!(out[29], 0.0);
        // Must wait for the prebuffer again.
        q.push(&[0.8; 5]);
        assert_eq!(q.pull(&mut out[..4]), 0);
    }

    #[test]
    fn playout_is_bounded() {
        let mut q = PlayoutQueue::with_limits(10, 100, 200);
        for _ in 0..100 {
            q.push(&[0.1; 37]);
        }
        assert!(q.len() <= 200);
        assert!(q.trims > 0);
        q.push(&[f32::NAN, f32::INFINITY]);
        let mut out = vec![0.0f32; q.len()];
        q.pull(&mut out);
        assert!(out.iter().all(|s| s.is_finite()));
    }

    /// Needs real audio hardware: run with `cargo test --lib -- --ignored device_enumeration`.
    #[test]
    #[ignore]
    fn device_enumeration_survives_thread_exit() {
        // The first enumeration happens on a short-lived thread, like the old device scan did.
        let first = std::thread::spawn(|| super::enumerate_device_names(true))
            .join()
            .expect("scan thread");
        let second = std::thread::spawn(|| super::enumerate_device_names(true))
            .join()
            .expect("scan thread");
        assert!(first.is_some() && second.is_some());
        assert_eq!(first, second);
    }

    #[test]
    fn dc_blocker_removes_offset() {
        let mut dc = DcBlocker::new(16_000);
        let mut buf = vec![0.3f32; 16_000];
        dc.process(&mut buf);
        assert!(buf[15_999].abs() < 0.01, "residual {}", buf[15_999]);
    }
}
