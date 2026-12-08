//! Whether any app has a microphone open right now (Discord call, Teams, this app's own
//! Replay...): any capture device with an active WASAPI audio session. Every app's mic use
//! goes through these sessions, whatever API it uses (WASAPI, DirectShow, WinRT).
//!
//! (The privacy "ConsentStore" registry log looked simpler but isn't reliable: on the test
//! laptop it had logged nothing for weeks, and FFmpeg holding the mic left no entry.)
//!
//! Why it matters: on the Intel Smart Sound laptop, an open mic halves QSV Direct
//! (~57 -> ~25 fps), whoever opened it. See `capture_plans`.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::Win32::Media::Audio::{
    eCapture, AudioSessionStateActive, IAudioSessionManager2, IMMDeviceEnumerator, MMDeviceEnumerator,
    DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};

/// Cached for a second: the encoder badge asks on every repaint.
static CACHE: Mutex<Option<(Instant, bool)>> = Mutex::new(None);

/// True if some app (any app, including this one) has a microphone open now.
/// Needs COM on the calling thread (the UI thread has it).
pub fn mic_in_use() -> bool {
    if let Ok(c) = CACHE.lock() {
        if let Some((at, v)) = *c {
            if at.elapsed() < Duration::from_secs(1) {
                return v;
            }
        }
    }
    let v = unsafe { any_active_capture_session() }.unwrap_or(false);
    if let Ok(mut c) = CACHE.lock() {
        *c = Some((Instant::now(), v));
    }
    v
}

unsafe fn any_active_capture_session() -> windows::core::Result<bool> {
    unsafe {
        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let devices = enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)?;
        for i in 0..devices.GetCount()? {
            let Ok(device) = devices.Item(i) else { continue };
            let Ok(manager) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
                continue;
            };
            let Ok(sessions) = manager.GetSessionEnumerator() else { continue };
            for j in 0..sessions.GetCount().unwrap_or(0) {
                let Ok(session) = sessions.GetSession(j) else { continue };
                if session.GetState().is_ok_and(|s| s == AudioSessionStateActive) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    /// Opt-in: prints what Windows says now. Run once with the mic closed and once while
    /// another app (e.g. `ffmpeg -f dshow -i audio=...`) holds it open.
    #[test]
    #[ignore]
    fn print_mic_in_use() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        }
        println!("MIC_IN_USE={}", super::mic_in_use());
    }
}
