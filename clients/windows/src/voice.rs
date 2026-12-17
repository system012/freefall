//! OS-neutral Windows voice pipeline:
//! - Protocol v1 audio framing (24 kHz mono PCM16LE, 40 ms / 960-sample / 1920-byte chunks)
//! - Linear resampling, stereo/multi-channel downmix, float32 <-> PCM16LE conversion, WAV decoding
//! - Real-time RMS level metering + exponential attack/release smoothing (tau 0.04 / 0.18)
//! - Push-to-Talk, Voice/Typing toggle, Live streaming, and TTS strategy state machine
//! - OS-neutral hotkey config, parser, and PTT hold/release state machine
//! - Backend traits (`AudioCaptureBackend`, `AudioPlaybackBackend`, `LocalTtsBackend`) + fakes

use std::collections::VecDeque;
use std::time::Instant;

// ------------------------------------------------------------------ Protocol v1 constants

/// Protocol v1 audio sample rate (Hz) for both `AudioIn` (kind 2) and `VoiceOut` (kind 3).
pub const SAMPLE_RATE: u32 = 24_000;
/// Protocol v1 audio channel count (mono).
pub const CHANNELS: u16 = 1;
/// Bits per sample for PCM16LE.
pub const BITS_PER_SAMPLE: u16 = 16;
/// Standard microphone chunk duration in milliseconds.
pub const CHUNK_MS: u32 = 40;
/// Number of mono samples per 40 ms chunk at 24 kHz.
pub const CHUNK_SAMPLES: usize = (SAMPLE_RATE as usize * CHUNK_MS as usize) / 1000; // 960
/// Number of PCM16LE bytes per 40 ms chunk at 24 kHz mono.
pub const CHUNK_BYTES: usize = CHUNK_SAMPLES * 2; // 1920

// ------------------------------------------------------------------ Format & conversion

/// Raw sample encoding from/to an OS audio endpoint (e.g. WASAPI mix format).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleFormat {
    Float32,
    Int16,
    /// Packed 3-byte little-endian signed 24-bit PCM.
    Int24,
    /// 4-byte little-endian signed 32-bit PCM (also handles MSB-aligned 24-in-32).
    Int32,
}

/// Describes a linear PCM stream format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub format: SampleFormat,
}

impl AudioFormat {
    pub const PROTOCOL_PCM16: Self = Self {
        sample_rate: SAMPLE_RATE,
        channels: CHANNELS,
        format: SampleFormat::Int16,
    };

    pub const fn bytes_per_sample(self) -> usize {
        match self.format {
            SampleFormat::Float32 => 4,
            SampleFormat::Int16 => 2,
            SampleFormat::Int24 => 3,
            SampleFormat::Int32 => 4,
        }
    }

    pub const fn frame_bytes(self) -> usize {
        self.bytes_per_sample() * (self.channels as usize)
    }
}

/// Smart multi-channel to mono mixdown matching macOS `Audio.swift` discrete-mic
/// safety: computes per-channel RMS and arithmetic-mean RMS; if the mean loses
/// more than 30% of the strongest channel (mono-on-one-side USB interfaces,
/// 4ch/8ch beamforming arrays, or anti-phase stereo), extracts the strongest
/// active channel instead of attenuating or cancelling speech.
fn mix_channels_to_mono(channels: usize, frames: usize, sample_at: impl Fn(usize, usize) -> f32) -> Vec<f32> {
    if channels == 0 || frames == 0 {
        return Vec::new();
    }
    if channels == 1 {
        let mut out = Vec::with_capacity(frames);
        for f in 0..frames {
            out.push(sample_at(f, 0));
        }
        return out;
    }

    let inv = 1.0 / (channels as f32);
    let mut ch_energy = vec![0.0_f64; channels];
    let mut avg_energy = 0.0_f64;
    let mut avg_out = Vec::with_capacity(frames);

    for f in 0..frames {
        let mut sum = 0.0_f32;
        for (c, e) in ch_energy.iter_mut().enumerate() {
            let s = sample_at(f, c);
            let s_clean = if s.is_finite() { s } else { 0.0 };
            *e += (s_clean as f64) * (s_clean as f64);
            sum += s_clean;
        }
        let avg = sum * inv;
        avg_energy += (avg as f64) * (avg as f64);
        avg_out.push(avg);
    }

    let mut best_ch = 0usize;
    let mut best_energy = 0.0_f64;
    for (c, &e) in ch_energy.iter().enumerate() {
        if e > best_energy {
            best_energy = e;
            best_ch = c;
        }
    }

    // Compare RMS: avg_rms < 0.70 * best_rms  <=>  avg_energy < 0.49 * best_energy.
    if best_energy > 0.0 && avg_energy < 0.49 * best_energy {
        let mut out = Vec::with_capacity(frames);
        for f in 0..frames {
            let s = sample_at(f, best_ch);
            out.push(if s.is_finite() { s } else { 0.0 });
        }
        out
    } else {
        avg_out
    }
}

/// Downmix interleaved `f32` samples with `channels >= 1` to mono safely.
pub fn downmix_f32_to_mono(samples: &[f32], channels: u16) -> Vec<f32> {
    let ch = channels as usize;
    if ch == 0 || samples.is_empty() {
        return Vec::new();
    }
    if ch == 1 {
        return samples.to_vec();
    }
    let frames = samples.len() / ch;
    mix_channels_to_mono(ch, frames, |f, c| samples[f * ch + c])
}

/// Downmix interleaved `i16` samples to mono `f32` normalized in `[-1.0, 1.0]`.
pub fn downmix_i16_to_mono_f32(samples: &[i16], channels: u16) -> Vec<f32> {
    let ch = channels as usize;
    if ch == 0 || samples.is_empty() {
        return Vec::new();
    }
    let frames = samples.len() / ch;
    let inv = 1.0 / 32_768.0_f32;
    mix_channels_to_mono(ch, frames, |f, c| samples[f * ch + c] as f32 * inv)
}

/// Downmix interleaved packed 24-bit signed little-endian PCM bytes (3 bytes/sample)
/// to mono `f32` normalized in `[-1.0, 1.0]`.
pub fn downmix_i24_to_mono_f32(raw: &[u8], channels: u16) -> Vec<f32> {
    let ch = channels as usize;
    let frame_bytes = ch.saturating_mul(3);
    if ch == 0 || raw.len() < frame_bytes {
        return Vec::new();
    }
    let frames = raw.len() / frame_bytes;
    let inv = 1.0 / 8_388_608.0_f64;
    mix_channels_to_mono(ch, frames, |f, c| {
        let base = f * frame_bytes + c * 3;
        let s = i32::from_le_bytes([0, raw[base], raw[base + 1], raw[base + 2]]) >> 8;
        (s as f64 * inv) as f32
    })
}

/// Downmix interleaved `i32` samples (32-bit PCM or MSB-aligned 24-in-32 container)
/// to mono `f32` normalized in `[-1.0, 1.0]`.
pub fn downmix_i32_to_mono_f32(samples: &[i32], channels: u16) -> Vec<f32> {
    let ch = channels as usize;
    if ch == 0 || samples.is_empty() {
        return Vec::new();
    }
    let frames = samples.len() / ch;
    let inv = 1.0 / 2_147_483_648.0_f64;
    mix_channels_to_mono(ch, frames, |f, c| (samples[f * ch + c] as f64 * inv) as f32)
}

/// Linearly resample a mono `f32` buffer from `from_rate` Hz to `to_rate` Hz.
pub fn resample_linear(mono: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
    if mono.is_empty() || from_rate == 0 || to_rate == 0 {
        return Vec::new();
    }
    if from_rate == to_rate {
        return mono.to_vec();
    }
    let out_len = ((mono.len() as u64 * to_rate as u64) / from_rate as u64) as usize;
    if out_len == 0 {
        return Vec::new();
    }
    let ratio = (from_rate as f64) / (to_rate as f64);
    let last = mono.len() - 1;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = (i as f64) * ratio;
        let idx = (pos as usize).min(last);
        let frac = (pos - idx as f64) as f32;
        let s0 = mono[idx];
        let s1 = mono[(idx + 1).min(last)];
        out.push(s0 + (s1 - s0) * frac);
    }
    out
}

/// Continuous streaming linear resampler preserving fractional sample phase and the
/// boundary sample across consecutive WASAPI capture packets (e.g. 44.1 kHz -> 24 kHz)
/// so there are zero packet-boundary clicks or sample drift.
#[derive(Debug, Clone)]
pub struct StreamResampler {
    from_rate: u32,
    to_rate: u32,
    phase: f64,
    prev_sample: Option<f32>,
}

impl StreamResampler {
    pub fn new(from_rate: u32, to_rate: u32) -> Self {
        Self {
            from_rate,
            to_rate,
            phase: 0.0,
            prev_sample: None,
        }
    }

