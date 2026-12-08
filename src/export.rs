//! One-click exporter: Full Quality MP4, Discord Free (<= 10 MB), and Discord Nitro (<= 50 MB).
//!
//! Computes optimal bitrate + resolution/FPS scaling automatically so clips always fit under
//! Discord's upload cap while staying as crisp as possible, and streams real-time progress.

use std::io::{BufRead, BufReader, Read};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use crate::recorder::{first_meaningful_line, RecordedClip, VideoEncoder};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportPreset {
    DiscordFree,  // aims for 9.5 MB (decimal), under Discord's 10 MB limit
    DiscordNitro, // aims for 48 MB (decimal), under the 50 MB Nitro Basic limit
    FullQuality,  // Crisp full-res MP4
}

impl ExportPreset {
    /// Discord's hard upload limit in bytes (decimal MB, the stricter reading), if any.
    fn hard_limit_bytes(self) -> Option<u64> {
        match self {
            Self::DiscordFree => Some(10_000_000),
            Self::DiscordNitro => Some(50_000_000),
            Self::FullQuality => None,
        }
    }

    pub fn suffix(self) -> &'static str {
        match self {
            Self::DiscordFree => "discord",
            Self::DiscordNitro => "nitro",
            Self::FullQuality => "full",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::DiscordFree => "Discord (10 MB)",
            Self::DiscordNitro => "Nitro (50 MB)",
            Self::FullQuality => "Full Quality",
        }
    }
}

/// Shared between the UI and an export thread.
#[derive(Clone, Default)]
pub struct ExportSignals {
    /// f32 bits in `0.0..=1.0`.
    pub progress: Arc<AtomicU32>,
    /// Stop the export (the output file is deleted).
    pub cancel: Arc<AtomicBool>,
    /// 1-based attempt number; above 1 means a Discord export is being redone smaller.
    pub attempt: Arc<AtomicU32>,
}

/// True when the trim covers the whole recording, so Full Quality can copy the video
/// stream as-is instead of re-encoding it.
pub fn is_untrimmed(clip: &RecordedClip) -> bool {
    clip.trim_start <= 0.05 && clip.trim_end >= clip.duration - 0.05
}

#[derive(Debug, Clone)]
pub struct ExportResult {
    pub output_path: PathBuf,
    pub file_size: u64,
    pub preset: ExportPreset,
}

/// Build a clean filename like `2026-12-07_13-40-12_Valorant_discord.mp4`.
pub fn build_output_path(save_dir: &Path, clip: &RecordedClip, preset: ExportPreset) -> PathBuf {
    let _ = std::fs::create_dir_all(save_dir);
    let stamp = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S").to_string();
    let app_slug = clip
        .focus
        .target_title
        .as_deref()
        .map(sanitize_slug)
        .filter(|s| !s.is_empty());

    let name = match app_slug {
        Some(slug) => format!("{stamp}_{slug}_{}.mp4", preset.suffix()),
        None => format!("{stamp}_{}.mp4", preset.suffix()),
    };
    save_dir.join(name)
}

fn sanitize_slug(title: &str) -> String {
    // Take the LAST " - " / " — " segment (usually the app name, e.g. "Google Chrome") so page or
    // document titles don't end up in a filename that gets shared. Then keep ASCII alphanumerics.
    let short = title
        .split(" - ")
        .last()
        .unwrap_or(title)
        .split(" — ")
        .last()
        .unwrap_or(title);
    let cleaned: String = short
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let collapsed: String = cleaned
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    collapsed.chars().take(24).collect()
}

