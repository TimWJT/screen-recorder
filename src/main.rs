//! Screen Recorder — Ultra-lightweight native Windows screen recorder.
//! Features:
//! - Zero-bloat native Win32 + Direct2D dark studio UI
//! - Hardware-accelerated DXGI Desktop Duplication (`ddagrab` + NVENC/AMF/QSV/MF)
//! - Native WASAPI System Loopback + Microphone capture
//! - Auto-Cut Alt+Tab start & end trimming + interactive scrubber
//! - One-click "Save for Discord (<= 10 MB)" + automatic Ctrl+V clipboard copy

#![windows_subsystem = "windows"]

mod audio;
mod clipboard;
mod export;
mod focus;
mod monitors;
mod recorder;
mod settings;
mod ui;
mod util;

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, LRESULT, RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
use windows::Win32::Graphics::Gdi::{InvalidateRect, ValidateRect};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, GetDpiForWindow, SetProcessDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, ReleaseCapture, SetCapture, UnregisterHotKey, MOD_NOREPEAT, VK_F9,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW, GetMessageW,
    IsIconic, LoadCursorW, MessageBoxW, PostQuitMessage, RegisterClassExW, SetForegroundWindow,
    SetTimer, SetWindowDisplayAffinity, SetWindowPos, ShowWindow, TranslateMessage, CS_HREDRAW,
    CS_VREDRAW, CW_USEDEFAULT, IDC_ARROW, IDC_HAND, IDC_SIZEWE, IDYES, MB_DEFBUTTON2,
    MB_ICONWARNING, MB_YESNO, MSG, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SW_HIDE, SW_RESTORE, SW_SHOW,
    WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WINDOW_STYLE, WM_CLOSE, WM_DESTROY, WM_DPICHANGED,
    WM_HOTKEY, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT, WM_SETCURSOR, WM_SIZE,
    WM_TIMER, WNDCLASSEXW, WS_CAPTION, WS_MINIMIZEBOX, WS_OVERLAPPED, WS_SYSMENU,
};

use crate::clipboard::copy_file_to_clipboard;
use crate::export::{run_export, ExportPreset, ExportResult};
use crate::monitors::{enumerate_monitors, MonitorInfo};
use crate::recorder::{detect_best_encoder, ActiveRecording, RecordedClip, StopOutcome, VideoEncoder};
use crate::settings::{QualityPreset, Settings};
use crate::ui::{
    point_in_rect, ActionId, AppView, DragHandle, LayoutResult, Point2F, Renderer, UiSnapshot,
};
use crate::util::{find_ffmpeg, hinstance, open_in_shell, reveal_in_explorer};

const WND_CLASS: PCWSTR = w!("TimWJT.ScreenRecorder.Main");
const INSTANCE_MUTEX: PCWSTR = w!("TimWJT.ScreenRecorder.Instance");
const TIMER_UI: usize = 1;
const HK_TOGGLE_RECORD: i32 = 1;
const LOGICAL_W: i32 = 470;
// 600 (was 570): the Review screen with a status banner + "Saved" card overlapped the
// New Recording button by a few pixels at 570.
const LOGICAL_H: i32 = 600;
const WINDOW_STYLE_MAIN: WINDOW_STYLE =
    WINDOW_STYLE(WS_OVERLAPPED.0 | WS_CAPTION.0 | WS_SYSMENU.0 | WS_MINIMIZEBOX.0);

enum WorkerMsg {
    EncoderDetected(VideoEncoder),
    RecordingStopped(Result<StopOutcome, String>),
    ExportFinished {
        id: u64,
        result: Result<ExportResult, String>,
    },
}

struct ExportJob {
    id: u64,
    preset: ExportPreset,
    progress: Arc<AtomicU32>,
    cancel: Arc<AtomicBool>,
}

/// A background stop or export thread. Closing the window waits for these (briefly) so they
/// can kill FFmpeg and delete the clip's temp files before the process exits.
struct Worker {
    handle: thread::JoinHandle<()>,
    cancel: Option<Arc<AtomicBool>>,
}

enum AppMode {
    Ready,
    Recording(ActiveRecording),
    Stopping,
    Review {
        clip: RecordedClip,
        exporting: Option<ExportJob>,
        last_export: Option<ExportResult>,
    },
}

