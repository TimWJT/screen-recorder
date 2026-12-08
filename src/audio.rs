//! Pure native Windows WASAPI audio capture (System Loopback + Microphone) -> WAV + live level meter.
//!
//! Writing silent frames during loopback idle periods keeps the WAV timeline 100% locked to wall-clock
//! video time even when no desktop audio is playing.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
    DEVICE_STATE_ACTIVE,
    MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};

const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

// KSDATAFORMAT_SUBTYPE_IEEE_FLOAT = {00000003-0000-0010-8000-00AA00389B71}
const SUBTYPE_IEEE_FLOAT_DATA1: u32 = 0x0000_0003;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioSource {
    SystemLoopback,
    Microphone,
}

/// An audio endpoint the user can pick.
#[derive(Debug, Clone)]
pub struct AudioDeviceInfo {
    /// WASAPI endpoint ID (stable across reboots).
    pub id: String,
    /// e.g. "Headphones (Realtek Audio)".
    pub name: String,
}

/// Active output devices (for `SystemLoopback`) or microphones. Needs COM on this thread.
pub fn enumerate_audio_devices(source: AudioSource) -> Vec<AudioDeviceInfo> {
    let flow = match source {
        AudioSource::SystemLoopback => eRender,
        AudioSource::Microphone => eCapture,
    };
    let mut out = Vec::new();
    unsafe {
        let Ok(enumerator) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else {
            return out;
        };
        let Ok(list) = enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) else {
            return out;
        };
        let count = list.GetCount().unwrap_or(0);
        for i in 0..count {
            let Ok(device) = list.Item(i) else { continue };
            let Some(id) = device_id(&device) else { continue };
            let name = friendly_name(&device).unwrap_or_else(|| "Unnamed device".into());
            out.push(AudioDeviceInfo { id, name });
        }
    }
    out
}

unsafe fn device_id(device: &IMMDevice) -> Option<String> {
    let p = device.GetId().ok()?;
    let s = p.to_string().ok();
    CoTaskMemFree(Some(p.0 as *const _));
    s
}

unsafe fn friendly_name(device: &IMMDevice) -> Option<String> {
    let store = device.OpenPropertyStore(STGM_READ).ok()?;
    let mut value = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
    let text = PropVariantToStringAlloc(&value).ok();
    let _ = PropVariantClear(&mut value);
    let p = text?;
    let s = p.to_string().ok();
    CoTaskMemFree(Some(p.0 as *const _));
    s.filter(|n| !n.is_empty())
}

pub struct AudioCapture {
    stop: Arc<AtomicBool>,
    level: Arc<AtomicU32>,
    path: PathBuf,
    handle: Option<JoinHandle<Result<CaptureResult, String>>>,
}

struct CaptureResult {
    bytes: u64,
    /// Seconds between the recording's reference instant and the first audio frame.
    start_offset: f64,
    /// Something went wrong partway (device unplugged, disk full, file too long). The audio
    /// up to that point is kept and the rest is silence or cut.
    problem: Option<String>,
}

/// What [`AudioCapture::stop`] returns.
pub struct AudioStop {
    /// The WAV file and the audio start offset (seconds after the reference instant).
    pub file: Option<(PathBuf, f64)>,
    /// Why audio is missing or incomplete, in plain words, if it is.
    pub problem: Option<String>,
}

/// A WAV's data size field is 32-bit: stop writing before 4 GiB (about 6 hours at 48 kHz).
const WAV_MAX_DATA_BYTES: u64 = (u32::MAX as u64 - 64) / 4 * 4;

impl AudioCapture {
    /// `reference` is the instant the video recording was started; the returned offset in
    /// [`AudioCapture::stop`] is measured from it so export can line audio up with video.
    /// `device_id`: a WASAPI endpoint ID, or `None` for the Windows default. If that device is
    /// gone, the default is used and the stop result says so.
    pub fn start(
        source: AudioSource,
        device_id: Option<String>,
        out_path: PathBuf,
        reference: Instant,
    ) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let level = Arc::new(AtomicU32::new(0));
        let stop_c = stop.clone();
        let level_c = level.clone();
        let path_c = out_path.clone();

