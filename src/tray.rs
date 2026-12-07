//! App icon (drawn in code, no image files at runtime) and the system tray icon.
//!
//! The same drawing code writes `assets/app.res` (the Explorer `.exe` icon) and
//! `assets/icon.ico` through the ignored test `write_icon_assets`, so there is one source of
//! truth for the icon. Re-run it only when the drawing changes:
//! `cargo test --release write_icon_assets -- --ignored`

use std::sync::atomic::{AtomicU32, Ordering};

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_NONE, NIM_ADD,
    NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NOTIFYICONDATAW, NOTIFYICON_VERSION_4,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconFromResourceEx, DestroyIcon, RegisterWindowMessageW, SendMessageW, HICON, ICON_BIG,
    ICON_SMALL, LR_DEFAULTCOLOR, SM_CXICON, SM_CXSMICON, WM_APP, WM_SETICON,
};

/// Tray icon callback message (`uCallbackMessage`).
pub const WM_APP_TRAY: u32 = WM_APP + 2;
const TRAY_ID: u32 = 1;

/// "TaskbarCreated" is broadcast when Explorer restarts; the tray icon must then be re-added.
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

pub fn register_taskbar_created() {
    let id = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    TASKBAR_CREATED.store(id, Ordering::Relaxed);
}

pub fn is_taskbar_created(msg: u32) -> bool {
    let id = TASKBAR_CREATED.load(Ordering::Relaxed);
    id != 0 && msg == id
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconKind {
    Idle,
    Recording,
}

// ---------------------------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------------------------

type Rgb = (u8, u8, u8);

const OBSIDIAN: Rgb = (0x1E, 0x1F, 0x26);
const RING_WHITE: Rgb = (0xF2, 0xF2, 0xF5);
const RECORD_RED: Rgb = (0xE5, 0x48, 0x4D);
const BRIGHT_RED: Rgb = (0xF0, 0x3E, 0x3E);

/// The colour at normalised radius `r` (0 = centre, 1 = edge), or `None` outside the icon.
fn shade(kind: IconKind, r: f32) -> Option<Rgb> {
    if r > 0.96 {
        return None;
    }
    Some(match kind {
        // Dark lens, white ring, small red dot.
        IconKind::Idle => {
            if r <= 0.40 {
                RECORD_RED
            } else if (0.60..=0.80).contains(&r) {
                RING_WHITE
            } else {
                OBSIDIAN
            }
        }
        // Whole disc bright red with a white centre: obvious even at 16 px.
        IconKind::Recording => {
            if r <= 0.34 {
                RING_WHITE
            } else {
                BRIGHT_RED
            }
        }
    })
}

/// Top-down BGRA pixels (straight alpha), 4x4 supersampled for smooth edges.
fn draw_bgra(kind: IconKind, size: u32) -> Vec<u8> {
    const SS: u32 = 4;
    let half = size as f32 / 2.0;
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let (mut r, mut g, mut b, mut hits) = (0u32, 0u32, 0u32, 0u32);
            for sy in 0..SS {
                for sx in 0..SS {
                    let px = x as f32 + (sx as f32 + 0.5) / SS as f32 - half;
                    let py = y as f32 + (sy as f32 + 0.5) / SS as f32 - half;
                    let dist = (px * px + py * py).sqrt() / half;
                    if let Some(c) = shade(kind, dist) {
                        r += c.0 as u32;
                        g += c.1 as u32;
                        b += c.2 as u32;
                        hits += 1;
                    }
                }
            }
            if hits == 0 {
                out.extend_from_slice(&[0, 0, 0, 0]);
            } else {
                let a = hits * 255 / (SS * SS);
                out.extend_from_slice(&[(b / hits) as u8, (g / hits) as u8, (r / hits) as u8, a as u8]);
            }
        }
    }
    out
}

/// An icon image in the `.ico` / `RT_ICON` format: BITMAPINFOHEADER, bottom-up 32-bit BGRA,
/// then a 1-bit AND mask (all zero: the alpha channel does the masking).
fn icon_dib(kind: IconKind, size: u32) -> Vec<u8> {
    let pixels = draw_bgra(kind, size);
    let row = (size * 4) as usize;
    let mask_row = size.div_ceil(32) as usize * 4;
    let mut out = Vec::with_capacity(40 + pixels.len() + mask_row * size as usize);
    out.extend_from_slice(&40u32.to_le_bytes()); // biSize
    out.extend_from_slice(&(size as i32).to_le_bytes()); // biWidth
    out.extend_from_slice(&(size as i32 * 2).to_le_bytes()); // biHeight (colour + mask)
    out.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    out.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    out.extend_from_slice(&[0u8; 24]); // compression, size, ppm x/y, clrUsed, clrImportant
    for y in (0..size as usize).rev() {
        out.extend_from_slice(&pixels[y * row..(y + 1) * row]);
    }
    out.resize(out.len() + mask_row * size as usize, 0);
    out
}