    /// Resample one contiguous block of mono `f32` samples continuously.
    pub fn process_mono(&mut self, mono: &[f32]) -> Vec<f32> {
        if mono.is_empty() || self.from_rate == 0 || self.to_rate == 0 {
            return Vec::new();
        }
        if self.from_rate == self.to_rate {
            self.prev_sample = mono.last().copied();
            return mono.to_vec();
        }
        let ratio = (self.from_rate as f64) / (self.to_rate as f64);
        let n = mono.len();
        let n_f = n as f64;
        let prev = self.prev_sample.unwrap_or(mono[0]);
        let est = ((n_f - self.phase) / ratio).ceil().max(0.0) as usize;
        let mut out = Vec::with_capacity(est + 1);

        // Input sample at virtual index `k` in `-1..n` where `-1` is `prev` from the
        // preceding packet and `0..n` is `mono`.
        while self.phase < n_f {
            let idx = self.phase.floor() as isize;
            let frac = (self.phase - idx as f64) as f32;
            let s0 = if idx < 0 { prev } else { mono[(idx as usize).min(n - 1)] };
            let s1 = if idx + 1 < 0 {
                prev
            } else if (idx + 1) as usize >= n {
                break;
            } else {
                mono[(idx + 1) as usize]
            };
            out.push(s0 + (s1 - s0) * frac);
            self.phase += ratio;
        }
        self.phase -= n_f;
        self.prev_sample = Some(mono[n - 1]);
        out
    }

    /// Convert raw WASAPI bytes in `fmt` directly to continuous 24 kHz mono PCM16LE bytes.
    pub fn process_raw(&mut self, raw: &[u8], fmt: AudioFormat) -> Vec<u8> {
        if raw.is_empty() || fmt.channels == 0 || fmt.sample_rate == 0 {
            return Vec::new();
        }
        if fmt == AudioFormat::PROTOCOL_PCM16 && self.from_rate == SAMPLE_RATE && self.to_rate == SAMPLE_RATE {
            let even = raw.len() - (raw.len() % 2);
            return raw[..even].to_vec();
        }
        let mono = decode_raw_to_mono_f32(raw, fmt);
        let resampled = self.process_mono(&mono);
        f32_to_pcm16le(&resampled)
    }
}

/// Decode raw little-endian audio bytes in `fmt` to mono `f32` in `[-1.0, 1.0]`.
fn decode_raw_to_mono_f32(raw: &[u8], fmt: AudioFormat) -> Vec<f32> {
    match fmt.format {
        SampleFormat::Float32 => {
            let mut floats = Vec::with_capacity(raw.len() / 4);
            for chunk in raw.chunks_exact(4) {
                floats.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
            }
            downmix_f32_to_mono(&floats, fmt.channels)
        }
        SampleFormat::Int16 => {
            let mut ints = Vec::with_capacity(raw.len() / 2);
            for chunk in raw.chunks_exact(2) {
                ints.push(i16::from_le_bytes([chunk[0], chunk[1]]));
            }
            downmix_i16_to_mono_f32(&ints, fmt.channels)
        }
        SampleFormat::Int24 => downmix_i24_to_mono_f32(raw, fmt.channels),
        SampleFormat::Int32 => {
            let mut ints = Vec::with_capacity(raw.len() / 4);
            for chunk in raw.chunks_exact(4) {
                ints.push(i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
            }
            downmix_i32_to_mono_f32(&ints, fmt.channels)
        }
    }
}

/// Convert mono `f32` samples in `[-1.0, 1.0]` to little-endian PCM16 bytes.
pub fn f32_to_pcm16le(mono: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(mono.len() * 2);
    for &s in mono {
        let clamped = if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 };
        let scaled = (clamped * 32_767.0).round() as i16;
        out.extend_from_slice(&scaled.to_le_bytes());
    }
    out
}

/// Convert little-endian PCM16 bytes to mono `f32` samples in `[-1.0, 1.0]`.
pub fn pcm16le_to_f32(pcm16: &[u8]) -> Vec<f32> {
    let mut out = Vec::with_capacity(pcm16.len() / 2);
    for pair in pcm16.chunks_exact(2) {
        let s = i16::from_le_bytes([pair[0], pair[1]]);
        out.push(s as f32 / 32_768.0);
    }
    out
}

/// Convert raw little-endian audio bytes in `fmt` (e.g., 48 kHz stereo float32 or
/// 24-bit/32-bit integer PCM from WASAPI) to protocol v1 24 kHz mono PCM16LE bytes.
pub fn convert_to_24k_mono_pcm16(raw: &[u8], fmt: AudioFormat) -> Vec<u8> {
    if raw.is_empty() || fmt.channels == 0 || fmt.sample_rate == 0 {
        return Vec::new();
    }
    // Fast path: already 24 kHz mono PCM16LE.
    if fmt == AudioFormat::PROTOCOL_PCM16 {
        let even = raw.len() - (raw.len() % 2);
        return raw[..even].to_vec();
    }
    let mono = decode_raw_to_mono_f32(raw, fmt);
    let resampled = resample_linear(&mono, fmt.sample_rate, SAMPLE_RATE);
    f32_to_pcm16le(&resampled)
}

/// Convert protocol v1 24 kHz mono PCM16LE bytes to a WASAPI render endpoint's
/// mix format (any sample rate, channel count >= 1, Float32/Int16/Int24/Int32).
pub fn convert_from_24k_mono_pcm16(pcm16: &[u8], dst: AudioFormat) -> Vec<u8> {
    if pcm16.len() < 2 || dst.channels == 0 || dst.sample_rate == 0 {
        return Vec::new();
    }
    if dst == AudioFormat::PROTOCOL_PCM16 {
        let even = pcm16.len() - (pcm16.len() % 2);
        return pcm16[..even].to_vec();
    }
    let mono = pcm16le_to_f32(pcm16);
    let resampled = resample_linear(&mono, SAMPLE_RATE, dst.sample_rate);
    let ch = dst.channels as usize;
    match dst.format {
        SampleFormat::Float32 => {
            let mut out = Vec::with_capacity(resampled.len() * ch * 4);
            for &s in &resampled {
                let bytes = s.clamp(-1.0, 1.0).to_le_bytes();
                for _ in 0..ch {
                    out.extend_from_slice(&bytes);
                }
            }
            out
        }
        SampleFormat::Int16 => {
            let mut out = Vec::with_capacity(resampled.len() * ch * 2);
            for &s in &resampled {
                let v = (s.clamp(-1.0, 1.0) * 32_767.0).round() as i16;
                let bytes = v.to_le_bytes();
                for _ in 0..ch {
                    out.extend_from_slice(&bytes);
                }
            }
            out
        }
        SampleFormat::Int24 => {
            let mut out = Vec::with_capacity(resampled.len() * ch * 3);
            for &s in &resampled {
                let clamped = if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 };
                let v = (clamped as f64 * 8_388_607.0).round() as i32;
                let le = v.to_le_bytes();
                let bytes = [le[0], le[1], le[2]];
                for _ in 0..ch {
                    out.extend_from_slice(&bytes);
                }
            }
            out
        }
        SampleFormat::Int32 => {
            let mut out = Vec::with_capacity(resampled.len() * ch * 4);
            for &s in &resampled {
                let clamped = if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 };
                let v = (clamped as f64 * 2_147_483_647.0).round() as i32;
                let bytes = v.to_le_bytes();
                for _ in 0..ch {
                    out.extend_from_slice(&bytes);
                }
            }
            out
        }
    }
}

/// Parse a standard RIFF/WAVE buffer (e.g. produced by WinRT `SpeechSynthesizer`)
/// and convert its PCM payload to protocol v1 24 kHz mono PCM16LE bytes.
pub fn parse_wav_to_24k_mono_pcm16(wav: &[u8]) -> Result<Vec<u8>, String> {
    if wav.len() < 12 || &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return Err("invalid WAV header".into());
    }
    let mut offset = 12usize;
    let mut fmt: Option<AudioFormat> = None;
    let mut data: Option<&[u8]> = None;

    while offset + 8 <= wav.len() {
        let id = &wav[offset..offset + 4];
        let size = u32::from_le_bytes([wav[offset + 4], wav[offset + 5], wav[offset + 6], wav[offset + 7]]) as usize;
        offset += 8;
        if offset + size > wav.len() {
            break;
        }
        let body = &wav[offset..offset + size];
        if id == b"fmt " && body.len() >= 16 {
            let audio_fmt = u16::from_le_bytes([body[0], body[1]]);
            let channels = u16::from_le_bytes([body[2], body[3]]);
            let sample_rate = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
            let bits = u16::from_le_bytes([body[14], body[15]]);
            let sample_format = match (audio_fmt, bits) {
                (1, 16) => SampleFormat::Int16,
                (1, 24) => SampleFormat::Int24,
                (1, 32) => SampleFormat::Int32,
                (3, 32) => SampleFormat::Float32,
                _ => return Err(format!("unsupported WAV format tag {audio_fmt} / {bits} bits")),
            };
            fmt = Some(AudioFormat {
                sample_rate,
                channels,
                format: sample_format,
            });
        } else if id == b"data" {
            data = Some(body);
        }
        // RIFF chunks are 2-byte aligned.
        offset += size + (size & 1);
    }

    let fmt = fmt.ok_or_else(|| "WAV missing fmt chunk".to_string())?;
    let data = data.ok_or_else(|| "WAV missing data chunk".to_string())?;
    Ok(convert_to_24k_mono_pcm16(data, fmt))
}

