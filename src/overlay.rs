//! Full-screen picker for Window and Region capture.
//!
//! A layered, topmost window over the whole virtual desktop, drawn into a 32-bit DIB and shown
//! with `UpdateLayeredWindowIndirect` (per-pixel alpha, only the changed area is re-sent).
//! Works in physical pixels only. The screen is dimmed; the picked area is a clear cut-out
//! (alpha 1, so it still takes clicks) with a coloured frame and a size label.
//! `pick` runs its own message loop and returns when the user picks or cancels.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::core::{w, BOOL};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, GdiFlush, GetDC,
    GetTextExtentPoint32W, ReleaseDC, SelectObject, SetBkMode, SetTextColor, TextOutW,
    ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, CLIP_DEFAULT_PRECIS,
    DEFAULT_CHARSET, DIB_RGB_COLORS, FW_SEMIBOLD, HBITMAP, HDC, HFONT, HGDIOBJ, OUT_DEFAULT_PRECIS,
    TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, VK_ESCAPE};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EnumWindows, GetClassNameW,
    GetCursorPos, GetMessageW, GetSystemMetrics, GetWindowLongW, GetWindowThreadProcessId,
    IsIconic, IsWindowVisible, LoadCursorW, PostQuitMessage, RegisterClassW, SetCursor,
    SetForegroundWindow, ShowWindow, TranslateMessage,
    UpdateLayeredWindowIndirect, GWL_EXSTYLE, IDC_CROSS, IDC_HAND, MSG, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_HIDE, SW_SHOW,
    UPDATELAYEREDWINDOWINFO, ULW_ALPHA, WM_ACTIVATE, WM_CAPTURECHANGED,
    WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_RBUTTONDOWN, WM_SETCURSOR,
    WNDCLASSW, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::capture_target::{fit_to_monitor, window_bounds, window_title, CropRect, RegionRect, WindowTarget, MIN_SIDE};
use crate::monitors::MonitorInfo;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickKind {
    Window,
    Region,
}

#[derive(Debug, Clone)]
pub enum PickResult {
    Window(WindowTarget),
    Region(RegionRect),
    Cancelled,
}

// Premultiplied BGRA pixels (0xAARRGGBB in memory order B, G, R, A).
const SCRIM: u32 = 0x6B00_0000; // black at 42%
const CLEAR: u32 = 0x0100_0000; // alpha 1: looks clear, still receives clicks
const FRAME: u32 = 0xFF58_65F2; // the app's accent blue
const PILL: u32 = 0xFF1E_2533;
/// A drag smaller than this (either side) counts as a stray click.
const MIN_DRAG: i32 = 32;

struct Candidate {
    rect: RECT,
    hwnd: isize,
    title: String,
}

struct Overlay {
    kind: PickKind,
    origin: POINT,
    w: i32,
    h: i32,
    dc: HDC,
    bits: *mut u32,
    monitors: Vec<MonitorInfo>,
    candidates: Vec<Candidate>,
    hover: Option<usize>,
    anchor: Option<POINT>,
    /// Current pick: monitor index and crop on it.
    sel: Option<(usize, CropRect)>,
    /// Buffer rects drawn last time (restored to scrim on the next repaint).
    drawn: Vec<RECT>,
    hint: Vec<u16>,
    /// Monitor the hint pill sits on (where the cursor was when the picker opened).
    hint_monitor: usize,
    scale: f32,
    result: Option<PickResult>,
}

thread_local! {
    static STATE: RefCell<Option<Overlay>> = const { RefCell::new(None) };
}

/// Run `f` on the picker state; skipped if there is none or it's already in use (re-entrant
/// messages such as `WM_CAPTURECHANGED` sent from inside a handler).
fn with_state(f: impl FnOnce(&mut Overlay)) {
    STATE.with(|s| {
        if let Ok(mut g) = s.try_borrow_mut() {
            if let Some(o) = g.as_mut() {
                f(o);
            }
        }
    });
}

fn union(a: RECT, b: RECT) -> RECT {
    RECT {
        left: a.left.min(b.left),
        top: a.top.min(b.top),
        right: a.right.max(b.right),
        bottom: a.bottom.max(b.bottom),
    }
}

