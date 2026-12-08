# Screen Recorder v2 — Full Upgrade Architecture

> **Audience:** Implementation blueprint for Claude (or any engineer) to review and implement in 5 independent phases.
> **Baseline:** `master` @ `1f34e88` (plus QSV Direct zero-copy in `recorder.rs`).
> **Status (2026-12-08):** All five phases built (see §2.4, §3.4, §4.5, §5.4, §6.8). Reviewed by Claude (`architecture-v2-review.md`, all points applied) and edited by Gemini. The §6.7 spike changed §6.2/§6.4 (CSV list + `-reset_timestamps 1`); Gemini hasn't reviewed that change. Tim chose to keep this version as is without another Gemini round.
> **Next:** build Phase 1 → 4 in order. Run the §6.7 clap test (check 3) as soon as the Phase 5 `AudioRing` exists, before building the rest of Replay.
>
> **Constraints:** Pure native Rust + Win32 + Direct2D + DirectWrite (`windows = "0.62"`), **no new external crates** (offline-cached `windows 0.62`, `serde`, `serde_json`, `chrono` only), release binary kept tiny (< ~700 KB), 0 clippy warnings (`cargo clippy --release -- -D warnings`).

---

## 1. Cross-Cutting Invariants & UI Structure

Before touching individual features, preserve every invariant established in v1:
- **Per-Monitor V2 DPI:** All D2D coordinates are in 96-DPI DIPs; all DXGI / `DWMWA_EXTENDED_FRAME_BOUNDS` / `GetCursorPos` coordinates are in **physical pixels**. Never mix them.
- **No GPU wake on startup:** Keep cached encoder + QSV probe in `settings.json`. Instant Replay is **never** armed automatically on launch (see §6.5), so startup stays GPU-free.
- **Multi-GPU rule:** Only pass `-init_hw_device d3d11va=sr:{adapter_idx} -filter_hw_device sr` when `monitor.adapter_idx != 0`.
- **Zero idle CPU:** `TIMER_UI` (30 Hz) only runs during `Recording`, `Review { exporting: Some(_) }`, or an in-flight preview request. The `Replay Armed` pill is **static** (no animation). **Deliberate exception:** while Replay is armed, FFmpeg + the WASAPI ring threads run continuously — that is the feature, and the user turns it on explicitly.
- **Physical pixels in the overlay:** `overlay.rs` works only in physical pixels (`UpdateLayeredWindow`, `GetCursorPos`, DWM bounds), never DIPs.
- **Re-entrancy & Cleanup:** Keep `with_app` (`try_borrow_mut`), `kill_with_app` Job Object on **every** spawned FFmpeg child (including preview and replay), and temp-file cleanup on discard/close.

### UI Scaling Strategy (Preventing Window Bloat)
The current window is `470 × 600` logical DIPs. Fitting all 5 upgrades onto a single `Ready` screen would overflow. Solve this cleanly:
1. **Header bar:** Add a compact `⚙` (Settings) icon button next to `Clips`. Clicking toggles `AppMode::Settings` (returning to `AppMode::Ready` on Back / Esc).
2. **`Ready` screen stays focused on recording:**
   - **Capture Card:** Mode segmented pill (`Monitor` | `Window` | `Region`) + target selector button (`Monitor: Display 1...` / `Pick Window...` / `Select Region...`) + 3-column `Res` / `FPS` / `Quality` row.
   - **Audio Card:** `System Audio` + `Microphone` toggles (each showing a subtle muted device subtitle or right-side chevron to pick device via native popup menu, or configured in Settings).
   - **Smart Workflow Card:** `Auto-Cut Alt+Tab`, `Hide Recorder`, `Auto-Copy (Ctrl+V)`, and `Instant Replay (30s)` toggle + live status pill (`Replay Armed · F10`).
   - **Bottom CTA:** `Start Recording (<hotkey>)`.
   - Bump `LOGICAL_H` modestly from `600` → `640` (gives comfortable breathing room for both `Ready` and `Review` with the live frame preview).
3. **`Settings` screen (`AppMode::Settings`):**
   - **Hotkeys:** Start/Stop Recording (`F9`), Save Replay (`F10`) — click to rebind.
   - **Audio Devices:** System Audio endpoint picker, Microphone endpoint picker (native Win32 `TrackPopupMenu` so arbitrarily long device names and counts work cleanly).
   - **Instant Replay:** Buffer length (`15s` / `30s` / `60s` / `90s`), behavior on Save (`Notify in tray` vs `Open Review`).
   - **App & Tray:** `Minimize to tray on close`, `Start minimized to tray`.

### Recommended Implementation Order
| Phase | Feature | New / Touched Files | Risk |
|---|---|---|---|
| **1** | Custom App Icon + System Tray | `src/tray.rs`, `assets/icon.ico`, `main.rs`, `settings.rs` | Low |
| **2** | Custom Hotkeys + Audio Device Selector + Settings View | `src/hotkeys.rs`, `audio.rs`, `settings.rs`, `ui.rs`, `main.rs` | Low–Med |
| **3** | Window & Region Capture | `src/capture_target.rs`, `src/overlay.rs`, `recorder.rs`, `ui.rs`, `main.rs` | Med–High |
| **4** | Trim Handle Thumbnail / Frame Preview | `src/preview.rs`, `ui.rs`, `main.rs` | Med |
| **5** | Instant Replay Buffer (30s / 60s) | `src/replay.rs`, `audio.rs`, `recorder.rs`, `tray.rs`, `ui.rs`, `main.rs` | High |

*Why this order:* Phase 1 (Tray), Phase 2 (Settings view + multi-hotkey support) **and Phase 3 (`CaptureSpec`)** are prerequisites for Phase 5 (Instant Replay runs in the tray with its own Save hotkey and reuses `CaptureSpec`). Phase 4 only needs Phase 2's layout and can be built any time after it.

*Before Phase 5:* run a small spike (§6.7) to confirm `-segment_list` flushes each closed segment immediately, single-pass `-output_ts_offset` rebasing works, and the PTS-based A/V offset (§6.4) lines up within ~40 ms.

---

## 2. Phase 1 — Custom App Icon + System Tray Mode

### 2.1 App Icon (Zero External Build Crates)
- Add `assets/icon.ico` (multi-size 16×16, 32×32, 48×48 dark studio lens/record icon) or generate 3 variants programmatically in `src/tray.rs` from RGBA pixel buffers via `CreateIconIndirect` (or `CreateIconFromResourceEx`):
  - `IconKind::Idle` — obsidian circle + crisp white ring + subtle red center dot.
  - `IconKind::Recording` — solid bright red dot with dark ring.
  - `IconKind::ReplayArmed` — emerald/indigo ring indicating background buffer is active.
