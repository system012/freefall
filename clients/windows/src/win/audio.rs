//! Native Windows WASAPI 24 kHz audio capture/playback and WinRT SpeechSynthesizer TTS fallback.
//!
//! All DSP, resampling, chunking, WAV parsing, and state transitions live in
//! OS-neutral [`crate::voice`]; this module is thin Win32/WASAPI/WinRT FFI.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::Media::SpeechSynthesis::SpeechSynthesizer;
use windows::Storage::Streams::{DataReader, IRandomAccessStream, InputStreamOptions};
use windows::Win32::Foundation::E_ACCESSDENIED;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, DEVICE_STATE_ACTIVE, IAudioCaptureClient, IAudioClient,
    IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEX,
    WAVEFORMATEXTENSIBLE, eCapture, eConsole, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::core::{GUID, HRESULT, HSTRING, IUnknown, Interface, PWSTR};

use crate::voice::{
    self, AudioCaptureBackend, AudioDeviceInfo, AudioFormat, AudioPlaybackBackend, LocalTtsBackend, MicAccessStatus,
    SampleFormat,
};

const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 0x0003;
const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;
const KSDATAFORMAT_SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
/// `Windows.Foundation.IAsyncInfo` IID (`{00000036-0000-0000-C000-000000000046}`).
const IID_IASYNC_INFO: GUID = GUID::from_u128(0x00000036_0000_0000_c000_000000000046);
/// 100 ms buffer in 100-nanosecond REFERENCE_TIME units.
const BUFFER_DURATION_HNS: i64 = 1_000_000;

struct ComGuard(bool);

impl ComGuard {
    fn init() -> Self {
        // SAFETY: initializes multithreaded COM on the current worker thread.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self(hr.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: balances the matching CoInitializeEx call on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// SAFETY: `ptr` must be a valid pointer returned by `IAudioClient::GetMixFormat`.
unsafe fn parse_mix_format(ptr: *const WAVEFORMATEX) -> Result<AudioFormat, String> {
    if ptr.is_null() {
        return Err("WASAPI: null mix format".into());
    }
    // SAFETY: caller guarantees `ptr` points to a valid WAVEFORMATEX.
    let wf = unsafe { *ptr };
    let sample_rate = wf.nSamplesPerSec;
    let channels = wf.nChannels;
    let format_tag = wf.wFormatTag;
    let bits = wf.wBitsPerSample;
    let format = match format_tag {
        t if t == WAVE_FORMAT_PCM as u16 && bits == 16 => SampleFormat::Int16,
        WAVE_FORMAT_IEEE_FLOAT_TAG if bits == 32 => SampleFormat::Float32,
        WAVE_FORMAT_EXTENSIBLE_TAG => {
            // SAFETY: WAVE_FORMAT_EXTENSIBLE guarantees the full struct is present.
            let ext = unsafe { *(ptr as *const WAVEFORMATEXTENSIBLE) };
            let sub = ext.SubFormat;
            if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && bits == 32 {
                SampleFormat::Float32
            } else if sub == KSDATAFORMAT_SUBTYPE_PCM && bits == 16 {
                SampleFormat::Int16
            } else {
                return Err(format!("WASAPI: unsupported extensible format ({bits} bits)"));
            }
        }
        other => {
            return Err(format!("WASAPI: unsupported format tag {other} ({bits} bits)"));
        }
    };
    Ok(AudioFormat {
        sample_rate,
        channels,
        format,
    })
}

fn device_id_string(device: &IMMDevice) -> Result<String, String> {
    // SAFETY: GetId returns a CoTaskMem-allocated UTF-16 string.
    unsafe {
        let raw: PWSTR = device.GetId().map_err(|e| format!("WASAPI GetId: {e}"))?;
        let s = raw.to_string().unwrap_or_default();
        CoTaskMemFree(Some(raw.0 as *const _));
        Ok(s)
    }
}

fn device_friendly_name(index: u32, is_default: bool, id: &str) -> String {
    if is_default {
        "Default Microphone".to_string()
    } else if id.is_empty() {
        format!("Microphone {}", index + 1)
    } else {
        format!("Microphone {} ({id})", index + 1)
    }
}

fn open_capture_device(enumerator: &IMMDeviceEnumerator, device_id: Option<&str>) -> Result<IMMDevice, String> {
    // SAFETY: COM calls on a valid IMMDeviceEnumerator.
    unsafe {
        if let Some(id) = device_id {
            let wide = HSTRING::from(id);
            if let Ok(dev) = enumerator.GetDevice(&wide) {
                return Ok(dev);
            }
        }
        enumerator
            .GetDefaultAudioEndpoint(eCapture, eConsole)
            .map_err(|e| format!("WASAPI default capture device: {e}"))
    }
}

/// Enumerate active Windows audio capture endpoints (microphones) for Onboarding & Settings.
pub fn list_capture_devices() -> Result<Vec<AudioDeviceInfo>, String> {
    let _com = ComGuard::init();
    // SAFETY: standard COM enumeration of active eCapture endpoints.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| format!("WASAPI enumerator: {e}"))?;
        let default_id = enumerator
            .GetDefaultAudioEndpoint(eCapture, eConsole)
            .ok()
            .and_then(|d| device_id_string(&d).ok());
        let collection = enumerator
            .EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)
            .map_err(|e| format!("WASAPI EnumAudioEndpoints: {e}"))?;
        let count = collection.GetCount().map_err(|e| format!("WASAPI GetCount: {e}"))?;
        let mut devices = Vec::with_capacity(count as usize);
        for i in 0..count {
            let Ok(dev) = collection.Item(i) else { continue };
            let Ok(id) = device_id_string(&dev) else { continue };
            let is_default = default_id.as_deref() == Some(id.as_str());
            let name = device_friendly_name(i, is_default, &id);
            devices.push(AudioDeviceInfo { id, name, is_default });
        }
        Ok(devices)
    }
}