fn contains(r: &RECT, p: POINT) -> bool {
    p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom
}

impl Overlay {
    fn buf(&mut self) -> &mut [u32] {
        unsafe { std::slice::from_raw_parts_mut(self.bits, (self.w * self.h) as usize) }
    }

    fn fill(&mut self, r: RECT, px: u32) {
        let (w, h) = (self.w, self.h);
        let (l, t, rr, b) = (r.left.max(0), r.top.max(0), r.right.min(w), r.bottom.min(h));
        if rr <= l || b <= t {
            return;
        }
        let buf = self.buf();
        for y in t..b {
            let row = (y * w) as usize;
            buf[row + l as usize..row + rr as usize].fill(px);
        }
    }

    fn px(&self, v: f32) -> i32 {
        (v * self.scale).round() as i32
    }

    /// Monitor rect in buffer coordinates.
    fn mon_buf(&self, i: usize) -> RECT {
        let m = &self.monitors[i];
        RECT {
            left: m.x - self.origin.x,
            top: m.y - self.origin.y,
            right: m.x + m.width - self.origin.x,
            bottom: m.y + m.height - self.origin.y,
        }
    }

    fn text_size(&self, text: &[u16]) -> (i32, i32) {
        let mut sz = SIZE::default();
        unsafe {
            let _ = GetTextExtentPoint32W(self.dc, text, &mut sz);
        }
        (sz.cx, sz.cy)
    }

    /// Pill size for `text` (padding included).
    fn pill_size(&self, text: &[u16]) -> (i32, i32) {
        let (tw, th) = self.text_size(text);
        (tw + self.px(24.0), th + self.px(12.0))
    }

    /// Draw a pill whose top-left is (x, y) in buffer coordinates.
    fn draw_pill(&mut self, text: &[u16], x: i32, y: i32) -> RECT {
        let (pw, ph) = self.pill_size(text);
        let r = RECT { left: x, top: y, right: x + pw, bottom: y + ph };
        self.fill(r, PILL);
        unsafe {
            let _ = GdiFlush();
            let _ = TextOutW(self.dc, x + self.px(12.0), y + self.px(6.0), text);
            let _ = GdiFlush();
        }
        // GDI leaves alpha bytes undefined: the pill is opaque.
        let (w, h) = (self.w, self.h);
        let buf = self.buf();
        for yy in r.top.max(0)..r.bottom.min(h) {
            for xx in r.left.max(0)..r.right.min(w) {
                buf[(yy * w + xx) as usize] |= 0xFF00_0000;
            }
        }
        r
    }

    fn hint_pos(&self) -> (i32, i32) {
        let mr = self.mon_buf(self.hint_monitor);
        let (pw, _) = self.pill_size(&self.hint);
        ((mr.left + mr.right - pw) / 2, mr.top + self.px(28.0))
    }

    fn label(&self) -> Option<Vec<u16>> {
        let (_, c) = self.sel?;
        let size = format!("{} \u{00D7} {}", c.width, c.height);
        let text = match (self.kind, self.hover) {
            (PickKind::Window, Some(i)) => {
                let t: String = self.candidates[i].title.chars().take(60).collect();
                format!("{t}   \u{00B7}   {size}")
            }
            _ => size,
        };
        Some(text.encode_utf16().collect())
    }