// ------------------------------------------------------------------ Fixed-size chunker

/// Accumulates 24 kHz mono PCM16LE bytes and emits fixed 40 ms (`CHUNK_BYTES = 1920`)
/// chunks ready for `Client::send_audio_chunk`.
#[derive(Debug, Clone)]
pub struct PcmChunker {
    chunk_bytes: usize,
    pending: Vec<u8>,
}

impl Default for PcmChunker {
    fn default() -> Self {
        Self::new(CHUNK_BYTES)
    }
}

impl PcmChunker {
    pub fn new(chunk_bytes: usize) -> Self {
        let even = (chunk_bytes - (chunk_bytes % 2)).max(2);
        Self {
            chunk_bytes: even,
            pending: Vec::with_capacity(even * 2),
        }
    }

    pub fn push(&mut self, pcm16: &[u8]) -> Vec<Vec<u8>> {
        let even = pcm16.len() - (pcm16.len() % 2);
        self.pending.extend_from_slice(&pcm16[..even]);
        let mut out = Vec::new();
        while self.pending.len() >= self.chunk_bytes {
            let chunk: Vec<u8> = self.pending.drain(..self.chunk_bytes).collect();
            out.push(chunk);
        }
        out
    }

    /// Flush any remaining even-length tail bytes (e.g. when PTT is released).
    pub fn flush(&mut self) -> Option<Vec<u8>> {
        if self.pending.len() < 2 {
            self.pending.clear();
            return None;
        }
        let even = self.pending.len() - (self.pending.len() % 2);
        let tail = self.pending[..even].to_vec();
        self.pending.clear();
        Some(tail)
    }

    pub fn clear(&mut self) {
        self.pending.clear();
    }
}

// ------------------------------------------------------------------ RMS metering & smoothing

/// Linear root-mean-square amplitude in `[0.0, 1.0]` for little-endian PCM16 samples.
pub fn rms_raw(pcm16: &[u8]) -> f32 {
    let n = pcm16.len() / 2;
    if n == 0 {
        return 0.0;
    }
    let mut sum = 0.0_f64;
    for pair in pcm16.chunks_exact(2) {
        let s = i16::from_le_bytes([pair[0], pair[1]]) as f64 / 32_768.0;
        sum += s * s;
    }
    (sum / n as f64).sqrt().clamp(0.0, 1.0) as f32
}

/// RMS level in dBFS (`-120.0` for digital silence), matching Python `freefall.audio.vad.rms_dbfs`.
pub fn rms_dbfs(pcm16: &[u8]) -> f32 {
    let r = rms_raw(pcm16);
    if r <= 0.0 {
        return -120.0;
    }
    (20.0 * (r as f64).log10()) as f32
}

/// Perceptual RMS level in `[0.0, 1.0]` (dBFS `-50..0` mapped linearly, matching
/// macOS `AudioLevel.level`), used to drive the Companion rings and Command Bar waveform.
pub fn rms_level(pcm16: &[u8]) -> f32 {
    let r = rms_raw(pcm16);
    if r <= 0.0 {
        return 0.0;
    }
    let db = 20.0 * (r as f64).log10();
    ((db + 50.0) / 50.0).clamp(0.0, 1.0) as f32
}

/// Exponential attack/release smoother for UI audio rings (`skydive_ui_spec.md` §5.3).
/// Attack `tau = 0.04 s` (fast rise), release `tau = 0.18 s` (smooth decay).
#[derive(Debug, Clone, Copy, Default)]
pub struct LevelSmoother {
    level: f32,
}

impl LevelSmoother {
    pub const ATTACK_TAU: f32 = 0.04;
    pub const RELEASE_TAU: f32 = 0.18;

    pub const fn new() -> Self {
        Self { level: 0.0 }
    }

    pub const fn level(&self) -> f32 {
        self.level
    }

    pub fn reset(&mut self) {
        self.level = 0.0;
    }

    /// Advance the smoothed level toward `raw` (`[0.0, 1.0]`) over `dt` seconds.
    pub fn update(&mut self, raw: f32, dt: f32) -> f32 {
        let target = if raw.is_finite() { raw.clamp(0.0, 1.0) } else { 0.0 };
        if dt <= 0.0 || !dt.is_finite() {
            return self.level;
        }
        let tau = if target > self.level {
            Self::ATTACK_TAU
        } else {
            Self::RELEASE_TAU
        };
        let alpha = 1.0 - (-dt / tau).exp();
        self.level = (self.level + (target - self.level) * alpha).clamp(0.0, 1.0);
        self.level
    }
}

// ------------------------------------------------------------------ Device & Backend traits

/// Audio endpoint metadata for Onboarding and Settings device pickers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

/// Result of probing microphone availability / Windows privacy permission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MicAccessStatus {
    Granted,
    Denied,
    Unavailable(String),
}

/// Windows Settings deep-link URI for Microphone privacy permissions.
pub const WINDOWS_MIC_PRIVACY_URI: &str = "ms-settings:privacy-microphone";

/// Windows CapabilityAccessManager ConsentStore microphone privacy state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MicPrivacyPolicy {
    Allowed,
    DeniedByUser,
    DeniedByPolicy,
    Unknown,
}

/// Detailed microphone probe result for Onboarding and Settings > Voice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MicProbeReport {
    pub status: MicAccessStatus,
    pub privacy: MicPrivacyPolicy,
    pub default_device_name: Option<String>,
    pub device_count: usize,
    pub summary: String,
}

/// Result of a short live microphone capture test (Settings > Voice "Test Mic").
#[derive(Debug, Clone, PartialEq)]
pub struct MicTestResult {
    /// Peak perceptual RMS level in `[0.0, 1.0]` observed during the test window.
    pub peak_rms: f32,
    /// True if every captured packet was marked silent (`AUDCLNT_BUFFERFLAGS_SILENT`) or had zero audio.
    pub all_silent: bool,
    /// Number of audio packets received during the test window.
    pub packet_count: usize,
}

/// Parse a Windows ConsentStore `Value` registry string (`"Allow"` / `"Deny"`).
pub fn parse_consent_store_value(val: Option<&str>) -> MicPrivacyPolicy {
    match val.map(str::trim) {
        Some(s) if s.eq_ignore_ascii_case("allow") => MicPrivacyPolicy::Allowed,
        Some(s) if s.eq_ignore_ascii_case("deny") => MicPrivacyPolicy::DeniedByUser,
        _ => MicPrivacyPolicy::Unknown,
    }
}

/// Build a concise human-readable summary for [`MicProbeReport`].
pub fn format_mic_probe_summary(
    status: &MicAccessStatus,
    privacy: &MicPrivacyPolicy,
    default_device_name: Option<&str>,
    device_count: usize,
    sample_rate_hz: Option<u32>,
) -> String {
    match status {
        MicAccessStatus::Denied => match privacy {
            MicPrivacyPolicy::DeniedByPolicy => {
                "Blocked by Windows Privacy Policy — click Allow Microphone".to_string()
            }
            _ => "Blocked in Windows Privacy — click Allow Microphone".to_string(),
        },
        MicAccessStatus::Granted => {
            let name = default_device_name
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Default Microphone");
            if let Some(hz) = sample_rate_hz
                && hz > 0
            {
                let rate = if hz % 1000 == 0 {
                    format!("{} kHz", hz / 1000)
                } else {
                    format!("{:.1} kHz", hz as f32 / 1000.0)
                };
                format!("Ready: {name} ({rate})")
            } else {
                format!("Ready: {name}")
            }
        }
        MicAccessStatus::Unavailable(reason) => {
            if device_count == 0 {
                "No microphone found".to_string()
            } else if reason.trim().is_empty() {
                "Microphone unavailable".to_string()
            } else {
                format!("Microphone unavailable: {}", reason.trim())
            }
        }
    }
}

/// OS microphone capture backend emitting 24 kHz mono PCM16LE chunks.
pub trait AudioCaptureBackend: Send {
    fn start(&mut self, device_id: Option<&str>) -> Result<(), String>;
    fn stop(&mut self);
    fn drain_chunks(&mut self) -> Vec<Vec<u8>>;
    fn is_running(&self) -> bool;

    /// Drain any asynchronous startup or runtime capture error without blocking.
    fn take_error(&mut self) -> Option<String> {
        None
    }
}

/// OS speaker playback backend consuming 24 kHz mono PCM16LE chunks.
pub trait AudioPlaybackBackend: Send {
    fn play_pcm16(&mut self, pcm16_24k_mono: &[u8]) -> Result<(), String>;
    /// Immediately silence output and drop all queued buffers.
    fn stop(&mut self);
    fn is_playing(&self) -> bool;
}

