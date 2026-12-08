Screen Recorder privacy policy

Screen Recorder does not collect, track, or upload your recordings, audio, settings, or any
personal information. Everything you record stays on your PC unless you share it yourself.

What it keeps on your PC:
- Your settings in `%APPDATA%\ScreenRecorder\settings.json`.
- Temporary raw recordings and Instant Replay segments in `%TEMP%\screen-recorder-clips`, removed
  when you start a new recording or exit the app.
- Exported MP4 files in your chosen save folder (defaults to `Videos\Screen Recorder`).
- If you choose "Start with Windows" during install, an entry in the current user's Run key.

Network use:
- Update checks: once a day after launch (and when you click "Check for updates" in the tray
  menu), the app asks GitHub (github.com) for the latest release version. If you choose to install
  an update, it downloads the installer and its signature from GitHub. These requests send no
  personal data beyond standard web request metadata (IP address and `ScreenRecorder/<version>`
  User-Agent). You can disable automatic update checks by setting `"check_for_updates": false` in
  `%APPDATA%\ScreenRecorder\settings.json`.
- Optional FFmpeg install: if FFmpeg is missing and you click "Install FFmpeg", the app runs
  Windows' built-in `winget` to install `Gyan.FFmpeg.Essentials`.
