//! What to record: a whole monitor, the area of one window, or a dragged region.
//!
//! Everything here is in physical pixels. Window and Region modes are a `ddagrab` crop of the
//! monitor that holds them (`offset_x`/`offset_y`/`video_size`), so GPU and zero-copy capture
//! keep working; a crop records whatever is on screen inside that rectangle.

use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, GetWindowTextW, IsIconic, IsWindow};

use crate::monitors::MonitorInfo;

/// Smallest crop side (physical px). Encoders and `vpp_qsv` dislike tiny frames.
pub const MIN_SIDE: i32 = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum CaptureMode {
    #[default]
    Monitor,
    Window,
    Region,
}

/// A dragged region, remembered across sessions. Physical px relative to the monitor's top-left.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegionRect {
    pub monitor_index: usize,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// The picked window (runtime only: window handles don't survive a restart).
#[derive(Debug, Clone)]
pub struct WindowTarget {
    pub hwnd_raw: isize,
    pub title: String,
}

impl WindowTarget {
    pub fn hwnd(&self) -> HWND {
        HWND(self.hwnd_raw as *mut _)
    }
}

/// Crop inside a monitor: physical px from its top-left, sizes even and at least `MIN_SIDE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CropRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl CropRect {
    /// Fit a rectangle inside a `mon_w` x `mon_h` monitor with even sizes (H.264 and the QSV
    /// zero-copy path need even frame sizes).
    pub fn clamp_even(mon_w: i32, mon_h: i32, x: i32, y: i32, w: i32, h: i32) -> CropRect {
        let x = x.clamp(0, (mon_w - MIN_SIDE).max(0));
        let y = y.clamp(0, (mon_h - MIN_SIDE).max(0));
        let w = (w.min(mon_w - x) & !1).max(MIN_SIDE);
        let h = (h.min(mon_h - y) & !1).max(MIN_SIDE);
        CropRect { x, y, width: w, height: h }
    }
}

/// Resolved capture geometry handed to the recorder right before FFmpeg starts.
#[derive(Debug, Clone)]
pub struct CaptureSpec {
    pub monitor: MonitorInfo,
    pub crop: Option<CropRect>,
    /// Window mode: the window's title (names the exported file).
    pub target_title: Option<String>,
}

impl CaptureSpec {
    pub fn whole(monitor: MonitorInfo) -> Self {
        CaptureSpec { monitor, crop: None, target_title: None }
    }

    /// Size of the captured picture before any downscaling.
    pub fn size(&self) -> (i32, i32) {
        match self.crop {
            Some(c) => (c.width, c.height),
            None => (self.monitor.width, self.monitor.height),
        }
    }

    /// The monitor with its size replaced by the crop size (what capture plans check).
    pub fn plan_monitor(&self) -> MonitorInfo {
        let (width, height) = self.size();
        MonitorInfo { width, height, ..self.monitor.clone() }
    }
}

/// The monitor holding most of `r` (virtual-desktop px), and `r` clipped to it as a crop.
/// `None` if `r` is off every screen or its visible part is smaller than `min` on a side.
pub fn fit_to_monitor(monitors: &[MonitorInfo], r: RECT, min: i32) -> Option<(usize, CropRect)> {
    let mut best: Option<(usize, RECT, i64)> = None;
    for (i, m) in monitors.iter().enumerate() {
        let c = RECT {
            left: r.left.max(m.x),
            top: r.top.max(m.y),
            right: r.right.min(m.x + m.width),
            bottom: r.bottom.min(m.y + m.height),
        };
        if c.right <= c.left || c.bottom <= c.top {
            continue;
        }
        let area = (c.right - c.left) as i64 * (c.bottom - c.top) as i64;
        if best.as_ref().is_none_or(|b| area > b.2) {
            best = Some((i, c, area));
        }
    }
    let (i, c, _) = best?;
    if c.right - c.left < min || c.bottom - c.top < min {
        return None;
    }
    let m = &monitors[i];
    Some((
        i,
        CropRect::clamp_even(m.width, m.height, c.left - m.x, c.top - m.y, c.right - c.left, c.bottom - c.top),
    ))
}

