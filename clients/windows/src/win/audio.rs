//! Native Windows WASAPI 24 kHz audio capture/playback and WinRT SpeechSynthesizer TTS fallback.
//!
//! All DSP, resampling, chunking, WAV parsing, and state transitions live in
//! OS-neutral [`crate::voice`]; this module is thin Win32/WASAPI/WinRT FFI.

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Media::SpeechSynthesis::SpeechSynthesizer;
use windows::Storage::Streams::{DataReader, IRandomAccessStream, InputStreamOptions};
use windows::Win32::Foundation::{E_ACCESSDENIED, PROPERTYKEY};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE_ACTIVE, IAudioCaptureClient, IAudioClient,
    IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEX,
    WAVEFORMATEXTENSIBLE, eCapture, eCommunications, eConsole, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, STGM_READ,
};
use windows::Win32::System::Registry::{HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{GUID, HRESULT, HSTRING, IUnknown, Interface, PCWSTR, PWSTR, w};

use crate::cred::{CredStore, WinCredStore};
use crate::voice::{
    self, AudioCaptureBackend, AudioDeviceInfo, AudioFormat, AudioPlaybackBackend, LocalTtsBackend, MicAccessStatus,
    MicPrivacyPolicy, MicProbeReport, MicTestResult, SampleFormat,
};

const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 0x0003;
const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;
const KSDATAFORMAT_SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
/// `PKEY_Device_FriendlyName` (`{A45C254E-DF1C-4EFD-8020-67D146A850E0}`, pid 14).
const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};
/// `Windows.Foundation.IAsyncInfo` IID (`{00000036-0000-0000-C000-000000000046}`).
const IID_IASYNC_INFO: GUID = GUID::from_u128(0x00000036_0000_0000_c000_000000000046);
/// 100 ms render buffer in 100-nanosecond REFERENCE_TIME units.
const BUFFER_DURATION_HNS: i64 = 1_000_000;
/// 250 ms capture buffer in 100-nanosecond REFERENCE_TIME units (extra headroom for Bluetooth HFP jitter).
const CAPTURE_BUFFER_DURATION_HNS: i64 = 2_500_000;
/// Win32 process creation flag to hide the console window for child helpers.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const CONSENT_STORE_MIC_HKLM: &str =
    r"SOFTWARE\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone";
const CONSENT_STORE_MIC_HKCU: &str =
    r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone";
const CONSENT_STORE_MIC_NONPACKAGED_HKCU: &str =
    r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone\NonPackaged";

const MIC_PRIVACY_BLOCKED_ERR: &str =
    "Microphone access is blocked in Windows Privacy Settings. Click 'Allow Microphone' in Settings > Voice.";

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

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