/// Probe microphone availability and Windows privacy permission without starting capture.
pub fn check_microphone_access() -> MicAccessStatus {
    let _com = ComGuard::init();
    // SAFETY: probes default capture device activation to distinguish Denied vs Unavailable.
    unsafe {
        let enumerator: IMMDeviceEnumerator = match CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) {
            Ok(e) => e,
            Err(e) => return MicAccessStatus::Unavailable(format!("WASAPI enumerator: {e}")),
        };
        let device = match enumerator.GetDefaultAudioEndpoint(eCapture, eConsole) {
            Ok(d) => d,
            Err(e) => {
                if e.code() == E_ACCESSDENIED {
                    return MicAccessStatus::Denied;
                }
                return MicAccessStatus::Unavailable(format!("no default microphone: {e}"));
            }
        };
        let client: IAudioClient = match device.Activate(CLSCTX_ALL, None) {
            Ok(c) => c,
            Err(e) => {
                if e.code() == E_ACCESSDENIED {
                    return MicAccessStatus::Denied;
                }
                return MicAccessStatus::Unavailable(format!("cannot activate microphone: {e}"));
            }
        };
        let mix = match client.GetMixFormat() {
            Ok(m) => m,
            Err(e) => {
                if e.code() == E_ACCESSDENIED {
                    return MicAccessStatus::Denied;
                }
                return MicAccessStatus::Unavailable(format!("cannot query mix format: {e}"));
            }
        };
        let init_res = client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, BUFFER_DURATION_HNS, 0, mix, None);
        CoTaskMemFree(Some(mix as *const _));
        match init_res {
            Ok(()) => MicAccessStatus::Granted,
            Err(e) if e.code() == E_ACCESSDENIED => MicAccessStatus::Denied,
            Err(e) => MicAccessStatus::Unavailable(format!("microphone init failed: {e}")),
        }
    }
}

// ------------------------------------------------------------------ WASAPI Capture

/// Native Windows WASAPI microphone capture streaming 24 kHz mono PCM16LE chunks.
#[derive(Default)]
pub struct WasapiCapture {
    stop_flag: Option<Arc<AtomicBool>>,
    rx: Option<Receiver<Vec<u8>>>,
    worker: Option<JoinHandle<()>>,
}