struct AppState {
    hwnd: HWND,
    renderer: Renderer,
    settings: Settings,
    monitors: Vec<MonitorInfo>,
    ffmpeg: Option<PathBuf>,
    encoder: Option<VideoEncoder>,
    mode: AppMode,
    next_export_id: u64,
    workers: Vec<Worker>,
    layout: LayoutResult,
    hover_action: Option<ActionId>,
    dragging: DragHandle,
    status_banner: Option<(String, bool)>,
    rx: Receiver<WorkerMsg>,
    tx: Sender<WorkerMsg>,
}

thread_local! {
    static APP: RefCell<Option<AppState>> = const { RefCell::new(None) };
}

/// Run `f` with the app state. Uses `try_borrow_mut` so a message that re-enters the window
/// procedure while the state is borrowed (Win32 calls like ShellExecute or MessageBox can pump
/// messages) is skipped instead of panicking — with `panic = "abort"` a panic kills the app.
fn with_app<R>(f: impl FnOnce(&mut AppState) -> R) -> Option<R> {
    APP.with(|cell| match cell.try_borrow_mut() {
        Ok(mut guard) => guard.as_mut().map(f),
        Err(_) => None,
    })
}

/// Ask a Yes/No question (No is the default). Must be called while the app state is NOT borrowed.
fn confirm(hwnd: HWND, text: &str) -> bool {
    let body = crate::util::wide(text);
    let title = crate::util::wide("Screen Recorder");
    unsafe {
        MessageBoxW(
            Some(hwnd),
            PCWSTR(body.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
        ) == IDYES
    }
}

/// Window size (outer) for the fixed logical client area at `dpi`.
fn window_size_for_dpi(dpi: u32) -> (i32, i32) {
    let scale = |v: i32| (v as i64 * dpi as i64 / 96) as i32;
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: scale(LOGICAL_W),
        bottom: scale(LOGICAL_H),
    };
    unsafe {
        let _ = AdjustWindowRectExForDpi(&mut rc, WINDOW_STYLE_MAIN, false, Default::default(), dpi);
    }
    (rc.right - rc.left, rc.bottom - rc.top)
}

/// What closing the window / starting over would throw away, if anything.
fn discard_warning(app: &AppState, closing: bool) -> Option<&'static str> {
    match &app.mode {
        AppMode::Recording(_) | AppMode::Stopping if closing => {
            Some("A recording is in progress.\n\nClose and throw it away?")
        }
        AppMode::Review {
            exporting: Some(_), ..
        } => Some("An export is still running and will be cancelled.\n\nThrow away this clip anyway?"),
        AppMode::Review {
            last_export: None, ..
        } => Some("This clip hasn't been saved yet.\n\nThrow it away?"),
        _ => None,
    }
}