- **Runtime window & taskbar icon:** On window creation, send `WM_SETICON` (`ICON_BIG` with 32×32, `ICON_SMALL` with 16×16) and store `HICON` handles in `AppState` (destroy via `DestroyIcon` on `WM_DESTROY`).
- **Explorer `.exe` icon (no crate, no SDK at build time):** Compile `assets/app.rc` (`1 ICON "icon.ico"`) to `assets/app.res` **once** (any machine with `rc.exe`, or `llvm-rc`) and commit the binary `.res`. A tiny `build.rs` only emits `cargo:rustc-link-arg=assets/app.res` (MSVC `link.exe` accepts `.res` directly) plus `cargo:rerun-if-changed=assets/app.res`. This PC has the MSVC toolchain but no `rc.exe` on `PATH`, so a build-time `rc.exe` step would always be skipped. Re-generate `app.res` only when the icon changes.

### 2.2 System Tray (`src/tray.rs`)
- **Cargo `windows` features:** Already has `Win32_UI_Shell` and `Win32_UI_WindowsAndMessaging`.
- **Win32 API:** `Shell_NotifyIconW` with `NOTIFYICONDATAW`:
  - `uCallbackMessage = WM_APP_TRAY` (`WM_APP + 2`).
  - `uID = 1`.
  - Flags: `NIF_MESSAGE | NIF_ICON | NIF_TIP` (+ `NIF_INFO` for toast balloons when saving a replay).
  - Call `NIM_SETVERSION` with `NOTIFYICON_VERSION_4` after `NIM_ADD`.
- **Explorer restart resilience:** Call `RegisterWindowMessageW(w!("TaskbarCreated"))` once at startup and store the message ID. In `wnd_proc`, if `msg == wm_taskbar_created`, re-add the tray icon.
- **Tray interactions (`NOTIFYICON_VERSION_4` only):** the event is in `LOWORD(lParam)`, the icon id in `HIWORD(lParam)`, and the anchor point in `GET_X/Y_LPARAM(wParam)`. Handle only the v4 events below — not the v0 `WM_LBUTTONUP` / `WM_RBUTTONUP` forms.
  - `NIN_SELECT` / `NIN_KEYSELECT`: toggle window visibility (`show_and_focus(hwnd)` if hidden/minimized, or `SW_HIDE` if visible and focused).
  - `NIN_BALLOONUSERCLICK`: user clicked a toast (e.g. "Replay saved") → `show_and_focus(hwnd)` straight into `Review`.
  - `WM_CONTEXTMENU`:
    - Call `SetForegroundWindow(hwnd)` before `TrackPopupMenu` and `PostMessageW(hwnd, WM_NULL, 0, 0)` after (prevents stuck menu).
    - Menu items (command IDs `IDM_OPEN`, `IDM_TOGGLE_REC`, `IDM_SAVE_REPLAY`, `IDM_TOGGLE_REPLAY`, `IDM_OPEN_FOLDER`, `IDM_QUIT`).