    /// Redraw what changed and send only that area to the screen.
    fn repaint(&mut self, first: bool) {
        let mut new_rects = Vec::new();
        let t = self.px(2.0).max(2);
        let sel = self.sel.map(|(i, c)| {
            let mr = self.mon_buf(i);
            let r = RECT {
                left: mr.left + c.x,
                top: mr.top + c.y,
                right: mr.left + c.x + c.width,
                bottom: mr.top + c.y + c.height,
            };
            (i, r)
        });
        let label = self.label();
        let (hx, hy) = self.hint_pos();
        let (hw, hh) = self.pill_size(&self.hint);
        new_rects.push(RECT { left: hx, top: hy, right: hx + hw, bottom: hy + hh });
        let mut label_at = None;
        if let (Some((i, r)), Some(text)) = (sel, label.as_ref()) {
            new_rects.push(RECT { left: r.left - t, top: r.top - t, right: r.right + t, bottom: r.bottom + t });
            let mr = self.mon_buf(i);
            let (pw, ph) = self.pill_size(text);
            let gap = self.px(8.0);
            let x = r.left.min(mr.right - pw).max(mr.left);
            let y = if r.bottom + t + gap + ph <= mr.bottom {
                r.bottom + t + gap
            } else {
                (r.top + gap).max(mr.top)
            };
            new_rects.push(RECT { left: x, top: y, right: x + pw, bottom: y + ph });
            label_at = Some((x, y));
        }

        let area = if first {
            RECT { left: 0, top: 0, right: self.w, bottom: self.h }
        } else {
            self.drawn.iter().chain(new_rects.iter()).copied().reduce(union).unwrap_or_default()
        };
        self.fill(area, SCRIM);
        if let Some((_, r)) = sel {
            self.fill(new_rects[1], FRAME);
            self.fill(r, CLEAR);
        }
        let hint = std::mem::take(&mut self.hint);
        self.draw_pill(&hint, hx, hy);
        self.hint = hint;
        if let (Some((x, y)), Some(text)) = (label_at, label) {
            self.draw_pill(&text, x, y);
        }
        self.drawn = new_rects;
        self.present(if first { None } else { Some(area) });
    }

    fn present(&self, dirty: Option<RECT>) {
        let Some(hwnd) = overlay_hwnd() else {
            return;
        };
        let dst = self.origin;
        let size = SIZE { cx: self.w, cy: self.h };
        let src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: 0,     // AC_SRC_OVER
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: 1, // AC_SRC_ALPHA
        };
        let dirty = dirty.map(|d| RECT {
            left: d.left.max(0),
            top: d.top.max(0),
            right: d.right.min(self.w),
            bottom: d.bottom.min(self.h),
        });
        let info = UPDATELAYEREDWINDOWINFO {
            cbSize: std::mem::size_of::<UPDATELAYEREDWINDOWINFO>() as u32,
            hdcDst: HDC::default(),
            pptDst: &dst,
            psize: &size,
            hdcSrc: self.dc,
            pptSrc: &src,
            crKey: COLORREF(0),
            pblend: &blend,
            dwFlags: ULW_ALPHA,
            prcDirty: dirty.as_ref().map_or(std::ptr::null(), |d| d as *const RECT),
        };
        unsafe {
            let _ = GdiFlush();
            let _ = UpdateLayeredWindowIndirect(hwnd, &info);
        }
    }

    /// Cursor moved to `p` (virtual-desktop px). Returns whether to repaint.
    fn on_move(&mut self, p: POINT) -> bool {
        match self.kind {
            PickKind::Window => {
                let hover = self.candidates.iter().position(|c| contains(&c.rect, p));
                if hover == self.hover && !self.drawn.is_empty() {
                    return false;
                }
                self.hover = hover;
                self.sel = hover.and_then(|i| fit_to_monitor(&self.monitors, self.candidates[i].rect, MIN_SIDE));
                true
            }
            PickKind::Region => {
                let Some(a) = self.anchor else {
                    return false;
                };
                let raw = RECT {
                    left: a.x.min(p.x),
                    top: a.y.min(p.y),
                    right: a.x.max(p.x) + 1,
                    bottom: a.y.max(p.y) + 1,
                };
                let sel = fit_to_monitor(&self.monitors, raw, 1);
                if sel == self.sel {
                    return false;
                }
                self.sel = sel;
                true
            }
        }
    }
}

static OVERLAY_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

fn overlay_hwnd() -> Option<HWND> {
    let raw = OVERLAY_HWND.load(Ordering::Relaxed);
    (raw != 0).then_some(HWND(raw as *mut _))
}

fn cursor() -> POINT {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    p
}

fn finish(o: &mut Overlay, r: PickResult) {
    if o.result.is_none() {
        o.result = Some(r);
    }
}

unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEMOVE => {
            let p = cursor();
            with_state(|o| {
                if o.on_move(p) {
                    o.repaint(false);
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let p = cursor();
            let mut capture = false;
            with_state(|o| match o.kind {
                PickKind::Window => {
                    o.on_move(p);
                    if let (Some(i), Some(_)) = (o.hover, o.sel) {
                        let c = &o.candidates[i];
                        let r = PickResult::Window(WindowTarget { hwnd_raw: c.hwnd, title: c.title.clone() });
                        finish(o, r);
                    }
                }
                PickKind::Region => {
                    o.anchor = Some(p);
                    o.sel = None;
                    o.repaint(false);
                    capture = true;
                }
            });
            if capture {
                SetCapture(hwnd);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let p = cursor();
            let mut release = false;
            with_state(|o| {
                let Some(a) = o.anchor.take() else {
                    return;
                };
                release = true;
                o.on_move_end(a, p);
            });
            if release {
                let _ = ReleaseCapture();
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            // Capture taken away mid-drag: drop the drag, keep the picker open.
            with_state(|o| {
                if o.anchor.take().is_some() {
                    o.sel = None;
                    o.repaint(false);
                }
            });
            LRESULT(0)
        }
        WM_RBUTTONDOWN => {
            with_state(|o| finish(o, PickResult::Cancelled));
            LRESULT(0)
        }
        WM_KEYDOWN if wparam.0 == VK_ESCAPE.0 as usize => {
            with_state(|o| finish(o, PickResult::Cancelled));
            LRESULT(0)
        }
        WM_ACTIVATE if (wparam.0 & 0xFFFF) == 0 => {
            // Switched away (Alt+Tab, Win key): close the picker rather than leave the screen dimmed.
            with_state(|o| finish(o, PickResult::Cancelled));
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let mut kind = PickKind::Region;
            with_state(|o| kind = o.kind);
            let id = if kind == PickKind::Region { IDC_CROSS } else { IDC_HAND };
            SetCursor(LoadCursorW(None, id).ok());
            LRESULT(1)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

impl Overlay {
    fn on_move_end(&mut self, a: POINT, p: POINT) {
        if (p.x - a.x).abs() < MIN_DRAG || (p.y - a.y).abs() < MIN_DRAG {
            // A click or tiny drag: ignore and let the user try again.
            self.sel = None;
            self.repaint(false);
            return;
        }
        self.on_move_with(a, p);
        if let Some((i, c)) = self.sel {
            finish(
                self,
                PickResult::Region(RegionRect { monitor_index: i, x: c.x, y: c.y, width: c.width, height: c.height }),
            );
        }
    }

    fn on_move_with(&mut self, a: POINT, p: POINT) {
        self.anchor = Some(a);
        self.on_move(p);
        self.anchor = None;
    }
}

/// Top-level windows a user would want to record, topmost first.
fn window_candidates() -> Vec<Candidate> {
    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let out = &mut *(lparam.0 as *mut Vec<Candidate>);
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return BOOL(1);
        }
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        // Tool windows and click-through overlays (e.g. GPU overlays) aren't pickable.
        if ex & (WS_EX_TOOLWINDOW.0 | WS_EX_TRANSPARENT.0) != 0 {
            return BOOL(1);
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == GetCurrentProcessId() {
            return BOOL(1);
        }
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, 4).is_ok() && cloaked != 0 {
            return BOOL(1);
        }
        let mut class = [0u16; 64];
        let n = GetClassNameW(hwnd, &mut class).max(0) as usize;
        let class = String::from_utf16_lossy(&class[..n]);
        if matches!(class.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd") {
            return BOOL(1);
        }
        let title = window_title(hwnd);
        if title.is_empty() {
            return BOOL(1);
        }
        let Some(rect) = window_bounds(hwnd) else {
            return BOOL(1);
        };
        if rect.right - rect.left < MIN_SIDE || rect.bottom - rect.top < MIN_SIDE {
            return BOOL(1);
        }
        out.push(Candidate { rect, hwnd: hwnd.0 as isize, title });
        BOOL(1)
    }
    let mut out = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut out as *mut Vec<Candidate> as isize));
    }
    out
}

/// Show the picker over every screen, hide `owner` while it's up, and wait for a pick.
/// The caller shows `owner` again.
pub fn pick(kind: PickKind, monitors: &[MonitorInfo], owner: HWND) -> PickResult {
    static REGISTERED: AtomicBool = AtomicBool::new(false);
    unsafe {
        let Ok(hinst) = GetModuleHandleW(None) else {
            return PickResult::Cancelled;
        };
        let class = w!("TimWJT.ScreenRecorder.Overlay");
        if !REGISTERED.swap(true, Ordering::Relaxed) {
            let wc = WNDCLASSW {
                lpfnWndProc: Some(overlay_proc),
                hInstance: hinst.into(),
                lpszClassName: class,
                ..Default::default()
            };
            RegisterClassW(&wc);
        }

        let origin = POINT {
            x: GetSystemMetrics(SM_XVIRTUALSCREEN),
            y: GetSystemMetrics(SM_YVIRTUALSCREEN),
        };
        let (w, h) = (
            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
        );
        let candidates = if kind == PickKind::Window { window_candidates() } else { Vec::new() };

        let Ok(hwnd) = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
            class,
            w!("Pick an area"),
            WS_POPUP,
            origin.x,
            origin.y,
            w,
            h,
            None,
            None,
            Some(hinst.into()),
            None,
        ) else {
            return PickResult::Cancelled;
        };

        let screen = GetDC(None);
        let dc = CreateCompatibleDC(Some(screen));
        ReleaseDC(None, screen);
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let bmp: HBITMAP = match CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(b) if !bits.is_null() => b,
            _ => {
                let _ = DeleteDC(dc);
                let _ = DestroyWindow(hwnd);
                return PickResult::Cancelled;
            }
        };
        let old_bmp = SelectObject(dc, HGDIOBJ(bmp.0));
        let dpi = GetDpiForWindow(hwnd).max(96);
        let scale = dpi as f32 / 96.0;
        let font: HFONT = CreateFontW(
            -((14.0 * scale).round() as i32),
            0,
            0,
            0,
            FW_SEMIBOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            0,
            w!("Segoe UI"),
        );
        let old_font = SelectObject(dc, HGDIOBJ(font.0));
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, COLORREF(0x00F9_F5F1)); // 0x00BBGGRR

        let start = cursor();
        let hint_monitor = monitors
            .iter()
            .position(|m| contains(&RECT { left: m.x, top: m.y, right: m.x + m.width, bottom: m.y + m.height }, start))
            .unwrap_or(0);
        let hint = match kind {
            PickKind::Window => "Click a window to record its area of the screen   \u{00B7}   Esc to cancel",
            PickKind::Region => "Drag to select the area to record   \u{00B7}   Esc to cancel",
        };
        OVERLAY_HWND.store(hwnd.0 as isize, Ordering::Relaxed);
        let mut o = Overlay {
            kind,
            origin,
            w,
            h,
            dc,
            bits: bits as *mut u32,
            monitors: if monitors.is_empty() { vec![MonitorInfo::fallback()] } else { monitors.to_vec() },
            candidates,
            hover: None,
            anchor: None,
            sel: None,
            drawn: Vec::new(),
            hint: hint.encode_utf16().collect(),
            hint_monitor,
            scale,
            result: None,
        };
        o.on_move(start);
        o.repaint(true);
        STATE.with(|s| *s.borrow_mut() = Some(o));

        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = ShowWindow(owner, SW_HIDE);

        let mut msg = MSG::default();
        let mut quit = None;
        loop {
            let mut done = false;
            with_state(|o| done = o.result.is_some());
            if done {
                break;
            }
            let r = GetMessageW(&mut msg, None, 0, 0);
            if r.0 == 0 {
                quit = Some(msg.wParam.0 as i32);
                break;
            }
            if r.0 == -1 {
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let state = STATE.with(|s| s.borrow_mut().take());
        let _ = DestroyWindow(hwnd);
        OVERLAY_HWND.store(0, Ordering::Relaxed);
        SelectObject(dc, old_font);
        SelectObject(dc, old_bmp);
        let _ = DeleteObject(HGDIOBJ(font.0));
        let _ = DeleteObject(HGDIOBJ(bmp.0));
        let _ = DeleteDC(dc);
        if let Some(code) = quit {
            // The app is quitting: pass WM_QUIT on to the main loop.
            PostQuitMessage(code);
        }
        state.and_then(|s| s.result).unwrap_or(PickResult::Cancelled)
    }
}
