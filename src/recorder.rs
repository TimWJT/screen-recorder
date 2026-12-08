//! Hardware-accelerated screen capture engine (`ddagrab` + auto-detected GPU encoder)
//! synchronized with native WASAPI audio and Alt+Tab focus tracking.

use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;

use crate::audio::{AudioCapture, AudioSource};
use crate::capture_target::CaptureSpec;
use crate::focus::{FocusSummary, FocusTracker};
use crate::monitors::MonitorInfo;
use crate::settings::{QualityPreset, Settings};
use crate::util::temp_dir;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoEncoder {
    Nvenc,
    Amf,
    Qsv,
    MediaFoundation,
    X264,
}

impl VideoEncoder {
    pub fn from_ffmpeg_name(name: &str) -> Option<Self> {
        match name {
            "h264_nvenc" => Some(Self::Nvenc),
            "h264_amf" => Some(Self::Amf),
            "h264_qsv" => Some(Self::Qsv),
            "h264_mf" => Some(Self::MediaFoundation),
            "libx264" => Some(Self::X264),
            _ => None,
        }
    }

    pub fn ffmpeg_name(self) -> &'static str {
        match self {
            Self::Nvenc => "h264_nvenc",
            Self::Amf => "h264_amf",
            Self::Qsv => "h264_qsv",
            Self::MediaFoundation => "h264_mf",
            Self::X264 => "libx264",
        }
    }

    pub fn badge(self) -> &'static str {
        match self {
            Self::Nvenc => "NVENC GPU",
            Self::Amf => "AMF GPU",
            Self::Qsv => "QSV GPU",
            Self::MediaFoundation => "HW GPU",
            Self::X264 => "CPU x264",
        }
    }

    pub fn quality_args(self, quality: QualityPreset) -> Vec<&'static str> {
        match (self, quality) {
            (Self::Nvenc, QualityPreset::High) => vec!["-preset", "p5", "-rc", "vbr", "-cq", "16", "-b:v", "0"],
            (Self::Nvenc, QualityPreset::Balanced) => vec!["-preset", "p4", "-rc", "vbr", "-cq", "21", "-b:v", "0"],
            (Self::Amf, QualityPreset::High) => vec!["-quality", "quality", "-rc", "cqp", "-qp_i", "16", "-qp_p", "16"],
            (Self::Amf, QualityPreset::Balanced) => vec!["-quality", "balanced", "-rc", "cqp", "-qp_i", "21", "-qp_p", "21"],
            // "faster", not "fast": at 3200x2000 "fast" dropped to ~54 fps vs ~58.
            (Self::Qsv, QualityPreset::High) => vec!["-preset", "faster", "-global_quality", "16"],
            (Self::Qsv, QualityPreset::Balanced) => vec!["-preset", "veryfast", "-global_quality", "21"],
            (Self::MediaFoundation, QualityPreset::High) => vec!["-b:v", "22M"],
            (Self::MediaFoundation, QualityPreset::Balanced) => vec!["-b:v", "12M"],
            (Self::X264, QualityPreset::High) => vec!["-preset", "superfast", "-crf", "16"],
            (Self::X264, QualityPreset::Balanced) => vec!["-preset", "ultrafast", "-crf", "21"],
        }
    }
}

/// What the encoder probe found: the best H.264 encoder, and whether Intel Quick Sync works
/// (needed for the GPU-only capture path, which is the only one that reaches 60 fps on a
/// high-resolution screen driven by an Intel GPU).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderProbe {
    pub best: VideoEncoder,
    pub qsv: bool,
}

/// Probe which hardware H.264 encoders work on this PC (background thread; the result is
/// cached in settings, so this only runs on first launch or after a recording fails).
pub fn detect_encoders(ffmpeg: &Path) -> EncoderProbe {
    let candidates = [
        VideoEncoder::Nvenc,
        VideoEncoder::Amf,
        VideoEncoder::Qsv,
        VideoEncoder::MediaFoundation,
    ];
    let mut best = VideoEncoder::X264;
    let mut qsv = false;
    for enc in candidates {
        if encoder_works(ffmpeg, enc) {
            best = enc;
            qsv = enc == VideoEncoder::Qsv;
            break;
        }
    }
    if !qsv && matches!(best, VideoEncoder::Nvenc | VideoEncoder::Amf) {
        qsv = encoder_works(ffmpeg, VideoEncoder::Qsv);
    }
    EncoderProbe { best, qsv }
}