fn read_reg_sz(root: HKEY, subkey: &str, value_name: &str) -> Option<String> {
    let subkey_w = to_wide_null(subkey);
    let value_w = to_wide_null(value_name);
    let mut size: u32 = 0;
    // SAFETY: query required byte count with valid null-terminated UTF-16 strings.
    let status = unsafe {
        RegGetValueW(
            root,
            PCWSTR(subkey_w.as_ptr()),
            PCWSTR(value_w.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        )
    };
    if status.is_err() || size < 2 {
        return None;
    }
    let mut buf = vec![0u16; (size as usize).div_ceil(2)];
    // SAFETY: buffer is sized to `size` bytes as reported by RegGetValueW.
    let status = unsafe {
        RegGetValueW(
            root,
            PCWSTR(subkey_w.as_ptr()),
            PCWSTR(value_w.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if status.is_err() {
        return None;
    }
    let len = buf.iter().position(|&u| u == 0).unwrap_or(buf.len());
    let s = String::from_utf16_lossy(&buf[..len]).trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// Query Windows 10/11 CapabilityAccessManager ConsentStore registry keys to determine
/// whether desktop apps are permitted to access the microphone.
pub fn check_mic_privacy_policy() -> MicPrivacyPolicy {
    let hklm = read_reg_sz(HKEY_LOCAL_MACHINE, CONSENT_STORE_MIC_HKLM, "Value");
    if voice::parse_consent_store_value(hklm.as_deref()) == MicPrivacyPolicy::DeniedByUser {
        return MicPrivacyPolicy::DeniedByPolicy;
    }

    let hkcu = read_reg_sz(HKEY_CURRENT_USER, CONSENT_STORE_MIC_HKCU, "Value");
    if voice::parse_consent_store_value(hkcu.as_deref()) == MicPrivacyPolicy::DeniedByUser {
        return MicPrivacyPolicy::DeniedByUser;
    }

    let non_packaged = read_reg_sz(HKEY_CURRENT_USER, CONSENT_STORE_MIC_NONPACKAGED_HKCU, "Value");
    if voice::parse_consent_store_value(non_packaged.as_deref()) == MicPrivacyPolicy::DeniedByUser {
        return MicPrivacyPolicy::DeniedByUser;
    }

    if matches!(
        voice::parse_consent_store_value(non_packaged.as_deref()),
        MicPrivacyPolicy::Allowed
    ) || matches!(
        voice::parse_consent_store_value(hkcu.as_deref()),
        MicPrivacyPolicy::Allowed
    ) || matches!(
        voice::parse_consent_store_value(hklm.as_deref()),
        MicPrivacyPolicy::Allowed
    ) {
        MicPrivacyPolicy::Allowed
    } else {
        MicPrivacyPolicy::Unknown
    }
}

/// Open Windows Settings directly to Microphone Privacy (`ms-settings:privacy-microphone`),
/// falling back to `ms-settings:sound` if the primary URI fails.
pub fn open_microphone_privacy_settings() -> Result<(), String> {
    let primary = to_wide_null(voice::WINDOWS_MIC_PRIVACY_URI);
    // SAFETY: valid null-terminated UTF-16 strings; ShellExecuteW returns > 32 on success.
    let res = unsafe { ShellExecuteW(None, w!("open"), PCWSTR(primary.as_ptr()), None, None, SW_SHOWNORMAL) };
    if (res.0 as isize) > 32 {
        return Ok(());
    }
    // SAFETY: fallback to Sound settings if privacy-microphone URI failed.
    let fallback = unsafe { ShellExecuteW(None, w!("open"), w!("ms-settings:sound"), None, None, SW_SHOWNORMAL) };
    if (fallback.0 as isize) > 32 {
        return Ok(());
    }
    Err(format!(
        "failed to open Windows microphone privacy settings (ShellExecuteW {})",
        res.0 as isize
    ))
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
        t if t == WAVE_FORMAT_PCM as u16 && bits == 24 => SampleFormat::Int24,
        t if t == WAVE_FORMAT_PCM as u16 && bits == 32 => SampleFormat::Int32,
        WAVE_FORMAT_IEEE_FLOAT_TAG if bits == 32 => SampleFormat::Float32,
        WAVE_FORMAT_EXTENSIBLE_TAG => {
            // SAFETY: WAVE_FORMAT_EXTENSIBLE guarantees the full struct is present.
            let ext = unsafe { *(ptr as *const WAVEFORMATEXTENSIBLE) };
            let sub = ext.SubFormat;
            if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && bits == 32 {
                SampleFormat::Float32
            } else if sub == KSDATAFORMAT_SUBTYPE_PCM && bits == 16 {
                SampleFormat::Int16
            } else if sub == KSDATAFORMAT_SUBTYPE_PCM && bits == 24 {
                SampleFormat::Int24
            } else if sub == KSDATAFORMAT_SUBTYPE_PCM && bits == 32 {
                SampleFormat::Int32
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

fn read_device_friendly_name(device: &IMMDevice) -> Option<String> {
    // SAFETY: reads PKEY_Device_FriendlyName from the device's read-only property store.
    unsafe {
        let store = device.OpenPropertyStore(STGM_READ).ok()?;
        let prop = store.GetValue(&PKEY_DEVICE_FRIENDLY_NAME).ok()?;
        let name = prop.to_string();
        let trimmed = name.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }
}

fn device_friendly_name(device: &IMMDevice, index: u32, is_default: bool) -> String {
    if let Some(name) = read_device_friendly_name(device) {
        return name;
    }
    if is_default {
        "Default Microphone".to_string()
    } else {
        format!("Microphone {}", index + 1)
    }
}

fn default_capture_device(enumerator: &IMMDeviceEnumerator) -> Result<IMMDevice, windows::core::Error> {
    // SAFETY: COM calls on a valid IMMDeviceEnumerator; fall back from eConsole to eCommunications.
    unsafe {
        enumerator
            .GetDefaultAudioEndpoint(eCapture, eConsole)
            .or_else(|_| enumerator.GetDefaultAudioEndpoint(eCapture, eCommunications))
    }
}

fn open_capture_device(enumerator: &IMMDeviceEnumerator, device_id: Option<&str>) -> Result<IMMDevice, String> {
    // SAFETY: COM calls on a valid IMMDeviceEnumerator.
    unsafe {
        if let Some(id) = device_id.filter(|s| !s.is_empty()) {
            let wide = HSTRING::from(id);
            if let Ok(dev) = enumerator.GetDevice(&wide) {
                return Ok(dev);
            }
        }
        default_capture_device(enumerator).map_err(|e| format!("WASAPI default capture device: {e}"))
    }
}

enum CaptureInitError {
    AccessDenied,
    Other(String),
}

impl CaptureInitError {
    fn into_string(self) -> String {
        match self {
            Self::AccessDenied => MIC_PRIVACY_BLOCKED_ERR.to_string(),
            Self::Other(msg) => msg,
        }
    }
}

/// Activate and initialize a WASAPI capture `IAudioClient` in shared mode.
/// Prefers `AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY`
/// requesting 24 kHz mono 16-bit PCM directly so Windows Audio Engine handles bandlimited
/// resampling, channel matrixing, and exotic driver `WAVEFORMATEXTENSIBLE` layouts natively.
/// Falls back to the device's native mix format (with `StreamResampler`) if `AUTOCONVERTPCM`
/// is rejected by a legacy driver.
unsafe fn activate_and_init_capture_client(
    device: &IMMDevice,
) -> Result<(IAudioClient, AudioFormat), CaptureInitError> {
    // SAFETY: caller ensures COM is initialized on the current thread.
    // 1. Prefer Windows Audio Engine's built-in bandlimited SRC + mono mixdown to 24 kHz PCM16LE.
    let auto_client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(|e| {
        if e.code() == E_ACCESSDENIED {
            CaptureInitError::AccessDenied
        } else {
            CaptureInitError::Other(format!("WASAPI Activate capture: {e}"))
        }
    })?;
    let proto_wf = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: voice::CHANNELS,
        nSamplesPerSec: voice::SAMPLE_RATE,
        nAvgBytesPerSec: voice::SAMPLE_RATE * (voice::CHANNELS as u32) * 2,
        nBlockAlign: voice::CHANNELS * 2,
        wBitsPerSample: voice::BITS_PER_SAMPLE,
        cbSize: 0,
    };
    let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    match unsafe {
        auto_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            CAPTURE_BUFFER_DURATION_HNS,
            0,
            &proto_wf,
            None,
        )
    } {
        Ok(()) => return Ok((auto_client, AudioFormat::PROTOCOL_PCM16)),
        Err(e) if e.code() == E_ACCESSDENIED => return Err(CaptureInitError::AccessDenied),
        Err(_) => {
            // Fall through to native mix format on a fresh IAudioClient.
        }
    }
    drop(auto_client);

    // 2. Fallback: open the device in its native mix format and resample in software.
    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(|e| {
        if e.code() == E_ACCESSDENIED {
            CaptureInitError::AccessDenied
        } else {
            CaptureInitError::Other(format!("WASAPI Activate capture fallback: {e}"))
        }
    })?;

    let mix_ptr = unsafe { client.GetMixFormat() }.map_err(|e| {
        if e.code() == E_ACCESSDENIED {
            CaptureInitError::AccessDenied
        } else {
            CaptureInitError::Other(format!("WASAPI GetMixFormat: {e}"))
        }
    })?;

    let parsed = unsafe { parse_mix_format(mix_ptr) };
    let fmt = match parsed {
        Ok(f) => f,
        Err(msg) => {
            unsafe { CoTaskMemFree(Some(mix_ptr as *const _)) };
            return Err(CaptureInitError::Other(msg));
        }
    };
    let init_res = unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            0,
            CAPTURE_BUFFER_DURATION_HNS,
            0,
            mix_ptr,
            None,
        )
    };
    unsafe { CoTaskMemFree(Some(mix_ptr as *const _)) };
    init_res.map_err(|e| {
        if e.code() == E_ACCESSDENIED {
            CaptureInitError::AccessDenied
        } else {
            CaptureInitError::Other(format!("WASAPI capture Initialize: {e}"))
        }
    })?;

    Ok((client, fmt))
}

/// Virtual device ID for the built-in LAN iPhone / Phone Microphone bridge.
pub const PHONE_MIC_DEVICE_ID: &str = "__phone_mic__";
/// Display name for the virtual LAN Phone Microphone in Settings > Voice.
pub const PHONE_MIC_DEVICE_NAME: &str = "iPhone / Phone Mic (LAN)";
/// Default HTTPS+WSS port for Safari on the local network.
pub const PHONE_MIC_PORT: u16 = 7339;
/// Default loopback-only TCP bridge port between `freefall.audio.phone_mic` and `freefall-app`.
pub const PHONE_MIC_BRIDGE_PORT: u16 = 7340;

const TAG_AUDIO_PCM: u8 = 0x01;
const TAG_PHONE_TOGGLE_ON: u8 = 0x02;
const TAG_PHONE_TOGGLE_OFF: u8 = 0x03;
const TAG_PHONE_STATUS: u8 = 0x04;
const TAG_PC_START: u8 = 0x10;
const TAG_PC_STOP: u8 = 0x11;

/// Detect the PC's primary LAN IPv4 address and format the Phone Mic HTTPS URL.
pub fn phone_mic_lan_url() -> String {
    let ip = UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("192.0.2.1:80")?;
            s.local_addr()
        })
        .ok()
        .map(|a| a.ip().to_string())
        .filter(|ip| !ip.starts_with("127."))
        .unwrap_or_else(|| "127.0.0.1".to_string());
    format!("https://{ip}:{PHONE_MIC_PORT}")
}

/// Control/status events emitted by [`PhoneMicServer`] for the UI loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PhoneMicEvent {
    Connected,
    Disconnected,
    Toggle(bool),
}

/// Shared handle passed to [`WasapiCapture`] when `PHONE_MIC_DEVICE_ID` is selected.
#[derive(Clone)]
pub struct PhoneMicHandle {
    capturing: Arc<AtomicBool>,
    chunks: Arc<Mutex<VecDeque<Vec<u8>>>>,
    cmd_tx: Sender<bool>,
}

/// Manages the bundled Python `freefall.audio.phone_mic` HTTPS+WSS server and
/// its loopback TCP bridge on `127.0.0.1:7340`.
pub struct PhoneMicServer {
    url: String,
    child: Option<Child>,
    shutdown: Arc<AtomicBool>,
    events_rx: Receiver<PhoneMicEvent>,
    handle: PhoneMicHandle,
}

impl PhoneMicServer {
    pub fn start(exe: &Path) -> Result<Self, String> {
        let python = crate::brain::bundled_python(exe)
            .ok_or_else(|| "Bundled Python not found for Phone Mic server".to_string())?;
        let url = phone_mic_lan_url();
        let mut cmd = Command::new(&python);
        cmd.args([
            "-I",
            "-B",
            "-m",
            "freefall.audio.phone_mic",
            "--port",
            &PHONE_MIC_PORT.to_string(),
            "--bridge-port",
            &PHONE_MIC_BRIDGE_PORT.to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
        let child = cmd
            .spawn()
            .map_err(|e| format!("Failed to start Phone Mic server: {e}"))?;

        let shutdown = Arc::new(AtomicBool::new(false));
        let capturing = Arc::new(AtomicBool::new(false));
        let chunks = Arc::new(Mutex::new(VecDeque::<Vec<u8>>::new()));
        let (events_tx, events_rx) = mpsc::channel::<PhoneMicEvent>();
        let (cmd_tx, cmd_rx) = mpsc::channel::<bool>();

        let sd = Arc::clone(&shutdown);
        let cap = Arc::clone(&capturing);
        let q = Arc::clone(&chunks);
        let _ = thread::Builder::new()
            .name("freefall-phone-mic-bridge".into())
            .spawn(move || {
                let addr: SocketAddr = ([127, 0, 0, 1], PHONE_MIC_BRIDGE_PORT).into();
                while !sd.load(Ordering::Relaxed) {
                    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(500)) else {
                        thread::sleep(Duration::from_millis(250));
                        continue;
                    };
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
                    let _ = stream.set_nodelay(true);
                    let mut writer = stream.try_clone().ok();
                    while !sd.load(Ordering::Relaxed) {
                        while let Ok(start_flag) = cmd_rx.try_recv() {
                            if let Some(w) = writer.as_mut() {
                                let tag = if start_flag { TAG_PC_START } else { TAG_PC_STOP };
                                let frame = [0u8, 0, 0, 0, tag];
                                if w.write_all(&frame).is_err() {
                                    break;
                                }
                            }
                        }
                        let mut hdr = [0u8; 5];
                        match stream.read_exact(&mut hdr) {
                            Ok(()) => {
                                let len = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
                                let tag = hdr[4];
                                if len > 1_048_576 {
                                    break;
                                }
                                let mut payload = vec![0u8; len];
                                if len > 0 && stream.read_exact(&mut payload).is_err() {
                                    break;
                                }
                                match tag {
                                    TAG_AUDIO_PCM => {
                                        if cap.load(Ordering::Relaxed)
                                            && !payload.is_empty()
                                            && let Ok(mut guard) = q.lock()
                                        {
                                            if guard.len() > 250 {
                                                guard.pop_front();
                                            }
                                            guard.push_back(payload);
                                        }
                                    }
                                    TAG_PHONE_TOGGLE_ON => {
                                        let _ = events_tx.send(PhoneMicEvent::Toggle(true));
                                    }
                                    TAG_PHONE_TOGGLE_OFF => {
                                        let _ = events_tx.send(PhoneMicEvent::Toggle(false));
                                    }
                                    TAG_PHONE_STATUS => {
                                        if payload == b"connected" {
                                            let _ = events_tx.send(PhoneMicEvent::Connected);
                                        } else {
                                            let _ = events_tx.send(PhoneMicEvent::Disconnected);
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                                ) => {}
                            Err(_) => break,
                        }
                    }
                    thread::sleep(Duration::from_millis(250));
                }
            });

        Ok(Self {
            url,
            child: Some(child),
            shutdown,
            events_rx,
            handle: PhoneMicHandle {
                capturing,
                chunks,
                cmd_tx,
            },
        })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn handle(&self) -> PhoneMicHandle {
        self.handle.clone()
    }

    pub fn drain_events(&self) -> Vec<PhoneMicEvent> {
        self.events_rx.try_iter().collect()
    }
}

impl Drop for PhoneMicServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        self.handle.capturing.store(false, Ordering::Relaxed);
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Enumerate active Windows audio capture endpoints (microphones) for Onboarding & Settings.
pub fn list_capture_devices() -> Result<Vec<AudioDeviceInfo>, String> {
    let _com = ComGuard::init();
    // SAFETY: standard COM enumeration of active eCapture endpoints.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| format!("WASAPI enumerator: {e}"))?;
        let default_id = default_capture_device(&enumerator)
            .ok()
            .and_then(|d| device_id_string(&d).ok());
        let collection = enumerator
            .EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)
            .map_err(|e| format!("WASAPI EnumAudioEndpoints: {e}"))?;
        let count = collection.GetCount().map_err(|e| format!("WASAPI GetCount: {e}"))?;
        let mut devices = Vec::with_capacity(count as usize + 1);
        for i in 0..count {
            let Ok(dev) = collection.Item(i) else { continue };
            let Ok(id) = device_id_string(&dev) else { continue };
            let is_default = default_id.as_deref() == Some(id.as_str());
            let name = device_friendly_name(&dev, i, is_default);
            devices.push(AudioDeviceInfo { id, name, is_default });
        }
        devices.push(AudioDeviceInfo {
            id: PHONE_MIC_DEVICE_ID.to_string(),
            name: PHONE_MIC_DEVICE_NAME.to_string(),
            is_default: false,
        });
        Ok(devices)
    }
}

/// Rich microphone probe combining Windows Privacy ConsentStore policy, active device
/// count, default device friendly name, and WASAPI capture initialization check.
pub fn probe_microphone_detail() -> MicProbeReport {
    let privacy = check_mic_privacy_policy();
    let _com = ComGuard::init();

    // SAFETY: queries WASAPI device enumeration and default endpoint activation.
    unsafe {
        let enumerator: IMMDeviceEnumerator = match CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) {
            Ok(e) => e,
            Err(e) => {
                let status = if matches!(
                    privacy,
                    MicPrivacyPolicy::DeniedByUser | MicPrivacyPolicy::DeniedByPolicy
                ) {
                    MicAccessStatus::Denied
                } else {
                    MicAccessStatus::Unavailable(format!("WASAPI enumerator: {e}"))
                };
                let summary = voice::format_mic_probe_summary(&status, &privacy, None, 0, None);
                return MicProbeReport {
                    status,
                    privacy,
                    default_device_name: None,
                    device_count: 0,
                    summary,
                };
            }
        };

        let device_count = enumerator
            .EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)
            .and_then(|c| c.GetCount())
            .unwrap_or(0) as usize;

        let default_dev = default_capture_device(&enumerator);
        let default_device_name = default_dev
            .as_ref()
            .ok()
            .and_then(read_device_friendly_name)
            .or_else(|| default_dev.is_ok().then(|| "Default Microphone".to_string()));

        if matches!(
            privacy,
            MicPrivacyPolicy::DeniedByUser | MicPrivacyPolicy::DeniedByPolicy
        ) {
            let status = MicAccessStatus::Denied;
            let summary =
                voice::format_mic_probe_summary(&status, &privacy, default_device_name.as_deref(), device_count, None);
            return MicProbeReport {
                status,
                privacy,
                default_device_name,
                device_count,
                summary,
            };
        }

        let device = match default_dev {
            Ok(d) => d,
            Err(e) => {
                let status = if e.code() == E_ACCESSDENIED {
                    MicAccessStatus::Denied
                } else {
                    MicAccessStatus::Unavailable(format!("no default microphone: {e}"))
                };
                let summary = voice::format_mic_probe_summary(
                    &status,
                    &privacy,
                    default_device_name.as_deref(),
                    device_count,
                    None,
                );
                return MicProbeReport {
                    status,
                    privacy,
                    default_device_name,
                    device_count,
                    summary,
                };
            }
        };

        let (status, sample_rate_hz) = match activate_and_init_capture_client(&device) {
            Ok((_client, fmt)) => (MicAccessStatus::Granted, Some(fmt.sample_rate)),
            Err(CaptureInitError::AccessDenied) => (MicAccessStatus::Denied, None),
            Err(CaptureInitError::Other(msg)) => (MicAccessStatus::Unavailable(msg), None),
        };

        let summary = voice::format_mic_probe_summary(
            &status,
            &privacy,
            default_device_name.as_deref(),
            device_count,
            sample_rate_hz,
        );
        MicProbeReport {
            status,
            privacy,
            default_device_name,
            device_count,
            summary,
        }
    }
}

/// Probe microphone availability and Windows privacy permission without starting capture.
pub fn check_microphone_access() -> MicAccessStatus {
    probe_microphone_detail().status
}

/// Capture live audio for `duration` on the selected (or default) microphone and return
/// peak perceptual RMS `[0.0, 1.0]` plus whether all captured packets were silent.
/// Intended to be invoked on a short background thread when the user clicks "Test Mic".
pub fn sample_microphone_peak_rms(device_id: Option<&str>, duration: Duration) -> Result<MicTestResult, String> {
    if matches!(
        check_mic_privacy_policy(),
        MicPrivacyPolicy::DeniedByUser | MicPrivacyPolicy::DeniedByPolicy
    ) {
        return Err(MIC_PRIVACY_BLOCKED_ERR.to_string());
    }

    let _com = ComGuard::init();
    let clamped = duration.clamp(Duration::from_millis(100), Duration::from_secs(10));

    // SAFETY: COM/WASAPI capture loop on the calling thread, cleaned up before return.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| format!("WASAPI enumerator: {e}"))?;
        let device = open_capture_device(&enumerator, device_id)?;
        let (client, fmt) = activate_and_init_capture_client(&device).map_err(CaptureInitError::into_string)?;
        let capture: IAudioCaptureClient = client
            .GetService()
            .map_err(|e| format!("WASAPI GetService capture: {e}"))?;
        client.Start().map_err(|e| format!("WASAPI capture Start: {e}"))?;

        let frame_bytes = fmt.frame_bytes();
        let deadline = Instant::now() + clamped;
        let mut peak_rms = 0.0_f32;
        let mut any_non_silent = false;
        let mut packet_count = 0usize;

        while Instant::now() < deadline {
            let mut packet_frames = capture.GetNextPacketSize().unwrap_or(0);
            if packet_frames == 0 {
                thread::sleep(Duration::from_millis(5));
                continue;
            }
            while packet_frames > 0 && Instant::now() < deadline {
                let mut data_ptr = std::ptr::null_mut();
                let mut num_frames = 0u32;
                let mut flags = 0u32;
                if capture
                    .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                    .is_err()
                {
                    break;
                }
                packet_count += 1;
                let is_silent_flag = (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data_ptr.is_null();
                if !is_silent_flag && num_frames > 0 && frame_bytes > 0 {
                    let byte_len = (num_frames as usize) * frame_bytes;
                    let raw = std::slice::from_raw_parts(data_ptr, byte_len);
                    let pcm16 = voice::convert_to_24k_mono_pcm16(raw, fmt);
                    let level = voice::rms_level(&pcm16);
                    if level > peak_rms {
                        peak_rms = level;
                    }
                    if pcm16.iter().any(|&b| b != 0) {
                        any_non_silent = true;
                    }
                }
                let _ = capture.ReleaseBuffer(num_frames);
                packet_frames = capture.GetNextPacketSize().unwrap_or(0);
            }
        }

        let _ = client.Stop();
        Ok(MicTestResult {
            peak_rms,
            all_silent: !any_non_silent,
            packet_count,
        })
    }
}

// ------------------------------------------------------------------ WASAPI Capture

/// Native Windows WASAPI microphone capture streaming 24 kHz mono PCM16LE chunks.
/// Starts and stops asynchronously on a background worker thread so slow Bluetooth HFP
/// SCO activation/teardown never stalls the Win32 UI message loop.
#[derive(Default)]
pub struct WasapiCapture {
    stop_flag: Option<Arc<AtomicBool>>,
    rx: Option<Receiver<Vec<u8>>>,
    err_rx: Option<Receiver<String>>,
    worker: Option<JoinHandle<()>>,
    phone_bridge: Option<PhoneMicHandle>,
    phone_active: bool,
}

impl WasapiCapture {
    pub fn new() -> Self {
        Self::default()
    }

    /// Attach or detach the LAN Phone Microphone bridge handle.
    pub fn set_phone_mic(&mut self, handle: Option<PhoneMicHandle>) {
        if handle.is_none() && self.phone_active {
            self.phone_active = false;
        }
        self.phone_bridge = handle;
    }
}

impl AudioCaptureBackend for WasapiCapture {
    fn start(&mut self, device_id: Option<&str>) -> Result<(), String> {
        if self.is_running() {
            return Ok(());
        }
        if device_id == Some(PHONE_MIC_DEVICE_ID) {
            let Some(bridge) = self.phone_bridge.as_ref() else {
                return Err("Phone Mic server is not running — select iPhone / Phone Mic (LAN) in Settings > Voice"
                    .to_string());
            };
            if let Ok(mut q) = bridge.chunks.lock() {
                q.clear();
            }
            bridge.capturing.store(true, Ordering::Relaxed);
            let _ = bridge.cmd_tx.send(true);
            self.phone_active = true;
            return Ok(());
        }
        if matches!(
            check_mic_privacy_policy(),
            MicPrivacyPolicy::DeniedByUser | MicPrivacyPolicy::DeniedByPolicy
        ) {
            return Err(MIC_PRIVACY_BLOCKED_ERR.to_string());
        }
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop_flag);
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let (err_tx, err_rx) = mpsc::channel::<String>();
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
                        let (client, fmt) =
                            activate_and_init_capture_client(&device).map_err(CaptureInitError::into_string)?;
                        if stop_clone.load(Ordering::Relaxed) {
                            return Err(String::new());
                        }
                        let capture: IAudioCaptureClient = client
                            .GetService()
                            .map_err(|e| format!("WASAPI GetService capture: {e}"))?;
                        client.Start().map_err(|e| format!("WASAPI capture Start: {e}"))?;
                        Ok((client, capture, fmt))
                    }
                })();

                let (client, capture, fmt) = match init {
                    Ok(v) => v,
                    Err(e) => {
                        if !stop_clone.load(Ordering::Relaxed) && !e.is_empty() {
                            let _ = err_tx.send(e);
                        }
                        return;
                    }
                };

                let frame_bytes = fmt.frame_bytes();
                let mut resampler = voice::StreamResampler::new(fmt.sample_rate, voice::SAMPLE_RATE);
                let mut saw_non_silent = false;
                while !stop_clone.load(Ordering::Relaxed) {
                    // SAFETY: reads available WASAPI capture packets and releases each buffer.
                    unsafe {
                        let mut packet_frames = match capture.GetNextPacketSize() {
                            Ok(n) => n,
                            Err(e) => {
                                if !stop_clone.load(Ordering::Relaxed) {
                                    let _ = err_tx.send(format!("Microphone disconnected ({e})"));
                                }
                                break;
                            }
                        };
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
                            let is_silent = (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data_ptr.is_null();
                            let pcm16 = if is_silent {
                                if !saw_non_silent {
                                    // Drop leading WASAPI warm-up silence packets (macOS AVAudioEngine parity):
                                    // a quick tap sends 0 bytes instead of zero-filled frames.
                                    Vec::new()
                                } else {
                                    let out_samples = ((num_frames as u64 * voice::SAMPLE_RATE as u64)
                                        / fmt.sample_rate as u64)
                                        as usize;
                                    vec![0u8; out_samples * 2]
                                }
                            } else {
                                saw_non_silent = true;
                                let raw = std::slice::from_raw_parts(data_ptr, byte_len);
                                resampler.process_raw(raw, fmt)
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

        self.stop_flag = Some(stop_flag);
        self.rx = Some(rx);
        self.err_rx = Some(err_rx);
        self.worker = Some(handle);
        Ok(())
    }

    fn stop(&mut self) {
        if self.phone_active {
            self.phone_active = false;
            if let Some(bridge) = self.phone_bridge.as_ref() {
                bridge.capturing.store(false, Ordering::Relaxed);
                let _ = bridge.cmd_tx.send(false);
            }
            return;
        }
        if let Some(flag) = self.stop_flag.take() {
            flag.store(true, Ordering::Relaxed);
        }
        // Detach the worker thread so slow Bluetooth HFP teardown (`client.Stop()`)
        // never blocks the UI message loop.
        let _ = self.worker.take();
        self.err_rx = None;
    }

    fn drain_chunks(&mut self) -> Vec<Vec<u8>> {
        if self.phone_active {
            return self
                .phone_bridge
                .as_ref()
                .and_then(|b| b.chunks.lock().ok())
                .map(|mut q| q.drain(..).collect())
                .unwrap_or_default();
        }
        match self.rx.as_ref() {
            Some(rx) => rx.try_iter().collect(),
            None => Vec::new(),
        }
    }

    fn is_running(&self) -> bool {
        self.phone_active || self.worker.as_ref().is_some_and(|h| !h.is_finished())
    }

    fn take_error(&mut self) -> Option<String> {
        self.err_rx.as_ref().and_then(|rx| rx.try_recv().ok())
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
        let mut guard = self.worker.lock().map_err(|_| "Audio playback lock poisoned")?;
        if guard.as_ref().is_some_and(|h| !h.is_finished()) {
            return Ok(());
        }
        if let Some(finished) = guard.take() {
            let _ = finished.join();
        }
        let shared = Arc::clone(&self.shared);
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        let handle = thread::Builder::new()
            .name("freefall-wasapi-playback".into())
            .spawn(move || playback_thread(shared, ready_tx))
            .map_err(|e| format!("Audio playback thread failed to start: {e}"))?;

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
                Err("Audio playback device timed out starting. Check Windows Sound settings.".into())
            }
        }
    }
}