impl WasapiCapture {
    pub fn new() -> Self {
        Self::default()
    }
}

impl AudioCaptureBackend for WasapiCapture {
    fn start(&mut self, device_id: Option<&str>) -> Result<(), String> {
        if self.is_running() {
            return Ok(());
        }
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop_flag);
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        let target_id = device_id.map(str::to_string);

        let handle = thread::Builder::new()
            .name("freefall-wasapi-capture".into())
            .spawn(move || {
                let _com = ComGuard::init();
                let init = (|| -> Result<(IAudioClient, IAudioCaptureClient, AudioFormat), String> {
                    // SAFETY: COM/WASAPI setup on dedicated worker thread.
                    unsafe {
                        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                            .map_err(|e| format!("WASAPI enumerator: {e}"))?;
                        let device = open_capture_device(&enumerator, target_id.as_deref())?;
                        let client: IAudioClient = device
                            .Activate(CLSCTX_ALL, None)
                            .map_err(|e| format!("WASAPI Activate capture: {e}"))?;
                        let mix_ptr = client.GetMixFormat().map_err(|e| format!("WASAPI GetMixFormat: {e}"))?;
                        let fmt = parse_mix_format(mix_ptr);
                        let init_res =
                            client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, BUFFER_DURATION_HNS, 0, mix_ptr, None);
                        CoTaskMemFree(Some(mix_ptr as *const _));
                        let fmt = fmt?;
                        init_res.map_err(|e| format!("WASAPI capture Initialize: {e}"))?;
                        let capture: IAudioCaptureClient = client
                            .GetService()
                            .map_err(|e| format!("WASAPI GetService capture: {e}"))?;
                        client.Start().map_err(|e| format!("WASAPI capture Start: {e}"))?;
                        Ok((client, capture, fmt))
                    }
                })();

                let (client, capture, fmt) = match init {
                    Ok(v) => {
                        let _ = ready_tx.send(Ok(()));
                        v
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };

                let frame_bytes = fmt.frame_bytes();
                while !stop_clone.load(Ordering::Relaxed) {
                    // SAFETY: reads available WASAPI capture packets and releases each buffer.
                    unsafe {
                        let mut packet_frames = capture.GetNextPacketSize().unwrap_or(0);
                        if packet_frames == 0 {
                            thread::sleep(Duration::from_millis(5));
                            continue;
                        }
                        while packet_frames > 0 && !stop_clone.load(Ordering::Relaxed) {
                            let mut data_ptr = std::ptr::null_mut();
                            let mut num_frames = 0u32;
                            let mut flags = 0u32;
                            if capture
                                .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                                .is_err()
                            {
                                break;
                            }
                            let byte_len = (num_frames as usize) * frame_bytes;
                            let pcm16 = if (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data_ptr.is_null() {
                                let out_samples =
                                    ((num_frames as u64 * voice::SAMPLE_RATE as u64) / fmt.sample_rate as u64) as usize;
                                vec![0u8; out_samples * 2]
                            } else {
                                let raw = std::slice::from_raw_parts(data_ptr, byte_len);
                                voice::convert_to_24k_mono_pcm16(raw, fmt)
                            };
                            let _ = capture.ReleaseBuffer(num_frames);
                            if !pcm16.is_empty() && tx.send(pcm16).is_err() {
                                stop_clone.store(true, Ordering::Relaxed);
                                break;
                            }
                            packet_frames = capture.GetNextPacketSize().unwrap_or(0);
                        }
                    }
                }
                // SAFETY: stop WASAPI stream before releasing COM objects on this thread.
                unsafe {
                    let _ = client.Stop();
                }
            })
            .map_err(|e| format!("WASAPI capture thread: {e}"))?;

        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {
                self.stop_flag = Some(stop_flag);
                self.rx = Some(rx);
                self.worker = Some(handle);
                Ok(())
            }
            Ok(Err(e)) => {
                let _ = handle.join();
                Err(e)
            }
            Err(_) => {
                stop_flag.store(true, Ordering::Relaxed);
                let _ = handle.join();
                Err("WASAPI capture thread timed out starting".into())
            }
        }
    }

    fn stop(&mut self) {
        if let Some(flag) = self.stop_flag.take() {
            flag.store(true, Ordering::Relaxed);
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }

    fn drain_chunks(&mut self) -> Vec<Vec<u8>> {
        match self.rx.as_ref() {
            Some(rx) => rx.try_iter().collect(),
            None => Vec::new(),
        }
    }

    fn is_running(&self) -> bool {
        self.worker.is_some()
    }
}