- **Close (`WM_CLOSE`) & Single-Instance behavior:**
  - Add `Settings::minimize_to_tray: bool`, **default `false`** (classic close stays the default).
  - `WM_CLOSE` hides the window (`SW_HIDE`) instead of calling `DestroyWindow` when `minimize_to_tray == true` **or Replay is armed** (closing must not silently kill an armed buffer). The first time Replay-armed close hides to tray, show a one-time toast: `"Still running in the tray — Replay is armed."` (remember via `Settings::tray_hint_shown: bool`).
  - While actively recording, `WM_CLOSE` keeps the existing v1 behavior (discard warning).
  - Clicking **Quit** in the tray menu runs the normal `discard_warning` check and calls `DestroyWindow`.
  - Single-instance wake in `main.rs`: when a second instance finds the existing `HWND` via `FindWindowW`, call `ShowWindow(existing, SW_SHOW)` in addition to `SW_RESTORE` and `SetForegroundWindow` (needed because `SW_RESTORE` alone doesn't always unhide a `SW_HIDE` tray window cleanly).

### 2.3 Verification (Phase 1)
- Taskbar, titlebar, Alt+Tab switcher, and tray all show the custom icon.
- Icon switches to red while recording; right-click tray menu starts/stops recording and quits cleanly.
- Launching a second `.exe` while hidden in tray brings the existing window back to foreground.

### 2.4 As built (2026-12-08)
- Icons are drawn in `src/tray.rs` (4x supersampled) at the exact size Windows asks for, so they stay sharp at 200%. Idle = dark lens, white ring, red dot; Recording = solid red disc with white centre. `ReplayArmed` is left for Phase 5.
- `assets/app.res` + `assets/icon.ico` are written by the ignored test `cargo test --release -- --ignored write_icon_assets`; `build.rs` links the `.res` (exe is ~605 KB).
- Tray menu: Show / Start-Stop recording (F9) / Open recordings folder / Hide to tray when closing (checkbox) / Start hidden in tray (checkbox) / Quit. The two checkboxes stand in for the Phase 2 Settings screen; move them there then.
- Deviation: with "Hide to tray when closing" on, X hides the window **in every mode, including while recording** (nothing is lost, F9 still stops). Quit from the tray runs the usual discard prompt.
- When the window is hidden, a notification says "Clip ready" after a stop, or why a recording failed; clicking it opens the window.
- Also fixed: `settings.json` saved with a UTF-8 BOM (Notepad, PowerShell 5) was silently ignored.
- Checked live: window/exe icons, X hides to tray, second launch unhides, F9 records while hidden and swaps the icon. Not checked by hand: real mouse clicks on the tray icon, the right-click menu, and the notification popping up (Windows 11 puts new tray icons in the ^ overflow).

---

## 3. Phase 2 — Custom Hotkeys & Audio Device Selector

### 3.1 Custom Hotkeys (`src/hotkeys.rs`)
- **Data model (in `settings.rs`):**
  ```rust
  #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
  pub struct Hotkey {
      /// Bitmask of MOD_ALT (0x1), MOD_CONTROL (0x2), MOD_SHIFT (0x4), MOD_WIN (0x8).
      pub modifiers: u32,
      /// Win32 virtual-key code (e.g. VK_F9 = 0x78). 0 = unbound.
      pub vk: u32,
  }
  ```
  Add to `Settings` (with `#[serde(default = "...")]`):
  - `record_hotkey: Hotkey` (default `F9`)
  - `replay_hotkey: Hotkey` (default `F10`)
- **Registration manager:**
  - Constants: `HK_TOGGLE_RECORD = 1`, `HK_SAVE_REPLAY = 2`.
  - `register_hotkey(hwnd, id, hk) -> Result<(), String>`: unregisters `id` first; if `hk.vk == 0` returns `Ok(())`; otherwise calls `RegisterHotKey(Some(hwnd), id, HOT_KEY_MODIFIERS(hk.modifiers | MOD_NOREPEAT.0), hk.vk)`.
  - **When each is registered:** `HK_TOGGLE_RECORD` always (as in v1). `HK_SAVE_REPLAY` **only while Replay is armed** — registered on arm, unregistered on disarm — so F10 (the menu key in many apps and games) isn't stolen system-wide when Replay is off.
  - `Hotkey::label(&self) -> String`: formats e.g. `"Ctrl+Shift+F9"` or `"None"` using `MapVirtualKeyW` + `GetKeyNameTextW` (with clean overrides for `F1..F24`, `Space`, `Insert`, `Delete`, `Home`, `End`, `PgUp`, `PgDn`).
- **UI Rebinding flow:**
  - `AppState::rebinding_hotkey: Option<HotkeySlot>` (`Record` | `Replay`).
  - While `rebinding_hotkey.is_some()`, temporarily unregister global hotkeys so pressing the current hotkey doesn't trigger recording!
  - In `WM_KEYDOWN` / `WM_SYSKEYDOWN`:
    - `VK_ESCAPE`: cancel rebind, re-register previous hotkeys.
    - `VK_BACK` / `VK_DELETE`: clear binding (`vk = 0`).
    - Ignore lone modifier keys (`VK_SHIFT`, `VK_CONTROL`, `VK_MENU`, `VK_LWIN`, `VK_RWIN`).
    - Otherwise read current modifier mask via `GetKeyState`, reject conflicting with the other slot, attempt `RegisterHotKey`: if it succeeds, save to `settings.json`; if taken by another app, show inline error banner and restore previous binding. (For the Replay slot while Replay is disarmed: test-register then unregister, so conflicts are still caught at bind time.)
    - Return 0 from `WM_SYSKEYDOWN` **and** swallow `WM_SYSCHAR` while rebinding, so Alt+key doesn't trigger the menu beep.
    - `VK_SNAPSHOT` (PrintScreen) only sends `WM_KEYUP` — accept it from `WM_KEYUP` while rebinding.
    - Known unbindable keys: `F12` (reserved for debuggers) and shell-owned `Win+key` combos — these fail `RegisterHotKey` or never reach the window; the error banner covers them.
  - Hint text under the slot while rebinding: `"Press a key combo · Esc cancel · Backspace clear"` (so Backspace/Delete can't themselves be bound — accepted).

### 3.2 Audio Device Selector (`src/audio.rs`)
- **Cargo `windows` features to add:**
  - `"Win32_UI_Shell_PropertiesSystem"` (for `IPropertyStore`, `PROPERTYKEY`)
  - `"Win32_Devices_FunctionDiscovery"` (for `PKEY_Device_FriendlyName`)
- **New API in `src/audio.rs`:**
  ```rust
  #[derive(Debug, Clone)]
  pub struct AudioDeviceInfo {
      pub id: String,   // WASAPI endpoint ID string (stable across reboots)
      pub name: String, // Friendly name, e.g. "Headphones (Realtek Audio)"
  }

  pub fn enumerate_audio_devices(source: AudioSource) -> Vec<AudioDeviceInfo>
  ```
  - Uses `IMMDeviceEnumerator::EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)` (`eRender` for SystemLoopback, `eCapture` for Microphone).
  - For each device: `device.GetId()` (free `PWSTR` with `CoTaskMemFree`), `device.OpenPropertyStore(STGM_READ)` -> `GetValue(&PKEY_Device_FriendlyName)` -> `PropVariantToStringAlloc` or reading `PROPVARIANT` `pwszVal`, then `PropVariantClear`.
- **Settings fields (`#[serde(default)]`):**
  - `sys_audio_device_id: Option<String>` (`None` = Windows Default)
  - `mic_device_id: Option<String>` (`None` = Windows Default)
- **Capture resolution in `audio.rs`:**
  - Change `AudioCapture::start` signature to accept `device_id: Option<String>`.
  - Inside `run_capture_inner`:
    - If `Some(id)`, call `enumerator.GetDevice(PCWSTR(wide(&id).as_ptr()))`.
    - If that fails (device unplugged since last session), fall back to `enumerator.GetDefaultAudioEndpoint(flow, eConsole)` and record a non-fatal note/warning so recording still succeeds!
- **UI picker:**
  - In `Settings` (and optionally a small clickable device label under each audio toggle on `Ready`), clicking opens a native Win32 `TrackPopupMenu` at the button's bottom-left listing:
    - `✓ Windows Default`
    - Separator
    - Every active endpoint from `enumerate_audio_devices` (re-enumerated fresh on click so hot-plugged USB mics/headsets appear immediately).

### 3.3 Verification (Phase 2)
- Rebind `F9` → `Ctrl+Shift+R`, verify `settings.json` persists it and global hotkey triggers recording while unfocused.
- Select a specific mic / output device, verify `AudioCapture` records from that device; unplugging/bogus ID in `settings.json` cleanly falls back to default.

### 3.4 As built (2026-12-08)
- `src/hotkeys.rs`: register/unregister, `label()` ("Ctrl+Shift+R"), `from_key_press()`. Settings screen (`AppMode::Settings`, header **Settings** button on Ready only, **Done (Esc)** at the bottom) has: Hotkey, Record sound from (System audio / Microphone popup menus), Window & tray toggles.
- Rebinding: the global hotkey is unregistered while waiting; Esc cancels, Backspace/Delete removes the hotkey; clicking elsewhere or switching windows cancels. **Added rule:** a key without Ctrl/Alt/Shift/Win is only allowed for F1–F24, PrtSc, Pause, Scroll Lock and Insert (a bare letter would be stolen from every app); Alt+F4 is refused. A refused or taken combo shows a red banner and keeps waiting.
- **Deviation:** `replay_hotkey` (F10) is not added yet — it has nothing to do until Phase 5. Add it, and its row on the Settings screen, with Replay.
- Audio: `enumerate_audio_devices()`; `AudioCapture::start` takes `device_id`. A saved device that is missing or not active falls back to the Windows default, and the clip's banner says so.
- Checked live: Settings screen, rebinding (bare R refused, F8 accepted, F9 released, saved to settings.json, Start button shows "(F8)"), device menu listing real devices, bogus saved IDs falling back with audio still recorded. Not checked: modifier combos via a real keyboard (posted keys don't set modifier state), picking a non-default device and hearing it in the clip.

---

## 4. Phase 3 — Window & Region Capture

### 4.1 Data Model (`src/capture_target.rs`)
```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum CaptureMode {
    #[default]
    Monitor,
    Window,
    Region,
}

/// Physical pixel crop rectangle relative to the owning monitor's top-left corner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegionRect {
    pub monitor_index: usize,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Runtime-only selected window (HWNDs are not persisted across restarts).
#[derive(Debug, Clone)]
pub struct WindowTarget {
    pub hwnd_raw: isize,
    pub title: String,
    pub process_name: String,
}

/// Resolved capture geometry passed into `recorder.rs` right before starting FFmpeg.
#[derive(Debug, Clone)]
pub struct CaptureSpec {
    pub monitor: MonitorInfo,
    /// Optional crop inside `monitor` (physical pixels, relative to monitor origin, even-aligned).
    pub crop: Option<CropRect>,
    /// Optional target title (for Window mode, populates `FocusSummary.target_title`).
    pub target_title: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CropRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}
```
- **Invariant enforced by `CropRect::clamp_even(mon, x, y, w, h)`:**
  - `x = x.clamp(0, (mon.width - 64).max(0))`
  - `y = y.clamp(0, (mon.height - 64).max(0))`
  - `w = ((w.min(mon.width - x)) & !1).max(64)`
  - `h = ((h.min(mon.height - y)) & !1).max(64)`
- **Settings fields (`#[serde(default)]`):**
  - `capture_mode: CaptureMode`
  - `last_region: Option<RegionRect>` (remembered across sessions so re-recording the same region is 1 click!)

### 4.2 FFmpeg Pipeline Integration (`src/recorder.rs`)
- **Key insight:** FFmpeg's `ddagrab` filter natively supports `offset_x`, `offset_y`, and `video_size`:
  ```
  ddagrab=output_idx={O}:offset_x={cx}:offset_y={cy}:video_size={cw}x{ch}:framerate={fps}:draw_mouse=1
  ```
- **Why this is huge:**
  - Works on **all hardware-accelerated apps & games** (Chrome, Electron, DX11/DX12/Vulkan) where `gdigrab` produces a black frame.
  - Preserves **QSV Direct zero-copy** (`ddagrab -> hwmap=derive_device=qsv -> vpp_qsv -> h264_qsv`) as long as `cw` and `ch` are even (which `CropRect::clamp_even` guarantees!).
  - Captures only the cropped pixels instead of copying the full 3200×2000 framebuffer.
- **Resolution scaling with Crop:**
  - Update `capture_size(src_w, src_h, max_height)` to take the **cropped** `(src_w, src_h)` instead of `monitor.width / monitor.height`. If the user selects a `900×600` region and `Resolution = 1080p`, `src_h <= 1080`, so it records at crisp native `900×600` without upscaling!
- **Window resolution right before recording (`resolve_capture_spec`):**
  - Validate `IsWindow(hwnd)` and `!IsIconic(hwnd)` (if minimized, return a friendly error: `"That window is minimized — restore it first."` or call `ShowWindow(SW_RESTORE)`).
  - Query exact visible bounds with `DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, ...)` (falls back to `GetWindowRect`). This strips Windows 11's invisible 7px resize shadow borders.
  - Find the owning `MonitorInfo` by intersecting the window rect with `monitors` (pick monitor with largest intersection area; if window spans monitors, clamp to the primary intersecting monitor).
  - Convert to monitor-relative `CropRect::clamp_even`.
  - Set `CaptureSpec.target_title = Some(win.title.clone())`.
  - *(Future extensibility: because `recorder.rs` consumes `CaptureSpec`, a native Windows Graphics Capture backend for occluded/moving windows can be dropped in later without touching UI or export.)*
- **Window mode semantics (v2 = "record this window's area"):** a `ddagrab` crop records whatever is on screen inside that rectangle — windows on top, notifications, or the desktop if the window moves. The rect is fixed at Start.
  - Say so in the UI: the overlay pill reads `"Click a window — records that area of the screen"`, and the Ready target button shows `Window area: <title>`.
  - While recording in Window mode, check the window once per second (piggyback on `TIMER_UI`): if `DWMWA_EXTENDED_FRAME_BOUNDS` changed or `!IsWindow(hwnd)`, show a non-fatal banner `"Window moved or closed — still recording the original area."` Don't restart FFmpeg.

### 4.3 Interactive Selection Overlay (`src/overlay.rs`)
A dedicated, self-contained Win32 layered overlay window (does not pollute `main.rs`):
- **Window creation:**
  - Register class `TimWJT.ScreenRecorder.Overlay`.
  - Bounds: full virtual desktop (`GetSystemMetrics(SM_XVIRTUALSCREEN / Y / CX / CY)`).
  - Style: `WS_POPUP`, ExStyle: `WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED`.
  - Call `SetWindowDisplayAffinity(overlay_hwnd, WDA_EXCLUDEFROMCAPTURE)`.
  - Hide main recorder window while overlay is active, restore it when overlay finishes/cancels.
- **Rendering:**
  - Use a 32-bit premultiplied BGRA DIB section + `UpdateLayeredWindow` (or D2D `ID2D1DCRenderTarget` into a memory DC + `UpdateLayeredWindow`). `UpdateLayeredWindow` gives per-pixel alpha with zero flicker across multi-monitor DPI setups!
  - Draw a 42% dark scrim across the virtual desktop; punch a clear cutout (alpha = 1/255 so it still receives mouse clicks!) inside the selected/hovered rect, framed by a 2px accent border (`DISCORD` / `GREEN`) and a floating dimension/title pill (`1280 × 720` or `Valorant — 1920×1080`).
  - Top-center instruction pill: `"Drag to select region · Esc to cancel"` or `"Click a window to capture · Esc to cancel"`.
- **Window Mode hit-testing:**
  - On overlay open, snapshot candidate windows via `EnumWindows`:
    - Filter: `IsWindowVisible`, `!IsIconic`, `GetWindowLongW(GWL_EXSTYLE) & WS_EX_TOOLWINDOW == 0`, not our own PID, not cloaked (`DwmGetWindowAttribute(DWMWA_CLOAKED) == 0`), non-empty title, area ≥ 64×64.
    - Store in Z-order (topmost first) with their `DWMWA_EXTENDED_FRAME_BOUNDS`.
  - On `WM_MOUSEMOVE`, find the first candidate containing physical cursor `(x, y)` and repaint highlight.
  - On `WM_LBUTTONDOWN`, return `OverlayResult::Window(WindowTarget)`.
- **Region Mode:**
  - `IDC_CROSS` cursor; `WM_LBUTTONDOWN` sets anchor; `WM_MOUSEMOVE` updates live rect; `WM_LBUTTONUP` maps to owning monitor, clamps & even-aligns, returns `OverlayResult::Region(RegionRect)` (ignore tiny accidental clicks < 32×32).
  - A drag that spans monitors is **clipped** to the monitor holding the largest part of it (same rule as Window mode). While dragging, the live rect is drawn already clipped so the user sees what they'll get.
- **Cancel:** `VK_ESCAPE` or `WM_RBUTTONDOWN` closes overlay and returns `OverlayResult::Cancelled`.

### 4.4 Verification (Phase 3)
- **Region:** Drag a region on a 200% DPI 3200×2000 monitor; verify recorded clip has exact physical pixel dimensions and crisp pixels, and QSV Direct stays active.
- **Window:** Pick a Chrome or VS Code window; verify no invisible border padding, filename uses the window's app slug, and minimizing the window before Start shows a clear banner instead of crashing.
- **Multi-monitor:** Drag region on Display 2 (if present), verify `output_idx` and monitor-relative `offset_x/y` are correct.

### 4.5 As built (2026-12-08)
- Files: `src/capture_target.rs` (model, `fit_to_monitor`, `resolve_window`, `resolve_region`, tests), `src/overlay.rs` (picker), `recorder.rs` takes a `CaptureSpec`, Capture card in `ui.rs`, wiring in `main.rs`. `LOGICAL_H` 600 → 640.
- Capture card: segmented `Whole screen | Window | Region` + target button (`Monitor: ...` cycles screens, `Window area: <title> ▾`, `Region: W × H ▾`). Switching to Window/Region with nothing picked opens the picker straight away. Start with nothing picked, a minimized or closed window, or a region whose screen is gone shows a banner (tray notification if hidden).
- Overlay: no `WDA_EXCLUDEFROMCAPTURE` (nothing records while it's up, and it hid the picker from screenshots). Redraws only the changed area via `UpdateLayeredWindowIndirect` + `prcDirty`. Pills are GDI text on an opaque background (alpha fixed up after drawing). Cancels on Esc, right-click, or losing focus. Window list also skips `WS_EX_TRANSPARENT` windows (GPU overlays) and desktop/taskbar classes. Hotkey is ignored while the picker is open.
- Window mode while recording: checked once a second; moved/minimized/closed shows "Window moved or closed. Still recording the original area." once.
- Verified on the 3200×2000 laptop (one screen): ddagrab crop with odd offsets works with QSV Direct at 60 fps; region 902×602 recorded at exactly 902×602, QSV Direct; window pick highlighted exactly the DWM bounds (1774×1188), recorded 1612×1080 (1080p cap), move warning appeared; minimized window → banner; Esc closes the picker and brings the window back. Not tested: second monitor, real mouse drags by a person, DPI mix across screens.

---

## 5. Phase 4 — Thumbnail / Frame Preview on Trim Scrubber

### 5.1 Design (`src/preview.rs`)
Goal: Instant visual feedback when trimming In/Out handles, with zero UI jank and zero FFmpeg process storms.

- **Preview dimensions:**
  - Reserve a `16:9` preview box at the top of the `Review` Clip Card (e.g., `410 × 150` logical DIPs max, centered letterboxed in `TRACK_BG`).
  - Compute target decode pixels in Rust: fit `clip.width × clip.height` into `(410 * dpi_scale, 150 * dpi_scale)` capped at e.g. `640 × 360` physical pixels, rounded to **even** `(pw, ph)`. Because `(pw, ph)` is known upfront, FFmpeg raw BGRA output is **deterministically `pw * ph * 4` bytes**.
- **FFmpeg single-frame extraction:**
  ```
  ffmpeg -hide_banner -loglevel error [-hwaccel d3d11va] [-skip_frame nokey]
         -ss {t:.3} -i {video_path}
         -frames:v 1 -vf scale={pw}:{ph}:flags=fast_bilinear
         -f rawvideo -pix_fmt bgra pipe:1
  ```
  - **Realistic cost:** process start on Windows is ~30–60 ms, and an exact seek decodes up to `fps` frames from the previous keyframe (`-g {fps}` = 1 s). At 3200×2000 / 60 fps in software that's ~150–400 ms per frame, i.e. ~3–5 fps while scrubbing.
  - **Two request kinds:**
    - `Drag` (handle moving): add `-skip_frame nokey` → decodes only the nearest keyframe, no catch-up. Fast, accurate to ≤ 1 s.
    - `Exact` (`WM_LBUTTONUP`, entering Review, Reset): no `-skip_frame` → exact frame at `t`.
  - **GPU decode:** add `-hwaccel d3d11va` when the cached encoder probe says a GPU encoder works; if FFmpeg exits non-zero, retry once without it and cache `preview_hwaccel_ok = false` in `settings.json`.
  - **Short reads:** read stdout into a `Vec` until EOF (not `read_exact`); if fewer than `pw * ph * 4` bytes arrive (bad timestamp, EOF), drop the frame silently and keep the previous bitmap.
  - `kill_with_app(&child)` on the spawned FFmpeg process. If a newer request arrives while a `Drag` decode is running, kill the running child instead of waiting for it.
- **Single-worker latest-wins queue (`PreviewEngine`):**
  ```rust
  enum PreviewKind { Drag, Exact }

  struct PreviewRequest {
      clip_id: u64,
      kind: PreviewKind,
      timestamp: f64,
      video_path: PathBuf,
      out_w: u32,
      out_h: u32,
  }

  pub struct PreviewFrame {
      pub clip_id: u64,
      pub timestamp: f64,
      pub width: u32,
      pub height: u32,
      pub bgra: Vec<u8>,
  }
  ```
  - Shared `Arc<(Mutex<Option<PreviewRequest>>, Condvar)>` + `shutdown: Arc<AtomicBool>`.
  - `request(req)` overwrites the single `Option<PreviewRequest>` slot and calls `cvar.notify_one()`.
  - Worker thread loops: waits for `Some(req)`, sleeps `35ms` debounce if dragging (or checks if replaced), takes the latest `req`, runs FFmpeg, reads exact `out_w * out_h * 4` bytes from stdout, sends `WorkerMsg::PreviewReady(PreviewFrame)` + `wake_ui(hwnd_raw)`.
  - At most **1** FFmpeg process runs at any moment; dragging scrubs keyframes at roughly 5–10 fps (depends on process start + GPU decode) and always lands on the exact final handle timestamp on `WM_LBUTTONUP`.
- **Layout check first:** before building Phase 4, mock the Review screen with the 150-DIP preview box at `LOGICAL_H = 640`; if it's cramped, shrink the preview (e.g. 120 DIPs) rather than growing the window further.
- **When preview requests fire:**
  1. Entering `AppMode::Review`: immediately request frame at `clip.trim_start` (so the Review screen opens with a real thumbnail of the post-Auto-Cut first frame!).
  2. Dragging `TrimStart`: request frame at `clip.trim_start`.
  3. Dragging `TrimEnd`: request frame at `(clip.trim_end - 0.05).max(0.0)` (avoids EOF empty frame at exact `clip.duration`).
  4. Clicking `Reset`: request frame at `0.0`.
  5. Leaving `AppMode::Review` (`NewRecording` / `WM_DESTROY`): increment `clip_id`, clear pending request, drop cached `ID2D1Bitmap`.

### 5.2 Direct2D Bitmap Rendering (`src/ui.rs`)
- Add `preview_bitmap: Option<(u64, ID2D1Bitmap)>` to `Renderer` (cleared whenever `rt` is recreated in `ensure_target`).
- Method `Renderer::set_preview_frame(&mut self, hwnd: HWND, frame: &PreviewFrame)`:
  - Calls `ensure_target(hwnd)`, creates `ID2D1Bitmap` with `DXGI_FORMAT_B8G8R8A8_UNORM` + `D2D1_ALPHA_MODE_IGNORE`, pitch = `frame.width * 4`, DPI `96.0`.
  - Stores `(frame.clip_id, bitmap)`.
- Method `Renderer::clear_preview(&mut self)`.
- In `render()` for `AppView::Review`:
  - Draw the preview card box (`TRACK_BG` with subtle border).
  - If `preview_bitmap` matches current `clip_id`, draw it aspect-fitted via `rt.DrawBitmap(...)` + a small corner timestamp badge (`"00:12.4 · In"` or `"00:45.1 · Out"`).
  - While loading the initial frame, show subtle centered `"Loading preview..."` muted text.

### 5.3 Verification (Phase 4)
- Record a clip with Auto-Cut enabled; verify Review immediately displays the first frame of the kept clip (not the Alt+Tab dead start).
- Rapidly scrub `TrimStart` and `TrimEnd` back and forth; verify CPU/memory stay flat, no zombie FFmpeg processes spawn, and the displayed frame matches the final handle position.
- Move window across DPI monitors (`WM_DPICHANGED`) while in Review; verify bitmap stays sharp and doesn't crash on render-target recreation.

### 5.4 As built (2026-12-08)
- **Changed from the plan:** no fixed preview box. At `LOGICAL_H = 640` the Review screen with a banner + "Saved" card had only ~98 DIPs spare, so the frame is a pop-up (max 224 × 126 DIPs, clip's aspect) above the trim bar, shown while a handle is dragged or hovered, with an `In 00:02.7` / `Out ...` tag and a tick down to the handle. Nothing is decoded until the user touches a handle (no frame on entering Review).
- `src/preview.rs`: `PreviewEngine` = one worker thread + one-slot mailbox (newest request replaces an unstarted one; identical repeats skipped). `Drag` adds `-skip_frame nokey`; mouse-up and hover ask for `Exact`. Raw BGRA read to EOF; a short read is dropped. No `-hwaccel` (≈0.3 s per frame incl. process start on a 1728×1080 clip either way). `kill_with_app` on each child.
- Renderer keeps the last frame + a lazily made `ID2D1Bitmap` (dropped when the render target is recreated); frames for another clip's file are ignored. New Recording clears it.
- Verified: dragging In across the bar showed the pop-up with the keyframe, release switched to the exact frame, at most one FFmpeg ran, none left afterwards. Not tested: DPI change while in Review, real mouse hover.
- Fixed with Phase 5 (from an outside audit): `PreviewEngine::reset` now kills a running FFmpeg (a generation count stops one that was just starting), and New Recording / exit reset it before deleting the clip, so no temp file is left. Letting go of a drag off the handle now hides the pop-up, as does losing mouse capture. Frames carry a tag (which handle asked) so the In frame never shows under the Out handle while the new one decodes.

---

## 6. Phase 5 — Instant Replay Buffer (30s / 60s)

### 6.1 Architecture Overview (`src/replay.rs`)
Keep Instant Replay ultra-lightweight (~15–25 MB RAM total, zero custom muxer bugs, full QSV Direct GPU acceleration) by combining:
1. **Video:** FFmpeg rolling **disk segment ring** (1-second MKV segments, wrapped via `-segment_wrap`).
2. **Audio:** In-memory **PCM ring buffer** in `src/audio.rs` (~12.7 MB RAM per track for 66s at 48 kHz 16-bit stereo; scales with the device's real rate).

**Costs to state in Settings:** while armed, the GPU encoder runs continuously and segments are written to `%TEMP%` — at ~20 Mbps that's ~9 GB/hour of SSD writes (the ring itself stays small on disk).

### 6.2 Video Segment Ring
- Directory: `%TEMP%\screen-recorder-clips\replay\` (wiped on startup and on `WM_DESTROY`).
- Segment length: `SEG_SECS = 1` (matches the 1 s GOP from `-g {fps}`; keeps the wait in §6.4 step 1 short).
- Number of rolling slots: `wrap = (buffer_secs / SEG_SECS) + 6` (e.g., 30s → 36 slots, 60s → 66 slots; extra slots ensure a segment isn't overwritten while a Save Replay copy is reading it).
- FFmpeg command: identical to `ActiveRecording::start` (reusing `CapturePlan`, `CaptureSpec`, `-g {fps}`, and `-progress pipe:1 -stats_period 0.2`), except output args are:
  ```
  -f segment
  -segment_time 1
  -segment_wrap {wrap}
  -segment_format matroska
  -segment_list {replay_dir}\segments.csv
  -segment_list_type csv
  -reset_timestamps 1
  {replay_dir}\seg_%03d.mkv
  ```
  **`-reset_timestamps 1` + CSV list (spike-verified, §6.7):** each segment file starts at PTS 0, and the CSV line `seg_014.mkv,14.033000,15.033000` gives its start/end in **continuous stream time**. That CSV start time is the `first_pts` used for A/V sync (§6.4). *Do not* drop `-reset_timestamps`: with continuous PTS inside the files, Matroska reports each file's duration as its absolute end time and the concat demuxer leaves huge gaps (5 × 1 s segments became an 87 s file with 20 s holes).
- **Keeping `-progress pipe:1` on stdout solves startup-delay sync:**
  - FFmpeg/`ddagrab` takes ~0.2–1.0 s after `spawn()` to deliver frame 0 (spike: x264 0.18 s, QSV Direct 0.61–0.94 s). Keeping `-progress pipe:1` lets Replay reuse `ActiveRecording`'s exact `min(elapsed - out_time_us)` estimator to compute `video_origin = spawn_at + video_start_delay`. Without this, `stream_start + first_pts` would be off by the FFmpeg startup delay.
- **`-segment_list {replay_dir}\segments.csv` is the "segment is done" signal:**
  - FFmpeg appends `seg_007.mkv,{start},{end}\n` to `segments.csv` when `seg_007.mkv` is closed — spike-verified to land in the same 10 ms poll as the next segment file appearing (no buffering). A tiny watcher thread polls `segments.csv` every ~50 ms, reading only from its last byte offset, and pushes `CompletedSegment { path, seq: u64, start: f64, end: f64 }` into a `VecDeque` capped at `(buffer_secs / SEG_SECS) + 2`, then signals a `Condvar` so a pending save (§6.4) wakes on the next close. `seq` is the line number (file names repeat after `segment_wrap`).
  - The CSV is never trimmed (default `segment_list_size 0` appends); it grows ~35 bytes/s (~3 MB/day), which is fine since it's wiped on every arm.
  - Guarantee: we **never** read a half-written segment.
  - **Not a sync source:** a segment closes only when the *next* segment's first packet arrives, after the capture → encoder → muxer pipeline (QSV async depth/lookahead) — 50–250 ms late, varying by machine and load. Never use close time for A/V alignment.

### 6.3 Audio Ring Buffer (`src/audio.rs`)
- Generalize `run_capture_inner` (or extract a shared `AudioRingCapture`) that writes 16-bit stereo PCM frames into a `Mutex<AudioRing>`:
  ```rust
  struct AudioRing {
      /// The device's real mix rate (`mix.nSamplesPerSec`, see `audio.rs:167`) — not a fixed 48 kHz.
      sample_rate: u32,
      /// Circular buffer of stereo frames (each frame = 4 bytes: i16 L + i16 R).
      buf: VecDeque<u8>,
      max_bytes: usize, // (buffer_secs + 10) * sample_rate * 4
      /// Total frames ever pushed (including padded silence). Frame k corresponds to
      /// `ring_start + k / sample_rate` on the wall clock.
      total_frames: u64,
      /// Instant the capture loop started (same role as `start_time` in `run_capture_inner`).
      ring_start: Instant,
  }
  ```
- **Silence padding is mandatory:** loopback sends no packets while nothing plays. Reuse the existing wall-clock padding from `run_capture_inner` (`audio.rs:310-321`) in the ring path, so `total_frames` always tracks `ring_start.elapsed() * sample_rate`. Timestamps come from the frame counter, **not** from `Instant::now()` at push time (8 ms polling + packet-size jitter).
- `AudioRingCapture::snapshot_wav(out_path, start_instant, duration_secs) -> Result<(PathBuf, f64), String>`:
  - Locks `AudioRing`, converts `start_instant` to a frame index `(start_instant - ring_start) * sample_rate`, clamps it to what's still in `buf`, copies `duration_secs * sample_rate` frames from there, and writes a valid 44-byte WAV header + PCM to `out_path` in < 10 ms.
  - Returns any leftover offset (seconds) if the requested start was already evicted, so it becomes `*_audio_offset` instead of silently shifting audio.
  - Never hits the 4 GiB WAV limit even if Instant Replay runs for 24 hours straight.

### 6.4 Save Replay Flow (`ReplayBuffer::save_replay`)
Runs on a background worker thread so the UI & replay buffer stay responsive:
1. **Don't lose the ending.** At hotkey press, record `pressed_at: Instant` and the newest `seq`. Show tray tooltip/toast `"Saving replay…"`. Wait on the `Condvar` until a segment with `seq > newest` closes (≤ ~1 s with `SEG_SECS = 1`; time out after 3 s and use what's there). Without this, the segment being written when F10 was pressed — the moment the user wanted — would be missing.
   Then snapshot the last `ceil(buffer_secs / SEG_SECS) + 1` entries from the `CompletedSegment` deque. (If fewer than 2 seconds are buffered yet, return a friendly `"Replay buffer still warming up..."` message.)
2. Immediately copy those `.mkv` segment files into a temp staging dir `clip_<stamp>/` (takes ~5–15 ms on SSD, frees the rolling slots so FFmpeg can keep recording uninterrupted).
3. `first_pts` = the CSV `start` of the first copied segment (seconds since stream start). No probing needed.
4. Write `list.txt` (`file 'seg_005.mkv'\n...`) and run a single lossless concat pass. Because every segment starts at PTS 0, the concat demuxer chains them back-to-back and the output already starts at `0.0` (spike: 5 segments → 300 frames, 4.98 s, no gaps), so `preview.rs` and `export.rs` work identically to manual clips:
   ```
   ffmpeg -hide_banner -loglevel error -y -f concat -safe 0 -i list.txt -c copy raw_<stamp>.mkv
   ```
   (`-output_ts_offset` is not needed — the spike showed it has no effect on concat output.)
   Delete the copied segment files & `list.txt`, then probe `duration` of `raw_<stamp>.mkv` via `probe_duration`.
5. Video start on the wall clock = `video_origin + first_pts` (where `video_origin = spawn_at + video_start_delay` from `-progress pipe:1`). Call `snapshot_wav` on `sys_ring` / `mic_ring` with `(start_instant = video_origin + first_pts, duration_secs = duration)`; use the returned leftover as `sys_audio_offset` / `mic_audio_offset` (normally `0.0`). This is the exact same reference-instant mechanism manual recordings use, so sync matches manual recordings — not dependent on segment close timing.
6. Build `RecordedClip`:
   - `end_at = pressed_at.saturating_duration_since(video_origin + first_pts).as_secs_f64().min(duration)` — where the press happened inside the stitched clip.
   - `trim_start = (end_at - buffer_secs as f64).max(0.0)`
   - `trim_end = end_at` (the ~0–1 s after the press stays available in the trim handles, not cut away)
   - `auto_trimmed = false`
   - `focus.target_title = current_foreground_title()` (captured at hotkey press time).
7. Send `WorkerMsg::ReplaySaved(Result<RecordedClip, String>)` + `wake_ui`.

### 6.5 Lifecycle & Interaction with App Modes
- **State in `AppState`:** `replay: Option<ReplayBuffer>` lives alongside `mode` (orthogonal to `Ready` / `Review` / `Settings` so Replay can stay armed while you review/export a saved replay!).
- **Manual Recording mutual exclusion:** When starting a normal `ActiveRecording`, temporarily stop `app.replay`; when returning to `Ready` (if Replay was armed before the recording — tracked in `AppState::replay_resume: bool`), re-arm `app.replay` automatically.
- **When `WorkerMsg::ReplaySaved(Ok(clip))` arrives:**
  - If currently in `AppMode::Ready` (or `Settings`): transition to `AppMode::Review { clip, ... }`.
    - If window is hidden in tray: show tray toast (`"Replay saved (30s) — click to trim & share for Discord"`), and keep the clip loaded in `Review` so clicking the tray icon opens straight into Trim/Discord Export!
    - If window is visible: transition straight to `Review` + green banner `"Saved last 30s replay!"`.
  - If user is already in `AppMode::Review` with an unsaved clip: don't clobber it — either auto-export Full Quality directly to `save_dir` with a tray toast, or show a non-destructive notice. (Auto-saving a Full Quality MP4 to `save_dir` when Review is busy guarantees the user *never* loses a replay press!)
- **Display change / early failure:** Same fallback `CapturePlan` logic as `ActiveRecording`; if `WM_DISPLAYCHANGE` fires while Replay is armed, restart Replay cleanly.
- **Arming:** Replay is armed only by the user (Ready toggle or tray menu) and is **never auto-armed on launch** (keeps the "no GPU wake on startup" invariant). When off, the Ready pill reads `Replay off · click to arm`. The setting below only remembers the buffer length, not the armed state.
- **Hotkey:** arming registers `HK_SAVE_REPLAY`; disarming (or quitting) unregisters it (§3.1).
- **Settings fields (`#[serde(default)]`):**
  - `replay_seconds: u32` (default `30`, choices `15 | 30 | 60 | 90`)

### 6.6 Verification (Phase 5)
- Arm Replay (30s), leave running for 2+ minutes, check Task Manager: RAM stays flat (< 40 MB), `%TEMP%\screen-recorder-clips\replay\` never exceeds `wrap` files.
- Press `F10` while in a game/browser: the saved clip includes the moment of the press (play a clap/beep right before pressing and check it's in the clip), saves within ~2 s of the press, lands in Review (or tray toast; clicking the toast opens Review), lip-sync matches within ~40 ms (same as manual recordings), Discord 10 MB export works identically to manual recordings, and Replay stays armed for a second `F10` press right after.
- With Replay **off**, F10 works normally in other apps (not registered globally). Relaunching the app never arms Replay by itself.
- Leave Replay armed with no audio playing for 2 minutes, then play a sound and press F10: audio stays in sync (silence padding works in the ring).
- Start a manual `F9` recording while Replay is armed: Replay pauses cleanly, manual recording succeeds, Replay re-arms when returning to Ready.
- Kill/close app: Job Object terminates Replay FFmpeg and `WM_DESTROY` cleans `replay/` temp files.

### 6.7 Spike Before Phase 5 — run 2026-12-07
Throwaway Python script driving FFmpeg 9.0 (winget Gyan build), `output_idx=0`, 60 fps, 20–25 s per run, QSV Direct and x264 paths.

| Check | Result |
|---|---|
| 1. List line appears when the segment closes, not at exit; `-progress pipe:1` works alongside | ✅ Line appears in the same 10 ms poll as the next segment file (0 ms, occasionally −11 ms = poll jitter). `out_time_us` arrives normally; video start delay x264 0.18 s, QSV 0.61–0.94 s. |
| 2. Concat of copied segments gives a clean clip from PTS 0 | ❌ with continuous PTS (no `-reset_timestamps`): 5 × 1 s segments → 87 s file with ~20 s gaps, on both encoders; `-output_ts_offset` changed nothing. ✅ with `-reset_timestamps 1` + `segment_list_type csv`: 300 frames, 0 → 4.98 s, no gaps; CSV carries the continuous start/end times. §6.2/§6.4 updated to this. |
| 3. Clap test (audio ring vs video within ~40 ms) | ✅ Run 2026-12-08 with a white full-screen flash + a sound started together: Replay clip video 108 ms behind audio, a manual recording of the same test 82 ms. The ~80 ms is the test itself (window paint + capture delay), so Replay matches manual recordings within ~25 ms. |

Other notes: segments start exactly on 1 s boundaries (`-g {fps}` keyframes are honoured by QSV and x264); QSV stream PTS starts at 0.033 (first frame), x264 at 0.000 — the CSV times handle both.

### 6.8 As built (2026-12-08)
- `src/replay.rs` `ReplayBuffer`: FFmpeg from the shared `recorder::capture_command` writes 1 s Matroska segments (`-segment_wrap secs+6`, CSV list, `-reset_timestamps 1`) into `%TEMP%\screen-recorder-clips\replay\<stamp>\`; a thread polls `segments.csv` every 50 ms. Audio: one `AudioRingCapture` per source (`audio.rs`, generic `FrameSink` with `WavSink` / `RingSink`), ring = seconds + 15 s spare.
- Save (worker thread): waits for the segment holding the press to close, copies the newest segments to a staging folder, concat-copies them to `raw_<stamp>.mkv`, snapshots each audio ring to a WAV (silence-padded at the front, so offset 0), and opens Review with trim = the last N s before the press. Clip title = foreground window at the press (none if it was the recorder).
- `main.rs`: `arm_replay` / `disarm_replay` / `save_replay` / `poll_replay` (early FFmpeg failure tries the next capture plan) / `settle` (opens a waiting replay once Ready, re-arms after a manual recording, restarts Replay when capture settings change). Saved replays that arrive while busy queue in `pending_replays`. Starting a manual recording pauses Replay; toggling Replay during a recording only sets it to come back afterwards. Closing the window while Replay is on hides to tray. `WM_DISPLAYCHANGE` restarts it. Start-up and exit wipe `replay/`.
- UI: 4th Smart Workflow row "Instant Replay (F10 saves last N s)"; Settings "HOTKEYS" card has a second row "Save replay" + a length button (15/30/60/90 s). The two hotkeys can't be the same; Save Replay is registered only while Replay is on. Tray menu: "Instant Replay" (checked) and "Save replay (F10)" (grayed when off).
- Verified live (QSV Direct, 15 s): arming, F10 → Review with 15.0 s trim and the foreground window's title, Full Quality export 15.0 s video + audio, the sync test (§6.7 row 3), a manual F9 recording pausing and re-arming Replay, turning it off kills FFmpeg and empties the buffer, clean exit leaves nothing in temp.
- Second test round (same day): a 2.5 min run kept the app at ~70-84 MB (flat once the audio ring is full) and the buffer at `wrap` = 21 files for 15 s; a second F10 while reviewing queued and opened after the first clip was discarded; F10 while hidden in the tray saved without showing the window, and the clip was waiting in Review; `WM_DISPLAYCHANGE` restarted FFmpeg; killing FFmpeg shows "Instant Replay stopped: FFmpeg quit unexpectedly." and turns the switch off (within 6 s of a start it tries the next capture plan instead).
- Bug found and fixed in that round: with Replay on and nothing else happening there was no UI timer, so a dead FFmpeg went unnoticed (switch stayed on, saves failed, closing hid to tray). `sync_timer` now runs a 500 ms tick while Replay is on.
- Seen once, not reproduced: during a run where the screen seems to have been off (all PrintWindow shots black), one buffer folder held 36 segment files instead of 21. A later run with the screen on held exactly 21.
- Release profile switched to `opt-level = "z"`: binary 671 KB (was 726 KB with `"s"`), back under the ~700 KB target. FFmpeg does the heavy work, so the speed cost doesn't matter; replay save + export re-checked with it.

---

## 7. Summary of `Cargo.toml` & `Settings` Changes

### `Cargo.toml` (`windows` features to add)
- Phase 2: `"Win32_UI_Shell_PropertiesSystem"`, `"Win32_Devices_FunctionDiscovery"`
- Phase 1, 3, 4, 5: **No new features needed** (D2D, DXGI, DWM, GDI, Shell, Audio, Hotkey, HiDpi and `Win32_System_Threading` — for `QueryFullProcessImageNameW` window slugs — are already enabled). `PropVariantToStringAlloc` comes with Phase 2's `Win32_UI_Shell_PropertiesSystem`.

### `Settings` additions (all `#[serde(default)]` for backwards compatibility)
```rust
// Phase 1
pub minimize_to_tray: bool,           // default: false (always hides to tray while Replay is armed)
pub start_minimized: bool,            // default: false
pub tray_hint_shown: bool,            // default: false
// Phase 2
pub record_hotkey: Hotkey,            // default: F9
pub replay_hotkey: Hotkey,            // default: F10
pub sys_audio_device_id: Option<String>,
pub mic_device_id: Option<String>,
// Phase 3
pub capture_mode: CaptureMode,        // default: Monitor
pub last_region: Option<RegionRect>,
// Phase 4
pub preview_hwaccel_ok: Option<bool>, // cached after first preview; None = untested
// Phase 5 (armed state is NOT persisted — never auto-arms on launch)
pub replay_seconds: u32,              // default: 30
```