        let handle = thread::Builder::new()
            .name(format!("wasapi-{source:?}"))
            .spawn(move || {
                let mut sink = WavSink { path: path_c, writer: None };
                run_capture(source, device_id, &mut sink, stop_c, level_c, reference)
            })
            .map_err(|e| format!("Failed to spawn audio thread: {e}"))?;

        Ok(Self {
            stop,
            level,
            path: out_path,
            handle: Some(handle),
        })
    }

    /// Current audio peak level in `0.0..=1.0`.
    pub fn level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }

    /// Stop capture, finalize the WAV header, and say what was recorded.
    pub fn stop(mut self) -> AudioStop {
        self.stop.store(true, Ordering::SeqCst);
        let outcome = match self.handle.take().map(|h| h.join()) {
            Some(Ok(Ok(res))) if res.bytes > 0 => {
                return AudioStop {
                    file: Some((std::mem::take(&mut self.path), res.start_offset)),
                    problem: res.problem,
                };
            }
            Some(Ok(Ok(res))) => res.problem.or_else(|| Some("no sound data arrived".into())),
            Some(Ok(Err(e))) => Some(e),
            Some(Err(_)) => Some("the audio thread crashed".into()),
            None => None,
        };
        // Nothing usable: don't leave an empty/partial WAV behind in %TEMP%.
        let _ = std::fs::remove_file(&self.path);
        AudioStop {
            file: None,
            problem: outcome,
        }
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Where captured 16-bit stereo frames go: a WAV file (recordings) or a memory ring (replay).
trait FrameSink {
    fn begin(&mut self, sample_rate: u32, start: Instant) -> Result<(), String>;
    fn push(&mut self, pcm: &[u8], total: &mut u64, writing: &mut bool, problem: &mut Option<String>);
    /// Non-fatal setup warning (e.g. chosen device unplugged, using default).
    fn note_problem(&mut self, _msg: &str) {}
    /// The device went away partway; `at` = seconds of audio before that.
    fn lost(&mut self, _at: f64) {}
    fn finish(&mut self, sample_rate: u32, total: u64) -> Result<(), String>;
}

struct WavSink {
    path: PathBuf,
    writer: Option<BufWriter<File>>,
}

impl FrameSink for WavSink {
    fn begin(&mut self, sample_rate: u32, _start: Instant) -> Result<(), String> {
        let file = File::create(&self.path).map_err(|e| format!("Create WAV: {e}"))?;
        let mut writer = BufWriter::with_capacity(64 * 1024, file);
        write_wav_header(&mut writer, sample_rate, 2, 16, 0).map_err(|e| format!("Write WAV header: {e}"))?;
        self.writer = Some(writer);
        Ok(())
    }

    fn push(&mut self, pcm: &[u8], total: &mut u64, writing: &mut bool, problem: &mut Option<String>) {
        if let Some(w) = self.writer.as_mut() {
            write_frames(w, pcm, total, writing, problem);
        }
    }

    fn finish(&mut self, sample_rate: u32, total: u64) -> Result<(), String> {
        let Some(mut writer) = self.writer.take() else {
            return Ok(());
        };
        let data_bytes = total * 4;
        writer.flush().map_err(|e| format!("Flush WAV: {e}"))?;
        let mut inner = writer.into_inner().map_err(|e| format!("Into inner WAV: {e}"))?;
        inner.seek(SeekFrom::Start(0)).map_err(|e| format!("Seek WAV: {e}"))?;
        write_wav_header(&mut inner, sample_rate, 2, 16, data_bytes.min(WAV_MAX_DATA_BYTES) as u32)
            .map_err(|e| format!("Finalize WAV header: {e}"))?;
        let _ = inner.flush();
        Ok(())
    }
}

/// The last few seconds of one audio source, in memory (Instant Replay).
pub struct AudioRing {
    sample_rate: u32,
    /// When frame 0 was captured. Frame `k` happened at `start + k / sample_rate`.
    start: Option<Instant>,
    /// 16-bit stereo frames (4 bytes each), oldest first.
    buf: VecDeque<u8>,
    keep_secs: u32,
    max_bytes: usize,
    /// Frames ever pushed, including padded silence.
    total_frames: u64,
    /// Set when the device went away; the rest is silence.
    pub problem: Option<String>,
}

impl AudioRing {
    pub fn new(keep_secs: u32) -> Self {
        AudioRing {
            sample_rate: 48_000,
            start: None,
            buf: VecDeque::new(),
            keep_secs,
            max_bytes: 0,
            total_frames: 0,
            problem: None,
        }
    }

    fn reset(&mut self, sample_rate: u32, start: Instant) {
        self.sample_rate = sample_rate.max(1);
        self.start = Some(start);
        self.buf.clear();
        self.max_bytes = self.keep_secs as usize * self.sample_rate as usize * 4;
        self.total_frames = 0;
        self.problem = None;
    }

    fn push(&mut self, pcm: &[u8]) {
        let n = pcm.len() / 4 * 4;
        self.buf.extend(&pcm[..n]);
        let over = self.buf.len().saturating_sub(self.max_bytes) / 4 * 4;
        self.buf.drain(..over);
        self.total_frames += n as u64 / 4;
    }

    /// Up to `secs` of audio starting at wall-clock `from`. If that moment is before capture
    /// began or already dropped, the gap is filled with silence so the audio still lines up
    /// with the video from its first frame (export can't delay audio, only skip into it).
    fn slice(&self, from: Instant, secs: f64) -> Option<Vec<u8>> {
        let start = self.start?;
        let rate = self.sample_rate as f64;
        let rel = match from.checked_duration_since(start) {
            Some(d) => d.as_secs_f64(),
            None => -start.duration_since(from).as_secs_f64(),
        };
        let want = (rel * rate).round() as i64;
        let held = (self.buf.len() / 4) as i64;
        let first = self.total_frames as i64 - held;
        let begin = want.max(first);
        // A little extra at the end: export trims to the video anyway.
        let end = (want + (secs * rate).ceil() as i64 + self.sample_rate as i64 / 10).min(self.total_frames as i64);
        if begin >= self.total_frames as i64 || end <= want {
            return None;
        }
        let gap = (begin - want).min(end - want).max(0) as usize;
        let gap = gap.min(self.sample_rate as usize * 600);
        let from_byte = ((begin - first) * 4) as usize;
        let to_byte = ((end.max(begin) - first) * 4) as usize;
        let mut pcm = vec![0u8; gap * 4];
        pcm.extend(self.buf.range(from_byte..to_byte));
        Some(pcm)
    }

    /// Write the audio for `secs` seconds from `from` as a WAV whose start lines up with
    /// `from` (so its offset against the video is 0).
    pub fn snapshot_wav(ring: &Mutex<AudioRing>, from: Instant, secs: f64, out_path: &Path) -> Result<PathBuf, String> {
        let (pcm, rate) = {
            let r = ring.lock().map_err(|_| "audio buffer unavailable".to_string())?;
            let pcm = r.slice(from, secs).ok_or("no audio in the buffer for that moment")?;
            (pcm, r.sample_rate)
        };
        let mut f = BufWriter::new(File::create(out_path).map_err(|e| format!("Create WAV: {e}"))?);
        write_wav_header(&mut f, rate, 2, 16, pcm.len() as u32)
            .and_then(|_| f.write_all(&pcm))
            .and_then(|_| f.flush())
            .map_err(|e| format!("Write WAV: {e}"))?;
        Ok(out_path.to_path_buf())
    }
}

struct RingSink(Arc<Mutex<AudioRing>>);

impl FrameSink for RingSink {
    fn begin(&mut self, sample_rate: u32, start: Instant) -> Result<(), String> {
        if let Ok(mut r) = self.0.lock() {
            r.reset(sample_rate, start);
        }
        Ok(())
    }

    fn push(&mut self, pcm: &[u8], total: &mut u64, _writing: &mut bool, _problem: &mut Option<String>) {
        if let Ok(mut r) = self.0.lock() {
            r.push(pcm);
        }
        *total += pcm.len() as u64 / 4;
    }

    fn note_problem(&mut self, msg: &str) {
        if let Ok(mut r) = self.0.lock() {
            r.problem = Some(msg.to_string());
        }
    }

    fn lost(&mut self, at: f64) {
        if let Ok(mut r) = self.0.lock() {
            r.problem = Some(format!(
                "the audio device was unplugged or switched {} into replay; after that it's silent",
                crate::util::format_time(at)
            ));
        }
    }

    fn finish(&mut self, _sample_rate: u32, _total: u64) -> Result<(), String> {
        Ok(())
    }
}

/// Captures one audio source into an [`AudioRing`] until stopped (Instant Replay).
pub struct AudioRingCapture {
    stop: Arc<AtomicBool>,
    ring: Arc<Mutex<AudioRing>>,
    handle: Option<JoinHandle<Result<CaptureResult, String>>>,
}

impl AudioRingCapture {
    pub fn start(source: AudioSource, device_id: Option<String>, keep_secs: u32) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let level = Arc::new(AtomicU32::new(0));
        let ring = Arc::new(Mutex::new(AudioRing::new(keep_secs)));
        let (stop_c, level_c, ring_c) = (stop.clone(), level, ring.clone());
        let handle = thread::Builder::new()
            .name(format!("replay-{source:?}"))
            .spawn(move || {
                let mut sink = RingSink(ring_c.clone());
                let res = run_capture(source, device_id, &mut sink, stop_c, level_c, Instant::now());
                if let Err(ref e) = res {
                    if let Ok(mut r) = ring_c.lock() {
                        if r.problem.is_none() {
                            r.problem = Some(e.clone());
                        }
                    }
                }
                res
            })
            .map_err(|e| format!("Failed to spawn audio thread: {e}"))?;
        Ok(Self { stop, ring, handle: Some(handle) })
    }

    pub fn ring(&self) -> Arc<Mutex<AudioRing>> {
        self.ring.clone()
    }

}

