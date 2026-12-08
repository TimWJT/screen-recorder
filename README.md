# Screen Recorder

An ultra-lightweight, zero-bloat native Windows screen recorder built in Rust + Win32 + Direct2D.

## Download

[![Download for Windows (recommended)](assets/download-button.svg)](https://github.com/TimWJT/screen-recorder/releases/latest)

**Not sure which file to pick? Click the green button**, then click the same green button at the top of the page it opens. Open the file it downloads and follow the steps.

| You want | Download the file ending in |
|---|---|
| **Install it** (Start menu, optional start with Windows, auto-updates) | **`_x64-setup.exe`** |
| **No install**, just run it | **`_x64-portable.exe`** |

Needs Windows 10 or 11, 64-bit.

### FFmpeg
Screen Recorder uses FFmpeg to record and export. If FFmpeg isn't installed yet, click **Install FFmpeg (One-Click)** inside the app (uses WinGet), or run `winget install Gyan.FFmpeg` in PowerShell, or put `ffmpeg.exe` next to the app.

## Why it's faster & cleaner than OBS for local clips
- **Tiny native binary & instant startup:** Pure Win32 + Direct2D + DirectWrite (no Qt, no Electron, no Chromium Browser Source, no streaming docks).
- **Hardware-accelerated capture:** DXGI Desktop Duplication (`ddagrab`) with auto-detected GPU H.264 encoding (`NVENC` / `QSV Direct` / `Media Foundation` / `x264` fallback). Automatically prefers NVENC when a microphone is active on Intel+NVIDIA laptops so capture stays at full 60 fps.
- **Native WASAPI audio:** Captures desktop/game audio (WASAPI loopback) and microphone out of the box — no Virtual Audio Cable needed — with a live audio level meter.
- **Auto-Cut Alt+Tab:** Automatically tracks when you Alt+Tab away from the recorder onto your game/app and when you Alt+Tab back to hit Stop, cleanly trimming the dead start & end (with an interactive trim bar to fine-tune or reset).
- **Hide From Capture:** Uses `WDA_EXCLUDEFROMCAPTURE` so the recorder window is invisible in recordings.
- **One-click Save for Discord:** Auto-fits any clip under **10 MB (Discord Free)** or **50 MB (Discord Nitro)** with adaptive bitrate/resolution scaling + `+faststart` MP4, and automatically copies the file to your clipboard (`CF_HDROP`) so you can press **`Ctrl+V`** straight into Discord.
- **Global Hotkeys:** Press **`F9`** anywhere to start/stop recording (customisable in Settings).
- **Instant Replay:** Turn it on and press **`F10`** to save the last 15–90 seconds you just saw, straight into trim and Discord export.
- **Auto-updates:** Checks GitHub once a day for new releases (or right-click tray → *Check for updates*). Installed copies verify the ECDSA P-256 release signature before running updates.

## Command line

```
screen-recorder.exe          open Screen Recorder
screen-recorder.exe --tray   start hidden in the system tray
screen-recorder.exe --quit   close any running instance cleanly
```

## Build & Run
Requires Rust (`cargo`) with the MSVC toolchain.

```powershell
cargo build --release
.\target\release\screen-recorder.exe
```

To build the installer locally (requires [Inno Setup 6](https://jrsoftware.org/isinfo.php)):

```powershell
iscc /DAppVersion=1.0.0 installer\screen-recorder.iss
```

## Release
`powershell -File tools\release.ps1 1.1.0` sets the version, runs tests, tags and pushes. GitHub Actions builds the installer and portable exe into a draft release; publish it with `gh release edit v1.1.0 --draft=false`.

- **Update signing:** Run `powershell -File tools\make-signing-key.ps1` once, commit `assets/update-key.pub`, and add the private key as the `UPDATE_SIGNING_KEY` repository secret.
- **Authenticode signing (optional):** Set the `SIGNPATH_ORGANIZATION_ID` repository variable and `SIGNPATH_API_TOKEN` secret using the artifact configs in `signpath/`. Without it, releases build unsigned.

## Privacy
See [PRIVACY.md](PRIVACY.md).

## License
MIT, see [LICENSE](LICENSE).
