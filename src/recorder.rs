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
            (Self::Qsv, QualityPreset::High) => vec!["-preset", "fast", "-global_quality", "16"],
            (Self::Qsv, QualityPreset::Balanced) => vec!["-preset", "veryfast", "-global_quality", "21"],
            (Self::MediaFoundation, QualityPreset::High) => vec!["-b:v", "22M"],
            (Self::MediaFoundation, QualityPreset::Balanced) => vec!["-b:v", "12M"],
            (Self::X264, QualityPreset::High) => vec!["-preset", "superfast", "-crf", "16"],
            (Self::X264, QualityPreset::Balanced) => vec!["-preset", "ultrafast", "-crf", "21"],
        }
    }
}

/// Probe which hardware H.264 encoder works on this PC (runs once at startup in a background thread).
pub fn detect_best_encoder(ffmpeg: &Path) -> VideoEncoder {
    let candidates = [
        VideoEncoder::Nvenc,
        VideoEncoder::Amf,
        VideoEncoder::Qsv,
        VideoEncoder::MediaFoundation,
        VideoEncoder::X264,
    ];
    for enc in candidates {
        let ok = Command::new(ffmpeg)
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
            .unwrap_or(false);
        if ok {
            return enc;
        }
    }
    VideoEncoder::X264
}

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
    video_start: Arc<Mutex<Option<f64>>>,
    ffmpeg: PathBuf,
    video_path: PathBuf,
    sys_audio: Option<AudioCapture>,
    mic_audio: Option<AudioCapture>,
    focus: FocusTracker,
    started_at: Instant,
    monitor: MonitorInfo,
    fps: u32,
    auto_cut_enabled: bool,
    wanted_sys_audio: bool,
    wanted_mic: bool,
}

/// Result of [`ActiveRecording::stop`]: the clip plus any non-fatal problems to show the user.
pub struct StopOutcome {
    pub clip: RecordedClip,
    pub warnings: Vec<String>,
}

impl ActiveRecording {
    pub fn start(
        ffmpeg: &Path,
        encoder: VideoEncoder,
        monitor: &MonitorInfo,
        settings: &Settings,
        recorder_hwnd: HWND,
    ) -> Result<Self, String> {
        let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S_%3f").to_string();
        let dir = temp_dir();
        let video_path = dir.join(format!("raw_{stamp}.mkv"));
        let sys_path = dir.join(format!("sys_{stamp}.wav"));
        let mic_path = dir.join(format!("mic_{stamp}.wav"));

        let fps = settings.fps;
        // Compute target capture dimensions (even-aligned). Skip scaling entirely on Native when
        // already even (faster + pixel-sharp), and use bicubic when downscaling so text stays crisp.
        let (cap_w, cap_h, scale_opt) = match settings.resolution.max_height() {
            Some(max_h) if monitor.height > max_h => {
                let h = (max_h / 2) * 2;
                let w = (((monitor.width as f64 * h as f64) / monitor.height as f64).round() as i32 / 2) * 2;
                (w.max(2), h.max(2), Some(format!("scale={}:{}:flags=bicubic", w.max(2), h.max(2))))
            }
            _ => {
                let w = (monitor.width / 2) * 2;
                let h = (monitor.height / 2) * 2;
                let need_even_crop = monitor.width % 2 != 0 || monitor.height % 2 != 0;
                let expr = if need_even_crop {
                    Some("scale=trunc(iw/2)*2:trunc(ih/2)*2:flags=bicubic".to_string())
                } else {
                    None
                };
                (w.max(2), h.max(2), expr)
            }
        };
        let filter = match scale_opt {
            Some(scale_expr) => format!(
                "ddagrab=output_idx={}:framerate={}:draw_mouse=1,hwdownload,format=bgra,{scale_expr},format=yuv420p",
                monitor.output_idx, fps
            ),
            None => format!(
                "ddagrab=output_idx={}:framerate={}:draw_mouse=1,hwdownload,format=bgra,format=yuv420p",
                monitor.output_idx, fps
            ),
        };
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
        cmd.args([
                "-filter_complex",
                &filter,
                "-c:v",
                encoder.ffmpeg_name(),
            ])
            .args(encoder.quality_args(settings.quality))
            .args([
                "-g",
                &fps.to_string(),
                "-pix_fmt",
                "yuv420p",
                "-f",
                "matroska",
                // Live progress (written video time) on stdout, used to find when the video's
                // first frame happened in wall-clock time. See `video_start` below.
                "-progress",
                "pipe:1",
                "-stats_period",
                "0.2",
            ])
            .arg(&video_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to start FFmpeg: {e}"))?;
        crate::util::kill_with_app(&child);

        let started_at = Instant::now();

        // Drain stderr on a thread. Left unread, the pipe fills up if FFmpeg keeps logging errors
        // and FFmpeg then blocks, freezing the recording. Keep the first few KB (the root cause
        // is usually the first error) to show on failure.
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

        // Each progress report says "video written up to T" at wall time W, so the video's first
        // frame was at most W - T after Start (encoder latency only makes it look later).
        // The smallest W - T seen is the best estimate of that start delay. This is immune to
        // how long FFmpeg takes to react to 'q' at the end, which skewed a length-based estimate
        // by ~0.4 s in testing.
        let video_start = Arc::new(Mutex::new(None::<f64>));
        if let Some(out) = child.stdout.take() {
            let vs = video_start.clone();
            std::thread::spawn(move || {
                use std::io::BufRead;
                for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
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

        let sys_audio = if settings.capture_system_audio {
            AudioCapture::start(AudioSource::SystemLoopback, sys_path, started_at).ok()
        } else {
            None
        };
        let mic_audio = if settings.capture_mic {
            AudioCapture::start(AudioSource::Microphone, mic_path, started_at).ok()
        } else {
            None
        };
        let focus = FocusTracker::start(recorder_hwnd, started_at);

        Ok(Self {
            child,
            stderr_tail,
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
            fps,
            auto_cut_enabled: settings.auto_cut_alt_tab,
            wanted_sys_audio: settings.capture_system_audio,
            wanted_mic: settings.capture_mic,
        })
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
        let focus = self.focus.stop();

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

        let sys_audio = self.sys_audio.take().and_then(|a| a.stop());
        let mic_audio = self.mic_audio.take().and_then(|a| a.stop());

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
        if self.wanted_sys_audio && sys_audio.is_none() {
            warnings.push("System audio wasn't captured (no output device?).".to_string());
        }
        if self.wanted_mic && mic_audio.is_none() {
            warnings.push("Microphone wasn't captured (no mic or access blocked?).".to_string());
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

fn ffmpeg_error(stderr_tail: &Mutex<String>, prefix: &str) -> String {
    let tail = stderr_tail.lock().map(|t| t.clone()).unwrap_or_default();
    match first_meaningful_line(&tail) {
        Some(line) => format!("{prefix} {line}"),
        None => prefix.to_string(),
    }
}

/// Read a media file's duration from `ffmpeg -i` (works without ffprobe).
fn probe_duration(ffmpeg: &Path, file: &Path) -> Option<f64> {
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