fn open_render_device(enumerator: &IMMDeviceEnumerator) -> Result<IMMDevice, String> {
    // SAFETY: COM calls on a valid IMMDeviceEnumerator; fall back from eConsole to eCommunications.
    unsafe {
        enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .or_else(|_| enumerator.GetDefaultAudioEndpoint(eRender, eCommunications))
            .map_err(|e| format!("No audio playback device found ({e}). Check Windows Sound settings."))
    }
}

/// Activate and initialize a WASAPI render `IAudioClient` in shared mode.
/// If the device's native mix format is unsupported or fails `Initialize`, retries with
/// `AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY`
/// requesting 24 kHz mono 16-bit PCM directly.
unsafe fn activate_and_init_render_client(device: &IMMDevice) -> Result<(IAudioClient, AudioFormat), String> {
    // SAFETY: caller ensures COM is initialized on the current thread.
    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|e| format!("Failed to activate audio playback device ({e})"))?;

    if let Ok(mix_ptr) = unsafe { client.GetMixFormat() } {
        let parsed = unsafe { parse_mix_format(mix_ptr) };
        if let Ok(fmt) = parsed {
            let init_res =
                unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, BUFFER_DURATION_HNS, 0, mix_ptr, None) };
            unsafe { CoTaskMemFree(Some(mix_ptr as *const _)) };
            if init_res.is_ok() {
                return Ok((client, fmt));
            }
        } else {
            unsafe { CoTaskMemFree(Some(mix_ptr as *const _)) };
        }
    }
    drop(client);

    // Retry with WASAPI automatic PCM format conversion from 24 kHz mono PCM16LE.
    let fallback_client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|e| format!("Failed to activate audio playback device ({e})"))?;
    let fallback_wf = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: voice::CHANNELS,
        nSamplesPerSec: voice::SAMPLE_RATE,
        nAvgBytesPerSec: voice::SAMPLE_RATE * (voice::CHANNELS as u32) * 2,
        nBlockAlign: voice::CHANNELS * 2,
        wBitsPerSample: voice::BITS_PER_SAMPLE,
        cbSize: 0,
    };
    let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    unsafe {
        fallback_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            BUFFER_DURATION_HNS,
            0,
            &fallback_wf,
            None,
        )
    }
    .map_err(|e| format!("Audio playback device failed to initialize ({e}). Check Windows Sound settings."))?;

    Ok((fallback_client, AudioFormat::PROTOCOL_PCM16))
}