impl Drop for WasapiCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

// ------------------------------------------------------------------ WASAPI Playback

#[derive(Default)]
struct PlaybackQueue {
    chunks: VecDeque<Vec<u8>>,
    generation: u64,
    stop_requested: bool,
    playing: bool,
    shutdown: bool,
}

/// Native Windows WASAPI render playback for 24 kHz mono PCM16LE `voice_out` audio
/// with instant `stop()` / `Reset()` interruption on `Esc` or PTT press.
#[derive(Clone)]
pub struct WasapiPlayback {
    shared: Arc<(Mutex<PlaybackQueue>, Condvar)>,
    worker: Arc<Mutex<Option<JoinHandle<()>>>>,
}

impl Default for WasapiPlayback {
    fn default() -> Self {
        Self::new()
    }
}

impl WasapiPlayback {
    pub fn new() -> Self {
        Self {
            shared: Arc::new((Mutex::new(PlaybackQueue::default()), Condvar::new())),
            worker: Arc::new(Mutex::new(None)),
        }
    }

    fn ensure_worker(&self) -> Result<(), String> {
        let mut guard = self.worker.lock().map_err(|_| "WASAPI playback lock poisoned")?;
        if guard.is_some() {
            return Ok(());
        }
        let shared = Arc::clone(&self.shared);
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        let handle = thread::Builder::new()
            .name("freefall-wasapi-playback".into())
            .spawn(move || playback_thread(shared, ready_tx))
            .map_err(|e| format!("WASAPI playback thread: {e}"))?;

        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {
                *guard = Some(handle);
                Ok(())
            }
            Ok(Err(e)) => {
                let _ = handle.join();
                Err(e)
            }
            Err(_) => {
                let _ = handle.join();
                Err("WASAPI playback thread timed out starting".into())
            }
        }
    }
}

