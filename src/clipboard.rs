//! Put a video file onto the Windows clipboard as `CF_HDROP` so `Ctrl+V` pastes it straight into Discord.

use std::mem::size_of;
use std::path::Path;

use windows::Win32::Foundation::{GlobalFree, HANDLE, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GHND};
use windows::Win32::UI::Shell::DROPFILES;

const CF_HDROP: u32 = 15;

pub fn copy_file_to_clipboard(hwnd: HWND, path: &Path) -> Result<(), String> {
    let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    // Strip extended-length prefix `\\?\` because Discord/Explorer prefer standard paths in CF_HDROP.
    let s = abs.to_string_lossy();
    let clean = s.strip_prefix(r"\\?\").unwrap_or(&s);

    // Double-null-terminated UTF-16 path list
    let mut wide_chars: Vec<u16> = clean.encode_utf16().collect();
    wide_chars.push(0);
    wide_chars.push(0);

    let header_size = size_of::<DROPFILES>();
    let total_bytes = header_size + wide_chars.len() * size_of::<u16>();

    unsafe {
        let hmem = GlobalAlloc(GHND, total_bytes)
            .map_err(|e| format!("GlobalAlloc failed: {e}"))?;
        let ptr = GlobalLock(hmem) as *mut u8;
        if ptr.is_null() {
            let _ = GlobalFree(Some(hmem));
            return Err("GlobalLock failed".into());
        }

        let header = ptr as *mut DROPFILES;
        (*header).pFiles = header_size as u32;
        (*header).fWide = true.into();

        std::ptr::copy_nonoverlapping(
            wide_chars.as_ptr() as *const u8,
            ptr.add(header_size),
            wide_chars.len() * size_of::<u16>(),
        );
        let _ = GlobalUnlock(hmem);

        // Clipboard History, Discord and browsers hold the clipboard briefly; retry for ~100 ms.
        let mut opened = false;
        for _ in 0..8 {
            if OpenClipboard(Some(hwnd)).is_ok() {
                opened = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(12));
        }
        if !opened {
            let _ = GlobalFree(Some(hmem));
            return Err("Couldn't copy: another app is using the clipboard. Try Copy again.".into());
        }
        let _ = EmptyClipboard();
        let res = SetClipboardData(CF_HDROP, Some(HANDLE(hmem.0)));
        let _ = CloseClipboard();

        if res.is_err() {
            let _ = GlobalFree(Some(hmem));
            return Err("SetClipboardData failed".into());
        }
    }
    Ok(())
}
