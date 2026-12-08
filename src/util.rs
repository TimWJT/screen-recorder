//! Small Windows & formatting helpers.

use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::OnceLock;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HINSTANCE};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{FOLDERID_Videos, SHGetKnownFolderPath, ShellExecuteW, KF_FLAG_DEFAULT};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn hinstance() -> HINSTANCE {
    unsafe { GetModuleHandleW(None).unwrap_or_default().into() }
}

/// A Job Object that kills every process in it when this app exits (its handle is never
/// closed, so Windows closes it when the process ends, even on a crash). Stored as usize
/// because HANDLE isn't Sync. 0 = couldn't be created.
fn app_job() -> Option<HANDLE> {
    static JOB: OnceLock<usize> = OnceLock::new();
    let raw = *JOB.get_or_init(|| unsafe {
        let Ok(job) = CreateJobObjectW(None, PCWSTR::null()) else {
            return 0;
        };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let set = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if set.is_err() {
            let _ = CloseHandle(job);
            return 0;
        }
        job.0 as usize
    });
    (raw != 0).then_some(HANDLE(raw as *mut core::ffi::c_void))
}

/// Make sure an FFmpeg child dies with the app, so closing mid-export or mid-recording
/// never leaves a stray FFmpeg running (and finishing a file the user threw away).
pub fn kill_with_app(child: &Child) {
    if let Some(job) = app_job() {
        unsafe {
            let _ = AssignProcessToJobObject(job, HANDLE(child.as_raw_handle()));
        }
    }
}

/// Returns the user's Videos folder (falling back to `%USERPROFILE%\Videos` or current dir).
pub fn default_videos_dir() -> PathBuf {
    unsafe {
        if let Ok(pwstr) = SHGetKnownFolderPath(&FOLDERID_Videos, KF_FLAG_DEFAULT, None) {
            let s = pwstr.to_string().unwrap_or_default();
            windows::Win32::System::Com::CoTaskMemFree(Some(pwstr.0 as *const _));
            if !s.is_empty() {
                let p = PathBuf::from(s).join("Screen Recorder");
                let _ = std::fs::create_dir_all(&p);
                return p;
            }
        }
    }
    let fallback = std::env::var("USERPROFILE")
        .map(|u| PathBuf::from(u).join("Videos").join("Screen Recorder"))
        .unwrap_or_else(|_| PathBuf::from("Recordings"));
    let _ = std::fs::create_dir_all(&fallback);
    fallback
}

/// Temporary staging folder for raw recordings before trim/export.
pub fn temp_dir() -> PathBuf {
    let dir = std::env::temp_dir().join("screen-recorder-clips");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Format seconds as `MM:SS.d` (e.g. `01:23.4`).
pub fn format_time(secs: f64) -> String {
    let tenths = (secs.max(0.0) * 10.0).round() as u64;
    let mins = tenths / 600;
    let rem = (tenths % 600) as f64 / 10.0;
    format!("{:02}:{:04.1}", mins, rem)
}

/// Format bytes as a compact human-readable string (e.g. `8.4 MB`).
pub fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    } else {
        format!("{} B", bytes)
    }
}

/// Open a file or folder in Windows Explorer / default player.
pub fn open_in_shell(path: &Path) {
    let verb = wide("open");
    let target = wide(&path.to_string_lossy());
    unsafe {
        let _ = ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(target.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// Reveal a file selected inside Windows Explorer.
pub fn reveal_in_explorer(path: &Path) {
    let verb = wide("open");
    let explorer = wide("explorer.exe");
    let args = wide(&format!("/select,\"{}\"", path.to_string_lossy()));
    unsafe {
        let _ = ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(explorer.as_ptr()),
            PCWSTR(args.as_ptr()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// Locate `ffmpeg.exe` either next to the executable or on `PATH`.
pub fn find_ffmpeg() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let local = dir.join("ffmpeg.exe");
            if local.is_file() {
                return Some(local);
            }
        }
    }
    if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        let app_ff = PathBuf::from(&local_app).join("ScreenRecorder\\ffmpeg.exe");
        if app_ff.is_file() {
            return Some(app_ff);
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("ffmpeg.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    // Check common WinGet install path
    if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        let winget = PathBuf::from(local_app).join("Microsoft\\WinGet\\Packages");
        if let Ok(entries) = std::fs::read_dir(winget) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_lowercase();
                if name.contains("ffmpeg") {
                    if let Some(found) = find_file_recursive(&entry.path(), "ffmpeg.exe", 3) {
                        return Some(found);
                    }
                }
            }
        }
    }
    None
}

/// Install FFmpeg via WinGet (`Gyan.FFmpeg.Essentials`) without opening a console window.
pub fn install_ffmpeg_via_winget() -> Result<PathBuf, String> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let status = Command::new("winget")
        .creation_flags(CREATE_NO_WINDOW)
        .args([
            "install",
            "--id",
            "Gyan.FFmpeg.Essentials",
            "--exact",
            "--silent",
            "--accept-source-agreements",
            "--accept-package-agreements",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|_| {
            "WinGet isn't available here. Download FFmpeg manually and put ffmpeg.exe next to this app.".to_string()
        })?;

    if let Some(found) = find_ffmpeg() {
        return Ok(found);
    }
    if !status.success() {
        return Err(
            "WinGet couldn't install FFmpeg. Run `winget install Gyan.FFmpeg` in PowerShell or put ffmpeg.exe next to this app."
                .into(),
        );
    }
    Err("FFmpeg installed, but couldn't be found yet. Restart Screen Recorder.".into())
}

fn find_file_recursive(dir: &Path, filename: &str, depth: usize) -> Option<PathBuf> {
    if depth == 0 {
        return None;
    }
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_file() && p.file_name().and_then(|n| n.to_str()).map(|n| n.eq_ignore_ascii_case(filename)).unwrap_or(false) {
            return Some(p);
        } else if p.is_dir() {
            if let Some(found) = find_file_recursive(&p, filename, depth - 1) {
                return Some(found);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_time_and_bytes() {
        assert_eq!(format_time(83.44), "01:23.4");
        assert_eq!(format_time(59.96), "01:00.0");
        assert_eq!(format_time(-1.0), "00:00.0");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(8 * 1024 * 1024 + 400_000), "8.4 MB");
    }
}
