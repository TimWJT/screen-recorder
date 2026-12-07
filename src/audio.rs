//! Pure native Windows WASAPI audio capture (System Loopback + Microphone) -> WAV + live level meter.
//!
//! Writing silent frames during loopback idle periods keeps the WAV timeline 100% locked to wall-clock
//! video time even when no desktop audio is playing.

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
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
}

impl AudioCapture {
    /// `reference` is the instant the video recording was started; the returned offset in
    /// [`AudioCapture::stop`] is measured from it so export can line audio up with video.
    pub fn start(source: AudioSource, out_path: PathBuf, reference: Instant) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let level = Arc::new(AtomicU32::new(0));
        let stop_c = stop.clone();
        let level_c = level.clone();
        let path_c = out_path.clone();

        let handle = thread::Builder::new()
            .name(format!("wasapi-{source:?}"))
            .spawn(move || run_capture(source, &path_c, stop_c, level_c, reference))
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

    /// Stop capture, finalize WAV header, and return the output path plus the audio start
    /// offset (seconds after the reference instant) if any audio was written.
    pub fn stop(mut self) -> Option<(PathBuf, f64)> {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            if let Ok(Ok(res)) = h.join() {
                if res.bytes > 0 {
                    return Some((self.path, res.start_offset));
                }
            }
        }
        // Nothing usable: don't leave an empty/partial WAV behind in %TEMP%.
        let _ = std::fs::remove_file(&self.path);
        None
    }
}

fn run_capture(
    source: AudioSource,
    out_path: &Path,
    stop: Arc<AtomicBool>,
    level: Arc<AtomicU32>,
    reference: Instant,
) -> Result<CaptureResult, String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let res = run_capture_inner(source, out_path, &stop, &level, reference);
    unsafe {
        CoUninitialize();
    }
    level.store(0f32.to_bits(), Ordering::Relaxed);
    res
}

fn run_capture_inner(
    source: AudioSource,
    out_path: &Path,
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

        let device = enumerator
            .GetDefaultAudioEndpoint(flow, eConsole)
            .map_err(|e| format!("GetDefaultAudioEndpoint: {e}"))?;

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

        // Output format: 16-bit PCM, stereo (2 channels), device sample_rate
        let out_channels: u16 = 2;
        let out_bits: u16 = 16;
        let file = File::create(out_path).map_err(|e| format!("Create WAV: {e}"))?;
        let mut writer = BufWriter::with_capacity(64 * 1024, file);
        write_wav_header(&mut writer, sample_rate, out_channels, out_bits, 0)
            .map_err(|e| format!("Write WAV header: {e}"))?;

        client.Start().map_err(|e| format!("IAudioClient::Start: {e}"))?;

        let start_time = Instant::now();
        let start_offset = start_time.saturating_duration_since(reference).as_secs_f64();
        let mut total_frames_written: u64 = 0;
        let mut pcm_buf: Vec<u8> = Vec::with_capacity(16384);

        while !stop.load(Ordering::Relaxed) {
            let mut got_packet = false;
            loop {
                let packet_len = capture.GetNextPacketSize().unwrap_or(0);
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

                if !pcm_buf.is_empty() {
                    let _ = writer.write_all(&pcm_buf);
                    total_frames_written += num_frames as u64;
                }

                // Smooth level meter update
                let prev = f32::from_bits(level.load(Ordering::Relaxed));
                let smoothed = peak.max(prev * 0.78);
                level.store(smoothed.to_bits(), Ordering::Relaxed);
            }

            // If WASAPI loopback is idle (no audio playing), pad silence to stay locked to wall clock!
            if !got_packet {
                let expected = (start_time.elapsed().as_secs_f64() * sample_rate as f64) as u64;
                if expected > total_frames_written + (sample_rate as u64 / 50) {
                    let missing = (expected - total_frames_written).min(sample_rate as u64 / 20);
                    let zeros = vec![0u8; missing as usize * 4];
                    let _ = writer.write_all(&zeros);
                    total_frames_written += missing;
                }
                let prev = f32::from_bits(level.load(Ordering::Relaxed));
                level.store((prev * 0.85).to_bits(), Ordering::Relaxed);
            }

            // Always yield between polls. The WASAPI buffer holds 100 ms, so 8 ms is safe; without
            // this the thread spun a full CPU core whenever audio was playing.
            thread::sleep(Duration::from_millis(8));
        }

        let _ = client.Stop();
        let data_bytes = total_frames_written * 4;
        writer.flush().map_err(|e| format!("Flush WAV: {e}"))?;
        let mut inner = writer.into_inner().map_err(|e| format!("Into inner WAV: {e}"))?;
        inner.seek(SeekFrom::Start(0)).map_err(|e| format!("Seek WAV: {e}"))?;
        write_wav_header(&mut inner, sample_rate, out_channels, out_bits, data_bytes as u32)
            .map_err(|e| format!("Finalize WAV header: {e}"))?;
        let _ = inner.flush();
        Ok(CaptureResult {
            bytes: data_bytes,
            start_offset,
        })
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