impl Drop for AudioRingCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn run_capture(
    source: AudioSource,
    device_id: Option<String>,
    sink: &mut dyn FrameSink,
    stop: Arc<AtomicBool>,
    level: Arc<AtomicU32>,
    reference: Instant,
) -> Result<CaptureResult, String> {
    let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
    let res = run_capture_inner(source, device_id.as_deref(), sink, &stop, &level, reference);
    if com_ok {
        unsafe {
            CoUninitialize();
        }
    }
    level.store(0f32.to_bits(), Ordering::Relaxed);
    res
}

fn run_capture_inner(
    source: AudioSource,
    device_id: Option<&str>,
    sink: &mut dyn FrameSink,
    stop: &Arc<AtomicBool>,
    level: &Arc<AtomicU32>,
    reference: Instant,
) -> Result<CaptureResult, String> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("IMMDeviceEnumerator: {e}"))?;

        let (flow, flags) = match source {
            AudioSource::SystemLoopback => (eRender, AUDCLNT_STREAMFLAGS_LOOPBACK),
            AudioSource::Microphone => (eCapture, 0),
        };

        let mut problem: Option<String> = None;
        let chosen = device_id.and_then(|id| {
            let wide = crate::util::wide(id);
            let dev = enumerator.GetDevice(PCWSTR(wide.as_ptr())).ok()?;
            // Unplugged devices still resolve by ID but can't be opened: check it's active.
            let state = dev.GetState().ok()?;
            (state == DEVICE_STATE_ACTIVE).then_some(dev)
        });
        if device_id.is_some() && chosen.is_none() {
            problem = Some(match source {
                AudioSource::SystemLoopback => {
                    "chosen output not found, recorded the Windows default".into()
                }
                AudioSource::Microphone => {
                    "chosen mic not found, recorded the Windows default".into()
                }
            });
        }
        let device = match chosen {
            Some(d) => d,
            None => enumerator.GetDefaultAudioEndpoint(flow, eConsole).map_err(|_| match source {
                AudioSource::SystemLoopback => "no audio output device is set up".to_string(),
                AudioSource::Microphone => "no microphone found".to_string(),
            })?,
        };

        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("Activate IAudioClient: {e}"))?;

        let mix_ptr = client
            .GetMixFormat()
            .map_err(|e| format!("GetMixFormat: {e}"))?;
        let mix = *mix_ptr;

        let sample_rate = mix.nSamplesPerSec;
        let in_channels = mix.nChannels.max(1) as usize;
        let bits_per_sample = mix.wBitsPerSample;
        let is_float = is_float_format(mix_ptr);

        // 100ms buffer in 100-ns units
        let buffer_duration: i64 = 1_000_000;
        let init_res = client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            buffer_duration,
            0,
            mix_ptr,
            None,
        );
        CoTaskMemFree(Some(mix_ptr as *const _));
        init_res.map_err(|e| format!("IAudioClient::Initialize: {e}"))?;

        let capture: IAudioCaptureClient = client
            .GetService()
            .map_err(|e| format!("GetService IAudioCaptureClient: {e}"))?;

        // Output format: 16-bit PCM, stereo, device sample_rate.
        client.Start().map_err(|e| format!("IAudioClient::Start: {e}"))?;
        // After the device goes away (unplugged, default device switched) WASAPI only returns
        // AUDCLNT_E_DEVICE_INVALIDATED. Keep padding silence so the WAV stays in step with the
        // video, and say so afterwards instead of silently recording nothing.
        let mut device_lost = false;
        // Stop writing after a disk error or at the WAV size limit.
        let mut writing = true;

        let start_time = Instant::now();
        let start_offset = start_time.saturating_duration_since(reference).as_secs_f64();
        if let Err(e) = sink.begin(sample_rate, start_time) {
            let _ = client.Stop();
            return Err(e);
        }
        if let Some(ref p) = problem {
            sink.note_problem(p);
        }
        let mut lost_reported = false;
        let mut total_frames_written: u64 = 0;
        let mut pcm_buf: Vec<u8> = Vec::with_capacity(16384);

        while !stop.load(Ordering::Relaxed) {
            let mut got_packet = false;
            while !device_lost {
                let packet_len = match capture.GetNextPacketSize() {
                    Ok(n) => n,
                    Err(_) => {
                        device_lost = true;
                        break;
                    }
                };
                if packet_len == 0 {
                    break;
                }
                got_packet = true;

                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut num_frames: u32 = 0;
                let mut buf_flags: u32 = 0;

                if capture
                    .GetBuffer(&mut data_ptr, &mut num_frames, &mut buf_flags, None, None)
                    .is_err()
                {
                    device_lost = true;
                    break;
                }

                pcm_buf.clear();
                let mut peak: f32 = 0.0;
                let silent = (buf_flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null();

                if silent {
                    pcm_buf.resize(num_frames as usize * 4, 0);
                } else if is_float && bits_per_sample == 32 {
                    let samples = std::slice::from_raw_parts(
                        data_ptr as *const f32,
                        num_frames as usize * in_channels,
                    );
                    for frame in samples.chunks_exact(in_channels) {
                        let l = frame[0].clamp(-1.0, 1.0);
                        let r = if in_channels > 1 { frame[1].clamp(-1.0, 1.0) } else { l };
                        peak = peak.max(l.abs()).max(r.abs());
                        let li = (l * 32767.0) as i16;
                        let ri = (r * 32767.0) as i16;
                        pcm_buf.extend_from_slice(&li.to_le_bytes());
                        pcm_buf.extend_from_slice(&ri.to_le_bytes());
                    }
                } else if !is_float && bits_per_sample == 32 {
                    let samples = std::slice::from_raw_parts(
                        data_ptr as *const i32,
                        num_frames as usize * in_channels,
                    );
                    for frame in samples.chunks_exact(in_channels) {
                        let li = (frame[0] >> 16) as i16;
                        let ri = if in_channels > 1 { (frame[1] >> 16) as i16 } else { li };
                        peak = peak.max((li as f32 / 32768.0).abs()).max((ri as f32 / 32768.0).abs());
                        pcm_buf.extend_from_slice(&li.to_le_bytes());
                        pcm_buf.extend_from_slice(&ri.to_le_bytes());
                    }
                } else if !is_float && bits_per_sample == 24 {
                    let bytes = std::slice::from_raw_parts(
                        data_ptr as *const u8,
                        num_frames as usize * in_channels * 3,
                    );
                    for frame in bytes.chunks_exact(in_channels * 3) {
                        // Keep the top 16 bits of each little-endian 24-bit sample.
                        let li = i16::from_le_bytes([frame[1], frame[2]]);
                        let ri = if in_channels > 1 { i16::from_le_bytes([frame[4], frame[5]]) } else { li };
                        peak = peak.max((li as f32 / 32768.0).abs()).max((ri as f32 / 32768.0).abs());
                        pcm_buf.extend_from_slice(&li.to_le_bytes());
                        pcm_buf.extend_from_slice(&ri.to_le_bytes());
                    }
                } else if bits_per_sample == 16 {
                    let samples = std::slice::from_raw_parts(
                        data_ptr as *const i16,
                        num_frames as usize * in_channels,
                    );
                    for frame in samples.chunks_exact(in_channels) {
                        let li = frame[0];
                        let ri = if in_channels > 1 { frame[1] } else { li };
                        peak = peak.max((li as f32 / 32768.0).abs()).max((ri as f32 / 32768.0).abs());
                        pcm_buf.extend_from_slice(&li.to_le_bytes());
                        pcm_buf.extend_from_slice(&ri.to_le_bytes());
                    }
                } else {
                    pcm_buf.resize(num_frames as usize * 4, 0);
                }

                let _ = capture.ReleaseBuffer(num_frames);

                if !pcm_buf.is_empty() && writing {
                    sink.push(&pcm_buf, &mut total_frames_written, &mut writing, &mut problem);
                }

                // Smooth level meter update
                let prev = f32::from_bits(level.load(Ordering::Relaxed));
                let smoothed = peak.max(prev * 0.78);
                level.store(smoothed.to_bits(), Ordering::Relaxed);
            }

            // If WASAPI loopback is idle (no audio playing) or the device is gone, pad silence to
            // stay locked to wall clock.
            if !got_packet && writing {
                let expected = (start_time.elapsed().as_secs_f64() * sample_rate as f64) as u64;
                if expected > total_frames_written + (sample_rate as u64 / 50) {
                    let missing = (expected - total_frames_written).min(sample_rate as u64 / 20);
                    pcm_buf.clear();
                    pcm_buf.resize(missing as usize * 4, 0);
                    sink.push(&pcm_buf, &mut total_frames_written, &mut writing, &mut problem);
                }
                let prev = f32::from_bits(level.load(Ordering::Relaxed));
                level.store((prev * 0.85).to_bits(), Ordering::Relaxed);
            }

            if device_lost && !lost_reported {
                lost_reported = true;
                sink.lost(total_frames_written as f64 / sample_rate.max(1) as f64);
            }

            // Always yield between polls. The WASAPI buffer holds 100 ms, so 8 ms is safe; without
            // this the thread spun a full CPU core whenever audio was playing.
            thread::sleep(Duration::from_millis(8));
        }

        let _ = client.Stop();
        if device_lost && problem.is_none() {
            let at = total_frames_written as f64 / sample_rate.max(1) as f64;
            problem = Some(format!(
                "the audio device was unplugged or switched at {}; the rest is silent",
                crate::util::format_time(at)
            ));
        }
        let data_bytes = total_frames_written * 4;
        sink.finish(sample_rate, total_frames_written)?;
        Ok(CaptureResult {
            bytes: data_bytes,
            start_offset,
            problem,
        })
    }
}