fn playback_thread(shared: Arc<(Mutex<PlaybackQueue>, Condvar)>, ready_tx: mpsc::Sender<Result<(), String>>) {
    let _com = ComGuard::init();
    let init = (|| -> Result<(IAudioClient, IAudioRenderClient, AudioFormat, u32), String> {
        // SAFETY: COM/WASAPI render initialization on dedicated playback thread.
        unsafe {
            let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("Windows audio system unavailable ({e})"))?;
            let device = open_render_device(&enumerator)?;
            let (client, fmt) = activate_and_init_render_client(&device)?;
            let buffer_frames = client
                .GetBufferSize()
                .map_err(|e| format!("Audio playback buffer unavailable ({e})"))?;
            let render: IAudioRenderClient = client
                .GetService()
                .map_err(|e| format!("Audio playback render service unavailable ({e})"))?;
            client
                .Start()
                .map_err(|e| format!("Audio playback failed to start ({e}). Check Windows Sound settings."))?;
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

// ------------------------------------------------------------------ Synchronous TTS Helpers

/// Synthesize `text` using the local Windows WinRT `SpeechSynthesizer` and return
/// 24 kHz mono PCM16LE audio bytes. Blocking; intended for background UI worker threads.
pub fn synthesize_winrt_tts_pcm16(text: &str) -> Result<Vec<u8>, String> {
    let clean = text.trim();
    if clean.is_empty() {
        return Err("Cannot synthesize empty text".into());
    }
    let _com = ComGuard::init();
    let wav = synthesize_winrt_wav(clean)?;
    let pcm16 = voice::parse_wav_to_24k_mono_pcm16(&wav)?;
    if pcm16.len() < 2 {
        return Err("Windows Speech returned empty audio".into());
    }
    Ok(pcm16)
}

/// Synthesize `text` via `python -m freefall.audio.tts` (OpenAI TTS) and return
/// 24 kHz mono PCM16LE audio bytes. Blocking; intended for background UI worker threads.
pub fn synthesize_openai_tts_pcm16(
    exe: &Path,
    text: &str,
    tts_model: &str,
    voice_name: &str,
) -> Result<Vec<u8>, String> {
    let clean = text.trim();
    if clean.is_empty() {
        return Err("Cannot synthesize empty text".into());
    }

    let api_key = WinCredStore
        .get("OPENAI_API_KEY")
        .ok()
        .flatten()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::env::var("OPENAI_API_KEY")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .ok_or_else(|| "No OPENAI_API_KEY saved — add it in Settings > Models".to_string())?;

    let (python, isolated) = match crate::brain::bundled_python(exe) {
        Some(path) => (path, true),
        None => (PathBuf::from("python"), false),
    };

    let model_trimmed = tts_model.trim();
    let spec = if model_trimmed.is_empty() {
        "openai:gpt-4o-mini-tts".to_string()
    } else if model_trimmed.contains(':') {
        model_trimmed.to_string()
    } else {
        format!("openai:{model_trimmed}")
    };

    let voice = voice_name.trim();
    let voice = if voice.is_empty() { "alloy" } else { voice };

    let mut cmd = Command::new(&python);
    cmd.creation_flags(CREATE_NO_WINDOW);
    if isolated {
        cmd.args(["-I", "-B"]);
    }
    cmd.args([
        "-m",
        "freefall.audio.tts",
        "--text",
        clean,
        "--spec",
        &spec,
        "--voice",
        voice,
    ])
    .env("OPENAI_API_KEY", &api_key)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    let output = cmd
        .output()
        .map_err(|e| format!("Failed to start OpenAI TTS helper: {e}"))?;

    if !output.status.success() {
        let detail = scrub_tts_stderr(&output.stderr, &api_key);
        if detail.is_empty() {
            return Err(format!("OpenAI TTS failed ({})", output.status));
        }
        return Err(detail);
    }

    if output.stdout.len() < 2 {
        return Err("OpenAI TTS returned empty audio".into());
    }

    let mut pcm16 = output.stdout;
    let even = pcm16.len() - (pcm16.len() % 2);
    pcm16.truncate(even);
    Ok(pcm16)
}

/// Duration in seconds of 24 kHz mono PCM16LE audio bytes.
pub fn pcm16_duration_secs(pcm16: &[u8]) -> f32 {
    pcm16.len() as f32 / (voice::SAMPLE_RATE as f32 * 2.0)
}

fn scrub_tts_stderr(stderr: &[u8], secret: &str) -> String {
    let raw = String::from_utf8_lossy(stderr);
    let scrubbed = if secret.is_empty() {
        raw.into_owned()
    } else {
        raw.replace(secret, "[redacted]")
    };
    scrubbed.trim().to_string()
}