/// Run the FFmpeg trim + audio mix + encode synchronously (call from a worker thread).
/// Updates `progress` (f32 bits in `0.0..=1.0`) as FFmpeg encodes.
///
/// Discord presets are checked against the real upload limit afterwards: one-pass bitrate
/// targeting can overshoot, so if the file is too big it is re-encoded at a lower bitrate.
pub fn run_export(
    ffmpeg: &Path,
    encoder: VideoEncoder,
    clip: &RecordedClip,
    save_dir: &Path,
    preset: ExportPreset,
    signals: &ExportSignals,
) -> Result<ExportResult, String> {
    let progress = &signals.progress;
    let cancel = &signals.cancel;
    let out_path = build_output_path(save_dir, clip, preset);
    let mut budget = 1.0f64;
    let mut last_size = 0u64;
    for attempt in 1..=3u32 {
        signals.attempt.store(attempt, Ordering::Relaxed);
        if cancel.load(Ordering::Relaxed) {
            let _ = std::fs::remove_file(&out_path);
            return Err("Export cancelled.".into());
        }
        progress.store(0f32.to_bits(), Ordering::Relaxed);
        let file_size = export_once(
            ffmpeg, encoder, clip, &out_path, preset, budget, progress, cancel,
        )?;
        last_size = file_size;
        match preset.hard_limit_bytes() {
            Some(limit) if file_size > limit => {
                // Shrink the target by how much we overshot, plus a safety margin.
                budget *= (limit as f64 / file_size as f64) * 0.92;
            }
            _ => {
                progress.store(1.0f32.to_bits(), Ordering::Relaxed);
                return Ok(ExportResult {
                    output_path: out_path,
                    file_size,
                    preset,
                });
            }
        }
    }
    Err(format!(
        "Couldn't fit the clip under the limit ({:.1} MB). Trim it shorter and try again. File kept: {}",
        last_size as f64 / 1_000_000.0,
        out_path.file_name().and_then(|n| n.to_str()).unwrap_or("export")
    ))
}

