//! Screen Recorder — Ultra-lightweight native Windows screen recorder.
//! Features:
//! - Zero-bloat native Win32 + Direct2D dark studio UI
//! - Hardware-accelerated DXGI Desktop Duplication (`ddagrab` + NVENC/AMF/QSV/MF)
//! - Native WASAPI System Loopback + Microphone capture
//! - Auto-Cut Alt+Tab start & end trimming + interactive scrubber
//! - One-click "Save for Discord (<= 10 MB)" + automatic Ctrl+V clipboard copy

#![windows_subsystem = "windows"]

mod audio;
mod capture_target;
mod clipboard;
mod export;
mod focus;
mod hotkeys;
mod mic_use;
mod monitors;
mod overlay;
mod preview;
mod recorder;
mod replay;
mod settings;
mod tray;
mod ui;
mod update;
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
use windows::Win32::Graphics::Gdi::{ClientToScreen, InvalidateRect, ValidateRect};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, GetDpiForWindow, SetProcessDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TrackMouseEvent, MOD_ALT, TME_LEAVE, TRACKMOUSEEVENT, VK_BACK,
    VK_DELETE, VK_ESCAPE, VK_F4, VK_SNAPSHOT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetForegroundWindow, IsWindowVisible,
    SetMenuDefaultItem, TrackPopupMenu, MF_CHECKED, MF_GRAYED, MF_SEPARATOR, MF_STRING,
    TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TPM_TOPALIGN, WA_INACTIVE,
    WM_ACTIVATE, WM_CONTEXTMENU, WM_KEYUP, WM_NULL, WM_SYSCHAR, WM_SYSKEYDOWN,
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW, GetMessageW,
    IsIconic, KillTimer, LoadCursorW, MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassExW,
    SetForegroundWindow, SetTimer, WM_APP, WM_CAPTURECHANGED, WM_DISPLAYCHANGE, WM_KEYDOWN, SetWindowDisplayAffinity, SetWindowPos, ShowWindow, TranslateMessage, CS_HREDRAW,
    CS_VREDRAW, CW_USEDEFAULT, IDC_ARROW, IDC_HAND, IDC_SIZEWE, IDYES, MB_DEFBUTTON2,
    MB_ICONWARNING, MB_YESNO, MSG, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SW_HIDE, SW_RESTORE, SW_SHOW,
    WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WINDOW_STYLE, WM_CLOSE, WM_DESTROY, WM_DPICHANGED,
    WM_HOTKEY, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT, WM_SETCURSOR, WM_SIZE,
    WM_TIMER, WNDCLASSEXW, WS_CAPTION, WS_MINIMIZEBOX, WS_OVERLAPPED, WS_SYSMENU,
};

use crate::audio::{enumerate_audio_devices, AudioDeviceInfo, AudioSource};
use crate::capture_target::{resolve_region, resolve_window, window_bounds, CaptureMode, CaptureSpec, WindowTarget};
use crate::clipboard::copy_file_to_clipboard;
use crate::overlay::{PickKind, PickResult};
use crate::preview::{fit_size, PreviewEngine, PreviewFrame, PreviewKind, PreviewRequest};
use crate::hotkeys::{HotkeyTarget, HK_SAVE_REPLAY, HK_TOGGLE_RECORD};
use crate::replay::ReplayBuffer;
use crate::export::{run_export, ExportPreset, ExportResult, ExportSignals};
use crate::monitors::{enumerate_monitors, MonitorInfo};
use crate::recorder::{
    capture_plans, detect_encoders, ActiveRecording, CapturePlan, EncoderProbe, RecordedClip,
    StopOutcome, VideoEncoder,
};
use crate::settings::{Hotkey, QualityPreset, Settings};
use crate::tray::{IconKind, Tray, WM_APP_TRAY};
use crate::ui::{
    point_in_rect, ActionId, AppView, DragHandle, ExportView, LayoutResult, Point2F, Renderer,
    UiSnapshot,
};
use crate::util::{find_ffmpeg, hinstance, open_in_shell, reveal_in_explorer};

const WND_CLASS: PCWSTR = w!("TimWJT.ScreenRecorder.Main");
const INSTANCE_MUTEX: PCWSTR = w!("TimWJT.ScreenRecorder.Instance");
const TIMER_UI: usize = 1;
/// Defined in `Win32_UI_Controls`, which this app doesn't otherwise need.
const WM_MOUSELEAVE: u32 = 0x02A3;
/// Posted by worker threads after they send a `WorkerMsg`, so the UI reacts at once without
/// polling. The 30 Hz timer only runs while recording or exporting (live timer / progress).
const WM_APP_WAKE: u32 = WM_APP + 1;
/// Posted by `--quit` (installer/uninstaller) to close cleanly without a confirmation dialog.
const WM_APP_QUIT: u32 = WM_APP + 3;
/// A recording that fails this soon after starting is retried with the next capture plan.
const EARLY_FAILURE_SECS: f64 = 6.0;
// Tray menu commands.
const IDM_OPEN: u32 = 1;
const IDM_TOGGLE_REC: u32 = 2;
const IDM_OPEN_FOLDER: u32 = 3;
const IDM_CLOSE_TO_TRAY: u32 = 4;
const IDM_START_HIDDEN: u32 = 5;
const IDM_QUIT: u32 = 6;
const IDM_REPLAY: u32 = 7;
const IDM_SAVE_REPLAY: u32 = 8;
const IDM_UPDATE: u32 = 9;
// Tray events (NOTIFYICON_VERSION_4, in LOWORD(lParam)).
const NIN_SELECT: u32 = 0x400;
const NIN_KEYSELECT: u32 = 0x401;
const NIN_BALLOONUSERCLICK: u32 = 0x405;
const LOGICAL_W: i32 = 470;
// 600 (was 570): the Review screen with a status banner + "Saved" card overlapped the
// New Recording button by a few pixels at 570.
const LOGICAL_H: i32 = 640;
const WINDOW_STYLE_MAIN: WINDOW_STYLE =
    WINDOW_STYLE(WS_OVERLAPPED.0 | WS_CAPTION.0 | WS_SYSMENU.0 | WS_MINIMIZEBOX.0);

enum WorkerMsg {
    EncoderDetected(EncoderProbe),
    FfmpegInstalled(Result<PathBuf, String>),
    UpdateChecked {
        manual: bool,
        result: Result<update::Release, String>,
    },
    UpdateDownloaded(Result<(PathBuf, Vec<u8>), String>),
    RecordingStopped(Result<StopOutcome, String>),
    PreviewReady(PreviewFrame),
    ReplaySaved(Result<StopOutcome, String>),
    ExportFinished {
        id: u64,
        result: Result<ExportResult, String>,
    },
}

struct ExportJob {
    id: u64,
    preset: ExportPreset,
    signals: ExportSignals,
    /// Set together with `signals.cancel` when the clip is being thrown away (New Recording,
    /// closing): the export thread then deletes the clip's temp files. Cancel Export alone
    /// keeps the clip.
    discard: Arc<AtomicBool>,
}

/// A background stop or export thread. Closing the window waits for these (briefly) so they
/// can kill FFmpeg and delete the clip's temp files before the process exits.
struct Worker {
    handle: thread::JoinHandle<()>,
    /// (cancel, discard) flags of an export thread.
    cancel: Option<(Arc<AtomicBool>, Arc<AtomicBool>)>,
}

enum AppMode {
    Ready,
    Settings,
    Recording(ActiveRecording),
    Stopping,
    Review {
        clip: RecordedClip,
        exporting: Option<ExportJob>,
        last_export: Option<ExportResult>,
    },
}

/// Checks once a second whether the recorded window moved or closed.
struct WindowWatch {
    hwnd_raw: isize,
    rect: RECT,
    last_check: std::time::Instant,
    warned: bool,
}

struct AppState {
    hwnd: HWND,
    renderer: Renderer,
    settings: Settings,
    monitors: Vec<MonitorInfo>,
    ffmpeg: Option<PathBuf>,
    installing_ffmpeg: bool,
    available_update: Option<update::Release>,
    updating: bool,
    encoder: Option<VideoEncoder>,
    /// Intel Quick Sync usable (from the probe or its cached result).
    qsv_ok: bool,
    probing: bool,
    /// Plans still to try if the current recording fails right after starting.
    record_fallbacks: Vec<CapturePlan>,
    /// Interval of the running UI timer in ms (0 = off).
    timer_ms: u32,
    tracking_mouse: bool,
    mode: AppMode,
    next_export_id: u64,
    workers: Vec<Worker>,
    layout: LayoutResult,
    hover_action: Option<ActionId>,
    dragging: DragHandle,
    status_banner: Option<(String, bool)>,
    tray: Tray,
    /// When the window last lost focus. Clicking the tray icon takes focus from the window
    /// before the click arrives, so this tells "was in front" apart from "was behind".
    deactivated_at: Option<std::time::Instant>,
    /// The Settings screen is waiting for a new hotkey (the global hotkey is unregistered).
    rebinding: Option<HotkeyTarget>,
    /// Device lists for the Settings screen, read when it opens and after each pick.
    sys_devices: Vec<AudioDeviceInfo>,
    mic_devices: Vec<AudioDeviceInfo>,
    /// Window mode's picked window (not saved: window handles don't survive a restart).
    window_target: Option<WindowTarget>,
    /// The Window/Region picker is open (hotkeys and tray actions wait).
    picking: bool,
    /// What the current recording captures; fallback plans reuse it.
    record_spec: Option<CaptureSpec>,
    /// Window mode while recording: the window and where it was at Start.
    window_watch: Option<WindowWatch>,
    /// Pulls trim-handle preview frames (None without FFmpeg).
    preview: Option<PreviewEngine>,
    /// Trim handle under the mouse on the Review screen (shows its frame).
    handle_hover: DragHandle,
    /// Instant Replay, while it's on.
    replay: Option<ReplayBuffer>,
    /// Capture plans still to try if Replay's FFmpeg quits right after starting.
    replay_fallbacks: Vec<CapturePlan>,
    /// Capture settings the running Replay was started with (restart it when they change).
    replay_config: String,
    /// Replay was paused for a manual recording: turn it back on once back on Ready.
    replay_resume: bool,
    /// Saves still running.
    replay_saving: u32,
    /// Saved replays waiting for the Review screen to be free.
    pending_replays: std::collections::VecDeque<StopOutcome>,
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
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cli_quit = args.iter().any(|a| a == "--quit");
    let cli_tray = args.iter().any(|a| a == "--tray");