fn encoder_works(ffmpeg: &Path, enc: VideoEncoder) -> bool {
    Command::new(ffmpeg)
        .creation_flags(CREATE_NO_WINDOW)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=256x256:d=0.05:r=30",
            "-frames:v",
            "2",
            "-pix_fmt",
            "yuv420p",
            "-c:v",
            enc.ffmpeg_name(),
            "-f",
            "null",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// How one recording attempt captures and encodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapturePlan {
    pub encoder: VideoEncoder,
    /// Keep frames on the GPU: `ddagrab -> hwmap(qsv) -> vpp_qsv -> h264_qsv`. Only for a
    /// screen on an Intel GPU. Measured 59.6 fps at 3200x2000 vs 47.5 fps for the CPU path.
    pub zero_copy: bool,
}

impl CapturePlan {
    pub fn describe(self) -> &'static str {
        if self.zero_copy {
            "QSV Direct"
        } else {
            self.encoder.badge()
        }
    }
}

/// Recording attempts in order of preference. If FFmpeg fails in the first seconds of a
/// recording, the app moves on to the next plan (covers GPU paths that probe fine but fail
/// on a real screen, e.g. NVENC with a screen on a second GPU).
pub fn capture_plans(best: VideoEncoder, qsv_ok: bool, monitor: &MonitorInfo, mic: bool) -> Vec<CapturePlan> {
    let mut plans = Vec::new();
    let even = monitor.width % 2 == 0 && monitor.height % 2 == 0;
    let zero_copy = qsv_ok && even && monitor.vendor_id == crate::monitors::VENDOR_INTEL;
    // While any app has the mic open, Intel Smart Sound mic processing halves QSV on this
    // laptop (QSV Direct 3200x2000: ~57 -> ~25 fps; ffmpeg alone with the mic open did the
    // same). NVENC isn't affected (~52 fps with the mic), so it goes first then.
    if mic && zero_copy && best == VideoEncoder::Nvenc {
        plans.push(CapturePlan { encoder: best, zero_copy: false });
    }
    if zero_copy {
        plans.push(CapturePlan { encoder: VideoEncoder::Qsv, zero_copy: true });
    }
    let mut add = |encoder| {
        let p = CapturePlan { encoder, zero_copy: false };
        if !plans.contains(&p) {
            plans.push(p);
        }
    };
    add(best);
    if qsv_ok {
        add(VideoEncoder::Qsv);
    }
    add(VideoEncoder::X264);
    plans
}

/// Target capture size (even) for a `src_w` x `src_h` picture, and whether it's scaled.
/// Smaller than `max_height` (e.g. a 900x600 region at 1080p) records at its own size.
fn capture_size(src_w: i32, src_h: i32, max_height: Option<i32>) -> (i32, i32, bool) {
    match max_height {
        Some(max_h) if src_h > max_h => {
            let h = (max_h / 2) * 2;
            let w = (((src_w as f64 * h as f64) / src_h as f64).round() as i32 / 2) * 2;
            (w.max(2), h.max(2), true)
        }
        _ => {
            let w = ((src_w / 2) * 2).max(2);
            let h = ((src_h / 2) * 2).max(2);
            (w, h, w != src_w || h != src_h)
        }
    }
}

/// The `-filter_complex` graph for one plan. A crop is done by `ddagrab` itself, on the GPU.
fn capture_filter(plan: CapturePlan, spec: &CaptureSpec, fps: u32, w: i32, h: i32, scaled: bool) -> String {
    let crop = match spec.crop {
        Some(c) => format!(":offset_x={}:offset_y={}:video_size={}x{}", c.x, c.y, c.width, c.height),
        None => String::new(),
    };
    let grab = format!(
        "ddagrab=output_idx={}{crop}:framerate={}:draw_mouse=1",
        spec.monitor.output_idx, fps
    );
    if plan.zero_copy {
        let size = if scaled { format!("w={w}:h={h}:") } else { String::new() };
        // vpp_qsv converts with BT.709, limited range (checked against swscale), while the
        // frames still carry ddagrab's "full-range RGB" tags: label the file with the truth.
        return format!("{grab},hwmap=derive_device=qsv,format=qsv,vpp_qsv={size}format=nv12,{TAGS_709}");
    }
    let scale = if scaled { format!(",scale={w}:{h}:flags=bicubic") } else { String::new() };
    if takes_bgra(plan.encoder) {
        // NVENC converts BGRA to YUV 4:2:0 on the GPU (BT.601, limited range: the same pixels
        // as FFmpeg's CPU conversion). Skipping the CPU conversion took 3200x2000 from ~27-47
        // to ~48-54 fps on the Intel + RTX 4050 laptop. ddagrab tags its frames as full-range
        // RGB, which would end up in the file's colour info, so say what NVENC really writes.
        format!("{grab},hwdownload,format=bgra{scale},{TAGS_601}")
    } else {
        // FFmpeg's CPU conversion is BT.601 too; untagged, players would guess BT.709 for HD.
        format!("{grab},hwdownload,format=bgra{scale},format=yuv420p,{TAGS_601}")
    }
}

