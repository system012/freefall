//! End-to-end verification of the Windows Voice pipeline:
//! 1. OS-neutral DSP (48 kHz / 44.1 kHz stereo f32 -> 24 kHz mono PCM16LE, render upsampling),
//!    RMS metering & attack/release smoothing, PTT/Live/Toggle state machine, TTS fallback,
//!    and immediate `Esc` / PTT interruption.
//! 2. Real Python brain E2E over loopback WebSocket (`clients/scripts/fake_brain.py` with
//!    `FREEFALL_TTS=fake`), verifying `AudioIn` binary streaming, `input.audio.end`,
//!    `voice.out` + `tts` capability negotiation, and zero-delay `VoiceOut` decoding & playback.

use std::cell::RefCell;
use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use freefall_client_core::fakes;
use freefall_client_core::protocol::BrainEvent;
use freefall_client_core::session::{ClientEvent, ClientObserver};
use freefall_client_core::transport::WsTransport;
use freefall_client_core::{Client, ClientConfig};
use freefall_windows::brain;
use freefall_windows::ui::app_state::{AppSettings, format_brain_launch_options};
use freefall_windows::voice::{
    AudioCaptureBackend, AudioFormat, AudioPlaybackBackend, CHUNK_BYTES, FakeCaptureBackend, FakeLocalTtsBackend,
    FakePlaybackBackend, HotkeySet, LevelSmoother, LocalTtsBackend, Modifiers, PttHoldState, PttTransition,
    SAMPLE_RATE, SampleFormat, TtsEngineChoice, VoiceAction, VoiceController, VoiceInputMode, VoiceState,
    convert_from_24k_mono_pcm16, convert_to_24k_mono_pcm16, parse_hotkey, rms_level,
};

fn synth_stereo_f32_sine(sample_rate: u32, duration_ms: u32, freq_hz: f32, amp: f32) -> Vec<u8> {
    let frames = ((sample_rate as u64 * duration_ms as u64) / 1000) as usize;
    let mut raw = Vec::with_capacity(frames * 2 * 4);
    for i in 0..frames {
        let t = i as f32 / sample_rate as f32;
        let s = (2.0 * std::f32::consts::PI * freq_hz * t).sin() * amp;
        raw.extend_from_slice(&s.to_le_bytes()); // L
        raw.extend_from_slice(&s.to_le_bytes()); // R
    }
    raw
}