    if cli_quit {
        unsafe {
            if let Ok(existing) = FindWindowW(WND_CLASS, PCWSTR::null()) {
                let _ = PostMessageW(Some(existing), WM_APP_QUIT, WPARAM(0), LPARAM(0));
                for _ in 0..30 {
                    if FindWindowW(WND_CLASS, PCWSTR::null()).is_err() {
                        break;
                    }
                    thread::sleep(std::time::Duration::from_millis(100));
                }
            }
        }
        return;
    }

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        // ShellExecute (Open folder / Play / Show file) expects COM on the calling thread.
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
    }

    update::clean_up();

    // Single-instance guard: if already running, bring the existing window to the front.
    let instance_mutex: Option<HANDLE> = unsafe {
        match CreateMutexW(None, false, INSTANCE_MUTEX) {
            Ok(h) => {
                if GetLastError() == ERROR_ALREADY_EXISTS {
                    if let Ok(existing) = FindWindowW(WND_CLASS, PCWSTR::null()) {
                        // SW_SHOW too: SW_RESTORE alone doesn't unhide a window hidden in the tray.
                        show_and_focus(existing);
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
    // Trust the cached probe result: probing NVENC takes ~2 s and wakes the discrete GPU on
    // every launch. It is re-run if the cache is empty or a recording fails.
    let initial_encoder = settings
        .cached_encoder
        .as_deref()
        .and_then(VideoEncoder::from_ffmpeg_name);
    let initial_qsv = settings.cached_qsv;
    let monitors = enumerate_monitors();
    let ffmpeg = find_ffmpeg();
    // Leftovers from a crash or a forced shutdown.
    replay::wipe_all();
    let (tx, rx) = mpsc::channel();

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

        crate::tray::register_taskbar_created();
        let tray = Tray::new(hwnd);
        // Without a tray icon (Explorer not running) a hidden window couldn't be brought back.
        let start_hidden = (cli_tray || settings.start_minimized) && tray.is_added();

        // Apply hide-from-capture affinity
        apply_capture_affinity(hwnd, settings.hide_from_capture);

        // Register the global record hotkey (fails if another app already owns it).
        let hotkey_ok = hotkeys::register(hwnd, HK_TOGGLE_RECORD, settings.record_hotkey);
        let hotkey_name = hotkeys::label(settings.record_hotkey);


        let init_banner = if ffmpeg.is_none() {
            Some(("FFmpeg is missing. Install it (PowerShell: winget install Gyan.FFmpeg), then restart.".into(), true))
        } else if !hotkey_ok {
            Some((
                format!("{hotkey_name} is taken by another app. Pick another key in Settings."),
                true,
            ))
        } else {
            None
        };

        let preview_engine = ffmpeg.clone().map(|f| {
            let ptx = tx.clone();
            let hwnd_raw = hwnd.0 as isize;
            PreviewEngine::start(f, move |frame| {
                let _ = ptx.send(WorkerMsg::PreviewReady(frame));
                wake_ui(hwnd_raw);
            })
        });

        APP.with(|cell| {
            *cell.borrow_mut() = Some(AppState {
                hwnd,
                renderer,
                settings,
                monitors,
                ffmpeg,
                installing_ffmpeg: false,
                available_update: None,
                updating: false,
                encoder: initial_encoder.filter(|_| initial_qsv.is_some()),
                qsv_ok: initial_qsv.unwrap_or(false),
                probing: false,
                record_fallbacks: Vec::new(),
                timer_ms: 0,
                tracking_mouse: false,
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
                tray,
                deactivated_at: None,
                rebinding: None,
                sys_devices: Vec::new(),
                mic_devices: Vec::new(),
                window_target: None,
                picking: false,
                record_spec: None,
                window_watch: None,
                preview: preview_engine,
                handle_hover: DragHandle::None,
                replay: None,
                replay_fallbacks: Vec::new(),
                replay_config: String::new(),
                replay_resume: false,
                replay_saving: 0,
                pending_replays: std::collections::VecDeque::new(),
                rx,
                tx,
            });
        });

        with_app(|app| {
            if app.encoder.is_none() {
                start_probe(app);
            }
            maybe_auto_check_update(app);
        });

        if !start_hidden {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        let _ = InvalidateRect(Some(hwnd), None, false);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        hotkeys::unregister(hwnd, HK_TOGGLE_RECORD);
        hotkeys::unregister(hwnd, HK_SAVE_REPLAY);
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
        if let Some((cancel, discard)) = &w.cancel {
            discard.store(true, Ordering::SeqCst);
            cancel.store(true, Ordering::SeqCst);
        }
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while workers.iter().any(|w| !w.handle.is_finished()) && std::time::Instant::now() < deadline {
        thread::sleep(std::time::Duration::from_millis(20));
    }
    while let Ok(ev) = rx.try_recv() {
        if let WorkerMsg::RecordingStopped(Ok(out)) | WorkerMsg::ReplaySaved(Ok(out)) = ev {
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

/// Unhide (from the tray), restore (if minimised) and bring the window to the front.
fn show_and_focus(hwnd: HWND) {
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let _ = SetForegroundWindow(hwnd);
    }
}

fn window_hidden(hwnd: HWND) -> bool {
    unsafe { !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() }
}

/// Hide to the tray; the first time, say where the app went.
fn hide_to_tray(app: &mut AppState) {
    unsafe {
        let _ = ShowWindow(app.hwnd, SW_HIDE);
    }
    if !app.settings.tray_hint_shown {
        app.settings.tray_hint_shown = true;
        app.settings.save();
        let text = if app.settings.record_hotkey.is_none() {
            "Right-click the tray icon to record or quit.".to_string()
        } else {
            format!(
                "{} still starts and stops recording. Right-click the tray icon to quit.",
                hotkeys::label(app.settings.record_hotkey)
            )
        };
        app.tray.notify("Still running in the tray", &text);
    }
}

/// Left-click on the tray icon: show the window, or hide it if it was already in front.
fn toggle_from_tray(app: &mut AppState) {
    let hwnd = app.hwnd;
    let just_in_front = app
        .deactivated_at
        .is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(400));
    let in_front = unsafe { GetForegroundWindow() } == hwnd || just_in_front;
    if !window_hidden(hwnd) && in_front {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    } else {
        show_and_focus(hwnd);
    }
}

/// Build and show the tray right-click menu; returns the chosen command (0 = none).
/// Must be called while the app state is NOT borrowed (the menu pumps messages).
fn run_tray_menu(hwnd: HWND, x: i32, y: i32) -> u32 {
    let Some((rec_label, rec_enabled, close_to_tray, start_hidden, replay_on, replay_checked, replay_label)) = with_app(|app| {
        let key = if app.settings.record_hotkey.is_none() {
            String::new()
        } else {
            format!(" ({})", hotkeys::label(app.settings.record_hotkey))
        };
        let (label, enabled) = match app.mode {
            AppMode::Ready | AppMode::Settings => (format!("Start recording{key}"), app.ffmpeg.is_some()),
            AppMode::Recording(_) => (format!("Stop recording{key}"), true),
            AppMode::Stopping => ("Finishing clip...".to_string(), false),
            AppMode::Review { .. } => (format!("Start recording{key}"), false),
        };
        let replay_key = if app.settings.replay_hotkey.is_none() {
            String::new()
        } else {
            format!(" ({})", hotkeys::label(app.settings.replay_hotkey))
        };
        (
            label,
            enabled,
            app.settings.minimize_to_tray,
            app.settings.start_minimized,
            app.replay.is_some(),
            app.replay.is_some() || app.replay_resume,
            format!("Save replay{replay_key}"),
        )
    }) else {
        return 0;
    };
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return 0;
        };
        let checked = |on: bool| if on { MF_STRING | MF_CHECKED } else { MF_STRING };
        let rec = crate::util::wide(&rec_label);
        let _ = AppendMenuW(menu, MF_STRING, IDM_OPEN as usize, w!("Show Screen Recorder"));
        let _ = AppendMenuW(
            menu,
            if rec_enabled { MF_STRING } else { MF_STRING | MF_GRAYED },
            IDM_TOGGLE_REC as usize,
            PCWSTR(rec.as_ptr()),
        );
        let _ = AppendMenuW(menu, MF_STRING, IDM_OPEN_FOLDER as usize, w!("Open recordings folder"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, checked(replay_checked), IDM_REPLAY as usize, w!("Instant Replay"));
        let save = crate::util::wide(&replay_label);
        let _ = AppendMenuW(
            menu,
            if replay_on { MF_STRING } else { MF_STRING | MF_GRAYED },
            IDM_SAVE_REPLAY as usize,
            PCWSTR(save.as_ptr()),
        );
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, checked(close_to_tray), IDM_CLOSE_TO_TRAY as usize, w!("Hide to tray when closing"));
        let _ = AppendMenuW(menu, checked(start_hidden), IDM_START_HIDDEN as usize, w!("Start hidden in tray"));
        let update_label = with_app(|app| match &app.available_update {
            Some(rel) if app.updating => format!("Downloading v{}...", rel.version),
            Some(rel) => format!("Install update v{}", rel.version),
            None => "Check for updates".into(),
        })
        .unwrap_or_else(|| "Check for updates".into());
        let upd_w = crate::util::wide(&update_label);
        let _ = AppendMenuW(menu, MF_STRING, IDM_UPDATE as usize, PCWSTR(upd_w.as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, IDM_QUIT as usize, w!("Quit"));
        let _ = SetMenuDefaultItem(menu, IDM_OPEN, 0);
        // Without SetForegroundWindow the menu doesn't close when clicking elsewhere.
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            x,
            y,
            None,
            hwnd,
            None,
        );
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        cmd.0 as u32
    }
}

/// Ask before throwing work away, then quit. Must be called while the app state is NOT borrowed.
fn quit(hwnd: HWND) {
    let warning = with_app(|app| discard_warning(app, true)).flatten();
    if warning.is_none_or(|q| {
        show_and_focus(hwnd);
        confirm(hwnd, q)
    }) {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
}

/// Wake the UI thread after sending a `WorkerMsg` (HWND isn't Send, so it travels as isize).
fn wake_ui(hwnd_raw: isize) {
    unsafe {
        let _ = PostMessageW(
            Some(HWND(hwnd_raw as *mut core::ffi::c_void)),
            WM_APP_WAKE,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

/// Probe encoders in the background; the result arrives as `WorkerMsg::EncoderDetected`.
fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn maybe_auto_check_update(app: &mut AppState) {
    if !app.settings.check_for_updates {
        return;
    }
    let now = now_unix_secs();
    if now.saturating_sub(app.settings.last_update_check) < 24 * 3600 {
        return;
    }
    spawn_update_check(app, false);
}

fn spawn_update_check(app: &mut AppState, manual: bool) {
    let tx = app.tx.clone();
    let hwnd_raw = app.hwnd.0 as isize;
    let _ = thread::Builder::new().name("update-check".into()).spawn(move || {
        let result = update::check_latest();
        let _ = tx.send(WorkerMsg::UpdateChecked { manual, result });
        wake_ui(hwnd_raw);
    });
}

fn trigger_update_action(app: &mut AppState) {
    if app.updating {
        return;
    }
    if let Some(rel) = app.available_update.clone() {
        if update::installed() && update::has_signing_key() {
            app.updating = true;
            app.status_banner = Some((format!("Downloading Screen Recorder v{}...", rel.version), false));
            let tx = app.tx.clone();
            let hwnd_raw = app.hwnd.0 as isize;
            let _ = thread::Builder::new().name("update-download".into()).spawn(move || {
                let res = update::fetch_installer(&rel);
                let _ = tx.send(WorkerMsg::UpdateDownloaded(res));
                wake_ui(hwnd_raw);
            });
        } else {
            open_in_shell(std::path::Path::new(update::PAGE));
        }
    } else {
        app.status_banner = Some(("Checking GitHub for updates...".into(), false));
        spawn_update_check(app, true);
    }
}

fn start_probe(app: &mut AppState) {
    let Some(ff) = app.ffmpeg.clone() else {
        return;
    };
    if app.probing {
        return;
    }
    app.probing = true;
    let tx = app.tx.clone();
    let hwnd_raw = app.hwnd.0 as isize;
    thread::spawn(move || {
        let probe = detect_encoders(&ff);
        let _ = tx.send(WorkerMsg::EncoderDetected(probe));
        wake_ui(hwnd_raw);
    });
}

/// Run the 30 Hz timer only while something on screen changes by itself (recording timer,
/// audio meter, export progress). Idle, the app sleeps until a message arrives.
fn sync_timer(app: &mut AppState) {
    let busy = matches!(
        app.mode,
        AppMode::Recording(_) | AppMode::Review { exporting: Some(_), .. }
    );
    // While Replay is on, a slow tick notices its FFmpeg quitting (crash, GPU reset).
    let want = if busy {
        33
    } else if app.replay.is_some() {
        500
    } else {
        0
    };
    if want != app.timer_ms {
        unsafe {
            if want > 0 {
                SetTimer(Some(app.hwnd), TIMER_UI, want, None);
            } else {
                let _ = KillTimer(Some(app.hwnd), TIMER_UI);
            }
        }
        app.timer_ms = want;
    }
    let kind = if matches!(app.mode, AppMode::Recording(_)) {
        IconKind::Recording
    } else {
        IconKind::Idle
    };
    app.tray.set_kind(kind);
}

/// The capture plans for the selected monitor with what's known about the encoders.
/// The mic counts as open if this app will record it or any other app (e.g. a Discord call)
/// has it open: either one slows QSV Direct on Intel Smart Sound laptops.
fn plans_for(app: &AppState, monitor: &MonitorInfo) -> Vec<CapturePlan> {
    let mic = app.settings.capture_mic || mic_use::mic_in_use();
    capture_plans(app.encoder.unwrap_or(VideoEncoder::X264), app.qsv_ok, monitor, mic)
}

fn selected_monitor(app: &AppState) -> MonitorInfo {
    app.monitors
        .get(app.settings.monitor_index)
        .or_else(|| app.monitors.first())
        .cloned()
        .unwrap_or_else(MonitorInfo::fallback)
}

/// The screen the Ready screen's GPU badge describes: the saved region's screen in Region
/// mode, otherwise the selected one (a picked window's screen is only known at Start).
fn badge_monitor(app: &AppState) -> MonitorInfo {
    match (app.settings.capture_mode, app.settings.last_region) {
        (CaptureMode::Region, Some(r)) => match resolve_region(&app.monitors, r) {
            Ok(spec) => spec.plan_monitor(),
            Err(_) => selected_monitor(app),
        },
        _ => selected_monitor(app),
    }
}

/// What Start would record right now, or why it can't.
fn resolve_spec(app: &AppState) -> Result<CaptureSpec, String> {
    match app.settings.capture_mode {
        CaptureMode::Monitor => Ok(CaptureSpec::whole(selected_monitor(app))),
        CaptureMode::Window => match &app.window_target {
            Some(t) => resolve_window(&app.monitors, t),
            None => Err("Pick a window first (Capture card, \"Pick a window...\").".into()),
        },
        CaptureMode::Region => match app.settings.last_region {
            Some(r) => resolve_region(&app.monitors, r),
            None => Err("Select an area first (Capture card, \"Select an area...\").".into()),
        },
    }
}

/// Open the full-screen Window/Region picker. Runs its own message loop, so call it with the
/// app state released. The main window hides while it's up.
fn run_area_picker(hwnd: HWND, kind: PickKind) {
    let Some(monitors) = with_app(|app| {
        if app.picking || !matches!(app.mode, AppMode::Ready) {
            return None;
        }
        app.picking = true;
        app.status_banner = None;
        app.monitors = enumerate_monitors();
        Some(app.monitors.clone())
    })
    .flatten() else {
        return;
    };
    let result = overlay::pick(kind, &monitors, hwnd);
    with_app(|app| {
        app.picking = false;
        app.hover_action = None;
        match result {
            PickResult::Window(t) => {
                app.window_target = Some(t);
                app.settings.capture_mode = CaptureMode::Window;
            }
            PickResult::Region(r) => {
                app.settings.last_region = Some(r);
                app.settings.capture_mode = CaptureMode::Region;
            }
            PickResult::Cancelled => {}
        }
        app.settings.save();
        settle(app);
    });
    show_and_focus(hwnd);
}

/// Handle finished background work and live recording checks. Called on every timer tick
/// and whenever a worker wakes the UI. Returns whether to repaint.
fn pump(app: &mut AppState) -> bool {
    let mut need_repaint = false;
    app.workers.retain(|w| !w.handle.is_finished());
    while let Ok(ev) = app.rx.try_recv() {
        need_repaint = true;
        match ev {
            WorkerMsg::EncoderDetected(probe) => {
                app.probing = false;
                app.encoder = Some(probe.best);
                app.qsv_ok = probe.qsv;
                let name = probe.best.ffmpeg_name().to_string();
                if app.settings.cached_encoder.as_deref() != Some(name.as_str())
                    || app.settings.cached_qsv != Some(probe.qsv)
                {
                    app.settings.cached_encoder = Some(name);
                    app.settings.cached_qsv = Some(probe.qsv);
                    app.settings.save();
                }
            }
            WorkerMsg::FfmpegInstalled(res) => {
                app.installing_ffmpeg = false;
                match res {
                    Ok(path) => {
                        let ptx = app.tx.clone();
                        let hwnd_raw = app.hwnd.0 as isize;
                        app.preview = Some(PreviewEngine::start(path.clone(), move |frame| {
                            let _ = ptx.send(WorkerMsg::PreviewReady(frame));
                            wake_ui(hwnd_raw);
                        }));
                        app.ffmpeg = Some(path);
                        app.status_banner = Some(("FFmpeg installed! Ready to record.".into(), false));
                        start_probe(app);
                    }
                    Err(e) => {
                        app.status_banner = Some((e, true));
                    }
                }
            }
            WorkerMsg::UpdateChecked { manual, result } => match result {
                Ok(rel) => {
                    app.settings.last_update_check = now_unix_secs();
                    app.settings.save();
                    if update::is_newer(&rel.version, env!("CARGO_PKG_VERSION")) {
                        let msg = format!(
                            "Screen Recorder v{} is available (right-click tray → Install update).",
                            rel.version
                        );
                        if window_hidden(app.hwnd) {
                            app.tray.notify("Update available", &msg);
                        }
                        app.status_banner = Some((msg, false));
                        app.available_update = Some(rel);
                    } else if manual {
                        app.status_banner = Some((
                            format!("You're on the latest version (v{}).", env!("CARGO_PKG_VERSION")),
                            false,
                        ));
                    }
                }
                Err(e) if manual => {
                    app.status_banner = Some((e, true));
                }
                Err(_) => {}
            },
            WorkerMsg::UpdateDownloaded(res) => {
                app.updating = false;
                match res {
                    Ok((path, sig)) => {
                        if !update::verify_file(&path, &sig) {
                            app.status_banner = Some((
                                "Downloaded installer failed verification and wasn't run.".into(),
                                true,
                            ));
                        } else {
                            let _ = std::process::Command::new(&path)
                                .args(["/SILENT", "/CLOSEAPPLICATIONS"])
                                .spawn();
                            let _ = unsafe { DestroyWindow(app.hwnd) };
                        }
                    }
                    Err(e) => {
                        app.status_banner = Some((e, true));
                    }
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
                            if window_hidden(app.hwnd) {
                                app.tray.notify("Clip ready", "Click here to trim and save it.");
                            }
                        }
                        Err(e) => {
                            if window_hidden(app.hwnd) {
                                app.tray.notify("Recording failed", &e);
                            }
                            app.status_banner = Some((e, true));
                            app.mode = AppMode::Ready;
                        }
                    }
                } else if let Ok(out) = res {
                    // Stale stop after window already moved on: clean up temp files.
                    out.clip.cleanup_temp_files();
                }
            }
            WorkerMsg::ReplaySaved(res) => {
                app.replay_saving = app.replay_saving.saturating_sub(1);
                match res {
                    Ok(out) => {
                        let busy = !matches!(app.mode, AppMode::Ready | AppMode::Settings) || app.picking;
                        app.pending_replays.push_back(out);
                        if busy {
                            let msg = "Replay saved. It opens when you're done with this clip.";
                            if window_hidden(app.hwnd) {
                                app.tray.notify("Replay saved", msg);
                            } else {
                                app.status_banner = Some((msg.into(), false));
                            }
                        }
                    }
                    Err(e) => {
                        if window_hidden(app.hwnd) {
                            app.tray.notify("Replay not saved", &e);
                        }
                        app.status_banner = Some((e, true));
                    }
                }
            }
            WorkerMsg::PreviewReady(frame) => {
                if let AppMode::Review { clip, .. } = &app.mode {
                    if frame.video_path == clip.video_path && Some(frame.tag) == active_handle(app).map(handle_tag) {
                        app.renderer.set_preview_frame(frame);
                    }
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
                    let was_cancelled = exporting
                        .as_ref()
                        .is_some_and(|j| j.signals.cancel.load(Ordering::Relaxed));
                    *exporting = None;
                    match result {
                        Ok(er) => {
                            let mut copied = false;
                            let mut copy_err = None;
                            if app.settings.auto_copy_discord {
                                match copy_file_to_clipboard(app.hwnd, &er.output_path) {
                                    Ok(()) => copied = true,
                                    Err(e) => copy_err = Some(e),
                                }
                            }
                            let name = er
                                .output_path
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("file")
                                .to_string();
                            app.status_banner = Some(match copy_err {
                                Some(e) => (format!("Exported to {name}. {e}"), true),
                                None if copied => {
                                    ("Copied to clipboard — press Ctrl+V in Discord!".to_string(), false)
                                }
                                None => (format!("Exported to {name}"), false),
                            });
                            *last_export = Some(er);
                        }
                        Err(_) if was_cancelled => {
                            app.status_banner = Some(("Export cancelled. The clip is still here.".into(), false));
                        }
                        Err(e) => {
                            app.status_banner = Some((e, true));
                        }
                    }
                }
            }
        }
    }

    // FFmpeg died mid-recording (bad monitor, encoder error...).
    let failed = match &mut app.mode {
        AppMode::Recording(rec) => rec.poll_failure().map(|e| (e, rec.elapsed_secs())),
        _ => None,
    };
    if let Some((err, elapsed)) = failed {
        let partial = match std::mem::replace(&mut app.mode, AppMode::Ready) {
            AppMode::Recording(rec) => rec.stop().ok(),
            _ => None,
        };
        need_repaint = true;
        let early = elapsed < EARLY_FAILURE_SECS;
        if let Some(out) = partial {
            if early {
                out.clip.cleanup_temp_files();
            } else {
                // Capture broke partway (UAC prompt, lock screen, driver reset): keep what was
                // recorded instead of throwing it away.
                app.status_banner = Some((format!("{err} What was recorded before that is kept."), true));
                if window_hidden(app.hwnd) {
                    app.tray.notify("Recording stopped", "Capture broke partway. Click here to keep what was recorded.");
                }
                app.mode = AppMode::Review {
                    clip: out.clip,
                    exporting: None,
                    last_export: None,
                };
                sync_timer(app);
                return need_repaint;
            }
        }
        if early && !app.record_fallbacks.is_empty() {
            // This capture path doesn't work here: quietly try the next one.
            let next = app.record_fallbacks.remove(0);
            let rest = std::mem::take(&mut app.record_fallbacks);
            start_recording_with(app, next, rest);
            if let AppMode::Recording(rec) = &app.mode {
                app.status_banner = Some((
                    format!("Switched to {} capture (the faster one failed here).", rec.plan().describe()),
                    false,
                ));
            }
        } else {
            if window_hidden(app.hwnd) {
                app.tray.notify("Recording failed", &err);
            }
            app.status_banner = Some((err, true));
            // The cached encoder may be stale (driver update, GPU switched off): probe again.
            if early {
                start_probe(app);
            }
        }
    }

    let slow = match &mut app.mode {
        AppMode::Recording(rec) => rec.check_slow().map(|f| (f, app.settings.fps)),
        _ => None,
    };
    if let Some((f, setting)) = slow {
        app.status_banner = Some((recorder::slow_message(f, setting, "Recording"), true));
        need_repaint = true;
    }

    if matches!(app.mode, AppMode::Recording(_)) {
        check_window_watch(app);
    } else {
        app.window_watch = None;
    }

    if poll_replay(app) {
        need_repaint = true;
    }
    if settle(app) {
        need_repaint = true;
    }

    match &app.mode {
        AppMode::Recording(_) => need_repaint = true,
        AppMode::Review { exporting: Some(_), .. } => need_repaint = true,
        _ => {}
    }
    sync_timer(app);
    need_repaint
}

/// Window mode records a fixed area: say so (once) if the window moves or closes.
fn check_window_watch(app: &mut AppState) {
    let Some(w) = app.window_watch.as_mut() else {
        return;
    };
    if w.warned || w.last_check.elapsed() < std::time::Duration::from_secs(1) {
        return;
    }
    w.last_check = std::time::Instant::now();
    let hwnd = HWND(w.hwnd_raw as *mut _);
    let alive = unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(hwnd)).as_bool() && !IsIconic(hwnd).as_bool() };
    let moved = !alive || window_bounds(hwnd).is_none_or(|r| r != w.rect);
    if moved {
        w.warned = true;
        app.status_banner = Some(("Window moved or closed. Still recording the original area.".into(), true));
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
            if with_app(pump).unwrap_or(false) {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }

        WM_APP_WAKE => {
            if with_app(pump).unwrap_or(false) {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }

        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let vk = wparam.0 as u32;
            if with_app(|app| key_down(app, vk)).unwrap_or(false) {
                let _ = InvalidateRect(Some(hwnd), None, false);
                LRESULT(0)
            } else {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }

        // PrintScreen only sends a key-up.
        WM_KEYUP if wparam.0 == VK_SNAPSHOT.0 as usize => {
            if with_app(|app| app.rebinding.is_some() && key_down(app, VK_SNAPSHOT.0 as u32)).unwrap_or(false) {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }

        // Alt+key while rebinding: no menu beep.
        WM_SYSCHAR if with_app(|app| app.rebinding.is_some()).unwrap_or(false) => LRESULT(0),

        WM_DISPLAYCHANGE => {
            // A screen was plugged in, unplugged or changed resolution.
            with_app(|app| {
                if !matches!(app.mode, AppMode::Recording(_)) {
                    app.monitors = enumerate_monitors();
                }
                if app.replay.is_some() {
                    // The screen Replay captures may have changed size or gone.
                    disarm_replay(app);
                    arm_replay(app);
                }
                sync_timer(app);
            });
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }

        WM_CAPTURECHANGED => {
            // Mouse capture taken away mid-drag (e.g. Alt+Tab): end the trim drag.
            with_app(|app| {
                if app.dragging != DragHandle::None {
                    app.dragging = DragHandle::None;
                    app.handle_hover = DragHandle::None;
                }
            });
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }

        WM_MOUSELEAVE => {
            let mut repaint = false;
            with_app(|app| {
                app.tracking_mouse = false;
                if app.hover_action.take().is_some() {
                    repaint = true;
                }
                if app.dragging == DragHandle::None && app.handle_hover != DragHandle::None {
                    app.handle_hover = DragHandle::None;
                    repaint = true;
                }
            });
            if repaint {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }

        WM_HOTKEY if wparam.0 as i32 == HK_SAVE_REPLAY => {
            with_app(|app| {
                if !app.picking {
                    save_replay(app);
                }
            });
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }

        WM_HOTKEY if wparam.0 as i32 == HK_TOGGLE_RECORD => {
            with_app(|app| {
                if !app.picking {
                    toggle_recording(app);
                    sync_timer(app);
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
                    if !app.tracking_mouse {
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        app.tracking_mouse = TrackMouseEvent(&mut tme).is_ok();
                    }
                    if app.dragging != DragHandle::None {
                        update_trim_drag(app, pt.x);
                        request_preview(app, PreviewKind::Drag);
                        repaint = true;
                    } else {
                        let hover = handle_at(app, pt);
                        if hover != app.handle_hover {
                            app.handle_hover = hover;
                            request_preview(app, PreviewKind::Exact);
                            repaint = true;
                        }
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
                    if app.dragging != DragHandle::None || app.handle_hover != DragHandle::None {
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
            let mut pending_pick: Option<(AudioSource, windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F)> = None;
            let mut pending_area: Option<PickKind> = None;
            with_app(|app| {
                {
                    // Check trim handles first
                    if let Some(lh) = app.layout.trim_left_handle {
                        if point_in_rect(pt, expand_rect(lh, 6.0)) {
                            app.dragging = DragHandle::TrimStart;
                            request_preview(app, PreviewKind::Exact);
                            SetCapture(hwnd);
                            repaint = true;
                            return;
                        }
                    }
                    if let Some(rh) = app.layout.trim_right_handle {
                        if point_in_rect(pt, expand_rect(rh, 6.0)) {
                            app.dragging = DragHandle::TrimEnd;
                            request_preview(app, PreviewKind::Exact);
                            SetCapture(hwnd);
                            repaint = true;
                            return;
                        }
                    }
                    // Check buttons/toggles
                    let hit = app.layout.hits.iter().rev().find(|h| point_in_rect(pt, h.rect)).copied();
                    if let Some(hit) = hit {
                        let action = hit.action;
                        let source = match action {
                            ActionId::PickSysDevice => Some(AudioSource::SystemLoopback),
                            ActionId::PickMicDevice => Some(AudioSource::Microphone),
                            _ => None,
                        };
                        let pick = match action {
                            ActionId::PickWindow => Some(PickKind::Window),
                            ActionId::PickRegion => Some(PickKind::Region),
                            // Switching to a mode with nothing picked yet opens the picker.
                            ActionId::SetModeWindow if app.window_target.is_none() => Some(PickKind::Window),
                            ActionId::SetModeRegion if app.settings.last_region.is_none() => Some(PickKind::Region),
                            _ => None,
                        };
                        if let Some(kind) = pick {
                            // Don't switch mode yet: run_area_picker sets capture_mode on pick
                            // and keeps the previous mode (and Instant Replay) intact on cancel.
                            pending_area = Some(kind);
                            return;
                        }
                        if let Some(src) = source {
                            // The menu pumps messages: show it after releasing the state borrow.
                            if app.rebinding.is_some() {
                                cancel_rebind(app);
                            }
                            pending_pick = Some((src, hit.rect));
                            return;
                        }
                        if action == ActionId::NewRecording {
                            if let Some(q) = discard_warning(app, false) {
                                // Ask after releasing the state borrow (MessageBox pumps messages).
                                pending_confirm = Some(q);
                                return;
                            }
                        }
                        handle_action(app, action);
                        sync_timer(app);
                        repaint = true;
                    }
                }
            });
            if let Some((src, anchor)) = pending_pick {
                run_device_menu(hwnd, src, anchor);
                repaint = true;
            }
            if let Some(kind) = pending_area {
                run_area_picker(hwnd, kind);
                repaint = true;
            }
            if let Some(q) = pending_confirm {
                if confirm(hwnd, q) {
                    with_app(|app| {
                        handle_action(app, ActionId::NewRecording);
                        sync_timer(app);
                    });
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
                        // Keep showing the handle's frame (now the exact one) only if the
                        // pointer is still on it; let go elsewhere hides the pop-up.
                        let dragged = app.dragging;
                        app.dragging = DragHandle::None;
                        app.handle_hover = handle_at(app, mouse_dip(hwnd, lparam));
                        let _ = ReleaseCapture();
                        if app.handle_hover == dragged {
                            request_preview(app, PreviewKind::Exact);
                        }
                        let _ = InvalidateRect(Some(hwnd), None, false);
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

                    let sys_label = device_label(&app.sys_devices, &app.settings.sys_audio_device_id);
                    let mic_label = device_label(&app.mic_devices, &app.settings.mic_device_id);
                    let view = match &app.mode {
                        AppMode::Ready => AppView::Ready,
                        AppMode::Settings => AppView::Settings {
                            rebinding: app.rebinding,
                            sys_device: &sys_label,
                            mic_device: &mic_label,
                        },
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
                            exporting: exporting.as_ref().map(|j| ExportView {
                                preset: j.preset,
                                progress: f32::from_bits(j.signals.progress.load(Ordering::Relaxed)),
                                attempt: j.signals.attempt.load(Ordering::Relaxed),
                                cancelling: j.signals.cancel.load(Ordering::Relaxed),
                            }),
                            last_export: last_export.as_ref(),
                        },
                    };

                    let banner = app
                        .status_banner
                        .as_ref()
                        .map(|(m, e)| (m.as_str(), *e));

                    // Badge: how recording encodes right now / will encode on the chosen screen.
                    let encoder_badge = match &app.mode {
                        AppMode::Recording(rec) => Some(rec.plan().describe()),
                        _ if app.encoder.is_none() => None,
                        _ => plans_for(app, &badge_monitor(app)).first().map(|p| p.describe()),
                    };
                    let snap = UiSnapshot {
                        settings: &app.settings,
                        monitors: &app.monitors,
                        window_target: app.window_target.as_ref().map(|t| t.title.as_str()),
                        encoder_badge,
                        ffmpeg_found: app.ffmpeg.is_some(),
                        installing_ffmpeg: app.installing_ffmpeg,
                        view,
                        hover_action: app.hover_action,
                        status_banner: banner,
                        trim_preview: active_handle(app),
                        replay_on: app.replay.is_some(),
                    };
                    app.layout = app.renderer.render(hwnd, &snap);
                }
            });
            let _ = ValidateRect(Some(hwnd), None);
            LRESULT(0)
        }

        WM_APP_QUIT => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }

        WM_CLOSE => {
            // "Hide to tray when closing": nothing is lost, the recording/clip stays.
            let hidden = with_app(|app| {
                if (app.settings.minimize_to_tray || app.replay.is_some()) && app.tray.is_added() {
                    hide_to_tray(app);
                    true
                } else {
                    false
                }
            });
            if hidden != Some(true) {
                // Closing used to silently throw away a recording in progress or an unsaved clip.
                quit(hwnd);
            }
            LRESULT(0)
        }

        WM_ACTIVATE => {
            if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE {
                with_app(|app| {
                    app.deactivated_at = Some(std::time::Instant::now());
                    if app.rebinding.is_some() {
                        cancel_rebind(app);
                    }
                });
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }

        WM_APP_TRAY => {
            if with_app(|app| app.picking).unwrap_or(false) {
                return LRESULT(0);
            }
            let event = (lparam.0 & 0xFFFF) as u32;
            match event {
                NIN_SELECT | NIN_KEYSELECT => {
                    with_app(toggle_from_tray);
                }
                NIN_BALLOONUSERCLICK => show_and_focus(hwnd),
                WM_CONTEXTMENU => {
                    let x = (wparam.0 & 0xFFFF) as i16 as i32;
                    let y = ((wparam.0 >> 16) & 0xFFFF) as i16 as i32;
                    match run_tray_menu(hwnd, x, y) {
                        IDM_OPEN => show_and_focus(hwnd),
                        IDM_TOGGLE_REC => {
                            with_app(|app| {
                                toggle_recording(app);
                                sync_timer(app);
                            });
                        }
                        IDM_OPEN_FOLDER => {
                            with_app(|app| handle_action(app, ActionId::OpenFolder));
                        }
                        IDM_CLOSE_TO_TRAY => {
                            with_app(|app| {
                                app.settings.minimize_to_tray = !app.settings.minimize_to_tray;
                                app.settings.save();
                            });
                        }
                        IDM_START_HIDDEN => {
                            with_app(|app| {
                                app.settings.start_minimized = !app.settings.start_minimized;
                                app.settings.save();
                            });
                        }
                        IDM_REPLAY => {
                            with_app(|app| handle_action(app, ActionId::ToggleReplay));
                        }
                        IDM_SAVE_REPLAY => {
                            with_app(save_replay);
                        }
                        IDM_UPDATE => {
                            with_app(trigger_update_action);
                        }
                        IDM_QUIT => quit(hwnd),
                        _ => {}
                    }
                }
                _ => {}
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }

        WM_DPICHANGED => {
            // Moved to a monitor with different scaling: use Windows' suggested size and DPI.
            let dpi = (wparam.0 & 0xFFFF) as u32;
            let r = &*(lparam.0 as *const RECT);
            with_app(|app| {
                app.renderer.set_dpi(dpi);
                app.tray.refresh_dpi();
            });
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
                    if let Some(r) = app.replay {
                        r.stop();
                    }
                    for p in &app.pending_replays {
                        p.clip.cleanup_temp_files();
                    }
                    if let Some(mut p) = app.preview {
                        p.reset(); // its FFmpeg may have the clip open
                    }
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
                        AppMode::Ready | AppMode::Settings | AppMode::Stopping => {}
                    }
                    finish_workers(app.workers, &app.rx);
                    replay::wipe_all();
                }
            });
            PostQuitMessage(0);
            LRESULT(0)
        }

        _ if crate::tray::is_taskbar_created(msg) => {
            // Explorer restarted (or the DPI changed): the tray icon has to be added again.
            with_app(|app| {
                app.tray.add();
            });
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

/// The trim handle whose frame the Review screen shows: the dragged one, else the hovered one.
fn active_handle(app: &AppState) -> Option<DragHandle> {
    if !matches!(app.mode, AppMode::Review { .. }) {
        return None;
    }
    match (app.dragging, app.handle_hover) {
        (DragHandle::None, DragHandle::None) => None,
        (DragHandle::None, h) => Some(h),
        (d, _) => Some(d),
    }
}

fn handle_tag(h: DragHandle) -> u32 {
    match h {
        DragHandle::TrimEnd => 1,
        _ => 0,
    }
}

/// Which trim handle (if any) is under `pt`.
fn handle_at(app: &AppState, pt: Point2F) -> DragHandle {
    if !matches!(app.mode, AppMode::Review { .. }) {
        return DragHandle::None;
    }
    let hit = |r: Option<windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F>| {
        r.is_some_and(|r| point_in_rect(pt, expand_rect(r, 6.0)))
    };
    if hit(app.layout.trim_left_handle) {
        DragHandle::TrimStart
    } else if hit(app.layout.trim_right_handle) {
        DragHandle::TrimEnd
    } else {
        DragHandle::None
    }
}

/// Ask for the frame at the active trim handle, sized for the pop-up at this window's DPI.
fn request_preview(app: &mut AppState, kind: PreviewKind) {
    let Some(which) = active_handle(app) else {
        return;
    };
    let AppMode::Review { clip, .. } = &app.mode else {
        return;
    };
    let time = match which {
        DragHandle::TrimStart => clip.trim_start,
        // The very last timestamp has no frame after it: step back a little.
        _ => (clip.trim_end - 0.05).max(0.0),
    };
    let scale = unsafe { GetDpiForWindow(app.hwnd) }.max(96) as f32 / 96.0;
    let (width, height) = fit_size(clip.width, clip.height, ui::PREVIEW_MAX_W * scale, ui::PREVIEW_MAX_H * scale);
    let req = PreviewRequest {
        video_path: clip.video_path.clone(),
        time,
        kind,
        width,
        height,
        tag: handle_tag(which),
    };
    if app.renderer.preview_tag() != Some(req.tag) {
        // The other handle's picture would show under this one's time until FFmpeg is done.
        app.renderer.clear_preview();
    }
    if let Some(p) = app.preview.as_mut() {
        p.request(req);
    }
}

fn handle_action(app: &mut AppState, action: ActionId) {
    // Clicking anything else while waiting for a hotkey cancels the rebind.
    if let Some(t) = app.rebinding {
        cancel_rebind(app);
        let same = match t {
            HotkeyTarget::Record => action == ActionId::RebindRecordHotkey,
            HotkeyTarget::Replay => action == ActionId::RebindReplayHotkey,
        };
        if same {
            return;
        }
    }
    match action {
        ActionId::OpenSettings => {
            if matches!(app.mode, AppMode::Ready) {
                app.sys_devices = enumerate_audio_devices(AudioSource::SystemLoopback);
                app.mic_devices = enumerate_audio_devices(AudioSource::Microphone);
                app.mode = AppMode::Settings;
                app.status_banner = None;
                app.hover_action = None;
            }
        }
        ActionId::CloseSettings => {
            if matches!(app.mode, AppMode::Settings) {
                app.mode = AppMode::Ready;
                app.hover_action = None;
            }
        }
        ActionId::RebindRecordHotkey | ActionId::RebindReplayHotkey => {
            let t = if action == ActionId::RebindRecordHotkey { HotkeyTarget::Record } else { HotkeyTarget::Replay };
            hotkeys::unregister(app.hwnd, hotkey_id(t));
            app.rebinding = Some(t);
            app.status_banner = None;
        }
        ActionId::CycleReplaySeconds => {
            let c = settings::REPLAY_CHOICES;
            let i = c.iter().position(|&v| v == app.settings.replay_seconds).map_or(1, |i| (i + 1) % c.len());
            app.settings.replay_seconds = c[i];
            app.settings.save();
        }
        ActionId::ToggleReplay => {
            if matches!(app.mode, AppMode::Recording(_) | AppMode::Stopping) {
                // One capture at a time: decide now, start it once this recording is done.
                app.replay_resume = !app.replay_resume;
                let msg = if app.replay_resume {
                    "Instant Replay turns on when this recording ends."
                } else {
                    "Instant Replay stays off."
                };
                app.status_banner = Some((msg.into(), false));
            } else if app.replay.is_some() {
                disarm_replay(app);
                app.replay_resume = false;
                app.status_banner = Some(("Instant Replay is off.".into(), false));
            } else {
                arm_replay(app);
            }
        }
        // Handled in WM_LBUTTONDOWN (the menu must run outside the state borrow).
        ActionId::PickSysDevice | ActionId::PickMicDevice | ActionId::PickWindow | ActionId::PickRegion => {}
        ActionId::SetModeMonitor | ActionId::SetModeWindow | ActionId::SetModeRegion => {
            app.settings.capture_mode = match action {
                ActionId::SetModeWindow => CaptureMode::Window,
                ActionId::SetModeRegion => CaptureMode::Region,
                _ => CaptureMode::Monitor,
            };
            app.settings.save();
        }
        ActionId::ToggleCloseToTray => {
            app.settings.minimize_to_tray = !app.settings.minimize_to_tray;
            app.settings.save();
        }
        ActionId::ToggleStartHidden => {
            app.settings.start_minimized = !app.settings.start_minimized;
            app.settings.save();
        }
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
        ActionId::InstallFfmpeg => {
            if !app.installing_ffmpeg {
                app.installing_ffmpeg = true;
                app.status_banner = Some(("Installing FFmpeg via WinGet (takes ~30-60 s)...".into(), false));
                let tx = app.tx.clone();
                let hwnd_raw = app.hwnd.0 as isize;
                let _ = thread::Builder::new().name("install-ffmpeg".into()).spawn(move || {
                    let res = crate::util::install_ffmpeg_via_winget();
                    let _ = tx.send(WorkerMsg::FfmpegInstalled(res));
                    wake_ui(hwnd_raw);
                });
            }
        }
        ActionId::StopRecording => stop_recording(app),
        ActionId::ResetTrim => {
            if let AppMode::Review { clip, .. } = &mut app.mode {
                clip.trim_start = 0.0;
                clip.trim_end = clip.duration;
                clip.auto_trimmed = false;
            }
            request_preview(app, PreviewKind::Exact);
        }
        ActionId::ExportDiscordFree => start_export(app, ExportPreset::DiscordFree),
        ActionId::ExportDiscordNitro => start_export(app, ExportPreset::DiscordNitro),
        ActionId::ExportFullQuality => start_export(app, ExportPreset::FullQuality),
        ActionId::CancelExport => {
            if let AppMode::Review {
                exporting: Some(job),
                ..
            } = &app.mode
            {
                job.signals.cancel.store(true, Ordering::SeqCst);
            }
        }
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
            if let Some(p) = app.preview.as_mut() {
                p.reset(); // its FFmpeg may have the clip open
            }
            if let AppMode::Review { clip, exporting, .. } = prev {
                if let Some(job) = exporting {
                    // Signal cancellation; the export worker kills FFmpeg and deletes temp files
                    // safely once file handles are closed.
                    job.discard.store(true, Ordering::SeqCst);
                    job.signals.cancel.store(true, Ordering::SeqCst);
                } else {
                    clip.cleanup_temp_files();
                }
            }
            app.status_banner = None;
            app.hover_action = None;
            app.handle_hover = DragHandle::None;
            app.renderer.clear_preview();
        }
    }
    settle(app);
}

/// The record hotkey: start from Ready (or Settings), stop while recording.
fn toggle_recording(app: &mut AppState) {
    match &app.mode {
        AppMode::Settings => {
            app.mode = AppMode::Ready;
            start_recording(app);
        }
        AppMode::Ready => start_recording(app),
        AppMode::Recording(_) => stop_recording(app),
        AppMode::Stopping | AppMode::Review { .. } => {}
    }
}

fn hotkey_id(t: HotkeyTarget) -> i32 {
    match t {
        HotkeyTarget::Record => HK_TOGGLE_RECORD,
        HotkeyTarget::Replay => HK_SAVE_REPLAY,
    }
}

fn hotkey_of(settings: &Settings, t: HotkeyTarget) -> Hotkey {
    match t {
        HotkeyTarget::Record => settings.record_hotkey,
        HotkeyTarget::Replay => settings.replay_hotkey,
    }
}

/// Whether the hotkey should be registered right now (Save Replay only while Replay is on).
fn hotkey_active(app: &AppState, t: HotkeyTarget) -> bool {
    t == HotkeyTarget::Record || app.replay.is_some()
}

/// Stop waiting for a new hotkey and put the old one back.
fn cancel_rebind(app: &mut AppState) {
    let Some(t) = app.rebinding.take() else {
        return;
    };
    let hk = hotkey_of(&app.settings, t);
    if hotkey_active(app, t) && !hotkeys::register(app.hwnd, hotkey_id(t), hk) {
        app.status_banner = Some((format!("{} is taken by another app.", hotkeys::label(hk)), true));
    }
}

/// Keys without Ctrl/Alt/Shift/Win that are safe to take over system-wide.
fn ok_without_modifier(vk: u32) -> bool {
    matches!(vk, 0x70..=0x87 | 0x2C | 0x13 | 0x91 | 0x2D)
}

/// Keyboard input to the window. Returns whether it was used.
fn key_down(app: &mut AppState, vk: u32) -> bool {
    let Some(target) = app.rebinding else {
        if vk == VK_ESCAPE.0 as u32 {
            let action = if matches!(app.mode, AppMode::Settings) {
                ActionId::CloseSettings
            } else {
                ActionId::CancelExport
            };
            handle_action(app, action);
            return true;
        }
        return false;
    };
    if vk == VK_ESCAPE.0 as u32 {
        cancel_rebind(app);
        return true;
    }
    if hotkeys::is_modifier_key(vk) {
        return true; // wait for the real key
    }
    let id = hotkey_id(target);
    let set = |settings: &mut Settings, hk: Hotkey| match target {
        HotkeyTarget::Record => settings.record_hotkey = hk,
        HotkeyTarget::Replay => settings.replay_hotkey = hk,
    };
    if vk == VK_BACK.0 as u32 || vk == VK_DELETE.0 as u32 {
        app.rebinding = None;
        set(&mut app.settings, Hotkey::NONE);
        app.settings.save();
        hotkeys::unregister(app.hwnd, id);
        let msg = match target {
            HotkeyTarget::Record => "No hotkey now. Use the Start button or the tray menu.",
            HotkeyTarget::Replay => "No replay hotkey now. Save replays from the tray menu.",
        };
        app.status_banner = Some((msg.into(), false));
        return true;
    }
    let hk = hotkeys::from_key_press(vk);
    let name = hotkeys::label(hk);
    let other = match target {
        HotkeyTarget::Record => app.settings.replay_hotkey,
        HotkeyTarget::Replay => app.settings.record_hotkey,
    };
    let problem = if hk.modifiers == 0 && !ok_without_modifier(vk) {
        Some(format!(
            "{name} on its own would stop working in every other app. Add Ctrl, Alt or Shift."
        ))
    } else if hk.modifiers == MOD_ALT.0 && vk == VK_F4.0 as u32 {
        Some("Alt+F4 closes windows. Pick another combo.".into())
    } else if hk == other {
        Some(format!("{name} is already the other hotkey. Pick a different one."))
    } else if !hotkeys::register(app.hwnd, id, hk) {
        Some(format!("{name} is taken by another app or by Windows. Try another."))
    } else {
        None
    };
    match problem {
        Some(msg) => {
            // Keep waiting so the user can just press another combo.
            hotkeys::unregister(app.hwnd, id);
            app.status_banner = Some((msg, true));
        }
        None => {
            if !hotkey_active(app, target) {
                // It's free; it gets registered when Instant Replay is turned on.
                hotkeys::unregister(app.hwnd, id);
            }
            app.rebinding = None;
            set(&mut app.settings, hk);
            app.settings.save();
            app.status_banner = Some((format!("Hotkey set to {name}."), false));
        }
    }
    true
}

fn device_label(list: &[AudioDeviceInfo], id: &Option<String>) -> String {
    match id {
        None => "Windows default".into(),
        Some(id) => list
            .iter()
            .find(|d| &d.id == id)
            .map(|d| d.name.clone())
            .unwrap_or_else(|| "Not connected (default is used)".into()),
    }
}

/// Pop up the device list under `anchor` (a button, in DIPs) and save the choice.
/// Must be called while the app state is NOT borrowed (the menu pumps messages).
fn run_device_menu(hwnd: HWND, source: AudioSource, anchor: windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F) {
    const ID_DEFAULT: usize = 1;
    const ID_FIRST: usize = 100;
    // Read fresh so a headset plugged in just now shows up.
    let devices = enumerate_audio_devices(source);
    let Some(current) = with_app(|app| match source {
        AudioSource::SystemLoopback => app.settings.sys_audio_device_id.clone(),
        AudioSource::Microphone => app.settings.mic_device_id.clone(),
    }) else {
        return;
    };
    let cmd = unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        let flags = |on: bool| if on { MF_STRING | MF_CHECKED } else { MF_STRING };
        let _ = AppendMenuW(menu, flags(current.is_none()), ID_DEFAULT, w!("Windows default"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        if devices.is_empty() {
            let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, w!("No devices found"));
        }
        // Menus treat '&' as an underline marker.
        let names: Vec<Vec<u16>> = devices
            .iter()
            .map(|d| crate::util::wide(&d.name.replace('&', "&&")))
            .collect();
        for (i, (d, name)) in devices.iter().zip(&names).enumerate() {
            let on = current.as_deref() == Some(d.id.as_str());
            let _ = AppendMenuW(menu, flags(on), ID_FIRST + i, PCWSTR(name.as_ptr()));
        }
        if current.is_some() && !devices.iter().any(|d| Some(&d.id) == current.as_ref()) {
            let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, w!("(Your chosen device isn't connected)"));
        }
        let dpi = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
        let mut pt = windows::Win32::Foundation::POINT {
            x: (anchor.left * dpi) as i32,
            y: (anchor.bottom * dpi) as i32,
        };
        let _ = ClientToScreen(hwnd, &mut pt);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_LEFTALIGN | TPM_TOPALIGN,
            pt.x,
            pt.y,
            None,
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
        cmd.0 as usize
    };
    let chosen = match cmd {
        ID_DEFAULT => Some(None),
        n if n >= ID_FIRST => devices.get(n - ID_FIRST).map(|d| Some(d.id.clone())),
        _ => None,
    };
    with_app(|app| {
        if let Some(id) = chosen {
            match source {
                AudioSource::SystemLoopback => app.settings.sys_audio_device_id = id,
                AudioSource::Microphone => app.settings.mic_device_id = id,
            }
            app.settings.save();
        }
        match source {
            AudioSource::SystemLoopback => app.sys_devices = devices,
            AudioSource::Microphone => app.mic_devices = devices,
        }
        settle(app);
    });
}

fn start_recording(app: &mut AppState) {
    if app.ffmpeg.is_none() {
        app.status_banner = Some(("FFmpeg is required to record.".into(), true));
        return;
    }
    // Screens may have been plugged in or out since the list was read.
    app.monitors = enumerate_monitors();
    if app.settings.monitor_index >= app.monitors.len() {
        app.settings.monitor_index = 0;
    }
    let spec = match resolve_spec(app) {
        Ok(spec) => spec,
        Err(e) => {
            if window_hidden(app.hwnd) {
                app.tray.notify("Can't start recording", &e);
            }
            app.status_banner = Some((e, true));
            return;
        }
    };
    app.window_watch = match (&app.window_target, app.settings.capture_mode) {
        (Some(t), CaptureMode::Window) => window_bounds(t.hwnd()).map(|rect| WindowWatch {
            hwnd_raw: t.hwnd_raw,
            rect,
            last_check: std::time::Instant::now(),
            warned: false,
        }),
        _ => None,
    };
    if app.replay.is_some() {
        // One capture at a time: Replay comes back on afterwards (see `settle`).
        disarm_replay(app);
        app.replay_resume = true;
    }
    let mut plans = plans_for(app, &spec.plan_monitor());
    app.record_spec = Some(spec);
    let first = plans.remove(0);
    start_recording_with(app, first, plans);
}

/// Start recording with `plan`; `fallbacks` are tried in order if it fails straight away.
fn start_recording_with(app: &mut AppState, plan: CapturePlan, mut fallbacks: Vec<CapturePlan>) {
    let Some(ffmpeg) = app.ffmpeg.clone() else {
        return;
    };
    let Some(spec) = app.record_spec.clone() else {
        return;
    };
    let mut plan = plan;
    loop {
        match ActiveRecording::start(&ffmpeg, plan, &spec, &app.settings, app.hwnd) {
            Ok(rec) => {
                app.status_banner = None;
                app.hover_action = None;
                app.record_fallbacks = fallbacks;
                app.mode = AppMode::Recording(rec);
                return;
            }
            Err(e) if fallbacks.is_empty() => {
                app.status_banner = Some((e, true));
                return;
            }
            Err(_) => plan = fallbacks.remove(0),
        }
    }
}

/// The capture settings Replay depends on; a change means Replay restarts with them.
fn replay_config(app: &AppState) -> String {
    let s = &app.settings;
    format!(
        "{:?}|{}|{:?}|{}|{:?}|{}|{}|{:?}|{:?}|{:?}|{}|{:?}|{}|{:?}|{}|{}",
        s.capture_mode,
        s.monitor_index,
        s.resolution,
        s.fps,
        s.quality,
        s.capture_system_audio,
        s.capture_mic,
        s.sys_audio_device_id,
        s.mic_device_id,
        s.last_region,
        s.replay_seconds,
        app.window_target.as_ref().map(|t| t.hwnd_raw),
        app.monitors.len(),
        app.encoder,
        app.qsv_ok,
        // Another app opening the mic (a call starting) can change the best capture plan.
        mic_use::mic_in_use()
    )
}

/// Turn Instant Replay on with the current capture settings.
fn arm_replay(app: &mut AppState) {
    let Some(ffmpeg) = app.ffmpeg.clone() else {
        app.status_banner = Some(("FFmpeg is required for Instant Replay.".into(), true));
        return;
    };
    app.monitors = enumerate_monitors();
    if app.settings.monitor_index >= app.monitors.len() {
        app.settings.monitor_index = 0;
    }
    let spec = match resolve_spec(app) {
        Ok(s) => s,
        Err(e) => {
            app.status_banner = Some((format!("Instant Replay: {e}"), true));
            return;
        }
    };
    let mut plans = plans_for(app, &spec.plan_monitor());
    let mut last_err = String::new();
    while !plans.is_empty() {
        let plan = plans.remove(0);
        match ReplayBuffer::start(&ffmpeg, plan, &spec, &app.settings) {
            Ok(r) => {
                let problems = r.audio_problems().join(" ");
                app.replay = Some(r);
                app.replay_fallbacks = plans;
                app.record_spec = Some(spec);
                app.replay_config = replay_config(app);
                app.replay_resume = false;
                let hk = app.settings.replay_hotkey;
                let secs = app.settings.replay_seconds;
                app.status_banner = Some(if !hk.is_none() && !hotkeys::register(app.hwnd, HK_SAVE_REPLAY, hk) {
                    (
                        format!("Instant Replay is on, but {} is taken by another app. Pick another key in Settings, or save from the tray menu.", hotkeys::label(hk)),
                        true,
                    )
                } else if !problems.is_empty() {
                    (format!("Instant Replay is on without some audio. {problems}"), true)
                } else if hk.is_none() {
                    (format!("Instant Replay is on: keeping the last {secs} s. Save it from the tray menu."), false)
                } else {
                    (format!("Instant Replay is on: press {} to save the last {secs} s.", hotkeys::label(hk)), false)
                });
                return;
            }
            Err(e) => last_err = e,
        }
    }
    app.status_banner = Some((format!("Instant Replay couldn't start. {last_err}"), true));
}

/// Turn Instant Replay off (stops FFmpeg and deletes the buffer in the background).
fn disarm_replay(app: &mut AppState) {
    hotkeys::unregister(app.hwnd, HK_SAVE_REPLAY);
    if let Some(r) = app.replay.take() {
        let handle = thread::spawn(move || r.stop());
        app.workers.push(Worker { handle, cancel: None });
    }
    app.replay_fallbacks.clear();
}

/// Save what Instant Replay holds right now (runs in the background).
fn save_replay(app: &mut AppState) {
    let Some(r) = app.replay.as_ref() else {
        return;
    };
    let pressed_at = std::time::Instant::now();
    let fg = unsafe { GetForegroundWindow() };
    let title = if fg == app.hwnd || fg.0.is_null() {
        None
    } else {
        Some(capture_target::window_title(fg)).filter(|t| !t.is_empty())
    };
    let job = r.saver(pressed_at, title);
    let secs = r.seconds();
    app.replay_saving += 1;
    if !window_hidden(app.hwnd) {
        app.status_banner = Some((format!("Saving the last {secs} s..."), false));
    }
    let tx = app.tx.clone();
    let hwnd_raw = app.hwnd.0 as isize;
    let handle = thread::spawn(move || {
        let _ = tx.send(WorkerMsg::ReplaySaved(job()));
        wake_ui(hwnd_raw);
    });
    app.workers.push(Worker { handle, cancel: None });
}

/// Replay's FFmpeg quit by itself: try the next capture plan, or turn Replay off and say why.
/// Returns whether to repaint.
fn poll_replay(app: &mut AppState) -> bool {
    let failed = match app.replay.as_mut() {
        Some(r) => r.poll_failure().map(|e| (e, r.elapsed_secs())),
        None => return false,
    };
    let Some((err, elapsed)) = failed else {
        if let Some((f, setting)) = app.replay.as_mut().and_then(|r| r.check_slow()) {
            app.status_banner = Some((recorder::slow_message(f, setting, "Instant Replay"), true));
            return true;
        }
        return false;
    };
    let mut fallbacks = std::mem::take(&mut app.replay_fallbacks);
    disarm_replay(app);
    if elapsed < EARLY_FAILURE_SECS && !fallbacks.is_empty() {
        if let (Some(ffmpeg), Some(spec)) = (app.ffmpeg.clone(), app.record_spec.clone()) {
            while !fallbacks.is_empty() {
                let plan = fallbacks.remove(0);
                if let Ok(r) = ReplayBuffer::start(&ffmpeg, plan, &spec, &app.settings) {
                    app.replay = Some(r);
                    app.replay_fallbacks = fallbacks;
                    app.replay_config = replay_config(app);
                    if !app.settings.replay_hotkey.is_none() {
                        hotkeys::register(app.hwnd, HK_SAVE_REPLAY, app.settings.replay_hotkey);
                    }
                    return true;
                }
            }
        }
    }
    if window_hidden(app.hwnd) {
        app.tray.notify("Instant Replay stopped", &err);
    }
    app.status_banner = Some((err, true));
    true
}

/// Bring state in line after anything changed: open a waiting replay on the Review screen,
/// turn Replay back on after a manual recording, restart it when capture settings changed.
/// Returns whether to repaint.
fn settle(app: &mut AppState) -> bool {
    let mut changed = false;
    let idle = matches!(app.mode, AppMode::Ready | AppMode::Settings) && !app.picking && app.rebinding.is_none();
    if idle {
        if let Some(out) = app.pending_replays.pop_front() {
            let secs = out.clip.trim_end - out.clip.trim_start;
            let mut msg = format!("Saved the last {secs:.0} s. Trim it, then save it for Discord.");
            for w in &out.warnings {
                msg.push(' ');
                msg.push_str(w);
            }
            if window_hidden(app.hwnd) {
                app.tray.notify("Replay saved", "Click here to trim and share it.");
            }
            app.status_banner = Some((msg, !out.warnings.is_empty()));
            app.hover_action = None;
            app.mode = AppMode::Review {
                clip: out.clip,
                exporting: None,
                last_export: None,
            };
            changed = true;
        }
    }
    let idle = matches!(app.mode, AppMode::Ready | AppMode::Settings | AppMode::Review { .. }) && !app.picking;
    if idle && app.replay_resume && app.replay.is_none() {
        let banner = app.status_banner.take();
        arm_replay(app);
        if app.replay.is_some() {
            // Keep whatever the screen was saying (e.g. a finished export).
            app.status_banner = banner;
        }
        app.replay_resume = false;
        changed = true;
    }
    if app.replay.is_some() && matches!(app.mode, AppMode::Ready | AppMode::Settings) && replay_config(app) != app.replay_config {
        disarm_replay(app);
        arm_replay(app);
        changed = true;
    }
    sync_timer(app);
    changed
}

fn stop_recording(app: &mut AppState) {
    let prev = std::mem::replace(&mut app.mode, AppMode::Stopping);
    if let AppMode::Recording(rec) = prev {
        app.hover_action = None;
        let tx = app.tx.clone();
        let hwnd_raw = app.hwnd.0 as isize;
        let handle = thread::spawn(move || {
            let res = rec.stop();
            let _ = tx.send(WorkerMsg::RecordingStopped(res));
            wake_ui(hwnd_raw);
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
        let signals = ExportSignals {
            progress: Arc::new(AtomicU32::new(0)),
            cancel: Arc::new(AtomicBool::new(false)),
            attempt: Arc::new(AtomicU32::new(1)),
        };
        let discard = Arc::new(AtomicBool::new(false));
        *exporting = Some(ExportJob {
            id: export_id,
            preset,
            signals: signals.clone(),
            discard: discard.clone(),
        });
        app.status_banner = None;

        let clip_clone = clip.clone();
        let worker_flags = (signals.cancel.clone(), discard.clone());
        let hwnd_raw = app.hwnd.0 as isize;
        let handle = thread::spawn(move || {
            let result = run_export(&ffmpeg, enc, &clip_clone, &save_dir, preset, &signals);
            if discard.load(Ordering::Relaxed) {
                clip_clone.cleanup_temp_files();
            }
            let _ = tx.send(WorkerMsg::ExportFinished {
                id: export_id,
                result,
            });
            wake_ui(hwnd_raw);
        });
        app.workers.push(Worker {
            handle,
            cancel: Some(worker_flags),
        });
    }
}
