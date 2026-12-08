# Screen Recorder

An ultra-lightweight, zero-bloat native Windows screen recorder built in Rust + Win32 + Direct2D.

## Why it's faster & cleaner than OBS for local clips
- **Tiny native binary & instant startup:** Pure Win32 + Direct2D + DirectWrite (no Qt, no Electron, no Chromium Browser Source, no streaming docks).
- **Hardware-accelerated capture:** DXGI Desktop Duplication (`ddagrab`) with auto-detected GPU H.264 encoding (`NVENC` / `AMF` / `QSV` / `Media Foundation` / `x264` fallback).
- **Native WASAPI audio:** Captures desktop/game audio (WASAPI loopback) and microphone out of the box — no Virtual Audio Cable needed — with a live audio level meter.
- **Auto-Cut Alt+Tab:** Automatically tracks when you Alt+Tab away from the recorder onto your game/app and when you Alt+Tab back to hit Stop, cleanly trimming the dead start & end (with an interactive trim bar to fine-tune or reset).
- **Hide From Capture:** Uses `WDA_EXCLUDEFROMCAPTURE` so the recorder window is invisible in recordings.
- **One-click Save for Discord:** Auto-fits any clip under **10 MB (Discord Free)** or **50 MB (Discord Nitro)** with adaptive bitrate/resolution scaling + `+faststart` MP4, and automatically copies the file to your clipboard (`CF_HDROP`) so you can press **`Ctrl+V`** straight into Discord.
- **Global Hotkey:** Press **`F9`** anywhere to start/stop recording.
- **Instant Replay:** Turn it on and press **`F10`** to save the last 15-90 seconds you just saw, straight into trim and Discord export.

## Build & Run
Requires Rust (`cargo`) and `ffmpeg.exe` on `PATH` (or next to `screen-recorder.exe`).

```powershell
cargo build --release
.\target\release\screen-recorder.exe
```

## License

MIT, see [LICENSE](LICENSE).
