//! Direct2D + DirectWrite dark studio renderer & hit-testing layout.

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D_RECT_F, D2D_SIZE_U};
use windows::Win32::Graphics::Direct2D::Common::{D2D1_ALPHA_MODE_IGNORE, D2D1_PIXEL_FORMAT};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Bitmap, ID2D1Factory, ID2D1HwndRenderTarget, ID2D1SolidColorBrush,
    D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, D2D1_BITMAP_PROPERTIES,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_HWND_RENDER_TARGET_PROPERTIES,
    D2D1_PRESENT_OPTIONS_NONE, D2D1_RENDER_TARGET_PROPERTIES, D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, DWRITE_FACTORY_TYPE_SHARED,
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_BOLD,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE_NATURAL,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING,
    DWRITE_WORD_WRAPPING_NO_WRAP, DWRITE_WORD_WRAPPING_WRAP,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;

use crate::export::{ExportPreset, ExportResult};
use crate::monitors::MonitorInfo;
use crate::preview::PreviewFrame;
use crate::recorder::RecordedClip;
use crate::capture_target::CaptureMode;
use crate::settings::{QualityPreset, Settings};
use crate::hotkeys::HotkeyTarget;
use crate::util::{format_bytes, format_time};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionId {
    CycleMonitor,
    CycleResolution,
    ToggleFps,
    ToggleQuality,
    ToggleSysAudio,
    ToggleMic,
    ToggleAutoCut,
    ToggleHideFromCapture,
    ToggleAutoCopy,
    OpenFolder,
    StartRecording,
    InstallFfmpeg,
    StopRecording,
    ResetTrim,
    ExportDiscordFree,
    ExportDiscordNitro,
    ExportFullQuality,
    CancelExport,
    CopyLastExport,
    PlayLastExport,
    RevealLastExport,
    NewRecording,
    OpenSettings,
    CloseSettings,
    RebindRecordHotkey,
    RebindReplayHotkey,
    CycleReplaySeconds,
    ToggleReplay,
    PickSysDevice,
    PickMicDevice,
    ToggleCloseToTray,
    ToggleStartHidden,
    SetModeMonitor,
    SetModeWindow,
    SetModeRegion,
    PickWindow,
    PickRegion,
}

#[derive(Debug, Clone, Copy)]
pub struct HitBox {
    pub rect: D2D_RECT_F,
    pub action: ActionId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragHandle {
    None,
    TrimStart,
    TrimEnd,
}

pub enum AppView<'a> {
    Ready,
    Settings {
        /// Waiting for the user to press a new hotkey.
        rebinding: Option<HotkeyTarget>,
        sys_device: &'a str,
        mic_device: &'a str,
    },
    Recording {
        elapsed: f64,
        audio_level: f32,
        in_target: bool,
        target_title: Option<&'a str>,
    },
    Stopping,
    Review {
        clip: &'a RecordedClip,
        exporting: Option<ExportView>,
        last_export: Option<&'a ExportResult>,
    },
}

/// A running export, as the Review screen shows it.
#[derive(Debug, Clone, Copy)]
pub struct ExportView {
    pub preset: ExportPreset,
    pub progress: f32,
    /// 1-based; above 1 means a Discord export is being redone at a lower bitrate.
    pub attempt: u32,
    pub cancelling: bool,
}

pub struct UiSnapshot<'a> {
    pub settings: &'a Settings,
    pub monitors: &'a [MonitorInfo],
    /// Title of the window picked for Window mode (runtime only).
    pub window_target: Option<&'a str>,
    /// Header badge for how recording will encode (`None` while still probing).
    pub encoder_badge: Option<&'static str>,
    pub ffmpeg_found: bool,
    pub installing_ffmpeg: bool,
    pub view: AppView<'a>,
    pub hover_action: Option<ActionId>,
    pub status_banner: Option<(&'a str, bool)>, // (message, is_error)
    /// Review screen: show the frame at this trim handle (dragged or hovered).
    pub trim_preview: Option<DragHandle>,
    /// Instant Replay is running.
    pub replay_on: bool,
}

/// Largest trim preview pop-up, in DIPs (16:9; other shapes fit inside it).
pub const PREVIEW_MAX_W: f32 = 224.0;
pub const PREVIEW_MAX_H: f32 = 126.0;

pub struct LayoutResult {
    pub hits: Vec<HitBox>,
    pub trim_track: Option<D2D_RECT_F>,
    pub trim_left_handle: Option<D2D_RECT_F>,
    pub trim_right_handle: Option<D2D_RECT_F>,
}

// Palette (Obsidian Studio Dark)
const BG: D2D1_COLOR_F = rgb(0x0E, 0x11, 0x17);
const CARD: D2D1_COLOR_F = rgb(0x16, 0x1B, 0x24);
const CARD_BORDER: D2D1_COLOR_F = rgb(0x25, 0x2C, 0x3A);
const BTN_BG: D2D1_COLOR_F = rgb(0x1E, 0x25, 0x33);
const BTN_HOVER: D2D1_COLOR_F = rgb(0x28, 0x31, 0x44);
const TEXT: D2D1_COLOR_F = rgb(0xF1, 0xF5, 0xF9);
const MUTED: D2D1_COLOR_F = rgb(0x8B, 0x97, 0xAD);
const RED: D2D1_COLOR_F = rgb(0xEF, 0x44, 0x44);
const RED_HOVER: D2D1_COLOR_F = rgb(0xDC, 0x26, 0x26);
const DISCORD: D2D1_COLOR_F = rgb(0x58, 0x65, 0xF2);
const DISCORD_HOVER: D2D1_COLOR_F = rgb(0x47, 0x52, 0xC4);
const GREEN: D2D1_COLOR_F = rgb(0x10, 0xB9, 0x81);
const GREEN_DIM: D2D1_COLOR_F = rgba(0x10, 0xB9, 0x81, 0.16);
const RED_DIM: D2D1_COLOR_F = rgba(0xEF, 0x44, 0x44, 0.16);
const DISCORD_DIM: D2D1_COLOR_F = rgba(0x58, 0x65, 0xF2, 0.18);
const TRACK_BG: D2D1_COLOR_F = rgb(0x0B, 0x0E, 0x14);
const SWITCH_OFF: D2D1_COLOR_F = rgb(0x33, 0x3C, 0x4D);

const fn rgb(r: u8, g: u8, b: u8) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: r as f32 / 255.0,
        g: g as f32 / 255.0,
        b: b as f32 / 255.0,
        a: 1.0,
    }
}

const fn rgba(r: u8, g: u8, b: u8, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: r as f32 / 255.0,
        g: g as f32 / 255.0,
        b: b as f32 / 255.0,
        a,
    }
}

pub struct Renderer {
    d2d: ID2D1Factory,
    rt: Option<ID2D1HwndRenderTarget>,
    fmt_title: IDWriteTextFormat,
    fmt_section: IDWriteTextFormat,
    fmt_body: IDWriteTextFormat,
    fmt_body_bold: IDWriteTextFormat,
    fmt_small: IDWriteTextFormat,
    fmt_timer: IDWriteTextFormat,
    /// One brush reused for every shape (recoloured per call) instead of creating ~30 brushes
    /// per frame. Tied to `rt`; dropped whenever the render target is recreated.
    brush: std::cell::RefCell<Option<ID2D1SolidColorBrush>>,
    /// Latest trim preview frame, and its D2D bitmap (made lazily; tied to `rt`).
    preview_frame: Option<PreviewFrame>,
    preview_bitmap: Option<ID2D1Bitmap>,
}