/// Colour labels for what each conversion really produces (screen content is sRGB).
const TAGS_601: &str = "setparams=colorspace=bt470bg:range=tv:color_primaries=bt709:color_trc=iec61966-2-1";
const TAGS_709: &str = "setparams=colorspace=bt709:range=tv:color_primaries=bt709:color_trc=iec61966-2-1";

/// Encoders fed BGRA straight from the capture (they convert to YUV themselves, on the GPU).
fn takes_bgra(encoder: VideoEncoder) -> bool {
    encoder == VideoEncoder::Nvenc
}

/// Live progress on stdout: lets [`watch_progress`] find when the first frame happened.
pub const PROGRESS_ARGS: [&str; 4] = ["-progress", "pipe:1", "-stats_period", "0.2"];

/// The FFmpeg screen-capture command for `plan` and `spec`, up to the output options (the
/// caller adds the muxer, `PROGRESS_ARGS` and the file). Also returns the capture size.
pub fn capture_command(ffmpeg: &Path, plan: CapturePlan, spec: &CaptureSpec, settings: &Settings) -> (Command, i32, i32) {
    let fps = settings.fps;
    let encoder = plan.encoder;
    let monitor = &spec.monitor;
    let (src_w, src_h) = spec.size();
    let (cap_w, cap_h, scaled) = capture_size(src_w, src_h, settings.resolution.max_height());
    let filter = capture_filter(plan, spec, fps, cap_w, cap_h, scaled);
    let mut cmd = Command::new(ffmpeg);
    cmd.creation_flags(CREATE_NO_WINDOW)
        .args(["-hide_banner", "-loglevel", "error", "-y", "-filter_threads", "4"]);
    // Screens on a second GPU need ddagrab pointed at that GPU. Only pass it when needed:
    // on adapter 0 (ffmpeg's default anyway) the explicit device made NVENC fail with
    // "no encode device" on this Intel + NVIDIA laptop, because NVENC then tried to use
    // the Intel D3D11 device.
    if monitor.adapter_idx != 0 {
        cmd.args([
            "-init_hw_device",
            &format!("d3d11va=sr:{}", monitor.adapter_idx),
            "-filter_hw_device",
            "sr",
        ]);
    }
    cmd.args(["-filter_complex", &filter, "-c:v", encoder.ffmpeg_name()])
        .args(encoder.quality_args(settings.quality))
        // One keyframe a second: trim previews seek fast and replay segments cut cleanly.
        .args(["-g", &fps.to_string()]);
    if !plan.zero_copy && !takes_bgra(encoder) {
        // The GPU paths already hand the encoder frames it converts itself; forcing a pixel
        // format there would insert a CPU conversion.
        cmd.args(["-pix_fmt", "yuv420p"]);
    }
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    (cmd, cap_w, cap_h)
}

/// Drain stderr on a thread. Left unread, the pipe fills up if FFmpeg keeps logging errors
/// and FFmpeg then blocks, freezing the recording. Keeps the first few KB (the root cause
/// is usually the first error) to show on failure.
pub fn drain_stderr(child: &mut Child) -> Arc<Mutex<String>> {
    let stderr_tail = Arc::new(Mutex::new(String::new()));
    if let Some(mut err) = child.stderr.take() {
        let tail = stderr_tail.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 1024];
            while let Ok(n) = err.read(&mut buf) {
                if n == 0 {
                    break;
                }
                if let Ok(mut t) = tail.lock() {
                    if t.len() < 4096 {
                        t.push_str(&String::from_utf8_lossy(&buf[..n]));
                    }
                }
            }
        });
    }
    stderr_tail
}