#[test]
fn voice_dsp_state_machine_and_interruption_pipeline() {
    // 1. Resampling: 48 kHz stereo f32 -> 24 kHz mono PCM16LE (100 ms = 2400 samples = 4800 bytes).
    let raw_48k = synth_stereo_f32_sine(48_000, 100, 440.0, 0.5);
    let pcm_from_48k = convert_to_24k_mono_pcm16(
        &raw_48k,
        AudioFormat {
            sample_rate: 48_000,
            channels: 2,
            format: SampleFormat::Float32,
        },
    );
    assert_eq!(pcm_from_48k.len(), 4800);
    assert!(rms_level(&pcm_from_48k) > 0.7);

    // 44.1 kHz stereo f32 -> 24 kHz mono PCM16LE.
    let raw_44k = synth_stereo_f32_sine(44_100, 100, 440.0, 0.5);
    let pcm_from_44k = convert_to_24k_mono_pcm16(
        &raw_44k,
        AudioFormat {
            sample_rate: 44_100,
            channels: 2,
            format: SampleFormat::Float32,
        },
    );
    assert!(
        (pcm_from_44k.len() as isize - 4800).abs() <= 4,
        "44.1 kHz -> 24 kHz len {}",
        pcm_from_44k.len()
    );

    // Render upsampling: 24 kHz mono PCM16LE -> 48 kHz stereo f32 (4800 bytes -> 4800 frames * 8 bytes = 38400 bytes).
    let render_48k = convert_from_24k_mono_pcm16(
        &pcm_from_48k,
        AudioFormat {
            sample_rate: 48_000,
            channels: 2,
            format: SampleFormat::Float32,
        },
    );
    assert_eq!(render_48k.len(), 38_400);

    // 2. RMS level & exponential attack/release smoothing (tau 0.04 / 0.18).
    let mut smoother = LevelSmoother::new();
    let silent = vec![0u8; CHUNK_BYTES];
    assert_eq!(rms_level(&silent), 0.0);
    let lv_attack = smoother.update(rms_level(&pcm_from_48k), 0.04);
    assert!(lv_attack > 0.4, "attack should rise quickly: {lv_attack}");
    let lv_release = smoother.update(0.0, 0.04);
    assert!(
        lv_release > lv_attack * 0.75,
        "release tau=0.18 should decay smoothly: {lv_release} vs {lv_attack}"
    );

    // 3. Push-to-Talk state machine + 40 ms chunking + Esc & PTT immediate interruption.
    let mut vc = VoiceController::new(
        FakeCaptureBackend::default(),
        FakePlaybackBackend::default(),
        FakeLocalTtsBackend::default(),
    );
    vc.set_tts_choice(TtsEngineChoice::OpenAiCloud);
    vc.set_cloud_tts_available(true);

    // Cloud TTS active: `on_say` defers to brain `voice_out`, no double local TTS.
    vc.on_say("Opening browser").unwrap();
    assert!(vc.local_tts.spoken.is_empty());
    vc.on_voice_out(&pcm_from_48k, 0.04).unwrap();
    assert_eq!(vc.state(), VoiceState::Speaking);
    assert!(vc.playback.is_playing());

    // Esc immediately cancels active TTS & drains playback.
    vc.on_escape();
    assert_eq!(vc.state(), VoiceState::Idle);
    assert!(!vc.playback.is_playing());
    assert_eq!(vc.playback.stops, 1);

    // Fallback to Windows Speech when OpenAiCloud is unavailable.
    vc.set_cloud_tts_available(false);
    vc.on_say("Falling back to Windows Speech").unwrap();
    assert_eq!(vc.local_tts.spoken, vec!["Falling back to Windows Speech"]);
    assert!(vc.local_tts.is_speaking());

    // New PTT press immediately interrupts active local TTS and starts capture.
    vc.on_ptt_press().unwrap();
    assert!(!vc.local_tts.is_speaking());
    assert_eq!(vc.state(), VoiceState::Capturing);
    assert!(vc.capture.is_running());

    // Push 4800 bytes (2.5 chunks of 1920 bytes): poll emits 2 full 1920-byte chunks,
    // release flushes the remaining 960-byte tail + EndAudio.
    vc.capture.push_chunk(pcm_from_48k.clone());
    let poll_actions = vc.poll_capture(0.04);
    assert_eq!(poll_actions.len(), 2);
    for a in &poll_actions {
        match a {
            VoiceAction::SendAudioChunk(bytes) => assert_eq!(bytes.len(), CHUNK_BYTES),
            other => panic!("expected SendAudioChunk, got {other:?}"),
        }
    }
    assert!(vc.input_level() > 0.3);

    let release_actions = vc.on_ptt_release();
    assert_eq!(release_actions.len(), 2);
    assert!(matches!(&release_actions[0], VoiceAction::SendAudioChunk(b) if b.len() == 960));
    assert_eq!(release_actions[1], VoiceAction::EndAudio);
    assert_eq!(vc.state(), VoiceState::Idle);
    assert!(!vc.capture.is_running());

    // 4. Ctrl+D toggle Voice <-> Typing.
    let (mode, _) = vc.toggle_voice_typing();
    assert_eq!(mode, VoiceInputMode::Typing);
    let (mode, _) = vc.toggle_voice_typing();
    assert_eq!(mode, VoiceInputMode::PushToTalk);

    // 5. Live mode start/stream/stop.
    let start_actions = vc.start_live(true).unwrap();
    assert_eq!(start_actions, vec![VoiceAction::LiveStart { speak: true }]);
    assert_eq!(vc.state(), VoiceState::LiveStreaming);
    let stop_actions = vc.stop_live();
    assert_eq!(stop_actions, vec![VoiceAction::LiveStop]);
    assert_eq!(vc.state(), VoiceState::Idle);

    // 6. Hotkey config & PTT hold state.
    let hotkeys = HotkeySet::default();
    assert_eq!(hotkeys.push_to_talk.display(), "Ctrl+Space");
    assert_eq!(hotkeys.toggle_voice_text.display(), "Ctrl+D");
    let mut ptt = PttHoldState::new(parse_hotkey("Ctrl+Space").unwrap());
    assert_eq!(ptt.update(Modifiers::CTRL, true), PttTransition::Pressed);
    assert_eq!(ptt.update(Modifiers::CTRL, false), PttTransition::Released);
}