fn playback_thread(shared: Arc<(Mutex<PlaybackQueue>, Condvar)>, ready_tx: mpsc::Sender<Result<(), String>>) {
    let _com = ComGuard::init();
    let init = (|| -> Result<(IAudioClient, IAudioRenderClient, AudioFormat, u32), String> {
        // SAFETY: COM/WASAPI render initialization on dedicated playback thread.
        unsafe {
            let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("WASAPI enumerator: {e}"))?;
            let device = enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .map_err(|e| format!("WASAPI default render device: {e}"))?;
            let client: IAudioClient = device
                .Activate(CLSCTX_ALL, None)
                .map_err(|e| format!("WASAPI Activate render: {e}"))?;
            let mix_ptr = client
                .GetMixFormat()
                .map_err(|e| format!("WASAPI render GetMixFormat: {e}"))?;
            let fmt = parse_mix_format(mix_ptr);
            let init_res = client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, BUFFER_DURATION_HNS, 0, mix_ptr, None);
            CoTaskMemFree(Some(mix_ptr as *const _));
            let fmt = fmt?;
            init_res.map_err(|e| format!("WASAPI render Initialize: {e}"))?;
            let buffer_frames = client
                .GetBufferSize()
                .map_err(|e| format!("WASAPI GetBufferSize: {e}"))?;
            let render: IAudioRenderClient = client
                .GetService()
                .map_err(|e| format!("WASAPI GetService render: {e}"))?;
            client.Start().map_err(|e| format!("WASAPI render Start: {e}"))?;
            Ok((client, render, fmt, buffer_frames))
        }
    })();

    let (client, render, fmt, buffer_frames) = match init {
        Ok(v) => {
            let _ = ready_tx.send(Ok(()));
            v
        }
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };

    let (lock, cvar) = &*shared;
    let frame_bytes = fmt.frame_bytes();
    let mut pending_out: Vec<u8> = Vec::new();
    let mut pending_offset: usize = 0;
    let mut active_gen: u64 = 0;

    loop {
        let (stop_now, shutdown) = {
            let mut q = match lock.lock() {
                Ok(g) => g,
                Err(_) => break,
            };
            while !q.shutdown && !q.stop_requested && q.chunks.is_empty() && pending_offset >= pending_out.len() {
                q.playing = false;
                q = match cvar.wait(q) {
                    Ok(g) => g,
                    Err(_) => return,
                };
            }
            if q.shutdown {
                (false, true)
            } else if q.stop_requested {
                q.stop_requested = false;
                q.chunks.clear();
                q.playing = false;
                active_gen = q.generation;
                pending_out.clear();
                pending_offset = 0;
                (true, false)
            } else {
                if pending_offset >= pending_out.len() {
                    if let Some(pcm16) = q.chunks.pop_front() {
                        active_gen = q.generation;
                        pending_out = voice::convert_from_24k_mono_pcm16(&pcm16, fmt);
                        pending_offset = 0;
                        q.playing = true;
                    }
                }
                (false, false)
            }
        };

        if shutdown {
            break;
        }
        if stop_now {
            // SAFETY: immediate hardware flush on Esc / PTT interruption.
            unsafe {
                let _ = client.Stop();
                let _ = client.Reset();
                let _ = client.Start();
            }
            continue;
        }

        if pending_offset < pending_out.len() && frame_bytes > 0 {
            let remaining_frames = (pending_out.len() - pending_offset) / frame_bytes;
            // SAFETY: query current padding and write available frames to WASAPI render buffer.
            unsafe {
                let padding = client.GetCurrentPadding().unwrap_or(buffer_frames);
                let avail = buffer_frames.saturating_sub(padding) as usize;
                let to_write = remaining_frames.min(avail);
                if to_write > 0 {
                    if let Ok(dst_ptr) = render.GetBuffer(to_write as u32) {
                        let byte_count = to_write * frame_bytes;
                        let dst = std::slice::from_raw_parts_mut(dst_ptr, byte_count);
                        dst.copy_from_slice(&pending_out[pending_offset..pending_offset + byte_count]);
                        let _ = render.ReleaseBuffer(to_write as u32, 0);
                        pending_offset += byte_count;
                    }
                } else {
                    // Check if generation changed before sleeping.
                    let interrupted = lock
                        .lock()
                        .map(|q| q.stop_requested || q.generation != active_gen || q.shutdown)
                        .unwrap_or(true);
                    if !interrupted {
                        thread::sleep(Duration::from_millis(5));
                    }
                }
            }
        }
    }

    // SAFETY: stop render stream before thread exit.
    unsafe {
        let _ = client.Stop();
    }
}

impl AudioPlaybackBackend for WasapiPlayback {
    fn play_pcm16(&mut self, pcm16_24k_mono: &[u8]) -> Result<(), String> {
        if pcm16_24k_mono.is_empty() {
            return Ok(());
        }
        self.ensure_worker()?;
        let (lock, cvar) = &*self.shared;
        let mut q = lock.lock().map_err(|_| "WASAPI playback lock poisoned")?;
        q.chunks.push_back(pcm16_24k_mono.to_vec());
        q.playing = true;
        cvar.notify_one();
        Ok(())
    }

    fn stop(&mut self) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut q) = lock.lock() {
            q.generation = q.generation.wrapping_add(1);
            q.chunks.clear();
            q.stop_requested = true;
            q.playing = false;
            cvar.notify_one();
        }
    }

    fn is_playing(&self) -> bool {
        let (lock, _) = &*self.shared;
        lock.lock().map(|q| q.playing || !q.chunks.is_empty()).unwrap_or(false)
    }
}

// ------------------------------------------------------------------ WinRT Local Speech Fallback