#[allow(clippy::too_many_arguments)]
fn export_once(
    ffmpeg: &Path,
    encoder: VideoEncoder,
    clip: &RecordedClip,
    out_path: &Path,
    preset: ExportPreset,
    budget: f64,
    progress: &AtomicU32,
    cancel: &AtomicBool,
) -> Result<u64, String> {
    let trim_start = clip.trim_start.max(0.0);
    let trim_dur = clip.trimmed_duration().max(0.2);

    let has_sys = clip.sys_audio_path.as_ref().map(|p| p.exists()).unwrap_or(false);
    let has_mic = clip.mic_audio_path.as_ref().map(|p| p.exists()).unwrap_or(false);
    let has_audio = has_sys || has_mic;
    // Untrimmed Full Quality: copy the recorded H.264 stream (instant, no quality loss).
    let copy_video = preset == ExportPreset::FullQuality && is_untrimmed(clip);

    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-y".into(),
        "-progress".into(),
        "pipe:1".into(),
    ];

    // Input 0: video (accurate seek)
    args.extend([
        "-ss".into(),
        format!("{trim_start:.3}"),
        "-t".into(),
        format!("{trim_dur:.3}"),
        "-i".into(),
        clip.video_path.to_string_lossy().into_owned(),
    ]);

    // Optional Input 1 / 2: WASAPI system audio and/or mic, shifted onto the video timeline.
    // (If an offset is negative the first few ms are lost instead of delayed; in practice audio
    // always starts before FFmpeg's first frame so offsets are positive.)
    if has_sys {
        if let Some(p) = &clip.sys_audio_path {
            let ss = (trim_start + clip.sys_audio_offset).max(0.0);
            args.extend([
                "-ss".into(),
                format!("{ss:.3}"),
                "-t".into(),
                format!("{trim_dur:.3}"),
                "-i".into(),
                p.to_string_lossy().into_owned(),
            ]);
        }
    }
    if has_mic {
        if let Some(p) = &clip.mic_audio_path {
            let ss = (trim_start + clip.mic_audio_offset).max(0.0);
            args.extend([
                "-ss".into(),
                format!("{ss:.3}"),
                "-t".into(),
                format!("{trim_dur:.3}"),
                "-i".into(),
                p.to_string_lossy().into_owned(),
            ]);
        }
    }

    // Build filter_complex if mixing 2 audio tracks, plus optional video scaling for Discord
    let (v_filter, v_codec_args, audio_kbps) = match preset {
        ExportPreset::FullQuality if copy_video => (None, vec!["-c:v".to_string(), "copy".to_string()], 192u32),
        ExportPreset::FullQuality => {
            let mut vc = vec!["-c:v".to_string(), encoder.ffmpeg_name().to_string()];
            for a in encoder.quality_args(crate::settings::QualityPreset::High) {
                vc.push(a.to_string());
            }
            (None, vc, 192u32)
        }
        ExportPreset::DiscordFree => compute_size_limited_params(9.5 * budget, trim_dur, clip.height, clip.fps, has_audio),
        ExportPreset::DiscordNitro => compute_size_limited_params(48.0 * budget, trim_dur, clip.height, clip.fps, has_audio),
    };

    if has_sys && has_mic {
        let mut fc = String::new();
        if let Some(vf) = &v_filter {
            fc.push_str(&format!("[0:v]{vf}[vout];"));
        }
        fc.push_str("[1:a][2:a]amix=inputs=2:duration=longest:dropout_transition=0:normalize=0,alimiter=limit=0.97:level=0[aout]");
        args.extend(["-filter_complex".into(), fc]);
        if v_filter.is_some() {
            args.extend(["-map".into(), "[vout]".into()]);
        } else {
            args.extend(["-map".into(), "0:v:0".into()]);
        }
        args.extend(["-map".into(), "[aout]".into()]);
    } else {
        if let Some(vf) = &v_filter {
            args.extend(["-vf".into(), vf.clone()]);
        }
        args.extend(["-map".into(), "0:v:0".into()]);
        if has_audio {
            args.extend(["-map".into(), "1:a:0".into()]);
        }
    }

    args.extend(v_codec_args);
    if !copy_video {
        args.extend(["-pix_fmt".into(), "yuv420p".into()]);
    }

    if has_audio {
        args.extend([
            "-c:a".into(),
            "aac".into(),
            "-b:a".into(),
            format!("{audio_kbps}k"),
            "-ac".into(),
            "2".into(),
        ]);
    } else {
        args.push("-an".into());
    }

    args.extend([
        "-movflags".into(),
        "+faststart".into(),
        out_path.to_string_lossy().into_owned(),
    ]);

    // normalize=0 keeps game audio at full volume when the mic is mixed in (the default halves
    // both); alimiter stops the sum from clipping.
    let mut child = Command::new(ffmpeg)
        .creation_flags(CREATE_NO_WINDOW)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to run FFmpeg export: {e}"))?;
    crate::util::kill_with_app(&child);

    // Drain stderr on its own thread so a chatty FFmpeg can't block while we read stdout.
    let stderr_handle = child.stderr.take().map(|mut err| {
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = err.read_to_string(&mut s);
            s
        })
    });

    // Parse `-progress pipe:1` lines for smooth progress updates, and abort cleanly if cancelled.
    let mut cancelled = false;
    if let Some(stdout) = child.stdout.take() {
        let reader = BufReader::new(stdout);
        let total_us = (trim_dur * 1_000_000.0).max(1.0);
        for line in reader.lines().map_while(Result::ok) {
            if cancel.load(Ordering::Relaxed) {
                cancelled = true;
                let _ = child.kill();
                break;
            }
            if let Some(val) = line.strip_prefix("out_time_us=") {
                if let Ok(us) = val.trim().parse::<f64>() {
                    let p = (us / total_us).clamp(0.0, 0.99) as f32;
                    progress.store(p.to_bits(), Ordering::Relaxed);
                }
            }
        }
    }

    let status = child
        .wait()
        .map_err(|e| format!("FFmpeg export wait failed: {e}"))?;
    let stderr = stderr_handle.and_then(|h| h.join().ok()).unwrap_or_default();

    if cancelled || cancel.load(Ordering::Relaxed) {
        let _ = std::fs::remove_file(out_path);
        return Err("Export cancelled.".into());
    }

    if !status.success() {
        let _ = std::fs::remove_file(out_path);
        let reason = first_meaningful_line(&stderr).unwrap_or_else(|| "unknown FFmpeg error".into());
        return Err(format!("Export failed: {reason}"));
    }

    Ok(std::fs::metadata(out_path).map(|m| m.len()).unwrap_or(0))
}