/// Seconds from `started_at` to the video's first frame, from FFmpeg's progress reports.
/// Each report says "video written up to T" at wall time W, so the first frame was at most
/// W - T after Start (encoder latency only makes it look later). The smallest W - T seen is
/// the best estimate. This is immune to how long FFmpeg takes to react to 'q' at the end,
/// which skewed a length-based estimate by ~0.4 s in testing.
///
/// `frames`, if given, gets (wall time, frames encoded so far) from each report, for
/// [`FrameLog::recent_fps`].
pub fn watch_progress(child: &mut Child, started_at: Instant, frames: Option<FrameLog>) -> Arc<Mutex<Option<f64>>> {
    let video_start = Arc::new(Mutex::new(None::<f64>));
    if let Some(out) = child.stdout.take() {
        let vs = video_start.clone();
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
                if let (Some(log), Some(n)) = (&frames, line.strip_prefix("frame=")) {
                    if let Ok(n) = n.trim().parse::<u64>() {
                        log.push(Instant::now(), n);
                    }
                    continue;
                }
                let Some(v) = line.strip_prefix("out_time_us=") else {
                    continue;
                };
                let Ok(us) = v.trim().parse::<f64>() else {
                    continue;
                };
                if us <= 0.0 {
                    continue;
                }
                let est = started_at.elapsed().as_secs_f64() - us / 1_000_000.0;
                if let Ok(mut g) = vs.lock() {
                    *g = Some(g.map_or(est, |cur: f64| cur.min(est)));
                }
            }
        });
    }
    video_start
}

/// Frames FFmpeg has encoded over the last few seconds, from its progress reports.
///
/// `ddagrab` repeats the last frame when the screen doesn't change, so even a still screen
/// gives the full rate (checked: ~48-50 fps at 3200x2000 on a still screen). A low rate
/// means the capture or encoder can't keep up, e.g. QSV Direct while a mic is open (~25).
#[derive(Clone, Default)]
pub struct FrameLog(Arc<Mutex<std::collections::VecDeque<(Instant, u64)>>>);

impl FrameLog {
    const KEEP: Duration = Duration::from_secs(6);

    fn push(&self, at: Instant, frames: u64) {
        if let Ok(mut q) = self.0.lock() {
            q.push_back((at, frames));
            while q.front().is_some_and(|(t, _)| at.duration_since(*t) > Self::KEEP) {
                q.pop_front();
            }
        }
    }

    /// Frames per second over the last `window` (needs reports covering most of it).
    pub fn recent_fps(&self, window: Duration) -> Option<f64> {
        let q = self.0.lock().ok()?;
        let &(last_t, last_n) = q.back()?;
        let &(first_t, first_n) = q.iter().find(|(t, _)| last_t.duration_since(*t) <= window)?;
        let span = last_t.duration_since(first_t).as_secs_f64();
        (span >= window.as_secs_f64() * 0.8).then(|| last_n.saturating_sub(first_n) as f64 / span)
    }
}

/// Below this share of the fps setting, a recording counts as too slow to keep quiet about.
pub(crate) const SLOW_SHARE: f64 = 0.6;

#[derive(Debug, Clone)]
pub struct RecordedClip {
    pub video_path: PathBuf,
    pub sys_audio_path: Option<PathBuf>,
    pub mic_audio_path: Option<PathBuf>,
    /// Seconds to add to a video timestamp to get the matching position in each WAV file.
    /// (The video's first frame lands later than the audio's because FFmpeg takes time to start.)
    pub sys_audio_offset: f64,
    pub mic_audio_offset: f64,
    /// Length of the recorded video file in seconds; trim points are on this timeline.
    pub duration: f64,
    pub width: i32,
    pub height: i32,
    pub fps: u32,
    pub focus: FocusSummary,
    pub trim_start: f64,
    pub trim_end: f64,
    pub auto_trimmed: bool,
}

impl RecordedClip {
    pub fn trimmed_duration(&self) -> f64 {
        (self.trim_end - self.trim_start).max(0.1)
    }

    pub fn cleanup_temp_files(&self) {
        let _ = std::fs::remove_file(&self.video_path);
        if let Some(p) = &self.sys_audio_path {
            let _ = std::fs::remove_file(p);
        }
        if let Some(p) = &self.mic_audio_path {
            let _ = std::fs::remove_file(p);
        }
    }
}

pub struct ActiveRecording {
    child: Child,
    stderr_tail: Arc<Mutex<String>>,
    plan: CapturePlan,
    video_start: Arc<Mutex<Option<f64>>>,
    ffmpeg: PathBuf,
    video_path: PathBuf,
    sys_audio: Option<AudioCapture>,
    mic_audio: Option<AudioCapture>,
    focus: FocusTracker,
    started_at: Instant,
    monitor: MonitorInfo,
    /// Window mode: the picked window's title, used instead of the Alt+Tab target's.
    fixed_title: Option<String>,
    fps: u32,
    auto_cut_enabled: bool,
    wanted_sys_audio: bool,
    wanted_mic: bool,
    frames: FrameLog,
    /// Lowest fps seen once it fell below [`SLOW_SHARE`] of the setting (shown once, then
    /// repeated in the stop warnings).
    slow_fps: Option<f64>,
}