/// Local Windows Speech fallback using WinRT `SpeechSynthesizer` -> WAV -> `WasapiPlayback`.
/// Routing synthesized PCM through `WasapiPlayback` ensures `stop()` silences speech immediately.
pub struct WinRtSpeechTts {
    playback: WasapiPlayback,
    generation: Arc<AtomicU64>,
    speaking: Arc<AtomicBool>,
}

impl WinRtSpeechTts {
    pub fn new(playback: WasapiPlayback) -> Self {
        Self {
            playback,
            generation: Arc::new(AtomicU64::new(0)),
            speaking: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl LocalTtsBackend for WinRtSpeechTts {
    fn speak(&mut self, text: &str) -> Result<(), String> {
        let clean = text.trim().to_string();
        if clean.is_empty() {
            return Ok(());
        }
        let epoch = self.generation.load(Ordering::SeqCst);
        let gen_ref = Arc::clone(&self.generation);
        let speaking_ref = Arc::clone(&self.speaking);
        let mut playback = self.playback.clone();
        speaking_ref.store(true, Ordering::SeqCst);

        thread::Builder::new()
            .name("freefall-winrt-tts".into())
            .spawn(move || {
                let _com = ComGuard::init();
                let res = synthesize_winrt_wav(&clean).and_then(|wav| voice::parse_wav_to_24k_mono_pcm16(&wav));
                if gen_ref.load(Ordering::SeqCst) != epoch {
                    return;
                }
                if let Ok(pcm16) = res {
                    let _ = playback.play_pcm16(&pcm16);
                }
                if gen_ref.load(Ordering::SeqCst) == epoch {
                    speaking_ref.store(false, Ordering::SeqCst);
                }
            })
            .map_err(|e| format!("WinRT TTS thread: {e}"))?;
        Ok(())
    }

    fn stop(&mut self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.speaking.store(false, Ordering::SeqCst);
        self.playback.stop();
    }

    fn is_speaking(&self) -> bool {
        self.speaking.load(Ordering::SeqCst) || self.playback.is_playing()
    }
}

/// Invoke WinRT `ISpeechSynthesizer::SynthesizeTextToStreamAsync` via its COM vtable
/// (slot 6) and await the returned `IAsyncOperation<SpeechSynthesisStream>` through
/// `IAsyncInfo` + `GetResults` (slot 8) -> `IRandomAccessStream` WAV bytes.
fn synthesize_winrt_wav(text: &str) -> Result<Vec<u8>, String> {
    let synth = SpeechSynthesizer::new().map_err(|e| format!("SpeechSynthesizer::new: {e}"))?;
    let htext = HSTRING::from(text);

    // SAFETY: SpeechSynthesizer's default interface is ISpeechSynthesizer whose vtable
    // slot 6 is SynthesizeTextToStreamAsync(this, HSTRING, *mut *mut c_void) -> HRESULT.
    let op_unk: IUnknown = unsafe {
        let this = synth.as_raw();
        let vtable = *(this as *const *const usize);
        let synth_fn: unsafe extern "system" fn(
            *mut core::ffi::c_void,
            *mut core::ffi::c_void,
            *mut *mut core::ffi::c_void,
        ) -> HRESULT = std::mem::transmute(*vtable.add(6));
        let mut op_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
        synth_fn(this, std::mem::transmute_copy(&htext), &mut op_ptr)
            .ok()
            .map_err(|e| format!("SynthesizeTextToStreamAsync: {e}"))?;
        if op_ptr.is_null() {
            return Err("SynthesizeTextToStreamAsync returned null".into());
        }
        IUnknown::from_raw(op_ptr)
    };

    // SAFETY: QueryInterface for Windows.Foundation.IAsyncInfo and poll Status (slot 7).
    let info_unk: IUnknown = unsafe {
        let mut info_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
        op_unk
            .query(&IID_IASYNC_INFO, &mut info_ptr)
            .ok()
            .map_err(|e| format!("WinRT TTS IAsyncInfo QI: {e}"))?;
        if info_ptr.is_null() {
            return Err("WinRT TTS IAsyncInfo QI returned null".into());
        }
        IUnknown::from_raw(info_ptr)
    };
    loop {
        // SAFETY: IAsyncInfo vtable slot 7 is get_Status(this, *mut i32) -> HRESULT.
        let status: i32 = unsafe {
            let this = info_unk.as_raw();
            let vtable = *(this as *const *const usize);
            let get_status: unsafe extern "system" fn(*mut core::ffi::c_void, *mut i32) -> HRESULT =
                std::mem::transmute(*vtable.add(7));
            let mut s = 0i32;
            get_status(this, &mut s)
                .ok()
                .map_err(|e| format!("WinRT TTS Status: {e}"))?;
            s
        };
        match status {
            0 => thread::sleep(Duration::from_millis(5)), // Started
            1 => break,                                   // Completed
            2 => return Err("WinRT TTS canceled".into()), // Canceled
            3 => {
                // SAFETY: IAsyncInfo vtable slot 8 is get_ErrorCode(this, *mut HRESULT) -> HRESULT.
                let code = unsafe {
                    let this = info_unk.as_raw();
                    let vtable = *(this as *const *const usize);
                    let get_err: unsafe extern "system" fn(*mut core::ffi::c_void, *mut HRESULT) -> HRESULT =
                        std::mem::transmute(*vtable.add(8));
                    let mut hr = HRESULT(-1);
                    let _ = get_err(this, &mut hr);
                    hr
                };
                return Err(format!("WinRT TTS error: {code}"));
            }
            other => return Err(format!("WinRT TTS unexpected async status {other}")),
        }
    }

    // SAFETY: IAsyncOperation<T> vtable slot 8 is GetResults(this, *mut *mut c_void) -> HRESULT.
    let stream_unk: IUnknown = unsafe {
        let this = op_unk.as_raw();
        let vtable = *(this as *const *const usize);
        let get_results: unsafe extern "system" fn(*mut core::ffi::c_void, *mut *mut core::ffi::c_void) -> HRESULT =
            std::mem::transmute(*vtable.add(8));
        let mut stream_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
        get_results(this, &mut stream_ptr)
            .ok()
            .map_err(|e| format!("WinRT TTS GetResults: {e}"))?;
        if stream_ptr.is_null() {
            return Err("WinRT TTS GetResults returned null".into());
        }
        IUnknown::from_raw(stream_ptr)
    };
    // SAFETY: IAsyncInfo vtable slot 10 is Close(this) -> HRESULT.
    unsafe {
        let this = info_unk.as_raw();
        let vtable = *(this as *const *const usize);
        let close_fn: unsafe extern "system" fn(*mut core::ffi::c_void) -> HRESULT =
            std::mem::transmute(*vtable.add(10));
        let _ = close_fn(this);
    }

    let stream: IRandomAccessStream = stream_unk
        .cast()
        .map_err(|e| format!("WinRT TTS IRandomAccessStream cast: {e}"))?;
    let size = stream.Size().map_err(|e| format!("stream Size: {e}"))? as usize;
    if size == 0 {
        return Ok(Vec::new());
    }
    let input = stream
        .GetInputStreamAt(0)
        .map_err(|e| format!("GetInputStreamAt: {e}"))?;
    let reader = DataReader::CreateDataReader(&input).map_err(|e| format!("CreateDataReader: {e}"))?;
    reader
        .SetInputStreamOptions(InputStreamOptions::Partial)
        .map_err(|e| format!("SetInputStreamOptions: {e}"))?;
    let mut out = Vec::with_capacity(size);
    while out.len() < size {
        let remaining = (size - out.len()).min(65_536) as u32;
        let loaded = reader
            .LoadAsync(remaining)
            .map_err(|e| format!("DataReader LoadAsync: {e}"))?
            .join()
            .map_err(|e| format!("DataReader LoadAsync join: {e}"))? as usize;
        if loaded == 0 {
            break;
        }
        let mut buf = vec![0u8; loaded];
        reader
            .ReadBytes(&mut buf)
            .map_err(|e| format!("DataReader ReadBytes: {e}"))?;
        out.extend_from_slice(&buf);
    }
    Ok(out)
}