fn make_icon(kind: IconKind, size: i32) -> HICON {
    let size = size.clamp(16, 256);
    let bits = icon_dib(kind, size as u32);
    unsafe {
        CreateIconFromResourceEx(&bits, true, 0x0003_0000, size, size, LR_DEFAULTCOLOR)
            .unwrap_or_default()
    }
}

fn copy_wide(dst: &mut [u16], s: &str) {
    let n = dst.len() - 1;
    for (i, c) in s.encode_utf16().take(n).enumerate() {
        dst[i] = c;
    }
    dst[s.encode_utf16().count().min(n)] = 0;
}

// ---------------------------------------------------------------------------------------------
// Window + tray icons
// ---------------------------------------------------------------------------------------------

pub struct Tray {
    hwnd: HWND,
    kind: IconKind,
    added: bool,
    tray_icon: HICON,
    small_icon: HICON,
    big_icon: HICON,
}

impl Tray {
    /// Set the window's titlebar/taskbar/Alt+Tab icons and add the tray icon.
    pub fn new(hwnd: HWND) -> Self {
        let mut t = Self {
            hwnd,
            kind: IconKind::Idle,
            added: false,
            tray_icon: HICON::default(),
            small_icon: HICON::default(),
            big_icon: HICON::default(),
        };
        t.rebuild_icons();
        t.add();
        t
    }

    pub fn is_added(&self) -> bool {
        self.added
    }

