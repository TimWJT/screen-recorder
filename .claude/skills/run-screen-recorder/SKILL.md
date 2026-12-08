---
name: run-screen-recorder
description: Launch and drive Screen Recorder (Rust/Win32/Direct2D) to check it works (record, F9, auto-cut, trim, exports, Yes/No prompts). Use when Tim asks to run, try or test the screen recorder.
---

# Run Screen Recorder (verified 2026-12-07)

Paths: app `Coding/App Development/screen-recorder`, exe `target\release\screen-recorder.exe`, ffmpeg from WinGet on PATH.
Settings `%APPDATA%\ScreenRecorder\settings.json`, exports `%USERPROFILE%\Videos\Screen Recorder`, raw clips `C:\Users\Tim\AppData\Local\Temp\screen-recorder-clips` (the real user TEMP, not the agent's).

1. Back up: copy settings.json if it exists; list existing exports.
2. The window is excluded from capture by default (`hide_from_capture`), so screenshots show nothing. Write settings.json with `"hide_from_capture": false` before launch (all fields: monitor_index 0, fps 60, quality "High", capture_system_audio true, capture_mic false, auto_cut_alt_tab true, auto_copy_discord true, save_dir).
3. `cargo build --release`, then `Start-Process target\release\screen-recorder.exe`.
   - Pick the encoder by writing `cached_encoder` ("h264_nvenc"/"h264_qsv") and `cached_qsv` into settings.json. With the mic on and NVENC cached it records with NVENC, otherwise QSV Direct. Measure fps with a small `ffplay testsrc2` window moving (a still screen gives few frames).
4. request_access with the full exe path (the name "Screen Recorder" doesn't resolve).
5. The computer-use `screenshot` returns a blank grey screen on this PC. Take screenshots with GDI instead (PowerShell: `SetProcessDPIAware`, `Graphics.CopyFromScreen`, save PNG, Read it); get the window rect with `GetWindowRect` after `SetProcessDPIAware`.
   Click coords for computer-use = physical pixel / 2.304 (3200x2000 maps to 1389x868).
6. Avoid `computer_batch`, `wait` and `key`: they kept aborting with "user interrupt". Single `left_click` / `left_click_drag` calls work.
7. Drive it:
   - Start: click **Start Recording (F9)**. Play sound from PowerShell (`(New-Object Media.SoundPlayer 'C:\Windows\Media\Windows Notify System Generic.wav').PlaySync()`).
   - F9 global hotkey: send it with `keybd_event(0x78,...)` from PowerShell; it starts and stops.
   - Auto-cut: start, `open_application Notepad`, wait, click back on the recorder, Stop → Review says "Auto-Cut removed Xs of Alt+Tab" and shows trim handles; drag a handle with `left_click_drag`.
   - Exports: **Full Quality MP4**, **Save for Discord** (copies the file to the clipboard). Check with `ffprobe -show_entries stream=codec_type,duration`.
   - Prompts (default No): New Recording on an unsaved clip, and closing during recording/unsaved review. Click No/Yes on the MessageBox.
   - No computer-use needed: PowerShell can drive it. Find windows with `EnumWindows` + the process id (`FindWindow` with `$null` passes "" and fails). Click with `ClientToScreen` + `SetCursorPos` + `mouse_event` (posted WM_LBUTTONDOWN didn't register). Answer a MessageBox with `PostMessage(dialog, WM_COMMAND, 6=Yes / 7=No)`. Review screen at 200%: Full Quality MP4 is at client (690, 634) physical px.
8. Clean up: close the app (X → Yes), close Notepad, delete only the exports you made, restore or delete settings.json (and the `ScreenRecorder` folder if it didn't exist). The empty `Videos\Screen Recorder` folder can't be removed (access denied); leave it.