fn main() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        // ShellExecute (Open folder / Play / Show file) expects COM on the calling thread.
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
    }

    // Single-instance guard: if already running, bring the existing window to the front.
    let instance_mutex: Option<HANDLE> = unsafe {
        match CreateMutexW(None, false, INSTANCE_MUTEX) {
            Ok(h) => {
                if GetLastError() == ERROR_ALREADY_EXISTS {
                    if let Ok(existing) = FindWindowW(WND_CLASS, PCWSTR::null()) {
                        if IsIconic(existing).as_bool() {
                            let _ = ShowWindow(existing, SW_RESTORE);
                        }
                        let _ = SetForegroundWindow(existing);
                    }
                    let _ = CloseHandle(h);
                    return;
                }
                Some(h)
            }
            Err(_) => None,
        }
    };

    let renderer = match Renderer::new() {
        Ok(r) => r,
        Err(_) => {
            if let Some(h) = instance_mutex {
                unsafe { let _ = CloseHandle(h); }
            }
            return;
        }
    };

    let settings = Settings::load();
    let initial_encoder = settings
        .cached_encoder
        .as_deref()
        .and_then(VideoEncoder::from_ffmpeg_name);
    let monitors = enumerate_monitors();
    let ffmpeg = find_ffmpeg();
    let (tx, rx) = mpsc::channel();

    if let Some(ff) = ffmpeg.clone() {
        let tx_enc = tx.clone();
        thread::spawn(move || {
            let enc = detect_best_encoder(&ff);
            let _ = tx_enc.send(WorkerMsg::EncoderDetected(enc));
        });
    }

    unsafe {
        let hinst = hinstance();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: WND_CLASS,
            ..Default::default()
        };
        RegisterClassExW(&wc);

        let style = WINDOW_STYLE_MAIN;
        let (init_w, init_h) = window_size_for_dpi(96);

        let hwnd = CreateWindowExW(
            Default::default(),
            WND_CLASS,
            w!("Screen Recorder"),
            style,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            init_w,
            init_h,
            None,
            None,
            Some(hinst),
            None,
        )
        .expect("CreateWindowExW failed");

        // Size the window for the monitor's scaling (e.g. 200% on a 3200x2000 laptop screen).
        // Before this the window stayed 470x570 physical pixels and the UI was cut off.
        let (win_w, win_h) = window_size_for_dpi(GetDpiForWindow(hwnd).max(96));
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            win_w,
            win_h,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        );

        // Enable Windows 11/10 dark titlebar
        let dark: i32 = 1;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const _ as *const _,
            std::mem::size_of::<i32>() as u32,
        );

        // Apply hide-from-capture affinity
        apply_capture_affinity(hwnd, settings.hide_from_capture);

        // Register global F9 hotkey (fails if another app already owns F9)
        let hotkey_ok =
            RegisterHotKey(Some(hwnd), HK_TOGGLE_RECORD, MOD_NOREPEAT, VK_F9.0 as u32).is_ok();

        // 30 Hz UI tick for live timer, audio meter, and worker messages
        SetTimer(Some(hwnd), TIMER_UI, 33, None);

        let init_banner = if ffmpeg.is_none() {
            Some(("FFmpeg not found on PATH — install FFmpeg to record.".into(), true))
        } else if !hotkey_ok {
            Some(("F9 is taken by another app — use the Start button instead.".into(), true))
        } else {
            None
        };

        APP.with(|cell| {
            *cell.borrow_mut() = Some(AppState {
                hwnd,
                renderer,
                settings,
                monitors,
                ffmpeg,
                encoder: initial_encoder,
                mode: AppMode::Ready,
                next_export_id: 1,
                workers: Vec::new(),
                layout: LayoutResult {
                    hits: Vec::new(),
                    trim_track: None,
                    trim_left_handle: None,
                    trim_right_handle: None,
                },
                hover_action: None,
                dragging: DragHandle::None,
                status_banner: init_banner,
                rx,
                tx,
            });
        });

        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = InvalidateRect(Some(hwnd), None, false);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = UnregisterHotKey(Some(hwnd), HK_TOGGLE_RECORD);
        if let Some(h) = instance_mutex {
            let _ = CloseHandle(h);
        }
    }
}