/// A window's visible bounds (without Windows 11's invisible resize border).
pub fn window_bounds(hwnd: HWND) -> Option<RECT> {
    unsafe {
        let mut r = RECT::default();
        let ok = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut r as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok();
        if (ok && r.right > r.left) || GetWindowRect(hwnd, &mut r).is_ok() {
            Some(r)
        } else {
            None
        }
    }
}

pub fn window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..len.max(0) as usize]).trim().to_string()
}

/// Where the picked window is right now, as a crop of the monitor holding most of it.
pub fn resolve_window(monitors: &[MonitorInfo], target: &WindowTarget) -> Result<CaptureSpec, String> {
    let hwnd = target.hwnd();
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return Err("The picked window was closed. Pick another one.".into());
        }
        if IsIconic(hwnd).as_bool() {
            return Err("That window is minimized. Restore it first, then start again.".into());
        }
    }
    let r = window_bounds(hwnd).ok_or("Couldn't read where that window is. Pick it again.")?;
    let (i, crop) = fit_to_monitor(monitors, r, MIN_SIDE).ok_or("That window is off-screen. Move it onto a screen first.")?;
    let title = window_title(hwnd);
    Ok(CaptureSpec {
        monitor: monitors[i].clone(),
        crop: Some(crop),
        target_title: Some(if title.is_empty() { target.title.clone() } else { title }),
    })
}

/// The saved region on today's screens.
pub fn resolve_region(monitors: &[MonitorInfo], r: RegionRect) -> Result<CaptureSpec, String> {
    let m = monitors
        .get(r.monitor_index)
        .ok_or("Your screens changed since you picked the area. Select it again.")?;
    Ok(CaptureSpec {
        monitor: m.clone(),
        crop: Some(CropRect::clamp_even(m.width, m.height, r.x, r.y, r.width, r.height)),
        target_title: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mon(index: usize, x: i32, y: i32, w: i32, h: i32) -> MonitorInfo {
        MonitorInfo { index, x, y, width: w, height: h, ..MonitorInfo::fallback() }
    }

    #[test]
    fn clamp_even_fits_and_evens() {
        assert_eq!(CropRect::clamp_even(1920, 1080, 101, 57, 901, 601), CropRect { x: 101, y: 57, width: 900, height: 600 });
        // Past the right/bottom edge: shrunk to fit.
        assert_eq!(CropRect::clamp_even(1920, 1080, 1800, 1000, 500, 500), CropRect { x: 1800, y: 1000, width: 120, height: 80 });
        // Too close to the edge for MIN_SIDE: pulled back in.
        assert_eq!(CropRect::clamp_even(1920, 1080, 1900, 1070, 10, 10), CropRect { x: 1856, y: 1016, width: 64, height: 64 });
        assert_eq!(CropRect::clamp_even(1920, 1080, -20, -5, 100, 100).x, 0);
    }

    #[test]
    fn fit_picks_monitor_with_most_of_the_rect() {
        let ms = [mon(0, 0, 0, 3200, 2000), mon(1, 3200, 0, 1920, 1080)];
        // Mostly on the second screen.
        let r = RECT { left: 3000, top: 100, right: 4000, bottom: 700 };
        let (i, c) = fit_to_monitor(&ms, r, 64).unwrap();
        assert_eq!(i, 1);
        assert_eq!(c, CropRect { x: 0, y: 100, width: 800, height: 600 });
        // Off every screen.
        assert!(fit_to_monitor(&ms, RECT { left: -900, top: 0, right: -10, bottom: 50 }, 64).is_none());
        // Visible part too small.
        assert!(fit_to_monitor(&ms, RECT { left: 3170, top: 0, right: 3210, bottom: 500 }, 64).is_none());
    }

    #[test]
    fn region_needs_its_screen() {
        let ms = [mon(0, 0, 0, 1920, 1080)];
        let r = RegionRect { monitor_index: 0, x: 10, y: 10, width: 301, height: 201 };
        let spec = resolve_region(&ms, r).unwrap();
        assert_eq!(spec.size(), (300, 200));
        assert_eq!(spec.plan_monitor().width, 300);
        assert!(resolve_region(&ms, RegionRect { monitor_index: 1, ..r }).is_err());
    }
}