/// Append 16-bit stereo frames, counting only what was really written. Stops (and records
/// why) on a disk error or at the WAV size limit.
fn write_frames<W: Write>(
    w: &mut W,
    pcm: &[u8],
    total_frames: &mut u64,
    writing: &mut bool,
    problem: &mut Option<String>,
) {
    let room = WAV_MAX_DATA_BYTES.saturating_sub(*total_frames * 4) as usize;
    let take = pcm.len().min(room) / 4 * 4;
    if take > 0 {
        if let Err(e) = w.write_all(&pcm[..take]) {
            *writing = false;
            *problem = Some(format!("couldn't write the audio file ({e}); audio stops there"));
            return;
        }
        *total_frames += take as u64 / 4;
    }
    if take < pcm.len() {
        *writing = false;
        *problem = Some("the recording passed the audio file's 6-hour limit; audio stops there".into());
    }
}

unsafe fn is_float_format(ptr: *const WAVEFORMATEX) -> bool {
    let tag = (*ptr).wFormatTag;
    if tag == WAVE_FORMAT_IEEE_FLOAT {
        return true;
    }
    if tag == WAVE_FORMAT_PCM {
        return false;
    }
    if tag == WAVE_FORMAT_EXTENSIBLE && (*ptr).cbSize >= 22 {
        let ext = &*(ptr as *const WAVEFORMATEXTENSIBLE);
        return ext.SubFormat.data1 == SUBTYPE_IEEE_FLOAT_DATA1;
    }
    false
}