/// Result of [`ActiveRecording::stop`]: the clip plus any non-fatal problems to show the user.
pub struct StopOutcome {
    pub clip: RecordedClip,
    pub warnings: Vec<String>,
}

impl ActiveRecording {
    pub fn start(
        ffmpeg: &Path,
        plan: CapturePlan,
        spec: &CaptureSpec,
        settings: &Settings,
        recorder_hwnd: HWND,
    ) -> Result<Self, String> {
        let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S_%3f").to_string();
        let dir = temp_dir();
        let video_path = dir.join(format!("raw_{stamp}.mkv"));
        let sys_path = dir.join(format!("sys_{stamp}.wav"));
        let mic_path = dir.join(format!("mic_{stamp}.wav"));

        let fps = settings.fps;
        let (mut cmd, cap_w, cap_h) = capture_command(ffmpeg, plan, spec, settings);
        cmd.args(["-f", "matroska"]).args(PROGRESS_ARGS).arg(&video_path);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to start FFmpeg: {e}"))?;
        crate::util::kill_with_app(&child);
        let started_at = Instant::now();
        let stderr_tail = drain_stderr(&mut child);
        let frames = FrameLog::default();
        let video_start = watch_progress(&mut child, started_at, Some(frames.clone()));
        let monitor = &spec.monitor;

        let sys_audio = if settings.capture_system_audio {
            AudioCapture::start(AudioSource::SystemLoopback, settings.sys_audio_device_id.clone(), sys_path, started_at).ok()
        } else {
            None
        };
        let mic_audio = if settings.capture_mic {
            AudioCapture::start(AudioSource::Microphone, settings.mic_device_id.clone(), mic_path, started_at).ok()
        } else {
            None
        };
        let focus = FocusTracker::start(recorder_hwnd, started_at);

        Ok(Self {
            child,
            stderr_tail,
            plan,
            video_start,
            ffmpeg: ffmpeg.to_path_buf(),
            video_path,
            sys_audio,
            mic_audio,
            focus,
            started_at,
            monitor: MonitorInfo {
                width: cap_w,
                height: cap_h,
                ..monitor.clone()
            },
            fixed_title: spec.target_title.clone(),
            fps,
            auto_cut_enabled: settings.auto_cut_alt_tab,
            wanted_sys_audio: settings.capture_system_audio,
            wanted_mic: settings.capture_mic,
            frames,
            slow_fps: None,
        })
    }

    /// `Some(fps)` the first time the recording runs well below its fps setting (after the
    /// first few seconds, measured over 3 s). Later calls track the lowest rate quietly.
    pub fn check_slow(&mut self) -> Option<f64> {
        if self.started_at.elapsed() < Duration::from_secs(4) {
            return None;
        }
        let fps = self.frames.recent_fps(Duration::from_secs(3))?;
        if fps >= self.fps as f64 * SLOW_SHARE {
            return None;
        }
        let first = self.slow_fps.is_none();
        self.slow_fps = Some(self.slow_fps.map_or(fps, |f| f.min(fps)));
        first.then_some(fps)
    }

    /// `Some(error)` if FFmpeg has already quit on its own (bad monitor, missing `ddagrab`,
    /// encoder failure...). Polled from the UI timer so failures show up straight away
    /// instead of after the user presses Stop.
    pub fn poll_failure(&mut self) -> Option<String> {
        match self.child.try_wait() {
            Ok(Some(_)) => {
                // Give the stderr thread a moment to collect the final lines.
                std::thread::sleep(Duration::from_millis(60));
                Some(self.ffmpeg_error("Recording stopped: FFmpeg quit unexpectedly."))
            }
            _ => None,
        }
    }

    fn ffmpeg_error(&self, prefix: &str) -> String {
        ffmpeg_error(&self.stderr_tail, prefix)
    }

    pub fn plan(&self) -> CapturePlan {
        self.plan
    }

    pub fn elapsed_secs(&self) -> f64 {
        self.started_at.elapsed().as_secs_f64()
    }