/// On-device local speech synthesizer fallback (e.g. WinRT `SpeechSynthesizer`).
pub trait LocalTtsBackend: Send {
    fn speak(&mut self, text: &str) -> Result<(), String>;
    /// Immediately stop local speech synthesis/playback.
    fn stop(&mut self);
    fn is_speaking(&self) -> bool;
}

// ------------------------------------------------------------------ Deterministic Fakes

/// In-memory capture backend for deterministic cross-OS tests.
#[derive(Debug, Default)]
pub struct FakeCaptureBackend {
    pub running: bool,
    pub device_id: Option<String>,
    pub queued: VecDeque<Vec<u8>>,
    pub starts: usize,
    pub stops: usize,
}

impl FakeCaptureBackend {
    pub fn push_chunk(&mut self, pcm16: Vec<u8>) {
        self.queued.push_back(pcm16);
    }
}

impl AudioCaptureBackend for FakeCaptureBackend {
    fn start(&mut self, device_id: Option<&str>) -> Result<(), String> {
        self.running = true;
        self.device_id = device_id.map(str::to_string);
        self.starts += 1;
        Ok(())
    }

    fn stop(&mut self) {
        if self.running {
            self.running = false;
            self.stops += 1;
        }
    }

    fn drain_chunks(&mut self) -> Vec<Vec<u8>> {
        self.queued.drain(..).collect()
    }

    fn is_running(&self) -> bool {
        self.running
    }
}

/// In-memory playback backend for deterministic cross-OS tests.
#[derive(Debug, Default)]
pub struct FakePlaybackBackend {
    pub playing: bool,
    pub played_chunks: Vec<Vec<u8>>,
    pub stops: usize,
}

impl FakePlaybackBackend {
    pub fn total_bytes(&self) -> usize {
        self.played_chunks.iter().map(Vec::len).sum()
    }
}

impl AudioPlaybackBackend for FakePlaybackBackend {
    fn play_pcm16(&mut self, pcm16_24k_mono: &[u8]) -> Result<(), String> {
        if !pcm16_24k_mono.is_empty() {
            self.playing = true;
            self.played_chunks.push(pcm16_24k_mono.to_vec());
        }
        Ok(())
    }

    fn stop(&mut self) {
        self.playing = false;
        self.stops += 1;
    }

    fn is_playing(&self) -> bool {
        self.playing
    }
}

/// In-memory local TTS backend for deterministic cross-OS tests.
#[derive(Debug, Default)]
pub struct FakeLocalTtsBackend {
    pub speaking: bool,
    pub spoken: Vec<String>,
    pub stops: usize,
}

impl LocalTtsBackend for FakeLocalTtsBackend {
    fn speak(&mut self, text: &str) -> Result<(), String> {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            self.speaking = true;
            self.spoken.push(trimmed.to_string());
        }
        Ok(())
    }

    fn stop(&mut self) {
        self.speaking = false;
        self.stops += 1;
    }

    fn is_speaking(&self) -> bool {
        self.speaking
    }
}

// ------------------------------------------------------------------ Voice State Machine

/// High-level input interaction mode (`Ctrl+D` toggles `PushToTalk <-> Typing`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VoiceInputMode {
    #[default]
    PushToTalk,
    Typing,
    Live,
}

/// Runtime voice activity state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VoiceState {
    #[default]
    Idle,
    Capturing,
    Speaking,
    LiveStreaming,
}

/// Spoken reply TTS strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TtsEngineChoice {
    /// Spoken replies disabled (visual text only).
    #[default]
    Off,
    /// Use the brain's OpenAI `voice_out` PCM16 stream when available; fall back to
    /// local Windows Speech if cloud TTS is unavailable.
    OpenAiCloud,
    /// Always use local Windows Speech (`SpeechSynthesizer`).
    WindowsSpeech,
}

/// Protocol actions emitted by [`VoiceController`] for the session loop to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceAction {
    SendAudioChunk(Vec<u8>),
    EndAudio,
    LiveStart { speak: bool },
    LiveStop,
}

/// Per-utterance audio capture telemetry recorded on the client side for live
/// metering and actionable `"No speech heard"` diagnostics.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CaptureStats {
    pub total_bytes: usize,
    pub peak_level: f32,
    pub peak_dbfs: f32,
    pub non_silent_chunks: usize,
}

impl Default for CaptureStats {
    fn default() -> Self {
        Self {
            total_bytes: 0,
            peak_level: 0.0,
            peak_dbfs: -120.0,
            non_silent_chunks: 0,
        }
    }
}

impl CaptureStats {
    /// Duration of captured 24 kHz mono PCM16LE audio in seconds.
    pub fn duration_secs(self) -> f32 {
        (self.total_bytes as f32) / (SAMPLE_RATE as f32 * 2.0)
    }
}

/// Format a brain `code="audio"` error with client-side capture telemetry so the
/// user immediately sees whether the utterance was too short, silent, or rejected by STT.
pub fn format_no_speech_diagnostic(
    base_message: &str,
    stats: Option<CaptureStats>,
    stt_label: &str,
    hotkey_ptt: &str,
) -> String {
    if !base_message.eq_ignore_ascii_case("No speech heard") {
        return format!("Error (audio): {base_message}");
    }
    let Some(st) = stats else {
        return format!(
            "Error (audio): {base_message} — hold {hotkey_ptt} while speaking, or click Mic, speak, then click Mic again"
        );
    };
    let secs = st.duration_secs();
    let pct = (st.peak_level.clamp(0.0, 1.0) * 100.0).round() as u32;
    if st.total_bytes == 0 || secs < 0.25 {
        format!(
            "Error (audio): No speech heard (captured {secs:.2}s — hold {hotkey_ptt} while speaking, or click Mic, speak, then click Mic again)"
        )
    } else if st.peak_dbfs <= -55.0 {
        format!(
            "Error (audio): No speech heard (captured {secs:.1}s, peak {:.0} dBFS — mic was silent; pick the right mic in Settings > Voice)",
            st.peak_dbfs
        )
    } else {
        format!(
            "Error (audio): No speech heard (sent {secs:.1}s at {pct}% peak / {:.0} dBFS to {stt_label} — STT returned empty)",
            st.peak_dbfs
        )
    }
}

/// Coordinates microphone capture, 40 ms chunking, RMS smoothing, Push-to-Talk,
/// Voice/Typing toggle, Live mode, OpenAI `voice_out` playback, Windows Speech
/// fallback, and immediate interruption on `Esc` or new PTT press.
pub struct VoiceController<C: AudioCaptureBackend, P: AudioPlaybackBackend, L: LocalTtsBackend> {
    pub capture: C,
    pub playback: P,
    pub local_tts: L,
    input_mode: VoiceInputMode,
    state: VoiceState,
    tts_choice: TtsEngineChoice,
    cloud_tts_available: bool,
    device_id: Option<String>,
    chunker: PcmChunker,
    input_level: LevelSmoother,
    output_level: LevelSmoother,
    current_capture: CaptureStats,
    last_capture: Option<CaptureStats>,
    capture_started_at: Option<Instant>,
}

impl<C: AudioCaptureBackend, P: AudioPlaybackBackend, L: LocalTtsBackend> VoiceController<C, P, L> {
    pub fn new(capture: C, playback: P, local_tts: L) -> Self {
        Self {
            capture,
            playback,
            local_tts,
            input_mode: VoiceInputMode::PushToTalk,
            state: VoiceState::Idle,
            tts_choice: TtsEngineChoice::Off,
            cloud_tts_available: false,
            device_id: None,
            chunker: PcmChunker::default(),
            input_level: LevelSmoother::new(),
            output_level: LevelSmoother::new(),
            current_capture: CaptureStats::default(),
            last_capture: None,
            capture_started_at: None,
        }
    }

    pub fn input_mode(&self) -> VoiceInputMode {
        self.input_mode
    }

    pub fn state(&self) -> VoiceState {
        self.state
    }

    pub fn tts_choice(&self) -> TtsEngineChoice {
        self.tts_choice
    }

    pub fn set_tts_choice(&mut self, choice: TtsEngineChoice) {
        self.tts_choice = choice;
        if choice == TtsEngineChoice::Off {
            self.interrupt_speech();
        }
    }

    pub fn set_cloud_tts_available(&mut self, available: bool) {
        self.cloud_tts_available = available;
    }

    pub fn set_device_id(&mut self, device_id: Option<String>) {
        self.device_id = device_id;
    }

    pub fn device_id(&self) -> Option<&str> {
        self.device_id.as_deref()
    }

    pub fn input_level(&self) -> f32 {
        self.input_level.level()
    }

    pub fn output_level(&self) -> f32 {
        self.output_level.level()
    }

    /// Elapsed seconds in the currently active recording (wall-clock smoothed against audio stall).
    pub fn current_capture_secs(&self) -> f32 {
        let wall = self.capture_started_at.map_or(0.0, |t| t.elapsed().as_secs_f32());
        wall.max(self.current_capture.duration_secs())
    }

    /// Capture statistics for the most recently completed Push-to-Talk utterance.
    pub fn last_capture_stats(&self) -> Option<CaptureStats> {
        self.last_capture
    }