    fn base_data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ID,
            ..Default::default()
        }
    }

    fn tooltip(&self) -> &'static str {
        match self.kind {
            IconKind::Idle => "Screen Recorder",
            IconKind::Recording => "Screen Recorder - recording (F9 to stop)",
        }
    }

    /// Add the tray icon (again after an Explorer restart). Returns whether it worked.
    pub fn add(&mut self) -> bool {
        let mut nid = self.base_data();
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        nid.uCallbackMessage = WM_APP_TRAY;
        nid.hIcon = self.tray_icon;
        copy_wide(&mut nid.szTip, self.tooltip());
        unsafe {
            // Explorer restarted: the old icon is gone, but delete in case it isn't.
            let _ = Shell_NotifyIconW(NIM_DELETE, &self.base_data());
            self.added = Shell_NotifyIconW(NIM_ADD, &nid).as_bool();
            if self.added {
                nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                let _ = Shell_NotifyIconW(NIM_SETVERSION, &nid);
            }
        }
        self.added
    }

    /// Switch between the idle and recording icons (no-op if unchanged).
    pub fn set_kind(&mut self, kind: IconKind) {
        if kind == self.kind {
            return;
        }
        self.kind = kind;
        self.rebuild_icons();
        if self.added {
            let mut nid = self.base_data();
            nid.uFlags = NIF_ICON | NIF_TIP | NIF_SHOWTIP;
            nid.hIcon = self.tray_icon;
            copy_wide(&mut nid.szTip, self.tooltip());
            unsafe {
                let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
            }
        }
    }

    /// The window moved to a screen with different scaling: redraw the window icons sharp.
    pub fn refresh_dpi(&mut self) {
        self.rebuild_icons();
        if self.added {
            let mut nid = self.base_data();
            nid.uFlags = NIF_ICON;
            nid.hIcon = self.tray_icon;
            unsafe {
                let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
            }
        }
    }

    /// Draw all three icons at the exact sizes Windows wants, so they're crisp at any scaling.
    fn rebuild_icons(&mut self) {
        let (win_dpi, sys_dpi) = unsafe { (GetDpiForWindow(self.hwnd).max(96), GetDpiForSystem().max(96)) };
        let metric = |m, dpi| unsafe { GetSystemMetricsForDpi(m, dpi) };
        let old = [self.tray_icon, self.small_icon, self.big_icon];
        // The taskbar and tray follow the system (primary screen) scaling.
        self.tray_icon = make_icon(self.kind, metric(SM_CXSMICON, sys_dpi));
        self.small_icon = make_icon(self.kind, metric(SM_CXSMICON, win_dpi));
        self.big_icon = make_icon(self.kind, metric(SM_CXICON, win_dpi));
        unsafe {
            SendMessageW(self.hwnd, WM_SETICON, Some(WPARAM(ICON_SMALL as usize)), Some(LPARAM(self.small_icon.0 as isize)));
            SendMessageW(self.hwnd, WM_SETICON, Some(WPARAM(ICON_BIG as usize)), Some(LPARAM(self.big_icon.0 as isize)));
        }
        // Destroy the old handles only after the window and tray have switched to the new ones.
        // (The tray copies its icon, so the caller's NIM_MODIFY afterwards is fine.)
        for h in old {
            if !h.is_invalid() {
                unsafe {
                    let _ = DestroyIcon(h);
                }
            }
        }
    }

    /// Show a Windows notification from the tray icon. Clicking it sends `NIN_BALLOONUSERCLICK`.
    pub fn notify(&self, title: &str, text: &str) {
        if !self.added {
            return;
        }
        let mut nid = self.base_data();
        nid.uFlags = NIF_INFO;
        nid.dwInfoFlags = NIIF_NONE;
        copy_wide(&mut nid.szInfoTitle, title);
        copy_wide(&mut nid.szInfo, text);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        unsafe {
            if self.added {
                let _ = Shell_NotifyIconW(NIM_DELETE, &self.base_data());
            }
            for h in [self.tray_icon, self.small_icon, self.big_icon] {
                if !h.is_invalid() {
                    let _ = DestroyIcon(h);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Icon asset files (.ico and the .res linked into the .exe by build.rs)
// ---------------------------------------------------------------------------------------------

/// Sizes stored in the `.exe`: covers 100%–200% scaling for small, medium and large icons.
#[cfg(test)]
const ASSET_SIZES: [u32; 8] = [16, 20, 24, 32, 40, 48, 64, 96];

#[cfg(test)]
fn build_ico() -> Vec<u8> {
    let images: Vec<Vec<u8>> = ASSET_SIZES.iter().map(|&s| icon_dib(IconKind::Idle, s)).collect();
    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&(images.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * images.len() as u32;
    for (s, img) in ASSET_SIZES.iter().zip(&images) {
        out.extend_from_slice(&[*s as u8, *s as u8, 0, 0]);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&(img.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += img.len() as u32;
    }
    for img in &images {
        out.extend_from_slice(img);
    }
    out
}

/// A compiled resource file (what `rc.exe` makes from `1 ICON "icon.ico"`).
#[cfg(test)]
fn build_res() -> Vec<u8> {
    fn entry(out: &mut Vec<u8>, res_type: u16, name: u16, flags: u16, data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_le_bytes()); // DataSize
        out.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize
        out.extend_from_slice(&[0xFF, 0xFF]);
        out.extend_from_slice(&res_type.to_le_bytes());
        out.extend_from_slice(&[0xFF, 0xFF]);
        out.extend_from_slice(&name.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
        out.extend_from_slice(&flags.to_le_bytes()); // MemoryFlags
        out.extend_from_slice(&0x0409u16.to_le_bytes()); // LanguageId (en-US)
        out.extend_from_slice(&0u32.to_le_bytes()); // Version
        out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
        out.extend_from_slice(data);
        while out.len() % 4 != 0 {
            out.push(0);
        }
    }
    const RT_ICON: u16 = 3;
    const RT_GROUP_ICON: u16 = 14;
    let mut out = Vec::new();
    entry(&mut out, 0, 0, 0, &[]); // the empty first entry every .res file starts with
    let mut group = Vec::new();
    group.extend_from_slice(&0u16.to_le_bytes());
    group.extend_from_slice(&1u16.to_le_bytes());
    group.extend_from_slice(&(ASSET_SIZES.len() as u16).to_le_bytes());
    for (i, &s) in ASSET_SIZES.iter().enumerate() {
        let img = icon_dib(IconKind::Idle, s);
        let id = i as u16 + 1;
        entry(&mut out, RT_ICON, id, 0x1010, &img);
        group.extend_from_slice(&[s as u8, s as u8, 0, 0]);
        group.extend_from_slice(&1u16.to_le_bytes());
        group.extend_from_slice(&32u16.to_le_bytes());
        group.extend_from_slice(&(img.len() as u32).to_le_bytes());
        group.extend_from_slice(&id.to_le_bytes());
    }
    entry(&mut out, RT_GROUP_ICON, 1, 0x1030, &group);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_has_transparent_corners_and_solid_centre() {
        for kind in [IconKind::Idle, IconKind::Recording] {
            let px = draw_bgra(kind, 32);
            assert_eq!(px[3], 0, "top-left corner should be transparent");
            let centre = (16 * 32 + 16) * 4;
            assert_eq!(px[centre + 3], 255, "centre should be opaque");
        }
    }

    #[test]
    fn dib_has_expected_length() {
        // 40 header + 32*32*4 colour + 32 rows * 4 bytes mask
        assert_eq!(icon_dib(IconKind::Idle, 32).len(), 40 + 4096 + 128);
        // 20 px: mask rows still pad to 4 bytes.
        assert_eq!(icon_dib(IconKind::Idle, 20).len(), 40 + 1600 + 80);
    }

    #[test]
    fn res_is_dword_aligned() {
        assert_eq!(build_res().len() % 4, 0);
    }

    /// Writes `assets/icon.ico` and `assets/app.res`. Run after changing the drawing.
    #[test]
    #[ignore]
    fn write_icon_assets() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("icon.ico"), build_ico()).unwrap();
        std::fs::write(dir.join("app.res"), build_res()).unwrap();
    }
}