    pub fn audio_level(&self) -> f32 {
        let s = self.sys_audio.as_ref().map(|a| a.level()).unwrap_or(0.0);
        let m = self.mic_audio.as_ref().map(|a| a.level()).unwrap_or(0.0);
        s.max(m)
    }

    pub fn focus_snapshot(&self) -> FocusSummary {
        self.focus.snapshot()
    }

    /// Gracefully stop video + audio + focus tracker and produce a `RecordedClip`.
    pub fn stop(mut self) -> Result<StopOutcome, String> {
        let elapsed = self.started_at.elapsed().as_secs_f64();
        let mut focus = self.focus.stop();
        if let Some(t) = self.fixed_title.take() {
            focus.target_title = Some(t);
        }

        // Send 'q' to FFmpeg stdin for clean Matroska finalization
        if let Some(mut stdin) = self.child.stdin.take() {
            let _ = stdin.write_all(b"q\n");
            let _ = stdin.flush();
        }

        // Wait up to 4 seconds for FFmpeg to flush and exit cleanly. Audio keeps recording
        // until FFmpeg is done so it also covers the last frames FFmpeg grabs after 'q'.
        let wait_start = Instant::now();
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {
                    if wait_start.elapsed() > Duration::from_secs(4) {
                        let _ = self.child.kill();
                        let _ = self.child.wait();
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(_) => break,
            }
        }

        let sys_stop = self.sys_audio.take().map(|a| a.stop());
        let mic_stop = self.mic_audio.take().map(|a| a.stop());
        let sys_problem = sys_stop.as_ref().and_then(|a| a.problem.clone());
        let mic_problem = mic_stop.as_ref().and_then(|a| a.problem.clone());
        let sys_audio = sys_stop.and_then(|a| a.file);
        let mic_audio = mic_stop.and_then(|a| a.file);

        if !self.video_path.exists()
            || std::fs::metadata(&self.video_path).map(|m| m.len()).unwrap_or(0) < 1024
        {
            // Clean up everything this attempt left in %TEMP%.
            let _ = std::fs::remove_file(&self.video_path);
            for (p, _) in sys_audio.iter().chain(mic_audio.iter()) {
                let _ = std::fs::remove_file(p);
            }
            return Err(ffmpeg_error(&self.stderr_tail, "Recording produced no video."));
        }

        // The video starts when FFmpeg delivers its first frame, some time after we pressed
        // Start. Use the progress-based estimate; fall back to wall time minus file length.
        let video_duration = probe_duration(&self.ffmpeg, &self.video_path)
            .filter(|d| *d > 0.0 && *d <= elapsed + 5.0)
            .unwrap_or(elapsed);
        let measured = self.video_start.lock().ok().and_then(|g| *g);
        let delay = measured
            .unwrap_or(elapsed - video_duration)
            .clamp(0.0, 10.0);
        let duration = video_duration.max(0.2);

        let mut warnings = Vec::new();
        if let Some(f) = self.slow_fps {
            warnings.push(slow_message(f, self.fps, "Parts of this clip ran"));
        }
        if self.wanted_sys_audio {
            match (&sys_audio, sys_problem) {
                (None, p) => warnings.push(format!(
                    "System audio wasn't captured ({}).",
                    p.unwrap_or_else(|| "no output device?".into())
                )),
                (Some(_), Some(p)) => warnings.push(format!("System audio: {p}.")),
                _ => {}
            }
        }
        if self.wanted_mic {
            match (&mic_audio, mic_problem) {
                (None, p) => warnings.push(format!(
                    "Microphone wasn't captured ({}).",
                    p.unwrap_or_else(|| "no mic, or access blocked in Windows privacy settings?".into())
                )),
                (Some(_), Some(p)) => warnings.push(format!("Microphone: {p}.")),
                _ => {}
            }
        }

        let (sys_audio_path, sys_audio_offset) = match sys_audio {
            Some((p, off)) => (Some(p), delay - off),
            None => (None, 0.0),
        };
        let (mic_audio_path, mic_audio_offset) = match mic_audio {
            Some((p, off)) => (Some(p), delay - off),
            None => (None, 0.0),
        };

        let focus = focus.shifted(delay);
        let (trim_start, trim_end, auto_trimmed) =
            focus.compute_auto_trim(duration, self.auto_cut_enabled);

        let clip = RecordedClip {
            video_path: self.video_path,
            sys_audio_path,
            mic_audio_path,
            sys_audio_offset,
            mic_audio_offset,
            duration,
            width: self.monitor.width,
            height: self.monitor.height,
            fps: self.fps,
            focus,
            trim_start,
            trim_end,
            auto_trimmed,
        };
        Ok(StopOutcome { clip, warnings })
    }
}