    /// Effective smoothed audio level (`[0.0, 1.0]`) driving UI rings/waveform.
    pub fn active_level(&self) -> f32 {
        match self.state {
            VoiceState::Capturing | VoiceState::LiveStreaming => self.input_level.level(),
            VoiceState::Speaking => self.output_level.level(),
            VoiceState::Idle => 0.0,
        }
    }

    /// Push-to-Talk key pressed (`Ctrl+Space` hold): interrupts active TTS immediately
    /// and starts 24 kHz mono microphone capture.
    pub fn on_ptt_press(&mut self) -> Result<Vec<VoiceAction>, String> {
        if self.state == VoiceState::Capturing || self.state == VoiceState::LiveStreaming {
            return Ok(Vec::new());
        }
        self.interrupt_speech();
        self.input_mode = VoiceInputMode::PushToTalk;
        self.chunker.clear();
        self.current_capture = CaptureStats::default();
        self.capture.start(self.device_id.as_deref())?;
        self.capture_started_at = Some(Instant::now());
        self.state = VoiceState::Capturing;
        Ok(Vec::new())
    }

    /// Push-to-Talk key released: stops capture, flushes any remaining audio bytes,
    /// and emits `VoiceAction::EndAudio`.
    pub fn on_ptt_release(&mut self) -> Vec<VoiceAction> {
        if self.state != VoiceState::Capturing {
            return Vec::new();
        }
        self.capture.stop();
        let mut actions = self.drain_into_actions(0.016);
        if let Some(tail) = self.chunker.flush() {
            actions.push(VoiceAction::SendAudioChunk(tail));
        }
        self.last_capture = Some(self.current_capture);
        self.capture_started_at = None;
        actions.push(VoiceAction::EndAudio);
        self.state = VoiceState::Idle;
        self.input_level.reset();
        actions
    }

    /// `Ctrl+D` toggle between Voice (`PushToTalk`) and `Typing` mode.
    /// If currently capturing PTT, cleanly finishes the capture and returns any pending actions.
    pub fn toggle_voice_typing(&mut self) -> (VoiceInputMode, Vec<VoiceAction>) {
        let mut actions = Vec::new();
        if self.state == VoiceState::Capturing {
            actions = self.on_ptt_release();
        } else if self.state == VoiceState::LiveStreaming {
            actions = self.stop_live();
        }
        self.input_mode = match self.input_mode {
            VoiceInputMode::Typing => VoiceInputMode::PushToTalk,
            VoiceInputMode::PushToTalk | VoiceInputMode::Live => VoiceInputMode::Typing,
        };
        (self.input_mode, actions)
    }

    /// Start continuous Live mode audio streaming.
    pub fn start_live(&mut self, speak: bool) -> Result<Vec<VoiceAction>, String> {
        if self.state == VoiceState::LiveStreaming {
            return Ok(Vec::new());
        }
        self.interrupt_speech();
        self.chunker.clear();
        self.current_capture = CaptureStats::default();
        self.capture.start(self.device_id.as_deref())?;
        self.capture_started_at = Some(Instant::now());
        self.input_mode = VoiceInputMode::Live;
        self.state = VoiceState::LiveStreaming;
        Ok(vec![VoiceAction::LiveStart { speak }])
    }

    /// Stop continuous Live mode audio streaming.
    pub fn stop_live(&mut self) -> Vec<VoiceAction> {
        if self.state != VoiceState::LiveStreaming {
            return Vec::new();
        }
        self.capture.stop();
        let mut actions = self.drain_into_actions(0.016);
        if let Some(tail) = self.chunker.flush() {
            actions.push(VoiceAction::SendAudioChunk(tail));
        }
        self.capture_started_at = None;
        actions.push(VoiceAction::LiveStop);
        self.input_mode = VoiceInputMode::PushToTalk;
        self.state = VoiceState::Idle;
        self.input_level.reset();
        actions
    }

    /// Poll captured audio chunks, update the smoothed RMS meter, and return 40 ms
    /// (`CHUNK_BYTES = 1920`) `SendAudioChunk` actions.
    pub fn poll_capture(&mut self, dt: f32) -> Vec<VoiceAction> {
        if !matches!(self.state, VoiceState::Capturing | VoiceState::LiveStreaming) {
            self.input_level.update(0.0, dt);
            return Vec::new();
        }
        self.drain_into_actions(dt)
    }

    fn drain_into_actions(&mut self, dt: f32) -> Vec<VoiceAction> {
        let chunks = self.capture.drain_chunks();
        if chunks.is_empty() {
            self.input_level.update(0.0, dt);
            return Vec::new();
        }
        let mut max_raw = 0.0_f32;
        let mut actions = Vec::new();
        for raw in chunks {
            self.current_capture.total_bytes = self.current_capture.total_bytes.saturating_add(raw.len());
            let lv = rms_level(&raw);
            let db = rms_dbfs(&raw);
            if lv > max_raw {
                max_raw = lv;
            }
            if lv > self.current_capture.peak_level {
                self.current_capture.peak_level = lv;
            }
            if db > self.current_capture.peak_dbfs {
                self.current_capture.peak_dbfs = db;
            }
            if db > -55.0 {
                self.current_capture.non_silent_chunks += 1;
            }
            for framed in self.chunker.push(&raw) {
                actions.push(VoiceAction::SendAudioChunk(framed));
            }
        }
        self.input_level.update(max_raw, dt);
        actions
    }

    /// Handle an incoming brain `voice_out` binary PCM16LE 24 kHz mono chunk.
    pub fn on_voice_out(&mut self, pcm16: &[u8], dt: f32) -> Result<(), String> {
        if self.tts_choice == TtsEngineChoice::Off || pcm16.is_empty() {
            return Ok(());
        }
        self.playback.play_pcm16(pcm16)?;
        self.output_level.update(rms_level(pcm16), dt);
        if self.state == VoiceState::Idle {
            self.state = VoiceState::Speaking;
        }
        Ok(())
    }

    /// Handle a brain `say` text event according to [`TtsEngineChoice`]:
    /// - `Off`: ignored
    /// - `OpenAiCloud`: uses brain `voice_out` when `cloud_tts_available`, otherwise
    ///   falls back to local Windows Speech (`local_tts`)
    /// - `WindowsSpeech`: speaks via `local_tts`
    pub fn on_say(&mut self, text: &str) -> Result<(), String> {
        let clean = text.trim();
        if clean.is_empty() {
            return Ok(());
        }
        match self.tts_choice {
            TtsEngineChoice::Off => Ok(()),
            TtsEngineChoice::OpenAiCloud => {
                if self.cloud_tts_available {
                    // Brain streams kind-3 `voice_out` frames directly; do not double-speak.
                    Ok(())
                } else {
                    self.local_tts.speak(clean)?;
                    if self.state == VoiceState::Idle {
                        self.state = VoiceState::Speaking;
                    }
                    Ok(())
                }
            }
            TtsEngineChoice::WindowsSpeech => {
                self.local_tts.speak(clean)?;
                if self.state == VoiceState::Idle {
                    self.state = VoiceState::Speaking;
                }
                Ok(())
            }
        }
    }

    /// Immediately cancel active TTS and drain playback queue (called on `Esc` or new PTT press).
    pub fn interrupt_speech(&mut self) {
        self.playback.stop();
        self.local_tts.stop();
        self.output_level.reset();
        if self.state == VoiceState::Speaking {
            self.state = VoiceState::Idle;
        }
    }

    /// Handle `Esc` key: cancels active TTS immediately (and if capturing, cancels capture).
    pub fn on_escape(&mut self) -> Vec<VoiceAction> {
        self.interrupt_speech();
        match self.state {
            VoiceState::Capturing => {
                self.capture.stop();
                self.chunker.clear();
                self.capture_started_at = None;
                self.state = VoiceState::Idle;
                self.input_level.reset();
                Vec::new()
            }
            VoiceState::LiveStreaming => self.stop_live(),
            VoiceState::Idle | VoiceState::Speaking => Vec::new(),
        }
    }
}

// ------------------------------------------------------------------ OS-neutral Hotkeys

/// Virtual-key codes shared between OS-neutral hotkey config and Win32 `RegisterHotKey`.
pub mod vk {
    pub const ESCAPE: u32 = 0x1B;
    pub const SPACE: u32 = 0x20;
    pub const RETURN: u32 = 0x0D;
    pub const TAB: u32 = 0x09;
    pub const CONTROL: u32 = 0x11;
    pub const LCONTROL: u32 = 0xA2;
    pub const RCONTROL: u32 = 0xA3;
    pub const MENU: u32 = 0x12; // Alt
    pub const LMENU: u32 = 0xA4;
    pub const RMENU: u32 = 0xA5;
    pub const SHIFT: u32 = 0x10;
    pub const LSHIFT: u32 = 0xA0;
    pub const RSHIFT: u32 = 0xA1;
    pub const LWIN: u32 = 0x5B;
    pub const RWIN: u32 = 0x5C;
}