/// Cancel every export, wait (up to ~10 s) for stop/export threads to end, then delete the
/// temp files of any recording that finished stopping meanwhile. Called on window close.
/// If a thread overruns, the Job Object still kills its FFmpeg when the process exits.
fn finish_workers(workers: Vec<Worker>, rx: &Receiver<WorkerMsg>) {
    for w in &workers {
        if let Some(c) = &w.cancel {
            c.store(true, Ordering::SeqCst);
        }
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while workers.iter().any(|w| !w.handle.is_finished()) && std::time::Instant::now() < deadline {
        thread::sleep(std::time::Duration::from_millis(20));
    }
    while let Ok(ev) = rx.try_recv() {
        if let WorkerMsg::RecordingStopped(Ok(out)) = ev {
            out.clip.cleanup_temp_files();
        }
    }
}

fn apply_capture_affinity(hwnd: HWND, hide: bool) {
    unsafe {
        let affinity = if hide { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE };
        let _ = SetWindowDisplayAffinity(hwnd, affinity);
    }
}

fn to_dip(hwnd: HWND, px: i32) -> f32 {
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as f32;
    px as f32 * 96.0 / dpi
}

fn mouse_dip(hwnd: HWND, lparam: LPARAM) -> Point2F {
    let x = (lparam.0 & 0xFFFF) as i16 as i32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
    Point2F {
        x: to_dip(hwnd, x),
        y: to_dip(hwnd, y),
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_SIZE => {
            let w = (lparam.0 & 0xFFFF) as u32;
            let h = ((lparam.0 >> 16) & 0xFFFF) as u32;
            with_app(|app| {
                {
                    app.renderer.resize(w, h);
                }
            });
            LRESULT(0)
        }

        WM_TIMER if wparam.0 == TIMER_UI => {
            let mut need_repaint = false;
            with_app(|app| {
                {
                    app.workers.retain(|w| !w.handle.is_finished());
                    while let Ok(ev) = app.rx.try_recv() {
                        need_repaint = true;
                        match ev {
                            WorkerMsg::EncoderDetected(enc) => {
                                app.encoder = Some(enc);
                                let name = enc.ffmpeg_name().to_string();
                                if app.settings.cached_encoder.as_deref() != Some(name.as_str()) {
                                    app.settings.cached_encoder = Some(name);
                                    app.settings.save();
                                }
                            }
                            WorkerMsg::RecordingStopped(res) => {
                                if matches!(app.mode, AppMode::Stopping) {
                                    match res {
                                        Ok(StopOutcome { clip, warnings }) => {
                                            app.status_banner = if warnings.is_empty() {
                                                None
                                            } else {
                                                Some((warnings.join(" "), true))
                                            };
                                            app.hover_action = None;
                                            app.mode = AppMode::Review {
                                                clip,
                                                exporting: None,
                                                last_export: None,
                                            };
                                        }
                                        Err(e) => {
                                            app.status_banner = Some((e, true));
                                            app.mode = AppMode::Ready;
                                        }
                                    }
                                } else if let Ok(out) = res {
                                    // Stale stop after window already moved on: clean up temp files.
                                    out.clip.cleanup_temp_files();
                                }
                            }
                            WorkerMsg::ExportFinished { id, result } => {
                                if let AppMode::Review {
                                    exporting,
                                    last_export,
                                    ..
                                } = &mut app.mode
                                {
                                    // Ignore stale completions from cancelled/previous exports.
                                    if exporting.as_ref().map(|j| j.id) != Some(id) {
                                        continue;
                                    }
                                    *exporting = None;
                                    match result {
                                        Ok(er) => {
                                            let mut copied = false;
                                            if app.settings.auto_copy_discord {
                                                copied = copy_file_to_clipboard(
                                                    app.hwnd,
                                                    &er.output_path,
                                                )
                                                .is_ok();
                                            }
                                            let msg = if copied {
                                                "Copied to clipboard — press Ctrl+V in Discord!"
                                                    .to_string()
                                            } else {
                                                format!(
                                                    "Exported to {}",
                                                    er.output_path
                                                        .file_name()
                                                        .and_then(|n| n.to_str())
                                                        .unwrap_or("file")
                                                )
                                            };
                                            app.status_banner = Some((msg, false));
                                            *last_export = Some(er);
                                        }
                                        Err(e) => {
                                            app.status_banner = Some((e, true));
                                        }
                                    }
                                }
                            }
                        }
                    }

                    // FFmpeg died mid-recording (bad monitor, encoder error...): say so now.
                    let failed = match &mut app.mode {
                        AppMode::Recording(rec) => rec.poll_failure(),
                        _ => None,
                    };
                    if let Some(err) = failed {
                        if let AppMode::Recording(rec) =
                            std::mem::replace(&mut app.mode, AppMode::Ready)
                        {
                            if let Ok(out) = rec.stop() {
                                out.clip.cleanup_temp_files();
                            }
                        }
                        app.status_banner = Some((err, true));
                        need_repaint = true;
                    }

                    match &app.mode {
                        AppMode::Recording(_) => need_repaint = true,
                        AppMode::Review { exporting: Some(_), .. } => need_repaint = true,
                        _ => {}
                    }
                }
            });
            if need_repaint {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }

        WM_HOTKEY if wparam.0 as i32 == HK_TOGGLE_RECORD => {
            with_app(|app| {
                {
                    match &app.mode {
                        AppMode::Ready => start_recording(app),
                        AppMode::Recording(_) => stop_recording(app),
                        AppMode::Stopping | AppMode::Review { .. } => {}
                    }
                }
            });
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }

        WM_MOUSEMOVE => {
            let pt = mouse_dip(hwnd, lparam);
            let mut repaint = false;
            with_app(|app| {
                {
                    if app.dragging != DragHandle::None {
                        update_trim_drag(app, pt.x);
                        repaint = true;
                    } else {
                        let new_hover = app
                            .layout
                            .hits
                            .iter()
                            .rev()
                            .find(|h| point_in_rect(pt, h.rect))
                            .map(|h| h.action);
                        if new_hover != app.hover_action {
                            app.hover_action = new_hover;
                            repaint = true;
                        }
                    }
                }
            });
            if repaint {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }

        WM_SETCURSOR => {
            let mut handled = false;
            with_app(|app| {
                {
                    if app.dragging != DragHandle::None {
                        let _ = windows::Win32::UI::WindowsAndMessaging::SetCursor(
                            LoadCursorW(None, IDC_SIZEWE).ok(),
                        );
                        handled = true;
                    } else if app.hover_action.is_some() {
                        let _ = windows::Win32::UI::WindowsAndMessaging::SetCursor(
                            LoadCursorW(None, IDC_HAND).ok(),
                        );
                        handled = true;
                    }
                }
            });
            if handled {
                LRESULT(1)
            } else {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }

        WM_LBUTTONDOWN => {
            let pt = mouse_dip(hwnd, lparam);
            let mut repaint = false;
            let mut pending_confirm: Option<&'static str> = None;
            with_app(|app| {
                {
                    // Check trim handles first
                    if let Some(lh) = app.layout.trim_left_handle {
                        if point_in_rect(pt, expand_rect(lh, 6.0)) {
                            app.dragging = DragHandle::TrimStart;
                            SetCapture(hwnd);
                            return;
                        }
                    }
                    if let Some(rh) = app.layout.trim_right_handle {
                        if point_in_rect(pt, expand_rect(rh, 6.0)) {
                            app.dragging = DragHandle::TrimEnd;
                            SetCapture(hwnd);
                            return;
                        }
                    }
                    // Check buttons/toggles
                    if let Some(hit) = app.layout.hits.iter().rev().find(|h| point_in_rect(pt, h.rect)) {
                        let action = hit.action;
                        if action == ActionId::NewRecording {
                            if let Some(q) = discard_warning(app, false) {
                                // Ask after releasing the state borrow (MessageBox pumps messages).
                                pending_confirm = Some(q);
                                return;
                            }
                        }
                        handle_action(app, action);
                        repaint = true;
                    }
                }
            });
            if let Some(q) = pending_confirm {
                if confirm(hwnd, q) {
                    with_app(|app| handle_action(app, ActionId::NewRecording));
                    repaint = true;
                }
            }
            if repaint {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }

        WM_LBUTTONUP => {
            with_app(|app| {
                {
                    if app.dragging != DragHandle::None {
                        app.dragging = DragHandle::None;
                        let _ = ReleaseCapture();
                    }
                }
            });
            LRESULT(0)
        }

        WM_PAINT => {
            with_app(|app| {
                {
                    let focus_snap = if let AppMode::Recording(rec) = &app.mode {
                        Some(rec.focus_snapshot())
                    } else {
                        None
                    };

                    let view = match &app.mode {
                        AppMode::Ready => AppView::Ready,
                        AppMode::Recording(rec) => {
                            let fs = focus_snap.as_ref().unwrap();
                            AppView::Recording {
                                elapsed: rec.elapsed_secs(),
                                audio_level: rec.audio_level(),
                                in_target: fs.currently_in_target,
                                target_title: fs.target_title.as_deref(),
                            }
                        }
                        AppMode::Stopping => AppView::Stopping,
                        AppMode::Review {
                            clip,
                            exporting,
                            last_export,
                        } => AppView::Review {
                            clip,
                            exporting: exporting
                                .as_ref()
                                .map(|j| (j.preset, f32::from_bits(j.progress.load(Ordering::Relaxed)))),
                            last_export: last_export.as_ref(),
                        },
                    };

                    let banner = app
                        .status_banner
                        .as_ref()
                        .map(|(m, e)| (m.as_str(), *e));

                    let snap = UiSnapshot {
                        settings: &app.settings,
                        monitors: &app.monitors,
                        encoder: app.encoder,
                        ffmpeg_found: app.ffmpeg.is_some(),
                        view,
                        hover_action: app.hover_action,
                        status_banner: banner,
                    };
                    app.layout = app.renderer.render(hwnd, &snap);
                }
            });
            let _ = ValidateRect(Some(hwnd), None);
            LRESULT(0)
        }

        WM_CLOSE => {
            // Closing used to silently throw away a recording in progress or an unsaved clip.
            let warning = with_app(|app| discard_warning(app, true)).flatten();
            if warning.is_none_or(|q| confirm(hwnd, q)) {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }

        WM_DPICHANGED => {
            // Moved to a monitor with different scaling: use Windows' suggested size and DPI.
            let dpi = (wparam.0 & 0xFFFF) as u32;
            let r = &*(lparam.0 as *const RECT);
            with_app(|app| app.renderer.set_dpi(dpi));
            let _ = SetWindowPos(
                hwnd,
                None,
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }

        WM_DESTROY => {
            APP.with(|cell| {
                let taken = cell.try_borrow_mut().ok().and_then(|mut g| g.take());
                if let Some(app) = taken {
                    app.settings.save();
                    // Hide first: finishing a stop or cancelling an export can take a moment.
                    let _ = ShowWindow(hwnd, SW_HIDE);
                    match app.mode {
                        AppMode::Recording(rec) => {
                            if let Ok(out) = rec.stop() {
                                out.clip.cleanup_temp_files();
                            }
                        }
                        AppMode::Review { clip, exporting, .. } => {
                            // A running export's thread deletes the temp files itself once it has
                            // killed FFmpeg (it holds them open until then); see `finish_workers`.
                            if exporting.is_none() {
                                clip.cleanup_temp_files();
                            }
                        }
                        AppMode::Ready | AppMode::Stopping => {}
                    }
                    finish_workers(app.workers, &app.rx);
                }
            });
            PostQuitMessage(0);
            LRESULT(0)
        }

        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn expand_rect(r: windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F, pad: f32) -> windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
    windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
        left: r.left - pad,
        top: r.top - pad,
        right: r.right + pad,
        bottom: r.bottom + pad,
    }
}

fn update_trim_drag(app: &mut AppState, mouse_x: f32) {
    let Some(track) = app.layout.trim_track else {
        return;
    };
    let AppMode::Review { clip, .. } = &mut app.mode else {
        return;
    };
    let tw = (track.right - track.left).max(1.0);
    let frac = ((mouse_x - track.left) / tw).clamp(0.0, 1.0) as f64;
    let t = frac * clip.duration;
    match app.dragging {
        DragHandle::TrimStart => {
            clip.trim_start = t.clamp(0.0, (clip.trim_end - 0.3).max(0.0));
            clip.auto_trimmed = false;
        }
        DragHandle::TrimEnd => {
            clip.trim_end = t.clamp((clip.trim_start + 0.3).min(clip.duration), clip.duration);
            clip.auto_trimmed = false;
        }
        DragHandle::None => {}
    }
}

fn handle_action(app: &mut AppState, action: ActionId) {
    match action {
        ActionId::CycleMonitor => {
            app.monitors = enumerate_monitors();
            if !app.monitors.is_empty() {
                app.settings.monitor_index = (app.settings.monitor_index + 1) % app.monitors.len();
                app.settings.save();
            }
        }
        ActionId::CycleResolution => {
            app.settings.resolution = app.settings.resolution.next();
            app.settings.save();
        }
        ActionId::ToggleFps => {
            app.settings.fps = if app.settings.fps == 60 { 30 } else { 60 };
            app.settings.save();
        }
        ActionId::ToggleQuality => {
            app.settings.quality = match app.settings.quality {
                QualityPreset::High => QualityPreset::Balanced,
                QualityPreset::Balanced => QualityPreset::High,
            };
            app.settings.save();
        }
        ActionId::ToggleSysAudio => {
            app.settings.capture_system_audio = !app.settings.capture_system_audio;
            app.settings.save();
        }
        ActionId::ToggleMic => {
            app.settings.capture_mic = !app.settings.capture_mic;
            app.settings.save();
        }
        ActionId::ToggleAutoCut => {
            app.settings.auto_cut_alt_tab = !app.settings.auto_cut_alt_tab;
            app.settings.save();
        }
        ActionId::ToggleHideFromCapture => {
            app.settings.hide_from_capture = !app.settings.hide_from_capture;
            apply_capture_affinity(app.hwnd, app.settings.hide_from_capture);
            app.settings.save();
        }
        ActionId::ToggleAutoCopy => {
            app.settings.auto_copy_discord = !app.settings.auto_copy_discord;
            app.settings.save();
        }
        ActionId::OpenFolder => {
            let _ = std::fs::create_dir_all(&app.settings.save_dir);
            open_in_shell(&app.settings.save_dir);
        }
        ActionId::StartRecording => start_recording(app),
        ActionId::StopRecording => stop_recording(app),
        ActionId::ResetTrim => {
            if let AppMode::Review { clip, .. } = &mut app.mode {
                clip.trim_start = 0.0;
                clip.trim_end = clip.duration;
                clip.auto_trimmed = false;
            }
        }
        ActionId::ExportDiscordFree => start_export(app, ExportPreset::DiscordFree),
        ActionId::ExportDiscordNitro => start_export(app, ExportPreset::DiscordNitro),
        ActionId::ExportFullQuality => start_export(app, ExportPreset::FullQuality),
        ActionId::CopyLastExport => {
            if let AppMode::Review {
                last_export: Some(res),
                ..
            } = &app.mode
            {
                match copy_file_to_clipboard(app.hwnd, &res.output_path) {
                    Ok(()) => {
                        app.status_banner = Some((
                            "Copied to clipboard — press Ctrl+V in Discord!".into(),
                            false,
                        ));
                    }
                    Err(e) => app.status_banner = Some((e, true)),
                }
            }
        }
        ActionId::PlayLastExport => {
            if let AppMode::Review {
                last_export: Some(res),
                ..
            } = &app.mode
            {
                open_in_shell(&res.output_path);
            }
        }
        ActionId::RevealLastExport => {
            if let AppMode::Review {
                last_export: Some(res),
                ..
            } = &app.mode
            {
                reveal_in_explorer(&res.output_path);
            }
        }
        ActionId::NewRecording => {
            let prev = std::mem::replace(&mut app.mode, AppMode::Ready);
            if let AppMode::Review { clip, exporting, .. } = prev {
                if let Some(job) = exporting {
                    // Signal cancellation; the export worker kills FFmpeg and deletes temp files
                    // safely once file handles are closed.
                    job.cancel.store(true, Ordering::SeqCst);
                } else {
                    clip.cleanup_temp_files();
                }
            }
            app.status_banner = None;
            app.hover_action = None;
        }
    }
}

fn start_recording(app: &mut AppState) {
    let Some(ffmpeg) = app.ffmpeg.clone() else {
        app.status_banner = Some(("FFmpeg is required to record.".into(), true));
        return;
    };
    let enc = app.encoder.unwrap_or(VideoEncoder::X264);
    let monitor = app
        .monitors
        .get(app.settings.monitor_index)
        .or_else(|| app.monitors.first())
        .cloned()
        .unwrap_or_else(MonitorInfo::fallback);

    match ActiveRecording::start(&ffmpeg, enc, &monitor, &app.settings, app.hwnd) {
        Ok(rec) => {
            app.status_banner = None;
            app.hover_action = None;
            app.mode = AppMode::Recording(rec);
        }
        Err(e) => {
            app.status_banner = Some((e, true));
        }
    }
}

fn stop_recording(app: &mut AppState) {
    let prev = std::mem::replace(&mut app.mode, AppMode::Stopping);
    if let AppMode::Recording(rec) = prev {
        app.hover_action = None;
        let tx = app.tx.clone();
        let handle = thread::spawn(move || {
            let res = rec.stop();
            let _ = tx.send(WorkerMsg::RecordingStopped(res));
        });
        app.workers.push(Worker { handle, cancel: None });
    } else {
        app.mode = prev;
    }
}

fn start_export(app: &mut AppState, preset: ExportPreset) {
    let Some(ffmpeg) = app.ffmpeg.clone() else {
        app.status_banner = Some(("FFmpeg is required to export.".into(), true));
        return;
    };
    let enc = app.encoder.unwrap_or(VideoEncoder::X264);
    let save_dir = app.settings.save_dir.clone();
    let tx = app.tx.clone();
    let export_id = app.next_export_id;
    app.next_export_id = app.next_export_id.wrapping_add(1);

    if let AppMode::Review {
        clip, exporting, ..
    } = &mut app.mode
    {
        if exporting.is_some() {
            return;
        }
        let progress = Arc::new(AtomicU32::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        *exporting = Some(ExportJob {
            id: export_id,
            preset,
            progress: progress.clone(),
            cancel: cancel.clone(),
        });
        app.status_banner = None;

        let clip_clone = clip.clone();
        let worker_cancel = cancel.clone();
        let handle = thread::spawn(move || {
            let result = run_export(
                &ffmpeg,
                enc,
                &clip_clone,
                &save_dir,
                preset,
                progress,
                cancel.clone(),
            );
            if cancel.load(Ordering::Relaxed) {
                clip_clone.cleanup_temp_files();
            }
            let _ = tx.send(WorkerMsg::ExportFinished {
                id: export_id,
                result,
            });
        });
        app.workers.push(Worker {
            handle,
            cancel: Some(worker_cancel),
        });
    }
}