pub fn ffmpeg_error(stderr_tail: &Mutex<String>, prefix: &str) -> String {
    let tail = stderr_tail.lock().map(|t| t.clone()).unwrap_or_default();
    match first_meaningful_line(&tail) {
        Some(line) => match friendly_capture_error(&line) {
            Some(msg) => msg.to_string(),
            None => format!("{prefix} {line}"),
        },
        None => prefix.to_string(),
    }
}

/// Plain-English text for FFmpeg errors whose cause isn't obvious from the raw line.
pub fn friendly_capture_error(line: &str) -> Option<&'static str> {
    let l = line.to_ascii_lowercase();
    if l.contains("access") && (l.contains("denied") || l.contains("lost")) {
        // Desktop Duplication stops while a UAC prompt, the lock screen or Ctrl+Alt+Del shows.
        return Some(
            "Windows paused screen capture (a UAC prompt or the lock screen appeared). Start a new recording.",
        );
    }
    None
}

/// Read a media file's duration from `ffmpeg -i` (works without ffprobe).
pub fn probe_duration(ffmpeg: &Path, file: &Path) -> Option<f64> {
    let out = Command::new(ffmpeg)
        .creation_flags(CREATE_NO_WINDOW)
        .args(["-hide_banner", "-i"])
        .arg(file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stderr);
    let rest = text.split("Duration:").nth(1)?;
    let stamp = rest.trim_start().split(',').next()?.trim();
    let mut parts = stamp.split(':');
    let h: f64 = parts.next()?.parse().ok()?;
    let m: f64 = parts.next()?.parse().ok()?;
    let s: f64 = parts.next()?.parse().ok()?;
    Some(h * 3600.0 + m * 60.0 + s)
}

/// First real FFmpeg error line (usually the root cause), without the `[filter @ 0x...]` prefix, kept short for the banner.
pub fn first_meaningful_line(log: &str) -> Option<String> {
    let line = log
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.contains("Terminating thread") && !l.contains("Task finished"))?;
    let line = match (line.starts_with('['), line.find("] ")) {
        (true, Some(i)) => &line[i + 2..],
        _ => line,
    };
    Some(line.chars().take(140).collect())
}

/// What to tell the user about a slow recording.
pub fn slow_message(fps: f64, setting: u32, lead: &str) -> String {
    format!("{lead} at only ~{fps:.0} fps (set to {setting}). Close heavy apps or lower Resolution/FPS.")
}

#[cfg(test)]
mod tests {
    #[test]
    fn frame_log_measures_recent_fps() {
        let log = super::FrameLog::default();
        let t0 = std::time::Instant::now();
        // 25 fps for 5 s, reported every 0.2 s.
        for i in 0..=25u64 {
            log.push(t0 + std::time::Duration::from_millis(i * 200), i * 5);
        }
        let fps = log.recent_fps(std::time::Duration::from_secs(3)).unwrap();
        assert!((fps - 25.0).abs() < 0.5, "{fps}");
        // Not enough history yet: no answer.
        let short = super::FrameLog::default();
        short.push(t0, 0);
        short.push(t0 + std::time::Duration::from_millis(400), 24);
        assert!(short.recent_fps(std::time::Duration::from_secs(3)).is_none());
    }

    use super::*;

    fn screen(vendor_id: u32, width: i32, height: i32) -> MonitorInfo {
        MonitorInfo {
            vendor_id,
            width,
            height,
            ..MonitorInfo::fallback()
        }
    }

    #[test]
    fn intel_screen_with_qsv_tries_zero_copy_first() {
        let plans = capture_plans(VideoEncoder::Nvenc, true, &screen(0x8086, 3200, 2000), false);
        assert_eq!(plans[0], CapturePlan { encoder: VideoEncoder::Qsv, zero_copy: true });
        assert_eq!(plans[1], CapturePlan { encoder: VideoEncoder::Nvenc, zero_copy: false });
        assert_eq!(plans.last().unwrap().encoder, VideoEncoder::X264);
        // With the mic on, NVENC goes first and QSV Direct stays as the fallback.
        let mic = capture_plans(VideoEncoder::Nvenc, true, &screen(0x8086, 3200, 2000), true);
        assert_eq!(mic[0], CapturePlan { encoder: VideoEncoder::Nvenc, zero_copy: false });
        assert_eq!(mic[1], CapturePlan { encoder: VideoEncoder::Qsv, zero_copy: true });
        assert_eq!(mic.iter().filter(|p| p.encoder == VideoEncoder::Nvenc).count(), 1);
        // Without NVENC the mic changes nothing.
        let qsv = capture_plans(VideoEncoder::Qsv, true, &screen(0x8086, 3200, 2000), true);
        assert!(qsv[0].zero_copy);
    }