/// Modifier bitmask for a global hotkey.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
}

impl Modifiers {
    pub const NONE: Self = Self {
        ctrl: false,
        alt: false,
        shift: false,
        win: false,
    };
    pub const CTRL: Self = Self {
        ctrl: true,
        alt: false,
        shift: false,
        win: false,
    };
    pub const CTRL_ALT: Self = Self {
        ctrl: true,
        alt: true,
        shift: false,
        win: false,
    };

    /// Win32 `HOT_KEY_MODIFIERS` bit flags (`MOD_ALT=1, MOD_CONTROL=2, MOD_SHIFT=4, MOD_WIN=8`).
    pub const fn to_win32_bits(self) -> u32 {
        (if self.alt { 0x0001 } else { 0 })
            | (if self.ctrl { 0x0002 } else { 0 })
            | (if self.shift { 0x0004 } else { 0 })
            | (if self.win { 0x0008 } else { 0 })
    }
}

/// One parsed hotkey specification (e.g. `Ctrl+Space`, `Ctrl+Alt+Space`, `Ctrl+D`, `Esc Esc`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hotkey {
    pub modifiers: Modifiers,
    pub vk: u32,
    pub key_name: String,
    pub double_tap: bool,
}

impl Hotkey {
    pub fn display(&self) -> String {
        if self.double_tap {
            return format!("{} {}", self.key_name, self.key_name);
        }
        let mut parts = Vec::new();
        if self.modifiers.ctrl {
            parts.push("Ctrl");
        }
        if self.modifiers.alt {
            parts.push("Alt");
        }
        if self.modifiers.shift {
            parts.push("Shift");
        }
        if self.modifiers.win {
            parts.push("Win");
        }
        parts.push(&self.key_name);
        parts.join("+")
    }
}

/// Actions bound to global hotkeys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HotkeyAction {
    PushToTalk,
    OpenCommandBar,
    ToggleVoiceText,
    StopAll,
}

/// Associates a [`HotkeyAction`] with a [`Hotkey`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyBinding {
    pub action: HotkeyAction,
    pub hotkey: Hotkey,
}

/// Default Windows hotkey set matching `skydive_ui_spec.md`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeySet {
    pub push_to_talk: Hotkey,
    pub open_command_bar: Hotkey,
    pub toggle_voice_text: Hotkey,
    pub stop_all: Hotkey,
}

impl Default for HotkeySet {
    fn default() -> Self {
        Self {
            push_to_talk: parse_hotkey("Ctrl+Space").expect("valid default PTT"),
            open_command_bar: parse_hotkey("Ctrl+Alt+Space").expect("valid default Open"),
            toggle_voice_text: parse_hotkey("Ctrl+D").expect("valid default Toggle"),
            stop_all: parse_hotkey("Esc Esc").expect("valid default Stop"),
        }
    }
}

impl HotkeySet {
    pub fn bindings(&self) -> [HotkeyBinding; 4] {
        [
            HotkeyBinding {
                action: HotkeyAction::PushToTalk,
                hotkey: self.push_to_talk.clone(),
            },
            HotkeyBinding {
                action: HotkeyAction::OpenCommandBar,
                hotkey: self.open_command_bar.clone(),
            },
            HotkeyBinding {
                action: HotkeyAction::ToggleVoiceText,
                hotkey: self.toggle_voice_text.clone(),
            },
            HotkeyBinding {
                action: HotkeyAction::StopAll,
                hotkey: self.stop_all.clone(),
            },
        ]
    }
}

/// Parse a human-readable hotkey string such as `"Ctrl+Space"`, `"Ctrl+Alt+Space"`,
/// `"Ctrl+D"`, `"Shift+F9"`, or `"Esc Esc"`.
pub fn parse_hotkey(spec: &str) -> Result<Hotkey, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("empty hotkey".into());
    }
    // Check double-tap syntax (e.g., "Esc Esc").
    let words: Vec<&str> = trimmed.split_whitespace().collect();
    if words.len() == 2 && words[0].eq_ignore_ascii_case(words[1]) && !words[0].contains('+') {
        let (vk_code, canonical) = parse_key_name(words[0])?;
        return Ok(Hotkey {
            modifiers: Modifiers::NONE,
            vk: vk_code,
            key_name: canonical,
            double_tap: true,
        });
    }

    let mut modifiers = Modifiers::NONE;
    let mut key_part: Option<&str> = None;
    for raw in trimmed.split('+') {
        let token = raw.trim();
        if token.is_empty() {
            return Err(format!("empty token in hotkey {spec:?}"));
        }
        match token.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => modifiers.ctrl = true,
            "alt" | "option" => modifiers.alt = true,
            "shift" => modifiers.shift = true,
            "win" | "super" | "meta" | "cmd" => modifiers.win = true,
            _ => {
                if key_part.is_some() {
                    return Err(format!("multiple trigger keys in hotkey {spec:?}"));
                }
                key_part = Some(token);
            }
        }
    }
    let key = key_part.ok_or_else(|| format!("missing trigger key in hotkey {spec:?}"))?;
    let (vk_code, canonical) = parse_key_name(key)?;
    Ok(Hotkey {
        modifiers,
        vk: vk_code,
        key_name: canonical,
        double_tap: false,
    })
}

fn parse_key_name(name: &str) -> Result<(u32, String), String> {
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "space" => return Ok((vk::SPACE, "Space".into())),
        "esc" | "escape" => return Ok((vk::ESCAPE, "Esc".into())),
        "enter" | "return" => return Ok((vk::RETURN, "Enter".into())),
        "tab" => return Ok((vk::TAB, "Tab".into())),
        _ => {}
    }
    if lower.len() == 1 {
        let b = lower.as_bytes()[0];
        if b.is_ascii_alphabetic() {
            let upper = b.to_ascii_uppercase();
            return Ok((upper as u32, (upper as char).to_string()));
        }
        if b.is_ascii_digit() {
            return Ok((b as u32, (b as char).to_string()));
        }
    }
    if let Some(rest) = lower.strip_prefix('f')
        && let Ok(n) = rest.parse::<u32>()
        && (1..=24).contains(&n)
    {
        return Ok((0x70 + (n - 1), format!("F{n}")));
    }
    Err(format!("unknown key {name:?}"))
}

/// Edge transition emitted by [`PttHoldState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PttTransition {
    Unchanged,
    Pressed,
    Released,
}

/// Pure hold/release state machine for a Push-to-Talk chord (e.g. `Ctrl+Space`).
/// Pressed when all required modifiers + trigger key are down; released as soon as
/// the trigger key or any required modifier is released.
#[derive(Debug, Clone)]
pub struct PttHoldState {
    hotkey: Hotkey,
    active: bool,
}