impl Renderer {
    pub fn new() -> Result<Self, String> {
        unsafe {
            let d2d: ID2D1Factory =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
                    .map_err(|e| format!("D2D1CreateFactory: {e}"))?;
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)
                .map_err(|e| format!("DWriteCreateFactory: {e}"))?;

            let fmt_title = make_format(&dwrite, "Segoe UI", DWRITE_FONT_WEIGHT_BOLD, 18.0)?;
            let fmt_section = make_format(&dwrite, "Segoe UI", DWRITE_FONT_WEIGHT_SEMI_BOLD, 11.5)?;
            let fmt_body = make_format(&dwrite, "Segoe UI", DWRITE_FONT_WEIGHT_NORMAL, 13.5)?;
            let fmt_body_bold = make_format(&dwrite, "Segoe UI", DWRITE_FONT_WEIGHT_SEMI_BOLD, 13.5)?;
            let fmt_small = make_format(&dwrite, "Segoe UI", DWRITE_FONT_WEIGHT_NORMAL, 11.5)?;
            let fmt_timer = make_format(&dwrite, "Cascadia Mono", DWRITE_FONT_WEIGHT_BOLD, 44.0)?;

            Ok(Self {
                d2d,
                rt: None,
                fmt_title,
                fmt_section,
                fmt_body,
                fmt_body_bold,
                fmt_small,
                fmt_timer,
                brush: std::cell::RefCell::new(None),
                preview_frame: None,
                preview_bitmap: None,
            })
        }
    }

    /// Match the window's DPI so the UI is laid out in 96-DPI units at any scaling
    /// (mouse input is converted with the same DPI in `main.rs`).
    pub fn set_dpi(&mut self, dpi: u32) {
        if let Some(rt) = &self.rt {
            let d = dpi.max(96) as f32;
            unsafe { rt.SetDpi(d, d) };
        }
    }

    pub fn set_preview_frame(&mut self, frame: PreviewFrame) {
        self.preview_frame = Some(frame);
        self.preview_bitmap = None;
    }

    /// Which request the shown preview frame answered.
    pub fn preview_tag(&self) -> Option<u32> {
        self.preview_frame.as_ref().map(|f| f.tag)
    }

    pub fn clear_preview(&mut self) {
        self.preview_frame = None;
        self.preview_bitmap = None;
    }

    /// The preview bitmap for `clip`'s video, made from the stored frame if needed.
    fn preview_bitmap_for(&mut self, rt: &ID2D1HwndRenderTarget, clip: &RecordedClip) -> Option<ID2D1Bitmap> {
        let f = self.preview_frame.as_ref().filter(|f| f.video_path == clip.video_path)?;
        if self.preview_bitmap.is_none() {
            let props = D2D1_BITMAP_PROPERTIES {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_IGNORE,
                },
                dpiX: 96.0,
                dpiY: 96.0,
            };
            self.preview_bitmap = unsafe {
                rt.CreateBitmap(
                    D2D_SIZE_U { width: f.width, height: f.height },
                    Some(f.bgra.as_ptr() as *const _),
                    f.width * 4,
                    &props,
                )
            }
            .ok();
        }
        self.preview_bitmap.clone()
    }

    pub fn resize(&mut self, w: u32, h: u32) {
        if let Some(rt) = &self.rt {
            unsafe {
                let _ = rt.Resize(&D2D_SIZE_U {
                    width: w.max(1),
                    height: h.max(1),
                });
            }
        }
    }

    fn ensure_target(&mut self, hwnd: HWND) -> Result<ID2D1HwndRenderTarget, String> {
        if let Some(rt) = &self.rt {
            return Ok(rt.clone());
        }
        unsafe {
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let props = D2D1_RENDER_TARGET_PROPERTIES::default();
            let hwnd_props = D2D1_HWND_RENDER_TARGET_PROPERTIES {
                hwnd,
                pixelSize: D2D_SIZE_U {
                    width: (rc.right - rc.left).max(1) as u32,
                    height: (rc.bottom - rc.top).max(1) as u32,
                },
                presentOptions: D2D1_PRESENT_OPTIONS_NONE,
            };
            let rt = self
                .d2d
                .CreateHwndRenderTarget(&props, &hwnd_props)
                .map_err(|e| format!("CreateHwndRenderTarget: {e}"))?;
            let dpi = GetDpiForWindow(hwnd).max(96) as f32;
            rt.SetDpi(dpi, dpi);
            self.rt = Some(rt.clone());
            *self.brush.borrow_mut() = None;
            self.preview_bitmap = None;
            Ok(rt)
        }
    }

    pub fn render(&mut self, hwnd: HWND, snap: &UiSnapshot<'_>) -> LayoutResult {
        let mut layout = LayoutResult {
            hits: Vec::with_capacity(24),
            trim_track: None,
            trim_left_handle: None,
            trim_right_handle: None,
        };

        let Ok(rt) = self.ensure_target(hwnd) else {
            return layout;
        };

        unsafe {
            let size = rt.GetSize();
            let w = size.width;
            let h = size.height;

            rt.BeginDraw();
            rt.Clear(Some(&BG));

            let pad = 20.0;
            let inner_w = w - pad * 2.0;

            // --- Header ---
            self.draw_text(
                &rt,
                "Screen Recorder",
                &self.fmt_title,
                rect(pad, 16.0, pad + 210.0, 44.0),
                TEXT,
                DWRITE_TEXT_ALIGNMENT_LEADING,
            );

            let hotkey = crate::hotkeys::label(snap.settings.record_hotkey);
            let with_hotkey = |text: &str| {
                if snap.settings.record_hotkey.is_none() {
                    text.to_string()
                } else {
                    format!("{text}   ({hotkey})")
                }
            };

            // Encoder badge
            let badge_text = if !snap.ffmpeg_found {
                "FFmpeg Missing"
            } else {
                snap.encoder_badge.unwrap_or("Probing GPU...")
            };
            let badge_bg = if !snap.ffmpeg_found { RED_DIM } else { GREEN_DIM };
            let badge_fg = if !snap.ffmpeg_found { RED } else { GREEN };
            let badge_r = rect(w - pad - 224.0, 19.0, w - pad - 136.0, 41.0);
            self.fill_round_rect(&rt, badge_r, 6.0, badge_bg);
            self.draw_text(&rt, badge_text, &self.fmt_small, badge_r, badge_fg, DWRITE_TEXT_ALIGNMENT_CENTER);

            // Settings button (only where changing settings makes sense)
            if matches!(snap.view, AppView::Ready) {
                let set_r = rect(w - pad - 128.0, 19.0, w - pad - 64.0, 41.0);
                self.draw_button(
                    &rt,
                    set_r,
                    "Settings",
                    BTN_BG,
                    BTN_HOVER,
                    TEXT,
                    snap.hover_action == Some(ActionId::OpenSettings),
                    false,
                );
                layout.hits.push(HitBox {
                    rect: set_r,
                    action: ActionId::OpenSettings,
                });
            }

            // Folder button
            let folder_r = rect(w - pad - 56.0, 19.0, w - pad, 41.0);
            self.draw_button(
                &rt,
                folder_r,
                "Clips",
                BTN_BG,
                BTN_HOVER,
                TEXT,
                snap.hover_action == Some(ActionId::OpenFolder),
                false,
            );
            layout.hits.push(HitBox {
                rect: folder_r,
                action: ActionId::OpenFolder,
            });

            let mut y = 58.0;

            // Optional status/error banner. In Settings it goes in the empty space above Done
            // instead, so the rows don't jump down under the mouse after a hotkey change.
            let in_settings = matches!(snap.view, AppView::Settings { .. });
            if let Some((msg, is_err)) = snap.status_banner {
                let top = if in_settings { h - 72.0 - 48.0 } else { y };
                self.draw_banner(&rt, rect(pad, top, w - pad, top + 40.0), msg, is_err);
                if !in_settings {
                    y += 48.0;
                }
            }

            match &snap.view {
                AppView::Ready => {
                    // --- Capture Card ---
                    let card1 = rect(pad, y, w - pad, y + 162.0);
                    self.draw_card(&rt, card1);
                    self.draw_text(
                        &rt,
                        "CAPTURE",
                        &self.fmt_section,
                        rect(pad + 14.0, y + 10.0, w - pad, y + 28.0),
                        MUTED,
                        DWRITE_TEXT_ALIGNMENT_LEADING,
                    );

                    // Mode: whole screen | window | region
                    let mode = snap.settings.capture_mode;
                    let seg_w = (inner_w - 28.0 - 8.0) / 3.0;
                    for (i, (label, m, action)) in [
                        ("Whole screen", CaptureMode::Monitor, ActionId::SetModeMonitor),
                        ("Window", CaptureMode::Window, ActionId::SetModeWindow),
                        ("Region", CaptureMode::Region, ActionId::SetModeRegion),
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        let left = pad + 14.0 + i as f32 * (seg_w + 4.0);
                        let seg_r = rect(left, y + 34.0, left + seg_w, y + 64.0);
                        let on = mode == m;
                        self.draw_button(
                            &rt,
                            seg_r,
                            label,
                            if on { DISCORD } else { BTN_BG },
                            if on { DISCORD_HOVER } else { BTN_HOVER },
                            TEXT,
                            snap.hover_action == Some(action),
                            on,
                        );
                        layout.hits.push(HitBox { rect: seg_r, action });
                    }

                    // What will be recorded in that mode (click to change it).
                    let (target_label, target_action) = match mode {
                        CaptureMode::Monitor => {
                            let mon_label = snap
                                .monitors
                                .get(snap.settings.monitor_index)
                                .or_else(|| snap.monitors.first())
                                .map(|m| m.label())
                                .unwrap_or_else(|| "Display 1".into());
                            (format!("Monitor:  {mon_label}"), ActionId::CycleMonitor)
                        }
                        CaptureMode::Window => (
                            match snap.window_target {
                                Some(t) => {
                                    let t: String = t.chars().take(34).collect();
                                    format!("Window area:  {t}  \u{25BE}")
                                }
                                None => "Pick a window...".to_string(),
                            },
                            ActionId::PickWindow,
                        ),
                        CaptureMode::Region => (
                            match snap.settings.last_region {
                                Some(r) if snap.monitors.len() > 1 => format!(
                                    "Region:  {} \u{00D7} {} on Display {}  \u{25BE}",
                                    r.width,
                                    r.height,
                                    r.monitor_index + 1
                                ),
                                Some(r) => format!("Region:  {} \u{00D7} {}  \u{25BE}", r.width, r.height),
                                None => "Select an area...".to_string(),
                            },
                            ActionId::PickRegion,
                        ),
                    };
                    let mon_r = rect(pad + 14.0, y + 72.0, w - pad - 14.0, y + 108.0);
                    self.draw_button(
                        &rt,
                        mon_r,
                        &target_label,
                        BTN_BG,
                        BTN_HOVER,
                        TEXT,
                        snap.hover_action == Some(target_action),
                        false,
                    );
                    layout.hits.push(HitBox {
                        rect: mon_r,
                        action: target_action,
                    });

                    let third_w = (inner_w - 28.0 - 16.0) / 3.0;
                    let res_r = rect(pad + 14.0, y + 116.0, pad + 14.0 + third_w, y + 150.0);
                    self.draw_button(
                        &rt,
                        res_r,
                        &format!("Res: {}", snap.settings.resolution.label()),
                        BTN_BG,
                        BTN_HOVER,
                        TEXT,
                        snap.hover_action == Some(ActionId::CycleResolution),
                        false,
                    );
                    layout.hits.push(HitBox {
                        rect: res_r,
                        action: ActionId::CycleResolution,
                    });

                    let fps_r = rect(res_r.right + 8.0, y + 116.0, res_r.right + 8.0 + third_w, y + 150.0);
                    self.draw_button(
                        &rt,
                        fps_r,
                        &format!("{} FPS", snap.settings.fps),
                        BTN_BG,
                        BTN_HOVER,
                        TEXT,
                        snap.hover_action == Some(ActionId::ToggleFps),
                        false,
                    );
                    layout.hits.push(HitBox {
                        rect: fps_r,
                        action: ActionId::ToggleFps,
                    });

                    let q_label = match snap.settings.quality {
                        QualityPreset::High => "Quality: High",
                        QualityPreset::Balanced => "Quality: Bal.",
                    };
                    let qual_r = rect(fps_r.right + 8.0, y + 116.0, w - pad - 14.0, y + 150.0);
                    self.draw_button(
                        &rt,
                        qual_r,
                        q_label,
                        BTN_BG,
                        BTN_HOVER,
                        TEXT,
                        snap.hover_action == Some(ActionId::ToggleQuality),
                        false,
                    );
                    layout.hits.push(HitBox {
                        rect: qual_r,
                        action: ActionId::ToggleQuality,
                    });

                    y += 174.0;

                    // --- Audio Card ---
                    let card2 = rect(pad, y, w - pad, y + 96.0);
                    self.draw_card(&rt, card2);
                    self.draw_text(
                        &rt,
                        "AUDIO (NATIVE WASAPI)",
                        &self.fmt_section,
                        rect(pad + 14.0, y + 10.0, w - pad, y + 28.0),
                        MUTED,
                        DWRITE_TEXT_ALIGNMENT_LEADING,
                    );

                    let sys_r = rect(pad + 14.0, y + 32.0, w - pad - 14.0, y + 58.0);
                    self.draw_toggle_row(
                        &rt,
                        sys_r,
                        "System Audio (Desktop / Game)",
                        snap.settings.capture_system_audio,
                        snap.hover_action == Some(ActionId::ToggleSysAudio),
                    );
                    layout.hits.push(HitBox {
                        rect: sys_r,
                        action: ActionId::ToggleSysAudio,
                    });

                    let mic_r = rect(pad + 14.0, y + 62.0, w - pad - 14.0, y + 88.0);
                    self.draw_toggle_row(
                        &rt,
                        mic_r,
                        "Microphone",
                        snap.settings.capture_mic,
                        snap.hover_action == Some(ActionId::ToggleMic),
                    );
                    layout.hits.push(HitBox {
                        rect: mic_r,
                        action: ActionId::ToggleMic,
                    });

                    y += 108.0;

                    // --- Smart Features Card ---
                    let card3 = rect(pad, y, w - pad, y + 158.0);
                    self.draw_card(&rt, card3);
                    self.draw_text(
                        &rt,
                        "SMART WORKFLOW",
                        &self.fmt_section,
                        rect(pad + 14.0, y + 10.0, w - pad, y + 28.0),
                        MUTED,
                        DWRITE_TEXT_ALIGNMENT_LEADING,
                    );

                    let ac_r = rect(pad + 14.0, y + 32.0, w - pad - 14.0, y + 58.0);
                    self.draw_toggle_row(
                        &rt,
                        ac_r,
                        "Auto-Cut Alt+Tab Start & End",
                        snap.settings.auto_cut_alt_tab,
                        snap.hover_action == Some(ActionId::ToggleAutoCut),
                    );
                    layout.hits.push(HitBox {
                        rect: ac_r,
                        action: ActionId::ToggleAutoCut,
                    });

                    let hide_r = rect(pad + 14.0, y + 62.0, w - pad - 14.0, y + 88.0);
                    self.draw_toggle_row(
                        &rt,
                        hide_r,
                        "Hide Recorder Window From Capture",
                        snap.settings.hide_from_capture,
                        snap.hover_action == Some(ActionId::ToggleHideFromCapture),
                    );
                    layout.hits.push(HitBox {
                        rect: hide_r,
                        action: ActionId::ToggleHideFromCapture,
                    });

                    let copy_r = rect(pad + 14.0, y + 92.0, w - pad - 14.0, y + 118.0);
                    self.draw_toggle_row(
                        &rt,
                        copy_r,
                        "Auto-Copy Exported File (Ctrl+V)",
                        snap.settings.auto_copy_discord,
                        snap.hover_action == Some(ActionId::ToggleAutoCopy),
                    );
                    layout.hits.push(HitBox {
                        rect: copy_r,
                        action: ActionId::ToggleAutoCopy,
                    });

                    let replay_r = rect(pad + 14.0, y + 122.0, w - pad - 14.0, y + 148.0);
                    let replay_key = snap.settings.replay_hotkey;
                    let replay_label = if replay_key.is_none() {
                        format!("Instant Replay (keeps last {} s)", snap.settings.replay_seconds)
                    } else {
                        format!(
                            "Instant Replay ({} saves last {} s)",
                            crate::hotkeys::label(replay_key),
                            snap.settings.replay_seconds
                        )
                    };
                    self.draw_toggle_row(
                        &rt,
                        replay_r,
                        &replay_label,
                        snap.replay_on,
                        snap.hover_action == Some(ActionId::ToggleReplay),
                    );
                    layout.hits.push(HitBox {
                        rect: replay_r,
                        action: ActionId::ToggleReplay,
                    });

                    // --- Big Record CTA (or one-click FFmpeg install) at bottom ---
                    let rec_r = rect(pad, h - 72.0, w - pad, h - 22.0);
                    if !snap.ffmpeg_found {
                        let label = if snap.installing_ffmpeg {
                            "Installing FFmpeg..."
                        } else {
                            "Install FFmpeg (One-Click)"
                        };
                        let bg = if snap.installing_ffmpeg { BTN_BG } else { DISCORD };
                        let hv = if snap.installing_ffmpeg { BTN_BG } else { DISCORD_HOVER };
                        self.draw_button(
                            &rt,
                            rec_r,
                            label,
                            bg,
                            hv,
                            TEXT,
                            !snap.installing_ffmpeg && snap.hover_action == Some(ActionId::InstallFfmpeg),
                            true,
                        );
                        if !snap.installing_ffmpeg {
                            layout.hits.push(HitBox {
                                rect: rec_r,
                                action: ActionId::InstallFfmpeg,
                            });
                        }
                    } else {
                        self.draw_button(
                            &rt,
                            rec_r,
                            &with_hotkey("●   Start Recording"),
                            RED,
                            RED_HOVER,
                            TEXT,
                            snap.hover_action == Some(ActionId::StartRecording),
                            true,
                        );
                        layout.hits.push(HitBox {
                            rect: rec_r,
                            action: ActionId::StartRecording,
                        });
                    }
                }

                AppView::Settings {
                    rebinding,
                    sys_device,
                    mic_device,
                } => {
                    // --- Hotkey Card ---
                    let card1 = rect(pad, y, w - pad, y + 150.0);
                    self.draw_card(&rt, card1);
                    self.draw_text(
                        &rt,
                        "HOTKEYS",
                        &self.fmt_section,
                        rect(pad + 14.0, y + 10.0, w - pad, y + 28.0),
                        MUTED,
                        DWRITE_TEXT_ALIGNMENT_LEADING,
                    );
                    let replay_hotkey = crate::hotkeys::label(snap.settings.replay_hotkey);
                    let right = w - pad - 14.0;
                    let secs_w = 72.0;
                    let rows = [
                        (
                            "Start / stop recording",
                            hotkey.as_str(),
                            HotkeyTarget::Record,
                            ActionId::RebindRecordHotkey,
                            rect(right - 170.0, y + 34.0, right, y + 70.0),
                        ),
                        (
                            "Save replay",
                            replay_hotkey.as_str(),
                            HotkeyTarget::Replay,
                            ActionId::RebindReplayHotkey,
                            rect(right - 170.0, y + 76.0, right - secs_w - 8.0, y + 112.0),
                        ),
                    ];
                    for (label, key, target, action, hk_r) in rows {
                        self.draw_text(
                            &rt,
                            label,
                            &self.fmt_body,
                            rect(pad + 18.0, hk_r.top, hk_r.left - 8.0, hk_r.bottom),
                            TEXT,
                            DWRITE_TEXT_ALIGNMENT_LEADING,
                        );
                        if *rebinding == Some(target) {
                            self.draw_button(&rt, hk_r, "Press a key...", DISCORD, DISCORD, TEXT, false, true);
                        } else {
                            self.draw_button(
                                &rt,
                                hk_r,
                                if key.is_empty() { "None" } else { key },
                                BTN_BG,
                                BTN_HOVER,
                                TEXT,
                                snap.hover_action == Some(action),
                                true,
                            );
                        }
                        layout.hits.push(HitBox { rect: hk_r, action });
                    }
                    let secs_r = rect(right - secs_w, y + 76.0, right, y + 112.0);
                    self.draw_button(
                        &rt,
                        secs_r,
                        &format!("{} s", snap.settings.replay_seconds),
                        BTN_BG,
                        BTN_HOVER,
                        TEXT,
                        snap.hover_action == Some(ActionId::CycleReplaySeconds),
                        true,
                    );
                    layout.hits.push(HitBox {
                        rect: secs_r,
                        action: ActionId::CycleReplaySeconds,
                    });
                    let hint = if rebinding.is_some() {
                        "Press a key combo  ·  Esc cancel  ·  Backspace removes the hotkey"
                    } else {
                        "Click a key to change it. They work even when this window is hidden."
                    };
                    self.draw_text(
                        &rt,
                        hint,
                        &self.fmt_small,
                        rect(pad + 18.0, y + 118.0, w - pad - 14.0, y + 140.0),
                        if rebinding.is_some() { TEXT } else { MUTED },
                        DWRITE_TEXT_ALIGNMENT_LEADING,
                    );

                    y += 162.0;

                    // --- Audio Devices Card ---
                    let card2 = rect(pad, y, w - pad, y + 126.0);
                    self.draw_card(&rt, card2);
                    self.draw_text(
                        &rt,
                        "RECORD SOUND FROM",
                        &self.fmt_section,
                        rect(pad + 14.0, y + 10.0, w - pad, y + 28.0),
                        MUTED,
                        DWRITE_TEXT_ALIGNMENT_LEADING,
                    );
                    for (i, (label, device, action)) in [
                        ("System audio", *sys_device, ActionId::PickSysDevice),
                        ("Microphone", *mic_device, ActionId::PickMicDevice),
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        let top = y + 34.0 + i as f32 * 44.0;
                        self.draw_text(
                            &rt,
                            label,
                            &self.fmt_body,
                            rect(pad + 18.0, top, pad + 14.0 + 110.0, top + 36.0),
                            TEXT,
                            DWRITE_TEXT_ALIGNMENT_LEADING,
                        );
                        let short: String = if device.chars().count() > 30 {
                            device.chars().take(29).chain(std::iter::once('…')).collect()
                        } else {
                            device.to_string()
                        };
                        let b = rect(pad + 14.0 + 112.0, top, w - pad - 14.0, top + 36.0);
                        self.draw_button(
                            &rt,
                            b,
                            &format!("{short}  ▾"),
                            BTN_BG,
                            BTN_HOVER,
                            TEXT,
                            snap.hover_action == Some(action),
                            false,
                        );
                        layout.hits.push(HitBox { rect: b, action });
                    }

                    y += 138.0;

                    // --- Window & Tray Card ---
                    let card3 = rect(pad, y, w - pad, y + 96.0);
                    self.draw_card(&rt, card3);
                    self.draw_text(
                        &rt,
                        "WINDOW & TRAY",
                        &self.fmt_section,
                        rect(pad + 14.0, y + 10.0, w - pad, y + 28.0),
                        MUTED,
                        DWRITE_TEXT_ALIGNMENT_LEADING,
                    );
                    let t1 = rect(pad + 14.0, y + 32.0, w - pad - 14.0, y + 58.0);
                    self.draw_toggle_row(
                        &rt,
                        t1,
                        "Hide to tray when closing",
                        snap.settings.minimize_to_tray,
                        snap.hover_action == Some(ActionId::ToggleCloseToTray),
                    );
                    layout.hits.push(HitBox {
                        rect: t1,
                        action: ActionId::ToggleCloseToTray,
                    });
                    let t2 = rect(pad + 14.0, y + 62.0, w - pad - 14.0, y + 88.0);
                    self.draw_toggle_row(
                        &rt,
                        t2,
                        "Start hidden in tray",
                        snap.settings.start_minimized,
                        snap.hover_action == Some(ActionId::ToggleStartHidden),
                    );
                    layout.hits.push(HitBox {
                        rect: t2,
                        action: ActionId::ToggleStartHidden,
                    });

                    // --- Done ---
                    let done_r = rect(pad, h - 72.0, w - pad, h - 22.0);
                    self.draw_button(
                        &rt,
                        done_r,
                        "Done   (Esc)",
                        BTN_BG,
                        BTN_HOVER,
                        TEXT,
                        snap.hover_action == Some(ActionId::CloseSettings),
                        true,
                    );
                    layout.hits.push(HitBox {
                        rect: done_r,
                        action: ActionId::CloseSettings,
                    });
                }

                AppView::Recording {
                    elapsed,
                    audio_level,
                    in_target,
                    target_title,
                } => {
                    let card = rect(pad, y + 8.0, w - pad, y + 290.0);
                    self.draw_card(&rt, card);

                    // Pulsing REC pill
                    let pulse = ((elapsed * 3.0).sin() * 0.5 + 0.5) as f32;
                    let pill_r = rect(w / 2.0 - 66.0, y + 32.0, w / 2.0 + 66.0, y + 58.0);
                    self.fill_round_rect(&rt, pill_r, 13.0, RED_DIM);
                    let dot_color = rgba(0xEF, 0x44, 0x44, 0.45 + 0.55 * pulse);
                    self.fill_round_rect(
                        &rt,
                        rect(pill_r.left + 16.0, pill_r.top + 8.0, pill_r.left + 26.0, pill_r.top + 18.0),
                        5.0,
                        dot_color,
                    );
                    self.draw_text(
                        &rt,
                        "RECORDING",
                        &self.fmt_section,
                        rect(pill_r.left + 28.0, pill_r.top, pill_r.right - 8.0, pill_r.bottom),
                        RED,
                        DWRITE_TEXT_ALIGNMENT_CENTER,
                    );

                    // Giant live timer
                    let timer_str = format_time(*elapsed);
                    self.draw_text(
                        &rt,
                        &timer_str,
                        &self.fmt_timer,
                        rect(pad, y + 72.0, w - pad, y + 138.0),
                        TEXT,
                        DWRITE_TEXT_ALIGNMENT_CENTER,
                    );

                    // Auto-Cut live status
                    let auto_msg = if !snap.settings.auto_cut_alt_tab {
                        "Auto-Cut Alt+Tab is OFF".to_string()
                    } else if *in_target {
                        let t = target_title.unwrap_or("target window");
                        let short: String = t.chars().take(34).collect();
                        format!("Auto-Cut armed · Capturing {short}")
                    } else {
                        "Alt+Tab to your app — dead start will be auto-cut".to_string()
                    };
                    let status_r = rect(pad + 20.0, y + 152.0, w - pad - 20.0, y + 184.0);
                    self.fill_round_rect(&rt, status_r, 8.0, if *in_target { GREEN_DIM } else { DISCORD_DIM });
                    self.draw_text(
                        &rt,
                        &auto_msg,
                        &self.fmt_small,
                        status_r,
                        if *in_target { GREEN } else { TEXT },
                        DWRITE_TEXT_ALIGNMENT_CENTER,
                    );

                    // Live Audio Meter
                    self.draw_text(
                        &rt,
                        "AUDIO LEVEL",
                        &self.fmt_section,
                        rect(pad + 24.0, y + 206.0, w - pad - 24.0, y + 224.0),
                        MUTED,
                        DWRITE_TEXT_ALIGNMENT_LEADING,
                    );
                    let meter_bg = rect(pad + 24.0, y + 230.0, w - pad - 24.0, y + 244.0);
                    self.fill_round_rect(&rt, meter_bg, 6.0, TRACK_BG);
                    let lvl = audio_level.clamp(0.0, 1.0);
                    if lvl > 0.01 {
                        let fill_w = (meter_bg.right - meter_bg.left) * lvl;
                        let fill_col = if lvl > 0.85 { RED } else { GREEN };
                        self.fill_round_rect(
                            &rt,
                            rect(meter_bg.left, meter_bg.top, meter_bg.left + fill_w.max(6.0), meter_bg.bottom),
                            6.0,
                            fill_col,
                        );
                    }

                    // Stop button
                    let stop_r = rect(pad, h - 72.0, w - pad, h - 22.0);
                    self.draw_button(
                        &rt,
                        stop_r,
                        &with_hotkey("■   Stop Recording"),
                        RED,
                        RED_HOVER,
                        TEXT,
                        snap.hover_action == Some(ActionId::StopRecording),
                        true,
                    );
                    layout.hits.push(HitBox {
                        rect: stop_r,
                        action: ActionId::StopRecording,
                    });
                }

                AppView::Stopping => {
                    let card = rect(pad, y + 8.0, w - pad, y + 150.0);
                    self.draw_card(&rt, card);
                    self.draw_text(
                        &rt,
                        "Finalizing clip...",
                        &self.fmt_title,
                        rect(pad + 16.0, y + 48.0, w - pad - 16.0, y + 82.0),
                        TEXT,
                        DWRITE_TEXT_ALIGNMENT_CENTER,
                    );
                    self.draw_text(
                        &rt,
                        "Flushing video, syncing audio, and computing Auto-Cut trim points",
                        &self.fmt_small,
                        rect(pad + 20.0, y + 86.0, w - pad - 20.0, y + 114.0),
                        MUTED,
                        DWRITE_TEXT_ALIGNMENT_CENTER,
                    );
                }

                AppView::Review {
                    clip,
                    exporting,
                    last_export,
                } => {
                    // --- Clip & Trim Card ---
                    let card = rect(pad, y, w - pad, y + 168.0);
                    self.draw_card(&rt, card);

                    let clip_title = clip
                        .focus
                        .target_title
                        .as_deref()
                        .map(|t| {
                            let s: String = t.chars().take(28).collect();
                            s
                        })
                        .unwrap_or_else(|| "Recorded Clip".into());

                    self.draw_text(
                        &rt,
                        &clip_title,
                        &self.fmt_body_bold,
                        rect(pad + 14.0, y + 12.0, w - pad - 110.0, y + 34.0),
                        TEXT,
                        DWRITE_TEXT_ALIGNMENT_LEADING,
                    );

                    let meta = format!("{}x{} · {}fps", clip.width, clip.height, clip.fps);
                    self.draw_text(
                        &rt,
                        &meta,
                        &self.fmt_small,
                        rect(w - pad - 140.0, y + 12.0, w - pad - 14.0, y + 34.0),
                        MUTED,
                        DWRITE_TEXT_ALIGNMENT_TRAILING,
                    );

                    // Auto-cut summary pill + Reset button
                    let cut_secs = (clip.duration - clip.trimmed_duration()).max(0.0);
                    let badge_msg = if clip.auto_trimmed {
                        format!(
                            "Auto-Cut removed {:.1}s of Alt+Tab  ->  {} clean clip",
                            cut_secs,
                            format_time(clip.trimmed_duration())
                        )
                    } else {
                        format!("Clip length:  {}  (drag handles to trim)", format_time(clip.trimmed_duration()))
                    };
                    let pill = rect(pad + 14.0, y + 40.0, w - pad - 76.0, y + 66.0);
                    self.fill_round_rect(&rt, pill, 6.0, if clip.auto_trimmed { GREEN_DIM } else { BTN_BG });
                    self.draw_text(
                        &rt,
                        &badge_msg,
                        &self.fmt_small,
                        rect(pill.left + 8.0, pill.top, pill.right - 8.0, pill.bottom),
                        if clip.auto_trimmed { GREEN } else { MUTED },
                        DWRITE_TEXT_ALIGNMENT_LEADING,
                    );

                    let reset_r = rect(w - pad - 68.0, y + 40.0, w - pad - 14.0, y + 66.0);
                    self.draw_button(
                        &rt,
                        reset_r,
                        "Reset",
                        BTN_BG,
                        BTN_HOVER,
                        MUTED,
                        snap.hover_action == Some(ActionId::ResetTrim),
                        false,
                    );
                    layout.hits.push(HitBox {
                        rect: reset_r,
                        action: ActionId::ResetTrim,
                    });

                    // Interactive Trim Scrubber
                    let track = rect(pad + 20.0, y + 92.0, w - pad - 20.0, y + 120.0);
                    self.fill_round_rect(&rt, track, 6.0, TRACK_BG);
                    let dur = clip.duration.max(0.1);
                    let f_start = (clip.trim_start / dur).clamp(0.0, 1.0) as f32;
                    let f_end = (clip.trim_end / dur).clamp(0.0, 1.0) as f32;
                    let tw = track.right - track.left;
                    let x1 = track.left + tw * f_start;
                    let x2 = track.left + tw * f_end;

                    // Kept region highlight
                    self.fill_round_rect(
                        &rt,
                        rect(x1, track.top, x2.max(x1 + 4.0), track.bottom),
                        4.0,
                        DISCORD_DIM,
                    );
                    self.stroke_round_rect(
                        &rt,
                        rect(x1, track.top, x2.max(x1 + 4.0), track.bottom),
                        4.0,
                        DISCORD,
                        1.5,
                    );

                    // Draggable Left & Right Handles
                    let lh = rect(x1 - 6.0, track.top - 4.0, x1 + 6.0, track.bottom + 4.0);
                    let rh = rect(x2 - 6.0, track.top - 4.0, x2 + 6.0, track.bottom + 4.0);
                    self.fill_round_rect(&rt, lh, 4.0, TEXT);
                    self.fill_round_rect(&rt, rh, 4.0, TEXT);

                    layout.trim_track = Some(track);
                    layout.trim_left_handle = Some(lh);
                    layout.trim_right_handle = Some(rh);

                    // Trim timestamps
                    self.draw_text(
                        &rt,
                        &format!("In: {}", format_time(clip.trim_start)),
                        &self.fmt_small,
                        rect(track.left, y + 132.0, track.left + 120.0, y + 154.0),
                        MUTED,
                        DWRITE_TEXT_ALIGNMENT_LEADING,
                    );
                    self.draw_text(
                        &rt,
                        &format!("Keep: {}", format_time(clip.trimmed_duration())),
                        &self.fmt_small,
                        rect(track.left, y + 132.0, track.right, y + 154.0),
                        TEXT,
                        DWRITE_TEXT_ALIGNMENT_CENTER,
                    );
                    self.draw_text(
                        &rt,
                        &format!("Out: {}", format_time(clip.trim_end)),
                        &self.fmt_small,
                        rect(track.right - 120.0, y + 132.0, track.right, y + 154.0),
                        MUTED,
                        DWRITE_TEXT_ALIGNMENT_TRAILING,
                    );

                    y += 180.0;

                    // --- Export Card ---
                    if let Some(ex) = exporting {
                        let prog = ex.progress;
                        let ec = rect(pad, y, w - pad, y + 150.0);
                        self.draw_card(&rt, ec);
                        let pct = (prog * 100.0).round() as u32;
                        let title = if ex.cancelling {
                            "Cancelling export...".to_string()
                        } else if ex.attempt > 1 {
                            format!("Too big, making it smaller (try {} of 3)...  {}%", ex.attempt, pct)
                        } else {
                            format!("Exporting {}...  {}%", ex.preset.label(), pct)
                        };
                        self.draw_text(
                            &rt,
                            &title,
                            &self.fmt_body_bold,
                            rect(pad + 16.0, y + 18.0, w - pad - 16.0, y + 44.0),
                            TEXT,
                            DWRITE_TEXT_ALIGNMENT_CENTER,
                        );
                        let bar = rect(pad + 24.0, y + 56.0, w - pad - 24.0, y + 72.0);
                        self.fill_round_rect(&rt, bar, 8.0, TRACK_BG);
                        let fw = (bar.right - bar.left) * prog.clamp(0.02, 1.0);
                        self.fill_round_rect(
                            &rt,
                            rect(bar.left, bar.top, bar.left + fw, bar.bottom),
                            8.0,
                            DISCORD,
                        );
                        if !ex.cancelling {
                            let c_r = rect(w / 2.0 - 90.0, y + 92.0, w / 2.0 + 90.0, y + 130.0);
                            self.draw_button(
                                &rt,
                                c_r,
                                "Cancel Export (Esc)",
                                BTN_BG,
                                BTN_HOVER,
                                TEXT,
                                snap.hover_action == Some(ActionId::CancelExport),
                                false,
                            );
                            layout.hits.push(HitBox {
                                rect: c_r,
                                action: ActionId::CancelExport,
                            });
                        }
                    } else {
                        // Primary: Save for Discord (10 MB)
                        let d_r = rect(pad, y, w - pad, y + 48.0);
                        self.draw_button(
                            &rt,
                            d_r,
                            "Save for Discord   (<= 10 MB · Auto-Fit)",
                            DISCORD,
                            DISCORD_HOVER,
                            TEXT,
                            snap.hover_action == Some(ActionId::ExportDiscordFree),
                            true,
                        );
                        layout.hits.push(HitBox {
                            rect: d_r,
                            action: ActionId::ExportDiscordFree,
                        });

                        let half_w = (inner_w - 10.0) / 2.0;
                        let n_r = rect(pad, y + 58.0, pad + half_w, y + 100.0);
                        self.draw_button(
                            &rt,
                            n_r,
                            "Discord Nitro (50 MB)",
                            BTN_BG,
                            BTN_HOVER,
                            TEXT,
                            snap.hover_action == Some(ActionId::ExportDiscordNitro),
                            false,
                        );
                        layout.hits.push(HitBox {
                            rect: n_r,
                            action: ActionId::ExportDiscordNitro,
                        });

                        let f_r = rect(n_r.right + 10.0, y + 58.0, w - pad, y + 100.0);
                        self.draw_button(
                            &rt,
                            f_r,
                            "Full Quality MP4",
                            BTN_BG,
                            BTN_HOVER,
                            TEXT,
                            snap.hover_action == Some(ActionId::ExportFullQuality),
                            false,
                        );
                        layout.hits.push(HitBox {
                            rect: f_r,
                            action: ActionId::ExportFullQuality,
                        });

                        y += 114.0;

                        // Last export result card
                        if let Some(res) = last_export {
                            let rc = rect(pad, y, w - pad, y + 84.0);
                            self.fill_round_rect(&rt, rc, 10.0, GREEN_DIM);
                            self.stroke_round_rect(&rt, rc, 10.0, GREEN, 1.0);
                            self.draw_text(
                                &rt,
                                &format!(
                                    "Saved {}  ({})",
                                    res.preset.label(),
                                    format_bytes(res.file_size)
                                ),
                                &self.fmt_body_bold,
                                rect(pad + 14.0, y + 10.0, w - pad - 14.0, y + 34.0),
                                GREEN,
                                DWRITE_TEXT_ALIGNMENT_LEADING,
                            );

                            let bw = (inner_w - 28.0 - 16.0) / 3.0;
                            let b1 = rect(pad + 14.0, y + 42.0, pad + 14.0 + bw, y + 72.0);
                            let b2 = rect(b1.right + 8.0, y + 42.0, b1.right + 8.0 + bw, y + 72.0);
                            let b3 = rect(b2.right + 8.0, y + 42.0, w - pad - 14.0, y + 72.0);

                            self.draw_button(
                                &rt,
                                b1,
                                "Copy (Ctrl+V)",
                                BTN_BG,
                                BTN_HOVER,
                                TEXT,
                                snap.hover_action == Some(ActionId::CopyLastExport),
                                false,
                            );
                            self.draw_button(
                                &rt,
                                b2,
                                "Play",
                                BTN_BG,
                                BTN_HOVER,
                                TEXT,
                                snap.hover_action == Some(ActionId::PlayLastExport),
                                false,
                            );
                            self.draw_button(
                                &rt,
                                b3,
                                "Show File",
                                BTN_BG,
                                BTN_HOVER,
                                TEXT,
                                snap.hover_action == Some(ActionId::RevealLastExport),
                                false,
                            );
                            layout.hits.push(HitBox {
                                rect: b1,
                                action: ActionId::CopyLastExport,
                            });
                            layout.hits.push(HitBox {
                                rect: b2,
                                action: ActionId::PlayLastExport,
                            });
                            layout.hits.push(HitBox {
                                rect: b3,
                                action: ActionId::RevealLastExport,
                            });
                        }
                    }

                    // Bottom New Recording button
                    let new_r = rect(pad, h - 58.0, w - pad, h - 18.0);
                    self.draw_button(
                        &rt,
                        new_r,
                        "New Recording",
                        BTN_BG,
                        BTN_HOVER,
                        MUTED,
                        snap.hover_action == Some(ActionId::NewRecording),
                        false,
                    );
                    layout.hits.push(HitBox {
                        rect: new_r,
                        action: ActionId::NewRecording,
                    });

                    // Frame preview above the dragged/hovered trim handle (drawn last: on top).
                    if let Some(which) = snap.trim_preview {
                        let (hx, label, t) = match which {
                            DragHandle::TrimStart => (x1, "In", clip.trim_start),
                            _ => (x2, "Out", clip.trim_end),
                        };
                        let (pw, ph) = {
                            let (sw, sh) = (clip.width.max(1) as f32, clip.height.max(1) as f32);
                            let k = (PREVIEW_MAX_W / sw).min(PREVIEW_MAX_H / sh);
                            (sw * k, sh * k)
                        };
                        let left = (hx - pw / 2.0).clamp(pad, w - pad - pw);
                        let bottom = track.top - 14.0;
                        let pr = rect(left, bottom - ph, left + pw, bottom);
                        self.fill_round_rect(&rt, expand_rect(pr, 3.0), 7.0, CARD_BORDER);
                        match self.preview_bitmap_for(&rt, clip) {
                            Some(bmp) => rt.DrawBitmap(&bmp, Some(&pr), 1.0, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, None),
                            None => {
                                self.fill_round_rect(&rt, pr, 4.0, TRACK_BG);
                                self.draw_text(&rt, "Loading...", &self.fmt_small, pr, MUTED, DWRITE_TEXT_ALIGNMENT_CENTER);
                            }
                        }
                        // Tick from the pop-up down to the handle.
                        self.fill_round_rect(&rt, rect(hx - 1.0, bottom + 3.0, hx + 1.0, track.top - 2.0), 1.0, TEXT);
                        let tag = format!("{label}  {}", format_time(t));
                        let tag_r = rect(pr.left + 6.0, pr.bottom - 26.0, pr.left + 104.0, pr.bottom - 6.0);
                        self.fill_round_rect(&rt, tag_r, 5.0, rgba(0x0B, 0x0E, 0x14, 0.82));
                        self.draw_text(&rt, &tag, &self.fmt_small, tag_r, TEXT, DWRITE_TEXT_ALIGNMENT_CENTER);
                    }
                }
            }

            if rt.EndDraw(None, None).is_err() {
                self.rt = None;
                *self.brush.borrow_mut() = None;
                self.preview_bitmap = None;
            }
        }

        layout
    }

    unsafe fn brush(&self, rt: &ID2D1HwndRenderTarget, color: D2D1_COLOR_F) -> Option<ID2D1SolidColorBrush> {
        let mut slot = self.brush.borrow_mut();
        if let Some(b) = slot.as_ref() {
            b.SetColor(&color);
            return Some(b.clone());
        }
        let b = rt.CreateSolidColorBrush(&color, None).ok()?;
        *slot = Some(b.clone());
        Some(b)
    }

    /// Status/error banner: two lines tall and word-wrapped so long FFmpeg errors stay readable.
    unsafe fn draw_banner(&self, rt: &ID2D1HwndRenderTarget, br: D2D_RECT_F, msg: &str, is_err: bool) {
        self.fill_round_rect(rt, br, 8.0, if is_err { RED_DIM } else { GREEN_DIM });
        self.draw_text_with_wrap(
            rt,
            msg,
            &self.fmt_small,
            rect(br.left + 10.0, br.top + 2.0, br.right - 10.0, br.bottom - 2.0),
            if is_err { RED } else { GREEN },
            DWRITE_TEXT_ALIGNMENT_LEADING,
            true,
        );
    }

    unsafe fn fill_round_rect(&self, rt: &ID2D1HwndRenderTarget, r: D2D_RECT_F, radius: f32, color: D2D1_COLOR_F) {
        if let Some(b) = self.brush(rt, color) {
            let rr = D2D1_ROUNDED_RECT {
                rect: r,
                radiusX: radius,
                radiusY: radius,
            };
            rt.FillRoundedRectangle(&rr, &b);
        }
    }

    unsafe fn stroke_round_rect(
        &self,
        rt: &ID2D1HwndRenderTarget,
        r: D2D_RECT_F,
        radius: f32,
        color: D2D1_COLOR_F,
        width: f32,
    ) {
        if let Some(b) = self.brush(rt, color) {
            let rr = D2D1_ROUNDED_RECT {
                rect: r,
                radiusX: radius,
                radiusY: radius,
            };
            rt.DrawRoundedRectangle(&rr, &b, width, None);
        }
    }

    unsafe fn draw_card(&self, rt: &ID2D1HwndRenderTarget, r: D2D_RECT_F) {
        self.fill_round_rect(rt, r, 12.0, CARD);
        self.stroke_round_rect(rt, r, 12.0, CARD_BORDER, 1.0);
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn draw_button(
        &self,
        rt: &ID2D1HwndRenderTarget,
        r: D2D_RECT_F,
        label: &str,
        bg: D2D1_COLOR_F,
        hover_bg: D2D1_COLOR_F,
        fg: D2D1_COLOR_F,
        hovered: bool,
        bold: bool,
    ) {
        self.fill_round_rect(rt, r, 9.0, if hovered { hover_bg } else { bg });
        let fmt = if bold { &self.fmt_body_bold } else { &self.fmt_body };
        self.draw_text(rt, label, fmt, r, fg, DWRITE_TEXT_ALIGNMENT_CENTER);
    }

    unsafe fn draw_toggle_row(
        &self,
        rt: &ID2D1HwndRenderTarget,
        r: D2D_RECT_F,
        label: &str,
        on: bool,
        hovered: bool,
    ) {
        if hovered {
            self.fill_round_rect(rt, r, 6.0, rgba(0xFF, 0xFF, 0xFF, 0.04));
        }
        self.draw_text(
            rt,
            label,
            &self.fmt_body,
            rect(r.left + 4.0, r.top, r.right - 50.0, r.bottom),
            TEXT,
            DWRITE_TEXT_ALIGNMENT_LEADING,
        );
        // Pill switch on the right
        let sw_w = 36.0;
        let sw_h = 20.0;
        let cy = (r.top + r.bottom) * 0.5;
        let sw = rect(r.right - sw_w - 2.0, cy - sw_h * 0.5, r.right - 2.0, cy + sw_h * 0.5);
        self.fill_round_rect(rt, sw, 10.0, if on { GREEN } else { SWITCH_OFF });
        let knob_x = if on { sw.right - 10.0 } else { sw.left + 10.0 };
        let knob = rect(knob_x - 7.0, cy - 7.0, knob_x + 7.0, cy + 7.0);
        self.fill_round_rect(rt, knob, 7.0, TEXT);
    }

    unsafe fn draw_text(
        &self,
        rt: &ID2D1HwndRenderTarget,
        text: &str,
        fmt: &IDWriteTextFormat,
        r: D2D_RECT_F,
        color: D2D1_COLOR_F,
        align: windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_ALIGNMENT,
    ) {
        self.draw_text_with_wrap(rt, text, fmt, r, color, align, false);
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn draw_text_with_wrap(
        &self,
        rt: &ID2D1HwndRenderTarget,
        text: &str,
        fmt: &IDWriteTextFormat,
        r: D2D_RECT_F,
        color: D2D1_COLOR_F,
        align: windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_ALIGNMENT,
        wrap: bool,
    ) {
        let _ = fmt.SetTextAlignment(align);
        let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        let _ = fmt.SetWordWrapping(if wrap {
            DWRITE_WORD_WRAPPING_WRAP
        } else {
            DWRITE_WORD_WRAPPING_NO_WRAP
        });
        if let Some(b) = self.brush(rt, color) {
            let wide: Vec<u16> = text.encode_utf16().collect();
            rt.DrawText(
                &wide,
                fmt,
                &r,
                &b,
                windows::Win32::Graphics::Direct2D::D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }
}

unsafe fn make_format(
    dwrite: &IDWriteFactory,
    family: &str,
    weight: windows::Win32::Graphics::DirectWrite::DWRITE_FONT_WEIGHT,
    size: f32,
) -> Result<IDWriteTextFormat, String> {
    let fam: Vec<u16> = family.encode_utf16().chain(std::iter::once(0)).collect();
    let loc: Vec<u16> = "en-us".encode_utf16().chain(std::iter::once(0)).collect();
    dwrite
        .CreateTextFormat(
            windows::core::PCWSTR(fam.as_ptr()),
            None,
            weight,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            size,
            windows::core::PCWSTR(loc.as_ptr()),
        )
        .map_err(|e| format!("CreateTextFormat({family}): {e}"))
}

fn expand_rect(r: D2D_RECT_F, by: f32) -> D2D_RECT_F {
    rect(r.left - by, r.top - by, r.right + by, r.bottom + by)
}

pub fn rect(left: f32, top: f32, right: f32, bottom: f32) -> D2D_RECT_F {
    D2D_RECT_F {
        left,
        top,
        right,
        bottom,
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Point2F {
    pub x: f32,
    pub y: f32,
}

pub fn point_in_rect(pt: Point2F, r: D2D_RECT_F) -> bool {
    pt.x >= r.left && pt.x <= r.right && pt.y >= r.top && pt.y <= r.bottom
}