    #[test]
    fn no_zero_copy_without_qsv_or_on_other_gpus() {
        for plans in [
            capture_plans(VideoEncoder::Nvenc, false, &screen(0x8086, 1920, 1080), false),
            capture_plans(VideoEncoder::Nvenc, true, &screen(0x10DE, 1920, 1080), false),
            capture_plans(VideoEncoder::Qsv, true, &screen(0x8086, 1921, 1080), false),
        ] {
            assert!(plans.iter().all(|p| !p.zero_copy), "{plans:?}");
        }
    }

    #[test]
    fn plans_have_no_duplicates() {
        let plans = capture_plans(VideoEncoder::X264, false, &screen(0, 1920, 1080), false);
        assert_eq!(plans, vec![CapturePlan { encoder: VideoEncoder::X264, zero_copy: false }]);
    }

    #[test]
    fn capture_size_and_filters() {
        let m = CaptureSpec::whole(screen(0x8086, 3200, 2000));
        assert_eq!(capture_size(3200, 2000, Some(1080)), (1728, 1080, true));
        assert_eq!(capture_size(3200, 2000, None), (3200, 2000, false));
        // A region smaller than the cap keeps its own size.
        assert_eq!(capture_size(900, 600, Some(1080)), (900, 600, false));
        let zc = CapturePlan { encoder: VideoEncoder::Qsv, zero_copy: true };
        assert!(capture_filter(zc, &m, 60, 1728, 1080, true).ends_with(&format!("vpp_qsv=w=1728:h=1080:format=nv12,{TAGS_709}")));
        assert!(capture_filter(zc, &m, 60, 3200, 2000, false).ends_with(&format!("vpp_qsv=format=nv12,{TAGS_709}")));
        let cpu = CapturePlan { encoder: VideoEncoder::Nvenc, zero_copy: false };
        assert!(capture_filter(cpu, &m, 60, 3200, 2000, false).contains("hwdownload"));
        assert!(!capture_filter(cpu, &m, 60, 3200, 2000, false).contains("offset_x"));
        // NVENC gets BGRA (no CPU conversion), with honest colour tags; x264 gets yuv420p.
        let nv = capture_filter(cpu, &m, 60, 1728, 1080, true);
        assert!(nv.ends_with(&format!("format=bgra,scale=1728:1080:flags=bicubic,{TAGS_601}")), "{nv}");
        assert!(!nv.contains("yuv420p"));
        let x264 = CapturePlan { encoder: VideoEncoder::X264, zero_copy: false };
        assert!(capture_filter(x264, &m, 60, 3200, 2000, false).ends_with(&format!("format=bgra,format=yuv420p,{TAGS_601}")));
    }

    #[test]
    fn crop_goes_into_ddagrab() {
        let spec = CaptureSpec {
            crop: Some(crate::capture_target::CropRect { x: 101, y: 57, width: 900, height: 600 }),
            ..CaptureSpec::whole(screen(0x8086, 3200, 2000))
        };
        let zc = CapturePlan { encoder: VideoEncoder::Qsv, zero_copy: true };
        let f = capture_filter(zc, &spec, 60, 900, 600, false);
        assert!(f.starts_with("ddagrab=output_idx=0:offset_x=101:offset_y=57:video_size=900x600:framerate=60"), "{f}");
        // Zero-copy stays available: the crop is even.
        assert!(capture_plans(VideoEncoder::Nvenc, true, &spec.plan_monitor(), false)[0].zero_copy);
    }

    #[test]
    fn first_line_strips_prefix_and_noise() {
        let log = "\n[ddagrab @ 0000] Failed to open output\nTerminating thread\n";
        assert_eq!(first_meaningful_line(log).unwrap(), "Failed to open output");
        assert_eq!(first_meaningful_line("  \n"), None);
    }

    #[test]
    fn secure_desktop_errors_are_explained() {
        assert!(friendly_capture_error("Desktop duplication access denied").is_some());
        assert!(friendly_capture_error("DXGI_ERROR_ACCESS_LOST").is_some());
        assert!(friendly_capture_error("Unknown encoder").is_none());
    }
}