impl PttHoldState {
    pub fn new(hotkey: Hotkey) -> Self {
        Self { hotkey, active: false }
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn hotkey(&self) -> &Hotkey {
        &self.hotkey
    }

    /// Update with current physical key state (`mods_held`, `trigger_down`).
    /// Matches macOS Carbon `RegisterEventHotKey` press/release semantics:
    /// requires the exact modifier chord + trigger key to engage, and stays active
    /// until the trigger key (`Space`) is released so relaxing `Ctrl` slightly early
    /// does not cut off speech mid-utterance.
    pub fn update(&mut self, mods: Modifiers, trigger_down: bool) -> PttTransition {
        if self.active {
            if !trigger_down {
                self.active = false;
                return PttTransition::Released;
            }
            return PttTransition::Unchanged;
        }
        let mods_match = (!self.hotkey.modifiers.ctrl || mods.ctrl)
            && (!self.hotkey.modifiers.alt || mods.alt)
            && (!self.hotkey.modifiers.shift || mods.shift)
            && (!self.hotkey.modifiers.win || mods.win);
        let extra_alt_blocks = !self.hotkey.modifiers.alt && mods.alt;
        let chord_down = trigger_down && mods_match && !extra_alt_blocks;

        if chord_down {
            self.active = true;
            PttTransition::Pressed
        } else {
            PttTransition::Unchanged
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_match_protocol_v1() {
        assert_eq!(SAMPLE_RATE, 24_000);
        assert_eq!(CHANNELS, 1);
        assert_eq!(CHUNK_MS, 40);
        assert_eq!(CHUNK_SAMPLES, 960);
        assert_eq!(CHUNK_BYTES, 1920);
    }

    #[test]
    fn resample_48k_stereo_f32_to_24k_mono_pcm16() {
        // 40 ms at 48 kHz stereo = 1920 frames -> 960 samples at 24 kHz mono = 1920 bytes.
        let frames = 1920usize;
        let mut raw = Vec::with_capacity(frames * 2 * 4);
        for i in 0..frames {
            let t = i as f32 / 48_000.0;
            let sample = (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.5;
            raw.extend_from_slice(&sample.to_le_bytes()); // L
            raw.extend_from_slice(&sample.to_le_bytes()); // R
        }
        let pcm = convert_to_24k_mono_pcm16(
            &raw,
            AudioFormat {
                sample_rate: 48_000,
                channels: 2,
                format: SampleFormat::Float32,
            },
        );
        assert_eq!(pcm.len(), CHUNK_BYTES);
        let level = rms_level(&pcm);
        assert!(level > 0.7 && level < 0.95, "unexpected level {level}");
    }

    #[test]
    fn level_smoother_attacks_faster_than_it_releases() {
        let mut s = LevelSmoother::new();
        let after_attack = s.update(1.0, 0.04);
        assert!((after_attack - (1.0 - (-1.0_f32).exp())).abs() < 1e-4);
        let after_release = s.update(0.0, 0.04);
        let drop = after_attack - after_release;
        assert!(drop < after_attack * 0.3, "release should be slower than attack");
    }

    #[test]
    fn wav_parser_converts_pcm16_wav_to_24k_mono() {
        let mut wav = Vec::new();
        let sample_rate = 16_000_u32;
        let channels = 1_u16;
        let bits = 16_u16;
        let pcm_samples: Vec<i16> = (0..1600).map(|i| if i % 2 == 0 { 4000 } else { -4000 }).collect();
        let data_bytes: Vec<u8> = pcm_samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let riff_size = 4 + (8 + 16) + (8 + data_bytes.len() as u32);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&riff_size.to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16_u32.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&channels.to_le_bytes());
        wav.extend_from_slice(&sample_rate.to_le_bytes());
        wav.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        wav.extend_from_slice(&2_u16.to_le_bytes());
        wav.extend_from_slice(&bits.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(data_bytes.len() as u32).to_le_bytes());
        wav.extend_from_slice(&data_bytes);

        let out = parse_wav_to_24k_mono_pcm16(&wav).unwrap();
        // 1600 samples at 16 kHz = 100 ms -> 2400 samples at 24 kHz = 4800 bytes.
        assert_eq!(out.len(), 4800);
    }

    #[test]
    fn hotkey_parser_and_defaults_round_trip() {
        let set = HotkeySet::default();
        assert_eq!(set.push_to_talk.display(), "Ctrl+Space");
        assert_eq!(set.open_command_bar.display(), "Ctrl+Alt+Space");
        assert_eq!(set.toggle_voice_text.display(), "Ctrl+D");
        assert_eq!(set.stop_all.display(), "Esc Esc");
        assert!(set.stop_all.double_tap);
        assert_eq!(set.push_to_talk.vk, vk::SPACE);
        assert_eq!(set.toggle_voice_text.vk, b'D' as u32);
        assert!(parse_hotkey("").is_err());
        assert!(parse_hotkey("Ctrl+").is_err());
    }

    #[test]
    fn ptt_hold_state_distinguishes_ctrl_space_from_ctrl_alt_space() {
        let mut ptt = PttHoldState::new(parse_hotkey("Ctrl+Space").unwrap());
        // Ctrl+Alt+Space (Open Command Bar) must NOT trigger Ctrl+Space PTT.
        assert_eq!(ptt.update(Modifiers::CTRL_ALT, true), PttTransition::Unchanged);
        assert_eq!(ptt.update(Modifiers::CTRL, true), PttTransition::Pressed);
        assert_eq!(ptt.update(Modifiers::CTRL, true), PttTransition::Unchanged);
        assert_eq!(ptt.update(Modifiers::CTRL, false), PttTransition::Released);
    }

    #[test]
    fn convert_int24_stereo_and_mono_48k_to_24k_pcm16_rms_accurate() {
        assert_eq!(
            AudioFormat {
                sample_rate: 48_000,
                channels: 2,
                format: SampleFormat::Int24,
            }
            .bytes_per_sample(),
            3
        );
        // 40 ms at 48 kHz = 1920 frames -> 960 samples at 24 kHz mono = 1920 bytes.
        let frames = 1920usize;
        let amp = 0.5_f64;
        let mut raw_stereo = Vec::with_capacity(frames * 2 * 3);
        let mut raw_mono = Vec::with_capacity(frames * 3);
        for i in 0..frames {
            let t = i as f64 / 48_000.0;
            let sample = (2.0 * std::f64::consts::PI * 440.0 * t).sin() * amp;
            let s24 = (sample * 8_388_607.0).round() as i32;
            let le = s24.to_le_bytes();
            let b3 = [le[0], le[1], le[2]];
            raw_stereo.extend_from_slice(&b3); // L
            raw_stereo.extend_from_slice(&b3); // R
            raw_mono.extend_from_slice(&b3);
        }

        let pcm_stereo = convert_to_24k_mono_pcm16(
            &raw_stereo,
            AudioFormat {
                sample_rate: 48_000,
                channels: 2,
                format: SampleFormat::Int24,
            },
        );
        let pcm_mono = convert_to_24k_mono_pcm16(
            &raw_mono,
            AudioFormat {
                sample_rate: 48_000,
                channels: 1,
                format: SampleFormat::Int24,
            },
        );
        assert_eq!(pcm_stereo.len(), CHUNK_BYTES);
        assert_eq!(pcm_mono.len(), CHUNK_BYTES);

        // Expected RMS of 0.5-amplitude sine wave is 0.5 / sqrt(2) ≈ 0.35355.
        let expected_rms = (amp / 2.0_f64.sqrt()) as f32;
        let rms_s = rms_raw(&pcm_stereo);
        let rms_m = rms_raw(&pcm_mono);
        assert!(
            (rms_s - expected_rms).abs() < 0.01,
            "stereo Int24 RMS {rms_s} != expected {expected_rms}"
        );
        assert!(
            (rms_m - expected_rms).abs() < 0.01,
            "mono Int24 RMS {rms_m} != expected {expected_rms}"
        );

        // Round-trip back to 48 kHz stereo Int24 render format.
        let rendered = convert_from_24k_mono_pcm16(
            &pcm_mono,
            AudioFormat {
                sample_rate: 48_000,
                channels: 2,
                format: SampleFormat::Int24,
            },
        );
        assert_eq!(rendered.len(), frames * 2 * 3);
    }

    #[test]
    fn convert_int32_and_24_in_32_stereo_mono_48k_to_24k_pcm16() {
        assert_eq!(
            AudioFormat {
                sample_rate: 48_000,
                channels: 2,
                format: SampleFormat::Int32,
            }
            .bytes_per_sample(),
            4
        );
        let frames = 1920usize;
        let amp = 0.5_f64;
        let mut raw_stereo_i32 = Vec::with_capacity(frames * 2 * 4);
        let mut raw_mono_24_in_32 = Vec::with_capacity(frames * 4);
        for i in 0..frames {
            let t = i as f64 / 48_000.0;
            let sample = (2.0 * std::f64::consts::PI * 440.0 * t).sin() * amp;
            let s32 = (sample * 2_147_483_647.0).round() as i32;
            raw_stereo_i32.extend_from_slice(&s32.to_le_bytes()); // L
            raw_stereo_i32.extend_from_slice(&s32.to_le_bytes()); // R
            // 24-in-32 container: 24-bit signed value MSB-aligned (shifted left by 8).
            let s24_in_32 = ((sample * 8_388_607.0).round() as i32) << 8;
            raw_mono_24_in_32.extend_from_slice(&s24_in_32.to_le_bytes());
        }

        let pcm_stereo = convert_to_24k_mono_pcm16(
            &raw_stereo_i32,
            AudioFormat {
                sample_rate: 48_000,
                channels: 2,
                format: SampleFormat::Int32,
            },
        );
        let pcm_24_in_32 = convert_to_24k_mono_pcm16(
            &raw_mono_24_in_32,
            AudioFormat {
                sample_rate: 48_000,
                channels: 1,
                format: SampleFormat::Int32,
            },
        );
        assert_eq!(pcm_stereo.len(), CHUNK_BYTES);
        assert_eq!(pcm_24_in_32.len(), CHUNK_BYTES);

        let expected_rms = (amp / 2.0_f64.sqrt()) as f32;
        assert!((rms_raw(&pcm_stereo) - expected_rms).abs() < 0.01);
        assert!((rms_raw(&pcm_24_in_32) - expected_rms).abs() < 0.01);

        // Round-trip back to 48 kHz stereo Int32 render format.
        let rendered = convert_from_24k_mono_pcm16(
            &pcm_stereo,
            AudioFormat {
                sample_rate: 48_000,
                channels: 2,
                format: SampleFormat::Int32,
            },
        );
        assert_eq!(rendered.len(), frames * 2 * 4);
    }

    #[test]
    fn parse_consent_store_value_handles_allow_deny_case_and_none() {
        assert_eq!(parse_consent_store_value(Some("Allow")), MicPrivacyPolicy::Allowed);
        assert_eq!(parse_consent_store_value(Some("allow")), MicPrivacyPolicy::Allowed);
        assert_eq!(parse_consent_store_value(Some("  ALLOW  ")), MicPrivacyPolicy::Allowed);
        assert_eq!(parse_consent_store_value(Some("Deny")), MicPrivacyPolicy::DeniedByUser);
        assert_eq!(parse_consent_store_value(Some("deny")), MicPrivacyPolicy::DeniedByUser);
        assert_eq!(parse_consent_store_value(Some("DENY")), MicPrivacyPolicy::DeniedByUser);
        assert_eq!(parse_consent_store_value(None), MicPrivacyPolicy::Unknown);
        assert_eq!(parse_consent_store_value(Some("")), MicPrivacyPolicy::Unknown);
        assert_eq!(parse_consent_store_value(Some("Prompt")), MicPrivacyPolicy::Unknown);
    }

    #[test]
    fn mic_probe_report_formatting_and_privacy_uri() {
        assert_eq!(WINDOWS_MIC_PRIVACY_URI, "ms-settings:privacy-microphone");

        let ready = format_mic_probe_summary(
            &MicAccessStatus::Granted,
            &MicPrivacyPolicy::Allowed,
            Some("HyperX SoloCast"),
            2,
            Some(24_000),
        );
        assert_eq!(ready, "Ready: HyperX SoloCast (24 kHz)");

        let ready_441 = format_mic_probe_summary(
            &MicAccessStatus::Granted,
            &MicPrivacyPolicy::Allowed,
            Some("USB Mic"),
            1,
            Some(44_100),
        );
        assert_eq!(ready_441, "Ready: USB Mic (44.1 kHz)");

        let denied_user = format_mic_probe_summary(
            &MicAccessStatus::Denied,
            &MicPrivacyPolicy::DeniedByUser,
            Some("HyperX SoloCast"),
            1,
            None,
        );
        assert_eq!(denied_user, "Blocked in Windows Privacy — click Allow Microphone");

        let denied_policy = format_mic_probe_summary(
            &MicAccessStatus::Denied,
            &MicPrivacyPolicy::DeniedByPolicy,
            None,
            1,
            None,
        );
        assert_eq!(
            denied_policy,
            "Blocked by Windows Privacy Policy — click Allow Microphone"
        );

        let no_mic = format_mic_probe_summary(
            &MicAccessStatus::Unavailable("no default microphone".into()),
            &MicPrivacyPolicy::Allowed,
            None,
            0,
            None,
        );
        assert_eq!(no_mic, "No microphone found");

        let report = MicProbeReport {
            status: MicAccessStatus::Granted,
            privacy: MicPrivacyPolicy::Allowed,
            default_device_name: Some("HyperX SoloCast".into()),
            device_count: 1,
            summary: ready.clone(),
        };
        assert_eq!(report.summary, "Ready: HyperX SoloCast (24 kHz)");
    }

    #[test]
    fn downmix_preserves_single_active_channel_and_antiphase_stereo() {
        let frames = 1920usize;
        let amp = 0.5_f32;
        let expected_rms = amp / 2.0_f32.sqrt();

        // 1. 4-channel sparse laptop array mic (only channel 2 carries voice, others silent).
        let mut sparse_4ch = Vec::with_capacity(frames * 4);
        for i in 0..frames {
            let s = (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48_000.0).sin() * amp;
            sparse_4ch.extend_from_slice(&[0.0, 0.0, s, 0.0]);
        }
        let mono_4ch = downmix_f32_to_mono(&sparse_4ch, 4);
        let pcm_4ch = f32_to_pcm16le(&mono_4ch);
        assert!(
            (rms_raw(&pcm_4ch) - expected_rms).abs() < 0.015,
            "4ch sparse mic must not attenuate by -12 dB (got rms {})",
            rms_raw(&pcm_4ch)
        );

        // 2. 2-channel anti-phase stereo (L = +s, R = -s): naive average would cancel to 0!
        let mut antiphase_2ch = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let s = (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48_000.0).sin() * amp;
            antiphase_2ch.push(s);
            antiphase_2ch.push(-s);
        }
        let mono_anti = downmix_f32_to_mono(&antiphase_2ch, 2);
        let pcm_anti = f32_to_pcm16le(&mono_anti);
        assert!(
            (rms_raw(&pcm_anti) - expected_rms).abs() < 0.015,
            "anti-phase stereo mic must not phase-cancel to zero (got rms {})",
            rms_raw(&pcm_anti)
        );
    }

    #[test]
    fn stream_resampler_is_continuous_across_44100hz_wasapi_packets() {
        // Simulate 100 consecutive 448-frame WASAPI shared-mode packets at 44.1 kHz stereo Float32.
        let fmt = AudioFormat {
            sample_rate: 44_100,
            channels: 2,
            format: SampleFormat::Float32,
        };
        let mut resampler = StreamResampler::new(44_100, SAMPLE_RATE);
        let packet_frames = 448usize;
        let packets = 100usize;
        let mut all_pcm = Vec::new();
        let mut frame_idx = 0usize;
        for _ in 0..packets {
            let mut raw = Vec::with_capacity(packet_frames * 2 * 4);
            for _ in 0..packet_frames {
                let t = frame_idx as f64 / 44_100.0;
                let s = (2.0 * std::f64::consts::PI * 440.0 * t).sin() as f32 * 0.5;
                raw.extend_from_slice(&s.to_le_bytes());
                raw.extend_from_slice(&s.to_le_bytes());
                frame_idx += 1;
            }
            all_pcm.extend_from_slice(&resampler.process_raw(&raw, fmt));
        }
        let out_samples = all_pcm.len() / 2;
        let expected_samples = ((packets * packet_frames) as f64 * 24_000.0 / 44_100.0).round() as usize;
        assert!(
            out_samples.abs_diff(expected_samples) <= 2,
            "expected ~{expected_samples} samples, got {out_samples}"
        );
        // Verify click-free waveform continuity: for 440 Hz @ 24 kHz, max step is 0.5 * 2*pi*440/24000 ≈ 0.058.
        let floats = pcm16le_to_f32(&all_pcm);
        let max_step = floats.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0_f32, f32::max);
        assert!(
            max_step < 0.08,
            "continuous StreamResampler must have no packet-boundary clicks (max_step={max_step})"
        );
        assert!(rms_dbfs(&all_pcm) > -15.0, "expected loud speech-level tone");
    }

    #[test]
    fn ptt_hold_state_stays_active_if_ctrl_releases_before_space() {
        let mut ptt = PttHoldState::new(parse_hotkey("Ctrl+Space").unwrap());
        assert_eq!(ptt.update(Modifiers::CTRL, true), PttTransition::Pressed);
        // Relaxing Ctrl slightly early while still holding Space keeps recording (macOS Carbon parity).
        assert_eq!(ptt.update(Modifiers::NONE, true), PttTransition::Unchanged);
        assert!(ptt.is_active());
        // Releasing Space ends recording.
        assert_eq!(ptt.update(Modifiers::NONE, false), PttTransition::Released);
        assert!(!ptt.is_active());
    }

    #[test]
    fn voice_controller_tracks_capture_stats_and_formats_no_speech_diagnostics() {
        let mut vc = VoiceController::new(
            FakeCaptureBackend::default(),
            FakePlaybackBackend::default(),
            FakeLocalTtsBackend::default(),
        );
        // Push 1 second of 440 Hz tone.
        vc.on_ptt_press().unwrap();
        let mut tone = Vec::with_capacity(SAMPLE_RATE as usize * 2);
        for i in 0..SAMPLE_RATE as usize {
            let s = ((2.0 * std::f64::consts::PI * 440.0 * i as f64 / SAMPLE_RATE as f64).sin() * 12_000.0) as i16;
            tone.extend_from_slice(&s.to_le_bytes());
        }
        vc.capture.push_chunk(tone);
        let _ = vc.poll_capture(0.016);
        assert!(vc.current_capture_secs() > 0.9);
        let _ = vc.on_ptt_release();
        let stats = vc.last_capture_stats().expect("stats recorded");
        assert!(stats.duration_secs() > 0.95);
        assert!(stats.peak_dbfs > -20.0);
        assert!(stats.non_silent_chunks >= 1);

        let loud_msg = format_no_speech_diagnostic(
            "No speech heard",
            Some(stats),
            "openai:gpt-4o-mini-transcribe",
            "Ctrl+Space",
        );
        assert!(loud_msg.contains("openai:gpt-4o-mini-transcribe"));
        assert!(loud_msg.contains("STT returned empty"));

        let short_msg = format_no_speech_diagnostic(
            "No speech heard",
            Some(CaptureStats {
                total_bytes: 1920,
                peak_level: 0.0,
                peak_dbfs: -120.0,
                non_silent_chunks: 0,
            }),
            "openai:gpt-4o-mini-transcribe",
            "Ctrl+Space",
        );
        assert!(short_msg.contains("hold Ctrl+Space while speaking"));

        let silent_msg = format_no_speech_diagnostic(
            "No speech heard",
            Some(CaptureStats {
                total_bytes: 48_000 * 2,
                peak_level: 0.0,
                peak_dbfs: -95.0,
                non_silent_chunks: 0,
            }),
            "openai:gpt-4o-mini-transcribe",
            "Ctrl+Space",
        );
        assert!(silent_msg.contains("mic was silent"));
    }
}