fn write_wav_header<W: Write>(
    w: &mut W,
    sample_rate: u32,
    channels: u16,
    bits_per_sample: u16,
    data_size: u32,
) -> std::io::Result<()> {
    let byte_rate = sample_rate * channels as u32 * (bits_per_sample as u32 / 8);
    let block_align = channels * (bits_per_sample / 8);
    let riff_size = 36u32.saturating_add(data_size);

    w.write_all(b"RIFF")?;
    w.write_all(&riff_size.to_le_bytes())?;
    w.write_all(b"WAVE")?;
    w.write_all(b"fmt ")?;
    w.write_all(&16u32.to_le_bytes())?;
    w.write_all(&1u16.to_le_bytes())?; // PCM
    w.write_all(&channels.to_le_bytes())?;
    w.write_all(&sample_rate.to_le_bytes())?;
    w.write_all(&byte_rate.to_le_bytes())?;
    w.write_all(&block_align.to_le_bytes())?;
    w.write_all(&bits_per_sample.to_le_bytes())?;
    w.write_all(b"data")?;
    w.write_all(&data_size.to_le_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_header_is_44_bytes_with_sizes() {
        let mut out = Vec::new();
        write_wav_header(&mut out, 48_000, 2, 16, 1000).unwrap();
        assert_eq!(out.len(), 44);
        assert_eq!(&out[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(out[4..8].try_into().unwrap()), 1036);
        assert_eq!(u32::from_le_bytes(out[28..32].try_into().unwrap()), 192_000);
        assert_eq!(u32::from_le_bytes(out[40..44].try_into().unwrap()), 1000);
    }

    #[test]
    fn ring_keeps_the_newest_seconds_and_finds_moments() {
        let start = Instant::now();
        let mut r = AudioRing::new(2);
        r.reset(100, start); // 100 frames per second keeps the numbers small
        // 3 s of frames numbered 0..300 (frame k = value k in its left sample).
        for k in 0..300u16 {
            let mut f = [0u8; 4];
            f[..2].copy_from_slice(&k.to_le_bytes());
            r.push(&f);
        }
        assert_eq!(r.buf.len(), 200 * 4, "only the last 2 s are kept");
        // From 1.5 s: frame 150, exactly where asked.
        let pcm = r.slice(start + Duration::from_millis(1500), 0.5).unwrap();
        assert_eq!(u16::from_le_bytes([pcm[0], pcm[1]]), 150);
        assert_eq!(pcm.len() / 4, 60); // 0.5 s + 0.1 s extra
        // From 0.5 s: already dropped. 0.5 s of silence, then frame 100 lands at 0.5 s.
        let pcm = r.slice(start + Duration::from_millis(500), 1.0).unwrap();
        assert!(pcm[..50 * 4].iter().all(|&b| b == 0));
        assert_eq!(u16::from_le_bytes([pcm[200], pcm[201]]), 100);
        assert_eq!(pcm.len() / 4, 110);
        // Past the end: nothing.
        assert!(r.slice(start + Duration::from_secs(5), 1.0).is_none());
        // Entirely before the oldest kept frame: padded silence must not exceed the requested window.
        let pcm = r.slice(start - Duration::from_secs(5), 1.0).unwrap();
        assert_eq!(pcm.len() / 4, 110);
        assert!(pcm.iter().all(|&b| b == 0));
    }

    #[test]
    fn writing_stops_at_the_size_limit() {
        let mut sink = std::io::sink();
        let mut frames = WAV_MAX_DATA_BYTES / 4 - 1;
        let (mut writing, mut problem) = (true, None);
        write_frames(&mut sink, &[0u8; 16], &mut frames, &mut writing, &mut problem);
        assert_eq!(frames, WAV_MAX_DATA_BYTES / 4);
        assert!(!writing && problem.is_some());
    }

    #[test]
    fn disk_errors_stop_writing_and_count_nothing() {
        struct Full;
        impl Write for Full {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("disk full"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (mut frames, mut writing, mut problem) = (0u64, true, None);
        write_frames(&mut Full, &[0u8; 16], &mut frames, &mut writing, &mut problem);
        assert_eq!(frames, 0);
        assert!(!writing && problem.unwrap().contains("disk full"));
    }
}
