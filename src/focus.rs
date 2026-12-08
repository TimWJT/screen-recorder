//! Auto-Cut Alt+Tab focus tracker.
//!
//! Tracks when the user switches away from Screen Recorder onto their target window
//! and when they switch back to Screen Recorder to hit Stop, producing exact trim points.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowTextW};

#[derive(Debug, Clone)]
pub struct FocusSummary {
    /// Whether our recorder window was focused when recording started.
    pub started_in_recorder: bool,
    /// Seconds from recording start when the user first Alt+Tabbed away from the recorder.
    pub left_recorder_at: Option<f64>,
    /// Seconds from recording start when the user returned to the recorder to stop.
    pub returned_to_recorder_at: Option<f64>,
    /// Title of the main app/game the user switched to.
    pub target_title: Option<String>,
    /// Whether currently focused on an external target window (for live UI badge).
    pub currently_in_target: bool,
}

impl FocusSummary {
    /// Focus times are measured from when the recorder pressed Start, but the video's first frame
    /// arrives `delay` seconds later (FFmpeg/ddagrab start-up). Move them onto the video timeline.
    pub fn shifted(mut self, delay: f64) -> Self {
        self.left_recorder_at = self.left_recorder_at.map(|t| (t - delay).max(0.0));
        self.returned_to_recorder_at = self.returned_to_recorder_at.map(|t| (t - delay).max(0.0));
        self
    }

    /// Compute smart `(trim_start, trim_end)` in seconds for a clip of `total_duration` seconds.
    pub fn compute_auto_trim(&self, total_duration: f64, enabled: bool) -> (f64, f64, bool) {
        if !enabled || total_duration < 0.8 {
            return (0.0, total_duration, false);
        }

        // Small 0.08s settle buffer after Alt+Tab animation so the target window is cleanly visible.
        let start = if self.started_in_recorder {
            self.left_recorder_at
                .map(|t| (t + 0.08).clamp(0.0, (total_duration - 0.5).max(0.0)))
                .unwrap_or(0.0)
        } else {
            0.0
        };

        // Cut 0.12s before returning to recorder so Alt+Tab switcher doesn't flash at the end.
        let end = self
            .returned_to_recorder_at
            .map(|t| (t - 0.12).clamp(start + 0.4, total_duration))
            .unwrap_or(total_duration);

        let trimmed = start > 0.15 || (total_duration - end) > 0.15;
        if end - start < 0.4 {
            (0.0, total_duration, false)
        } else {
            (start, end, trimmed)
        }
    }
}

pub struct FocusTracker {
    stop: Arc<AtomicBool>,
    state: Arc<Mutex<FocusSummary>>,
    handle: Option<JoinHandle<()>>,
}

impl FocusTracker {
    pub fn start(recorder_hwnd: HWND, started_at: Instant) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let initial_fg = unsafe { GetForegroundWindow() };
        let started_in_recorder = initial_fg == recorder_hwnd;

        let state = Arc::new(Mutex::new(FocusSummary {
            started_in_recorder,
            left_recorder_at: None,
            returned_to_recorder_at: None,
            target_title: None,
            currently_in_target: !started_in_recorder,
        }));

        let stop_c = stop.clone();
        let state_c = state.clone();
        let rec_raw = recorder_hwnd.0 as isize;

        let handle = thread::Builder::new()
            .name("focus-tracker".into())
            .spawn(move || {
                let rec_hwnd = HWND(rec_raw as *mut _);
                let mut was_in_recorder = started_in_recorder;

                while !stop_c.load(Ordering::Relaxed) {
                    let fg = unsafe { GetForegroundWindow() };
                    let now_in_recorder = fg == rec_hwnd;
                    let elapsed = started_at.elapsed().as_secs_f64();

                    if was_in_recorder && !now_in_recorder && !fg.0.is_null() {
                        // User just Alt+Tabbed / clicked away from our recorder!
                        let title = get_window_title(fg);
                        // Ignore transient Alt+Tab switcher / taskbar / empty windows
                        if !is_transient_shell_window(&title) {
                            if let Ok(mut s) = state_c.lock() {
                                if s.left_recorder_at.is_none() {
                                    s.left_recorder_at = Some(elapsed);
                                }
                                if s.target_title.is_none() && !title.is_empty() {
                                    s.target_title = Some(title);
                                }
                                // If they switched back out again, clear previous return timestamp
                                s.returned_to_recorder_at = None;
                                s.currently_in_target = true;
                            }
                            was_in_recorder = false;
                        }
                    } else if !was_in_recorder && now_in_recorder {
                        // User switched back to our recorder (about to click Stop)!
                        if let Ok(mut s) = state_c.lock() {
                            s.returned_to_recorder_at = Some(elapsed);
                            s.currently_in_target = false;
                        }
                        was_in_recorder = true;
                    } else if !now_in_recorder && !fg.0.is_null() {
                        // Capture target title if we started via global hotkey
                        if let Ok(mut s) = state_c.lock() {
                            if s.target_title.is_none() {
                                let title = get_window_title(fg);
                                if !title.is_empty() && !is_transient_shell_window(&title) {
                                    s.target_title = Some(title);
                                }
                            }
                        }
                    }

                    thread::sleep(Duration::from_millis(20));
                }
            })
            .ok();

        Self {
            stop,
            state,
            handle,
        }
    }

    pub fn snapshot(&self) -> FocusSummary {
        self.state.lock().map(|s| s.clone()).unwrap_or(FocusSummary {
            started_in_recorder: true,
            left_recorder_at: None,
            returned_to_recorder_at: None,
            target_title: None,
            currently_in_target: false,
        })
    }

    pub fn stop(mut self) -> FocusSummary {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        self.snapshot()
    }
}

impl Drop for FocusTracker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn get_window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize]).trim().to_string()
}

fn is_transient_shell_window(title: &str) -> bool {
    let t = title.to_lowercase();
    t.is_empty()
        || t == "task switching"
        || t == "program manager"
        || t == "windows shell experience host"
        || t == "search"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(left: Option<f64>, back: Option<f64>) -> FocusSummary {
        FocusSummary {
            started_in_recorder: true,
            left_recorder_at: left,
            returned_to_recorder_at: back,
            target_title: None,
            currently_in_target: false,
        }
    }

    #[test]
    fn trims_alt_tab_at_both_ends() {
        let (s, e, cut) = summary(Some(1.0), Some(9.0)).compute_auto_trim(10.0, true);
        assert!((s - 1.08).abs() < 1e-9 && (e - 8.88).abs() < 1e-9 && cut);
    }

    #[test]
    fn disabled_or_tiny_clips_are_kept_whole() {
        assert_eq!(summary(Some(1.0), Some(9.0)).compute_auto_trim(10.0, false), (0.0, 10.0, false));
        assert_eq!(summary(Some(0.1), None).compute_auto_trim(0.5, true), (0.0, 0.5, false));
    }

    #[test]
    fn shifting_moves_focus_times_onto_video() {
        let s = summary(Some(1.0), Some(0.2)).shifted(0.5);
        assert_eq!(s.left_recorder_at, Some(0.5));
        assert_eq!(s.returned_to_recorder_at, Some(0.0));
    }
}
