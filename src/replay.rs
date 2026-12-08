//! Instant Replay: keep the last N seconds ready to save with one hotkey.
//!
//! Video: FFmpeg records the same capture as a normal recording into a rolling ring of
//! 1-second Matroska segments in `%TEMP%\screen-recorder-clips\replay\<stamp>\`. Each segment
//! starts at PTS 0 (`-reset_timestamps 1`); `segments.csv` gets a line `name,start,end` (in
//! continuous stream time) the moment a segment is closed, so a save never reads a
//! half-written file. Audio: each source goes into an in-memory ring (`audio::AudioRing`).
//!
//! Saving waits for the segment being written at the press to close, copies the newest
//! segments, joins them losslessly, cuts the matching audio out of the rings and returns an
//! ordinary `RecordedClip` for the Review screen.

use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::audio::{AudioRing, AudioRingCapture, AudioSource};
use crate::capture_target::CaptureSpec;
use crate::focus::FocusSummary;
use crate::recorder::{
    capture_command, drain_stderr, ffmpeg_error, probe_duration, watch_progress, CapturePlan, FrameLog, RecordedClip,
    StopOutcome, PROGRESS_ARGS, SLOW_SHARE,
};
use crate::settings::Settings;
use crate::util::temp_dir;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// Seconds per segment (= the keyframe interval, so every segment starts on a keyframe).
const SEG_SECS: u32 = 1;
/// Extra segment slots beyond the buffer, so a slot isn't reused while a save copies it.
const SPARE_SLOTS: u32 = 6;
/// Audio kept beyond the buffer length, to cover the wait for the last segment.
const AUDIO_SPARE_SECS: u32 = 15;

/// Where all replay buffers live (wiped on start-up and exit).
pub fn replay_root() -> PathBuf {
    temp_dir().join("replay")
}

pub fn wipe_all() {
    let _ = std::fs::remove_dir_all(replay_root());
}

#[derive(Debug, Clone, PartialEq)]
struct Segment {
    path: PathBuf,
    /// Continuous stream time (seconds) of the segment's first frame, and of its end.
    start: f64,
    end: f64,
}

#[derive(Default)]
struct Segments {
    list: VecDeque<Segment>,
    /// Segments closed so far (also counts ones already dropped from `list`).
    closed: u64,
    /// True once the buffer is stopping, so a waiting save wakes immediately.
    stopped: bool,
}

/// What a save needs; shared with the save thread.
struct Shared {
    ffmpeg: PathBuf,
    segs: Mutex<Segments>,
    cvar: Condvar,
    /// When FFmpeg was started, and seconds from then to its first frame (from progress).
    spawn_at: Instant,
    video_start: Arc<Mutex<Option<f64>>>,
    sys: Option<Arc<Mutex<AudioRing>>>,
    mic: Option<Arc<Mutex<AudioRing>>>,
    seconds: u32,
    fps: u32,
    width: i32,
    height: i32,
}

pub struct ReplayBuffer {
    child: Child,
    dir: PathBuf,
    shared: Arc<Shared>,
    watcher_stop: Arc<AtomicBool>,
    stderr_tail: Arc<Mutex<String>>,
    sys_cap: Option<AudioRingCapture>,
    mic_cap: Option<AudioRingCapture>,
    /// Audio sources the user turned on that couldn't start.
    audio_problems: Vec<String>,
    frames: FrameLog,
    slow_fps: Option<f64>,
}

/// Parse one `segments.csv` line: `seg_014.mkv,14.033000,15.033000`.
fn parse_line(dir: &Path, line: &str) -> Option<Segment> {
    let mut it = line.trim().rsplitn(3, ',');
    let end: f64 = it.next()?.trim().parse().ok()?;
    let start: f64 = it.next()?.trim().parse().ok()?;
    let name = it.next()?.trim();
    if name.is_empty() || name.contains(['/', '\\']) {
        return None;
    }
    Some(Segment { path: dir.join(name), start, end })
}

