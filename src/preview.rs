//! Frame previews for the trim handles.
//!
//! One background thread pulls single frames out of the recorded clip with FFmpeg. Requests
//! go into a one-slot mailbox: a newer request replaces one that hasn't started, so dragging
//! never queues up work and at most one FFmpeg runs at a time.

use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewKind {
    /// While dragging: nearest keyframe only (fast, within about a second).
    Drag,
    /// Handle let go or hovered: the exact frame.
    Exact,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PreviewRequest {
    pub video_path: PathBuf,
    pub time: f64,
    pub kind: PreviewKind,
    pub width: u32,
    pub height: u32,
}

/// A decoded frame: top-down BGRA, `width * height * 4` bytes.
#[derive(Debug, Clone)]
pub struct PreviewFrame {
    pub video_path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

pub struct PreviewEngine {
    slot: Arc<(Mutex<Option<PreviewRequest>>, Condvar)>,
    /// The last request sent, so repeats (mouse moved without the time changing) are skipped.
    last: Option<PreviewRequest>,
}

impl PreviewEngine {
    /// Start the worker. `deliver` runs on the worker thread for each finished frame.
    pub fn start(ffmpeg: PathBuf, deliver: impl Fn(PreviewFrame) + Send + 'static) -> Self {
        let slot: Arc<(Mutex<Option<PreviewRequest>>, Condvar)> = Arc::new((Mutex::new(None), Condvar::new()));
        let worker_slot = slot.clone();
        let _ = std::thread::Builder::new().name("preview".into()).spawn(move || loop {
            let req = {
                let (lock, cvar) = &*worker_slot;
                let Ok(mut g) = lock.lock() else {
                    return;
                };
                loop {
                    if let Some(r) = g.take() {
                        break r;
                    }
                    g = match cvar.wait(g) {
                        Ok(g) => g,
                        Err(_) => return,
                    };
                }
            };
            if let Some(frame) = grab_frame(&ffmpeg, &req) {
                deliver(frame);
            }
        });
        PreviewEngine { slot, last: None }
    }

    pub fn request(&mut self, req: PreviewRequest) {
        if self.last.as_ref() == Some(&req) {
            return;
        }
        self.last = Some(req.clone());
        let (lock, cvar) = &*self.slot;
        if let Ok(mut g) = lock.lock() {
            *g = Some(req);
            cvar.notify_one();
        }
    }

    /// Forget the last request (a new clip, or the same frame should be fetched again).
    pub fn reset(&mut self) {
        self.last = None;
        if let Ok(mut g) = self.slot.0.lock() {
            *g = None;
        }
    }
}

/// Fit a `src_w` x `src_h` picture inside `max_w` x `max_h`, even sizes, at least 2x2.
pub fn fit_size(src_w: i32, src_h: i32, max_w: f32, max_h: f32) -> (u32, u32) {
    let (sw, sh) = (src_w.max(1) as f32, src_h.max(1) as f32);
    let scale = (max_w / sw).min(max_h / sh);
    let even = |v: f32| (((v.round() as u32) / 2) * 2).max(2);
    (even(sw * scale), even(sh * scale))
}

fn ffmpeg_args(req: &PreviewRequest) -> Vec<String> {
    let mut a: Vec<String> = ["-hide_banner", "-loglevel", "error", "-nostdin"].iter().map(|s| s.to_string()).collect();
    if req.kind == PreviewKind::Drag {
        a.extend(["-skip_frame", "nokey"].map(String::from));
    }
    a.extend(["-ss".into(), format!("{:.3}", req.time.max(0.0)), "-i".into()]);
    a.push(req.video_path.to_string_lossy().into_owned());
    a.extend(
        [
            "-frames:v",
            "1",
            "-an",
            "-vf",
            &format!("scale={}:{}:flags=bilinear", req.width, req.height),
            "-f",
            "rawvideo",
            "-pix_fmt",
            "bgra",
            "pipe:1",
        ]
        .map(String::from),
    );
    a
}

fn grab_frame(ffmpeg: &Path, req: &PreviewRequest) -> Option<PreviewFrame> {
    let mut child = Command::new(ffmpeg)
        .creation_flags(CREATE_NO_WINDOW)
        .args(ffmpeg_args(req))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    crate::util::kill_with_app(&child);
    let want = (req.width * req.height * 4) as usize;
    let mut bgra = Vec::with_capacity(want);
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_end(&mut bgra);
    }
    let _ = child.wait();
    // A short read means the seek landed past the end or the file is unreadable: skip it.
    (bgra.len() == want).then(|| PreviewFrame {
        video_path: req.video_path.clone(),
        width: req.width,
        height: req.height,
        bgra,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_keeps_aspect_and_evens() {
        assert_eq!(fit_size(1920, 1080, 448.0, 252.0), (448, 252));
        assert_eq!(fit_size(902, 602, 448.0, 252.0), (378, 252));
        assert_eq!(fit_size(600, 1000, 448.0, 252.0), (150, 252));
        assert_eq!(fit_size(0, 0, 10.0, 10.0), (10, 10));
    }

    #[test]
    fn drag_requests_skip_to_keyframes() {
        let mut r = PreviewRequest {
            video_path: PathBuf::from("a.mkv"),
            time: 1.25,
            kind: PreviewKind::Drag,
            width: 448,
            height: 252,
        };
        let a = ffmpeg_args(&r).join(" ");
        assert!(a.contains("-skip_frame nokey -ss 1.250 -i a.mkv"), "{a}");
        assert!(a.ends_with("scale=448:252:flags=bilinear -f rawvideo -pix_fmt bgra pipe:1"), "{a}");
        r.kind = PreviewKind::Exact;
        assert!(!ffmpeg_args(&r).join(" ").contains("skip_frame"));
    }
}