/// Compute libx264 ABR/VBV + adaptive resolution/FPS parameters aiming under `target_mb`
/// (decimal MB, the same unit as Discord's limit and `hard_limit_bytes`). `run_export` checks
/// the real size afterwards. Software x264 (`medium` up to 45 s, `faster` beyond) because it
/// gives much better quality per bit and more predictable sizes than hardware encoders.
fn compute_size_limited_params(
    target_mb: f64,
    duration_secs: f64,
    src_height: i32,
    src_fps: u32,
    has_audio: bool,
) -> (Option<String>, Vec<String>, u32) {
    let total_kbits = target_mb * 1_000_000.0 * 8.0 / 1000.0;
    let total_kbps = total_kbits / duration_secs.max(0.5);

    let audio_kbps = if !has_audio {
        0
    } else if total_kbps < 250.0 {
        48
    } else if total_kbps < 450.0 {
        64
    } else if total_kbps < 1200.0 {
        96
    } else {
        128
    };

    // Reserve ~4% for MP4 container overhead
    // Low floor so long clips can still squeeze under the cap (at 360p) instead of overshooting.
    let video_kbps = ((total_kbps * 0.96) - audio_kbps as f64).clamp(60.0, 12000.0) as u32;

    // Smart adaptive downscale so long clips stay clean while short/medium clips keep crisp 1080p
    let target_h = if video_kbps < 300 {
        360
    } else if video_kbps < 500 {
        480
    } else if video_kbps < 1800 {
        720
    } else {
        1080
    };

    let target_fps = if video_kbps < 1400 && src_fps > 30 {
        Some(30u32)
    } else {
        None
    };

    // Drop frames before scaling, so only the kept frames are scaled.
    let mut filters: Vec<String> = Vec::new();
    if let Some(fps) = target_fps {
        filters.push(format!("fps={fps}"));
    }
    if src_height > target_h {
        filters.push(format!("scale=-2:{target_h}:flags=lanczos"));
    }
    let vf = if filters.is_empty() {
        None
    } else {
        Some(filters.join(","))
    };

    let maxrate = ((video_kbps as f64) * 1.15) as u32;
    let bufsize = video_kbps * 2;

    let x264_preset = if duration_secs <= 45.0 {
        "medium"
    } else {
        "faster"
    };

    let codec_args = vec![
        "-c:v".into(),
        "libx264".into(),
        "-preset".into(),
        x264_preset.into(),
        "-b:v".into(),
        format!("{video_kbps}k"),
        "-maxrate".into(),
        format!("{maxrate}k"),
        "-bufsize".into(),
        format!("{bufsize}k"),
    ];

    (vf, codec_args, audio_kbps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_target_is_decimal_mb() {
        // 9.5 MB over 10 s, no audio: 9.5 * 8000 / 10 = 7600 kbps total, 96% for video.
        let (_, args, audio) = compute_size_limited_params(9.5, 10.0, 1080, 60, false);
        assert_eq!(audio, 0);
        let kbps: f64 = args[args.iter().position(|a| a == "-b:v").unwrap() + 1]
            .trim_end_matches('k')
            .parse()
            .unwrap();
        assert!((kbps - 7296.0).abs() < 1.0, "got {kbps}");
        // The whole target stays under Discord's decimal 10 MB limit.
        assert!(kbps * 10.0 * 1000.0 / 8.0 < 10_000_000.0);
    }

    #[test]
    fn long_clips_drop_resolution_and_fps() {
        let (vf, _, audio) = compute_size_limited_params(9.5, 600.0, 2000, 60, true);
        let vf = vf.unwrap();
        assert!(vf.contains("scale=-2:360"), "{vf}");
        assert!(vf.contains("fps=30"), "{vf}");
        assert_eq!(audio, 48);
    }

    #[test]
    fn slug_takes_last_title_segment() {
        assert_eq!(sanitize_slug("My Secret Doc - Google Chrome"), "Google-Chrome");
        assert_eq!(sanitize_slug("Valorant"), "Valorant");
        assert_eq!(sanitize_slug("!!!"), "");
        assert!(sanitize_slug("a very long application name that keeps going").len() <= 24);
    }
}

/// Real Discord exports of long clips (opt-in: needs FFmpeg and a few minutes). Point
/// `SR_LONG_CLIP_DIR` at a folder with `video.mkv`, `sys.wav` and `mic.wav`, then run
/// `cargo test --release long_discord_exports -- --ignored --nocapture`.
#[cfg(test)]
mod long_export_tests {
    use super::*;
    use crate::focus::FocusSummary;

    #[test]
    #[ignore]
    fn long_discord_exports_fit_the_limit() {
        let dir = PathBuf::from(std::env::var("SR_LONG_CLIP_DIR").expect("set SR_LONG_CLIP_DIR"));
        let ffmpeg = crate::util::find_ffmpeg().expect("ffmpeg");
        let video = dir.join("video.mkv");
        let probe = Command::new("ffprobe")
            .args(["-v", "error", "-show_entries", "format=duration:stream=width,height", "-of", "csv=p=0"])
            .arg(&video)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&probe.stdout).to_string();
        let mut nums = text.split(|c: char| c == ',' || c.is_whitespace()).filter_map(|s| s.parse::<f64>().ok());
        let (w, h, duration) = (nums.next().unwrap(), nums.next().unwrap(), nums.next().unwrap());
        let clip = RecordedClip {
            video_path: video,
            sys_audio_path: Some(dir.join("sys.wav")),
            mic_audio_path: Some(dir.join("mic.wav")),
            sys_audio_offset: 0.3,
            mic_audio_offset: 0.3,
            duration,
            width: w as i32,
            height: h as i32,
            fps: 60,
            focus: FocusSummary {
                started_in_recorder: true,
                left_recorder_at: None,
                returned_to_recorder_at: None,
                target_title: Some("Long Export Test".into()),
                currently_in_target: false,
            },
            trim_start: 0.0,
            trim_end: duration,
            auto_trimmed: false,
        };
        let out = dir.join("out");
        for preset in [ExportPreset::DiscordFree, ExportPreset::DiscordNitro] {
            let signals = ExportSignals::default();
            let t = std::time::Instant::now();
            let r = run_export(&ffmpeg, VideoEncoder::Nvenc, &clip, &out, preset, &signals);
            let r = r.unwrap_or_else(|e| panic!("{preset:?}: {e}"));
            println!(
                "{preset:?}: {} bytes, tries {}, {:.0} s, {}",
                r.file_size,
                signals.attempt.load(Ordering::Relaxed),
                t.elapsed().as_secs_f64(),
                r.output_path.display()
            );
            assert!(r.file_size <= preset.hard_limit_bytes().unwrap());
        }
    }

    /// Real WASAPI mic + system loopback capture and mix audit (opt-in: uses live audio devices).
    /// Run: `cargo test --release real_mic_and_system_mix_audit -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn real_mic_and_system_mix_audit() {
        use crate::audio::{AudioCapture, AudioSource};
        use std::time::{Duration, Instant};

        let ffmpeg = crate::util::find_ffmpeg().expect("ffmpeg");
        let dir = std::env::temp_dir().join("sr-real-mic-audit");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let sys_path = dir.join("sys.wav");
        let mic_path = dir.join("mic.wav");
        let video_path = dir.join("video.mkv");

        let ref_t = Instant::now();
        let sys = AudioCapture::start(AudioSource::SystemLoopback, None, sys_path.clone(), ref_t)
            .expect("start system loopback");
        let mic = AudioCapture::start(AudioSource::Microphone, None, mic_path.clone(), ref_t)
            .expect("start microphone");

        // Play two real sounds through the speakers during a 5 s capture so both loopback
        // (digital) and mic (real acoustic capture) receive live signal.
        let play_handle = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(900));
            let _ = Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-Command",
                    "(New-Object Media.SoundPlayer 'C:\\Windows\\Media\\Windows Notify System Generic.wav').PlaySync(); Start-Sleep -Milliseconds 900; $sp = New-Object Media.SoundPlayer 'C:\\Windows\\Media\\Ring01.wav'; $sp.Play(); Start-Sleep -Milliseconds 1600; $sp.Stop()",
                ])
                .status();
        });

        let mut max_sys_lvl: f32 = 0.0;
        let mut max_mic_lvl: f32 = 0.0;
        let mut nonzero_mic_ticks = 0u32;
        for _ in 0..50 {
            std::thread::sleep(Duration::from_millis(100));
            let sl = sys.level();
            let ml = mic.level();
            max_sys_lvl = max_sys_lvl.max(sl);
            max_mic_lvl = max_mic_lvl.max(ml);
            if ml > 0.0005 {
                nonzero_mic_ticks += 1;
            }
        }
        let _ = play_handle.join();

        let wall_secs = ref_t.elapsed().as_secs_f64();
        let sys_stop = sys.stop();
        let mic_stop = mic.stop();

        println!("=== CAPTURE SUMMARY (wall={wall_secs:.3}s) ===");
        println!("Live meter peaks: sys={max_sys_lvl:.4}, mic={max_mic_lvl:.4} (mic active ticks={nonzero_mic_ticks}/50)");
        println!("sys problem: {:?}", sys_stop.problem);
        println!("mic problem: {:?}", mic_stop.problem);

        let (sys_file, sys_off) = sys_stop.file.expect("sys wav captured");
        let (mic_file, mic_off) = mic_stop.file.expect("mic wav captured");
        println!("sys start_offset={sys_off:.4}s, mic start_offset={mic_off:.4}s");

        // Generate a matching 5 s H.264 video so we can run the real export::run_export pipeline.
        let status = Command::new(&ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                &format!("testsrc2=size=1280x720:rate=60:duration={wall_secs:.3}"),
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&video_path)
            .status()
            .expect("ffmpeg test video");
        assert!(status.success(), "test video generation failed");

        let analyze = |label: &str, path: &Path| {
            println!("\n--- {label}: {} ---", path.display());
            let probe = Command::new("ffprobe")
                .args([
                    "-hide_banner",
                    "-v",
                    "error",
                    "-show_entries",
                    "stream=codec_type,codec_name,sample_rate,channels,duration,bit_rate",
                    "-of",
                    "default=nw=1",
                ])
                .arg(path)
                .output()
                .unwrap();
            print!("{}", String::from_utf8_lossy(&probe.stdout));

            let stats = Command::new(&ffmpeg)
                .args(["-hide_banner", "-i"])
                .arg(path)
                .args(["-af", "volumedetect,astats=metadata=0:reset=0", "-f", "null", "-"])
                .output()
                .unwrap();
            let err = String::from_utf8_lossy(&stats.stderr);
            for line in err.lines() {
                if line.contains("mean_volume")
                    || line.contains("max_volume")
                    || line.contains("Channel:")
                    || line.contains("DC offset")
                    || line.contains("Peak level")
                    || line.contains("RMS level")
                    || line.contains("Flat factor")
                    || line.contains("Peak count")
                    || line.contains("Number of samples")
                {
                    println!("  {line}");
                }
            }
        };

        analyze("RAW SYSTEM WAV", &sys_file);
        analyze("RAW MIC WAV", &mic_file);

        let out_dir = dir.join("out");
        let base_clip = RecordedClip {
            video_path: video_path.clone(),
            sys_audio_path: Some(sys_file.clone()),
            mic_audio_path: Some(mic_file.clone()),
            // Synthetic testsrc2 starts at t=0; align mic relative to sys rather than skipping ahead.
            sys_audio_offset: 0.0,
            mic_audio_offset: (sys_off - mic_off).max(0.0),
            duration: wall_secs,
            width: 1280,
            height: 720,
            fps: 60,
            focus: FocusSummary {
                started_in_recorder: false,
                left_recorder_at: None,
                returned_to_recorder_at: None,
                target_title: Some("Mic Audit".into()),
                currently_in_target: false,
            },
            trim_start: 0.0,
            trim_end: wall_secs,
            auto_trimmed: false,
        };

        let fq = run_export(
            &ffmpeg,
            VideoEncoder::Nvenc,
            &base_clip,
            &out_dir,
            ExportPreset::FullQuality,
            &ExportSignals::default(),
        )
        .expect("FullQuality sys+mic export");
        analyze("EXPORT FULL QUALITY (SYS + MIC)", &fq.output_path);

        let disc = run_export(
            &ffmpeg,
            VideoEncoder::Nvenc,
            &base_clip,
            &out_dir,
            ExportPreset::DiscordFree,
            &ExportSignals::default(),
        )
        .expect("DiscordFree sys+mic export");
        analyze("EXPORT DISCORD FREE (SYS + MIC)", &disc.output_path);

        let mut mic_only = base_clip;
        mic_only.sys_audio_path = None;
        let mic_exp = run_export(
            &ffmpeg,
            VideoEncoder::Nvenc,
            &mic_only,
            &out_dir,
            ExportPreset::FullQuality,
            &ExportSignals::default(),
        )
        .expect("FullQuality mic-only export");
        analyze("EXPORT FULL QUALITY (MIC ONLY)", &mic_exp.output_path);

        if std::env::var("SR_KEEP_AUDIT_DIR").is_err() {
            let _ = std::fs::remove_dir_all(&dir);
        } else {
            println!("\nKept audit files in {}", dir.display());
        }
    }
}