impl ReplayBuffer {
    pub fn start(ffmpeg: &Path, plan: CapturePlan, spec: &CaptureSpec, settings: &Settings) -> Result<Self, String> {
        let seconds = settings.replay_seconds.clamp(5, 300);
        let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S_%3f").to_string();
        let dir = replay_root().join(&stamp);
        std::fs::create_dir_all(&dir).map_err(|e| format!("Couldn't make the replay folder: {e}"))?;
        let csv = dir.join("segments.csv");

        let (mut cmd, width, height) = capture_command(ffmpeg, plan, spec, settings);
        let wrap = seconds / SEG_SECS + SPARE_SLOTS;
        cmd.args([
            "-f",
            "segment",
            "-segment_time",
            &SEG_SECS.to_string(),
            "-segment_wrap",
            &wrap.to_string(),
            "-segment_format",
            "matroska",
            "-segment_list",
        ])
        .arg(&csv)
        .args(["-segment_list_type", "csv", "-reset_timestamps", "1"])
        .args(PROGRESS_ARGS)
        .arg(dir.join("seg_%03d.mkv"));
        let mut child = cmd.spawn().map_err(|e| format!("Failed to start FFmpeg: {e}"))?;
        crate::util::kill_with_app(&child);
        let spawn_at = Instant::now();
        let stderr_tail = drain_stderr(&mut child);
        let frames = FrameLog::default();
        let video_start = watch_progress(&mut child, spawn_at, Some(frames.clone()));

        let keep = seconds + AUDIO_SPARE_SECS;
        let mut audio_problems = Vec::new();
        let mut start_audio = |on: bool, src: AudioSource, dev: &Option<String>, name: &str| {
            if !on {
                return None;
            }
            match AudioRingCapture::start(src, dev.clone(), keep) {
                Ok(c) => Some(c),
                Err(e) => {
                    audio_problems.push(format!("{name}: {e}"));
                    None
                }
            }
        };
        let sys_cap = start_audio(settings.capture_system_audio, AudioSource::SystemLoopback, &settings.sys_audio_device_id, "System audio");
        let mic_cap = start_audio(settings.capture_mic, AudioSource::Microphone, &settings.mic_device_id, "Microphone");

        let shared = Arc::new(Shared {
            ffmpeg: ffmpeg.to_path_buf(),
            segs: Mutex::new(Segments::default()),
            cvar: Condvar::new(),
            spawn_at,
            video_start,
            sys: sys_cap.as_ref().map(|c| c.ring()),
            mic: mic_cap.as_ref().map(|c| c.ring()),
            seconds,
            fps: settings.fps,
            width,
            height,
        });

        // Watch segments.csv for closed segments.
        let watcher_stop = Arc::new(AtomicBool::new(false));
        {
            let (stop, shared, dir) = (watcher_stop.clone(), shared.clone(), dir.clone());
            let cap = (seconds / SEG_SECS + 2) as usize;
            let _ = std::thread::Builder::new().name("replay-segments".into()).spawn(move || {
                let mut offset = 0u64;
                let mut partial = String::new();
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(50));
                    let Ok(mut f) = std::fs::File::open(&csv) else {
                        continue;
                    };
                    if f.seek(SeekFrom::Start(offset)).is_err() {
                        continue;
                    }
                    let mut more = String::new();
                    let Ok(n) = f.read_to_string(&mut more) else {
                        continue;
                    };
                    if n == 0 {
                        continue;
                    }
                    offset += n as u64;
                    partial.push_str(&more);
                    let mut added = false;
                    while let Some(i) = partial.find('\n') {
                        let line: String = partial.drain(..=i).collect();
                        if let Some(seg) = parse_line(&dir, &line) {
                            if let Ok(mut s) = shared.segs.lock() {
                                s.list.push_back(seg);
                                while s.list.len() > cap {
                                    s.list.pop_front();
                                }
                                s.closed += 1;
                                added = true;
                            }
                        }
                    }
                    if added {
                        shared.cvar.notify_all();
                    }
                }
            });
        }

        Ok(ReplayBuffer {
            child,
            dir,
            shared,
            watcher_stop,
            stderr_tail,
            sys_cap,
            mic_cap,
            audio_problems,
            frames,
            slow_fps: None,
        })
    }

    pub fn seconds(&self) -> u32 {
        self.shared.seconds
    }

    /// Seconds since this buffer started.
    pub fn elapsed_secs(&self) -> f64 {
        self.shared.spawn_at.elapsed().as_secs_f64()
    }

    /// Audio sources that were asked for but didn't start.
    pub fn audio_problems(&self) -> &[String] {
        &self.audio_problems
    }

    /// Once, if Instant Replay falls well below its fps setting after warm-up.
    pub fn check_slow(&mut self) -> Option<(f64, u32)> {
        if self.elapsed_secs() < 4.0 {
            return None;
        }
        let fps = self.frames.recent_fps(Duration::from_secs(3))?;
        if fps >= self.shared.fps as f64 * SLOW_SHARE {
            return None;
        }
        let first = self.slow_fps.is_none();
        self.slow_fps = Some(self.slow_fps.map_or(fps, |f| f.min(fps)));
        first.then_some((fps, self.shared.fps))
    }

    /// `Some(error)` once FFmpeg has quit by itself.
    pub fn poll_failure(&mut self) -> Option<String> {
        match self.child.try_wait() {
            Ok(Some(_)) => {
                std::thread::sleep(Duration::from_millis(60));
                Some(ffmpeg_error(&self.stderr_tail, "Instant Replay stopped: FFmpeg quit unexpectedly."))
            }
            _ => None,
        }
    }

    /// The work of saving what's buffered at `pressed_at`, to run on a background thread.
    /// `title` (the window in front at the press) names the exported file.
    pub fn saver(&self, pressed_at: Instant, title: Option<String>) -> impl FnOnce() -> Result<StopOutcome, String> + Send + 'static {
        let shared = self.shared.clone();
        let closed_at_press = shared.segs.lock().map(|s| s.closed).unwrap_or(0);
        move || save(&shared, pressed_at, closed_at_press, title)
    }

    /// Stop FFmpeg and audio and delete the buffer. Takes up to ~2 s: call off the UI thread.
    pub fn stop(mut self) {
        if let Some(mut stdin) = self.child.stdin.take() {
            let _ = stdin.write_all(b"q\n");
            let _ = stdin.flush();
        }
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(2) {
            if !matches!(self.child.try_wait(), Ok(None)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.watcher_stop.store(true, Ordering::Relaxed);
        if let Ok(mut s) = self.shared.segs.lock() {
            s.stopped = true;
            self.shared.cvar.notify_all();
        }
        drop(self.sys_cap.take());
        drop(self.mic_cap.take());
        // A save that is copying segments right now may hold a file for a moment.
        for _ in 0..3 {
            if std::fs::remove_dir_all(&self.dir).is_ok() || !self.dir.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }
}

fn save(shared: &Shared, pressed_at: Instant, closed_at_press: u64, title: Option<String>) -> Result<StopOutcome, String> {
    // 1. Wait for the segment that was being written at the press to close (that's the
    //    moment the user wanted), at most 3 s.
    let wanted = (shared.seconds / SEG_SECS + 1) as usize;
    let segs: Vec<Segment> = {
        let g = shared.segs.lock().map_err(|_| "Replay buffer unavailable.".to_string())?;
        let (g, _) = shared
            .cvar
            .wait_timeout_while(g, Duration::from_secs(3), |s| s.closed <= closed_at_press && !s.stopped)
            .map_err(|_| "Replay buffer unavailable.".to_string())?;
        let n = g.list.len();
        g.list.iter().skip(n.saturating_sub(wanted)).cloned().collect()
    };
    let buffered: f64 = segs.iter().map(|s| s.end - s.start).sum();
    if segs.is_empty() || buffered < 2.0 {
        return Err("Instant Replay is still warming up. Try again in a few seconds.".into());
    }

    // 2. Copy the segments out so FFmpeg can keep reusing its slots.
    let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S_%3f").to_string();
    let base = temp_dir();
    let stage = base.join(format!("replay_stage_{stamp}"));
    std::fs::create_dir_all(&stage).map_err(|e| format!("Couldn't save the replay: {e}"))?;
    let cleanup = |stage: &Path| {
        let _ = std::fs::remove_dir_all(stage);
    };
    let mut list = String::new();
    for (i, seg) in segs.iter().enumerate() {
        let name = format!("part_{i:03}.mkv");
        if let Err(e) = std::fs::copy(&seg.path, stage.join(&name)) {
            cleanup(&stage);
            return Err(format!("Couldn't save the replay (buffer was turned off?): {e}"));
        }
        list.push_str(&format!("file '{name}'\n"));
    }
    let list_path = stage.join("list.txt");
    if let Err(e) = std::fs::write(&list_path, list) {
        cleanup(&stage);
        return Err(format!("Couldn't save the replay: {e}"));
    }

    // 3. Join them losslessly. Every segment starts at 0, so the result starts at 0.
    let video_path = base.join(format!("raw_{stamp}.mkv"));
    let ok = Command::new(&shared.ffmpeg)
        .creation_flags(CREATE_NO_WINDOW)
        .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "concat", "-safe", "0", "-i"])
        .arg(&list_path)
        .args(["-c", "copy"])
        .arg(&video_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .and_then(|mut child| {
            crate::util::kill_with_app(&child);
            child.wait()
        })
        .map(|s| s.success())
        .unwrap_or(false);
    cleanup(&stage);
    if !ok || std::fs::metadata(&video_path).map(|m| m.len()).unwrap_or(0) < 1024 {
        let _ = std::fs::remove_file(&video_path);
        return Err("Couldn't join the replay video.".into());
    }
    let duration = probe_duration(&shared.ffmpeg, &video_path)
        .filter(|d| *d > 0.0)
        .unwrap_or(buffered)
        .max(0.2);

    // 4. The clip's first frame on the wall clock: FFmpeg's start + its start-up delay + where
    //    the first segment sits in the stream. Same reference as a normal recording.
    let delay = shared.video_start.lock().ok().and_then(|g| *g).unwrap_or(0.0).clamp(0.0, 10.0);
    let clip_start = shared.spawn_at + Duration::from_secs_f64(delay + segs[0].start.max(0.0));

    let mut warnings = Vec::new();
    let mut audio = |ring: &Option<Arc<Mutex<AudioRing>>>, prefix: &str, label: &str| -> Option<PathBuf> {
        let ring = ring.as_ref()?;
        if let Some(p) = ring.lock().ok().and_then(|r| r.problem.clone()) {
            warnings.push(format!("{label}: {p}."));
        }
        match AudioRing::snapshot_wav(ring, clip_start, duration, &base.join(format!("{prefix}_{stamp}.wav"))) {
            Ok(p) => Some(p),
            Err(e) => {
                warnings.push(format!("{label} wasn't saved ({e})."));
                None
            }
        }
    };
    let sys_audio_path = audio(&shared.sys, "sys", "System audio");
    let mic_audio_path = audio(&shared.mic, "mic", "Microphone");

    // 5. Trim to the last N seconds before the press; the bit after it stays reachable.
    let end_at = pressed_at
        .checked_duration_since(clip_start)
        .map_or(0.0, |d| d.as_secs_f64())
        .clamp(0.0, duration);
    let (trim_start, trim_end) = if end_at < 0.5 {
        (0.0, duration)
    } else {
        ((end_at - shared.seconds as f64).max(0.0), end_at)
    };

    let clip = RecordedClip {
        video_path,
        sys_audio_path,
        mic_audio_path,
        sys_audio_offset: 0.0,
        mic_audio_offset: 0.0,
        duration,
        width: shared.width,
        height: shared.height,
        fps: shared.fps,
        focus: FocusSummary {
            started_in_recorder: false,
            left_recorder_at: None,
            returned_to_recorder_at: None,
            target_title: title,
            currently_in_target: false,
        },
        trim_start,
        trim_end,
        auto_trimmed: false,
    };
    Ok(StopOutcome { clip, warnings })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_segment_list_lines() {
        let d = Path::new("C:/r");
        assert_eq!(
            parse_line(d, "seg_014.mkv,14.033000,15.033000\n"),
            Some(Segment { path: d.join("seg_014.mkv"), start: 14.033, end: 15.033 })
        );
        assert!(parse_line(d, "garbage").is_none());
        assert!(parse_line(d, "..\\x.mkv,1,2").is_none());
    }
}