// ------------------------------------------------------------------ Real Brain E2E

struct Brain(Child);

impl Drop for Brain {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.0.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_fake_brain_with_tts() -> Option<(Brain, String)> {
    let Ok(python) = std::env::var("FREEFALL_PYTHON") else {
        eprintln!("skipped: set FREEFALL_PYTHON to a Python with the brain installed");
        return None;
    };
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
    let data = root.join(".scratch").join("fake-brain-voice-e2e");
    std::fs::create_dir_all(&data).unwrap();
    let mut child = Command::new(python)
        .arg(root.join("clients").join("scripts").join("fake_brain.py"))
        .arg("--data-dir")
        .arg(&data)
        .current_dir(&root)
        .env("FREEFALL_TTS", "fake")
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("GEMINI_API_KEY")
        .env_remove("OPENROUTER_API_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("start fake_brain.py");
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let port = line
        .trim()
        .strip_prefix("PORT ")
        .unwrap_or_else(|| panic!("fake brain said {line:?}"))
        .to_string();
    Some((Brain(child), format!("ws://127.0.0.1:{port}/v1/session")))
}

struct VoiceObserver {
    voice_out_frames: Rc<RefCell<Vec<(u32, usize)>>>,
    said: Rc<RefCell<Vec<String>>>,
}

impl ClientObserver for VoiceObserver {
    fn on_event(&mut self, event: &ClientEvent) {
        match event {
            ClientEvent::VoiceOut { seq, pcm16, .. } => {
                self.voice_out_frames.borrow_mut().push((*seq, pcm16.len()));
            }
            ClientEvent::Say(text) => {
                self.said.borrow_mut().push(text.clone());
            }
            _ => {}
        }
    }
}

#[test]
fn real_brain_audio_in_and_voice_out_round_trip() {
    let Some((_brain, url)) = spawn_fake_brain_with_tts() else {
        return;
    };

    let (backends, _h) = fakes::backends(None);
    let mut cfg = ClientConfig::new(freefall_windows::CLIENT_NAME);
    cfg.enable_voice_out = true;
    cfg.enable_tts = true;
    cfg.enable_live = true;

    let transport = WsTransport::connect(&url, Duration::from_secs(5)).unwrap();
    let mut client = Client::new(cfg, transport, backends);

    let observer_frames = Rc::new(RefCell::new(Vec::<(u32, usize)>::new()));
    let observer_said = Rc::new(RefCell::new(Vec::<String>::new()));
    client.set_observer(Box::new(VoiceObserver {
        voice_out_frames: Rc::clone(&observer_frames),
        said: Rc::clone(&observer_said),
    }));

    let playback = Rc::new(RefCell::new(FakePlaybackBackend::default()));
    let playback_cb = Rc::clone(&playback);
    client.set_voice_out_handler(Box::new(move |_ts, _seq, pcm16| {
        playback_cb.borrow_mut().play_pcm16(pcm16).unwrap();
    }));

    let created = client.start(Duration::from_secs(5)).unwrap();
    assert_eq!(created.brain, "freefall/0.2");
    client.capture_once().unwrap();

    // Stream a realistic 200 ms PTT utterance (48 kHz stereo f32 -> 24 kHz mono PCM16LE -> 40 ms chunks).
    let mut vc = VoiceController::new(
        FakeCaptureBackend::default(),
        FakePlaybackBackend::default(),
        FakeLocalTtsBackend::default(),
    );
    vc.on_ptt_press().unwrap();
    let raw_48k = synth_stereo_f32_sine(48_000, 200, 320.0, 0.4);
    let pcm_24k = convert_to_24k_mono_pcm16(
        &raw_48k,
        AudioFormat {
            sample_rate: 48_000,
            channels: 2,
            format: SampleFormat::Float32,
        },
    );
    assert_eq!(pcm_24k.len(), (SAMPLE_RATE as usize * 200 / 1000) * 2);
    vc.capture.push_chunk(pcm_24k);

    let mut sent_chunks = 0u32;
    for action in vc.poll_capture(0.04) {
        if let VoiceAction::SendAudioChunk(bytes) = action {
            let seq = client.send_audio_chunk(&bytes).unwrap();
            sent_chunks += 1;
            assert_eq!(seq, sent_chunks);
        }
    }
    assert_eq!(sent_chunks, 5, "200 ms / 40 ms = 5 audio chunks");

    for action in vc.on_ptt_release() {
        match action {
            VoiceAction::SendAudioChunk(bytes) => {
                client.send_audio_chunk(&bytes).unwrap();
            }
            VoiceAction::EndAudio => client.end_audio().unwrap(),
            _ => {}
        }
    }

    // Pump until task finishes and FakeTTS `voice_out` binary frames arrive.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut last_frame = Instant::now();
    let mut task_done = false;
    while Instant::now() < deadline {
        if let Some(BrainEvent::TaskUpdated(t)) = client.pump(Duration::from_millis(50)).unwrap()
            && t.state == "done"
        {
            task_done = true;
        }
        if task_done && !observer_frames.borrow().is_empty() {
            // Drain any remaining voice_out frames briefly.
            let _ = client.pump(Duration::from_millis(50));
            break;
        }
        if !task_done && last_frame.elapsed() > Duration::from_millis(400) {
            client.capture_once().unwrap();
            last_frame = Instant::now();
        }
    }

    assert!(task_done, "voice-initiated task did not finish; log: {:?}", client.log);
    assert!(!client.results.is_empty(), "expected planned command results");
    assert!(client.results.iter().all(|r| r.ok), "{:?}", client.results);
    assert!(!observer_said.borrow().is_empty(), "expected brain say events");

    let frames = observer_frames.borrow();
    assert!(!frames.is_empty(), "expected binary voice_out frames from brain TTS");
    assert!(
        frames.iter().all(|(_, len)| *len > 0 && *len % 2 == 0),
        "all voice_out frames must be non-empty even-length PCM16LE: {frames:?}"
    );
    assert!(
        playback.borrow().total_bytes() > 0 && playback.borrow().is_playing(),
        "zero-delay voice_out_handler must route PCM16 directly to playback"
    );

    // Immediate interruption stops playback.
    playback.borrow_mut().stop();
    assert!(!playback.borrow().is_playing());
}

#[test]
fn brain_command_with_options_forwards_all_voice_and_model_flags() {
    let settings = AppSettings::default();
    let opts = format_brain_launch_options(&settings);
    let addr: SocketAddr = "127.0.0.1:8765".parse().unwrap();
    let cmd = brain::command_with_options(Path::new("python.exe"), addr, &opts);

    let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
    assert_eq!(
        args,
        [
            "-I",
            "-B",
            "-m",
            "freefall.cli",
            "serve",
            "--host",
            "127.0.0.1",
            "--port",
            "8765",
            "--provider",
            "openai:gpt-4o",
            "--decider",
            "local",
            "--stt",
            "openai:gpt-4o-mini-transcribe",
        ]
    );
    let envs: Vec<_> = cmd.get_envs().collect();
    assert!(envs.contains(&(
        "FREEFALL_LIVE_PROVIDER".as_ref(),
        Some("openai-realtime:gpt-4o-realtime-preview".as_ref())
    )));
    assert!(envs.contains(&("FREEFALL_TTS".as_ref(), Some("openai:gpt-4o-mini-tts".as_ref()))));
}
