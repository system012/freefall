//! Native Skydive-style Windows 11 GUI application (`freefall-app.exe`).
//!
//! Zero `cmd.exe` console flash in release builds via `#![cfg_attr(..., windows_subsystem = "windows")]`.
//! Supports:
//! - `--version`: prints version and exits 0.
//! - `--smoke-test`: verifies `win::init`, Direct2D+WIC offscreen Drop render, `CredStore`, and `Hotkey` parsing.
//! - `--shots-dir <PATH>`: renders deterministic Direct2D PNG UI snapshots & flight frames into `<PATH>`.
//! - Default GUI launch: initializes per-monitor DPI v2 + COM, spawns a non-blocking Brain WebSocket
//!   session worker thread (`WsTransport` + `Client` + `win::backends` + `win::monitor::Monitor` +
//!   bundled brain lifecycle), loads `%LOCALAPPDATA%\Freefall\settings.json`, creates System Tray,
//!   Command Bar, Popover, Onboarding, Settings, OverlayPanel, and DrawPanel, wires VoiceController
//!   (`Ctrl+Space` PTT, `Ctrl+D` toggle, Live streaming, WASAPI playback), and runs a 60fps Win32 loop.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

fn main() {
    let code = run();
    std::process::exit(code);
}

#[cfg(not(windows))]
fn run() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("freefall-app {}", env!("CARGO_PKG_VERSION"));
        return 0;
    }
    eprintln!("freefall-app runs on Windows only.");
    2
}

#[cfg(windows)]
fn run() -> i32 {
    use std::path::PathBuf;

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--version" | "-V" => {
                println!("freefall-app {}", env!("CARGO_PKG_VERSION"));
                return 0;
            }
            "--smoke-test" => {
                return match run_smoke_test() {
                    Ok(summary) => {
                        println!("{summary}");
                        0
                    }
                    Err(e) => {
                        eprintln!("smoke-test failed: {e}");
                        1
                    }
                };
            }
            "--shots-dir" => {
                let Some(dir) = args.get(idx + 1) else {
                    eprintln!("--shots-dir requires a path argument");
                    return 2;
                };
                return match run_shots(PathBuf::from(dir)) {
                    Ok(count) => {
                        println!("rendered {count} Direct2D UI snapshots to {dir}");
                        0
                    }
                    Err(e) => {
                        eprintln!("shots failed: {e}");
                        1
                    }
                };
            }
            _ => {}
        }
        idx += 1;
    }

    match run_gui() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("freefall-app error: {e}");
            1
        }
    }
}

#[cfg(windows)]
fn run_smoke_test() -> Result<String, String> {
    use freefall_windows::cred::{CredStore, WinCredStore};
    use freefall_windows::voice::parse_hotkey;
    use freefall_windows::win;

    win::init()?;
    let png = win::shots::smoke_render_drop_png()?;
    if png.len() < 8 || &png[..8] != b"\x89PNG\r\n\x1a\n" {
        return Err("smoke render did not emit a valid PNG".into());
    }
    let _has_openai = WinCredStore.has("OPENAI_API_KEY")?;
    let ptt = parse_hotkey("Ctrl+Space")?;
    let toggle = parse_hotkey("Ctrl+D")?;
    Ok(format!(
        "freefall-app {} smoke-test ok (d2d_png={} bytes, ptt={}, toggle={})",
        env!("CARGO_PKG_VERSION"),
        png.len(),
        ptt.display(),
        toggle.display()
    ))
}

#[cfg(windows)]
fn run_shots(dir: std::path::PathBuf) -> Result<usize, String> {
    use freefall_windows::win;

    win::init()?;
    let reports = win::shots::render_all_shots(&dir)?;
    Ok(reports.len())
}

#[cfg(windows)]
mod gui {
    use std::collections::BTreeSet;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use freefall_client_core::backend::OverlayBackend;
    use freefall_client_core::lines::{DrawCommand, DrawShape, DrawSpec};
    use freefall_client_core::plan::Mapping;
    use freefall_client_core::privacy::CaptureScope;
    use freefall_client_core::protocol::Mode;
    use freefall_client_core::safety::{ConfirmPolicy, Decision};
    use freefall_client_core::serde_json::Value;
    use freefall_client_core::session::{Client, ClientConfig, ClientEvent, ClientObserver};
    use freefall_client_core::transport::WsTransport;
    use freefall_windows::brain::{self, BrainLaunchOptions, StartedBrain};
    use freefall_windows::ui::app_state::{
        CaptureScopeSetting, ClockBreakdown, PointerTolerance, StepRecord, StepStatus, SttEngine, TaskRecord,
        TtsEngine, format_brain_launch_options,
    };
    use freefall_windows::ui::layout::{
        CommandBarLayout, HISTORY_H, HISTORY_W, HistoryLayout, ONBOARDING_H, ONBOARDING_W, PopoverLayout, Rect,
        SETTINGS_H, SETTINGS_W, layout_history,
    };
    use freefall_windows::ui::onboarding::{
        OnboardingFacts, OnboardingFlow, OnboardingStep, ProviderId, is_refused_private_app,
    };
    use freefall_windows::ui::{
        AppSettings, BuddyState, ConfirmKeyAction, FlightSpeed, Palette, Point2D, ThemeConfig, UiBridge,
    };
    use freefall_windows::update::{self, UpdateOutcome};
    use freefall_windows::voice::{
        AudioCaptureBackend, AudioDeviceInfo, AudioPlaybackBackend, HotkeySet, MicAccessStatus, MicPrivacyPolicy,
        MicTestResult, PttTransition, TtsEngineChoice, VoiceAction, VoiceController, format_no_speech_diagnostic,
        rms_level,
    };
    use freefall_windows::win;
    use freefall_windows::win::audio::{
        PHONE_MIC_DEVICE_ID, PhoneMicEvent, PhoneMicServer, WasapiCapture, WasapiPlayback, WinRtSpeechTts,
        list_capture_devices, open_microphone_privacy_settings, pcm16_duration_secs, probe_microphone_detail,
        sample_microphone_peak_rms, synthesize_openai_tts_pcm16, synthesize_winrt_tts_pcm16,
    };
    use freefall_windows::win::d2d::{
        CommandBarVisualState, D2dContext, HistoryVisualState, OnboardingVisualState, PopoverVisualState,
        SettingsVisualState, history_close_btn_rect, history_list_rows, mode_display_name, provider_cred_key,
    };
    use freefall_windows::win::draw_win::{DrawPanel, DrawWindowEvent};
    use freefall_windows::win::hotkeys::{HotkeyEvent, HotkeyManager, PttKeyWatcher, check_hotkey_conflict};
    use freefall_windows::win::overlay_win::{OverlayAction, OverlayPanel, OverlayWindowEvent};
    use freefall_windows::win::shell_win::{
        CommandBarWindow, OnboardingHitAreas, PopoverAnswerHitAreas, PopoverWindow, SettingsHitAreas,
        ShellDialogWindow, ShellWindowEvent, clipboard_get_text, clipboard_set_text, detect_system_theme_mode,
        dpi_scale, has_provider_api_key, primary_monitor_dpi, save_provider_api_key, set_hand_cursor,
        set_open_at_login,
    };
    use freefall_windows::win::tray::{TrayIcon, TrayMenuAction};
    use windows::Graphics::Capture::GraphicsCaptureSession;
    use windows::Win32::Foundation::{POINT, RECT};
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetCursorPos, MSG, PM_REMOVE, PeekMessageW, TranslateMessage, WM_QUIT,
    };

    const VK_ESCAPE_U16: u16 = 0x1B;

    // ------------------------------------------------------------------ Thread/Channel Data Shapes

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum SessionStatus {
        Connecting,
        Connected,
        Reconnecting(String),
    }

    #[derive(Debug)]
    enum UiToSession {
        SendText(String),
        SendAudioChunk(Vec<u8>),
        EndAudio,
        LiveStart {
            speak: bool,
        },
        LiveStop,
        SendDrawEvent(Value),
        SendAnswerInsert(String),
        ClearMemory,
        SetMode {
            mode: Mode,
            drive_consent: bool,
        },
        UpdateConfig {
            brain_url: String,
            auto_start_brain: bool,
            draw_visible: bool,
            confirmations: bool,
            tts_enabled: bool,
            tts_engine: TtsEngine,
            capture_scope: CaptureScopeSetting,
            brain_opts: BrainLaunchOptions,
            restart_brain: bool,
        },
        Stop,
        Shutdown,
    }

    #[derive(Debug)]
    enum SessionToUi {
        Status(SessionStatus),
        ClientEvent(ClientEvent),
        DrawOverlay(DrawCommand),
        ClearOverlay,
        VoiceOutLevel(f32),
        KillSwitchTriggered(String),
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum ActiveDialogFocus {
        None,
        SettingsKey,
        SettingsModel,
        OnboardingKey,
        HistorySearch,
    }

    // ------------------------------------------------------------------ Session Worker Bridges

    struct WorkerComGuard(bool);

    impl WorkerComGuard {
        fn init() -> Self {
            // SAFETY: initializes multithreaded COM on the background worker thread.
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            Self(hr.is_ok())
        }
    }

    impl Drop for WorkerComGuard {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: balances CoInitializeEx on this worker thread.
                unsafe { CoUninitialize() };
            }
        }
    }

    struct ChannelObserver {
        tx: Sender<SessionToUi>,
    }

    impl ClientObserver for ChannelObserver {
        fn on_event(&mut self, event: &ClientEvent) {
            // Draw is forwarded with frame->screen Mapping by ChannelOverlay;
            // VoiceOut is streamed directly into WasapiPlayback via set_voice_out_handler.
            if matches!(event, ClientEvent::Draw(_) | ClientEvent::VoiceOut { .. }) {
                return;
            }
            let _ = self.tx.send(SessionToUi::ClientEvent(event.clone()));
        }
    }

    struct ChannelOverlay {
        tx: Sender<SessionToUi>,
    }

    impl OverlayBackend for ChannelOverlay {
        fn supports_draw(&self) -> bool {
            true
        }

        fn draw(&mut self, cmd: &DrawCommand, _mapping: Option<Mapping>) -> Result<(), String> {
            let _ = self.tx.send(SessionToUi::DrawOverlay(cmd.clone()));
            Ok(())
        }

        fn clear(&mut self) -> Result<(), String> {
            let _ = self.tx.send(SessionToUi::ClearOverlay);
            Ok(())
        }
    }

    struct SessionWorkerArgs {
        brain_url: String,
        auto_start_brain: bool,
        mode: Mode,
        drive_consent: bool,
        draw_visible: bool,
        confirmations: bool,
        tts_enabled: bool,
        tts_engine: TtsEngine,
        capture_scope: CaptureScopeSetting,
        brain_opts: BrainLaunchOptions,
        cmd_rx: Receiver<UiToSession>,
        ui_tx: Sender<SessionToUi>,
        confirm_reply_rx: Receiver<(String, bool)>,
        cancel_confirm: Arc<AtomicBool>,
        playback: WasapiPlayback,
    }

    struct WorkerConfigState {
        brain_url: String,
        auto_start_brain: bool,
        mode: Mode,
        drive_consent: bool,
        draw_visible: bool,
        confirmations: bool,
        tts_enabled: bool,
        tts_engine: TtsEngine,
        capture_scope: CaptureScopeSetting,
        brain_opts: BrainLaunchOptions,
        owner_token: String,
        started_brain: Option<StartedBrain>,
        need_brain_start: bool,
    }

    fn generate_owner_token() -> String {
        #[link(name = "bcrypt")]
        unsafe extern "system" {
            fn BCryptGenRandom(
                h_algorithm: *mut core::ffi::c_void,
                pb_buffer: *mut u8,
                cb_buffer: u32,
                dw_flags: u32,
            ) -> i32;
        }
        const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
        let mut bytes = [0u8; 32];
        // SAFETY: fills `bytes` using the Windows system-preferred CSPRNG.
        let status = unsafe {
            BCryptGenRandom(
                std::ptr::null_mut(),
                bytes.as_mut_ptr(),
                bytes.len() as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status != 0 {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0u128, |d| d.as_nanos());
            let mut seed = [0u8; 20];
            seed[..16].copy_from_slice(&nanos.to_le_bytes());
            seed[16..20].copy_from_slice(&std::process::id().to_le_bytes());
            bytes = freefall_client_core::protocol::sha256(&seed);
        }
        freefall_client_core::protocol::hex_lower(&bytes)
    }

    fn stop_brain_for_restart(st: &mut WorkerConfigState, ui_tx: &Sender<SessionToUi>) {
        st.started_brain = None;
        if let Ok(addr) = freefall_client_core::transport::loopback_addr(&st.brain_url) {
            let stopped = brain::wait_until_stopped(addr, Duration::from_secs(3));
            if !stopped && brain::listening(addr) {
                let msg = format!(
                    "External brain on port {} — close it to apply new key/model",
                    addr.port()
                );
                let _ = ui_tx.send(SessionToUi::Status(SessionStatus::Reconnecting(msg.clone())));
                let _ = ui_tx.send(SessionToUi::ClientEvent(ClientEvent::Error {
                    code: "external_brain".into(),
                    message: msg,
                }));
            }
        }
        st.need_brain_start = st.auto_start_brain;
    }

    fn spawn_session_worker(args: SessionWorkerArgs) -> JoinHandle<()> {
        thread::spawn(move || {
            let _com = WorkerComGuard::init();
            run_session_worker(args);
        })
    }

    fn run_session_worker(args: SessionWorkerArgs) {
        let SessionWorkerArgs {
            brain_url,
            auto_start_brain,
            mode,
            drive_consent,
            draw_visible,
            confirmations,
            tts_enabled,
            tts_engine,
            capture_scope,
            brain_opts,
            cmd_rx,
            ui_tx,
            confirm_reply_rx,
            cancel_confirm,
            mut playback,
        } = args;

        let exe = std::env::current_exe().unwrap_or_default();
        let mut st = WorkerConfigState {
            brain_url,
            auto_start_brain,
            mode,
            drive_consent,
            draw_visible,
            confirmations,
            tts_enabled,
            tts_engine,
            capture_scope,
            brain_opts,
            owner_token: generate_owner_token(),
            started_brain: None,
            need_brain_start: auto_start_brain,
        };
        let mut confirm_rx = Some(confirm_reply_rx);

        loop {
            if st.need_brain_start {
                st.need_brain_start = false;
                let _ = ui_tx.send(SessionToUi::Status(SessionStatus::Connecting));
                if st.auto_start_brain {
                    st.brain_opts.owner_token = Some(st.owner_token.clone());
                    match brain::ensure_with_options(&st.brain_url, &exe, Duration::from_secs(45), &st.brain_opts) {
                        Ok(started) => {
                            st.started_brain = started;
                        }
                        Err(err) => {
                            let _ = ui_tx.send(SessionToUi::Status(SessionStatus::Reconnecting(err.clone())));
                            let _ = ui_tx.send(SessionToUi::ClientEvent(ClientEvent::Error {
                                code: "brain_start".into(),
                                message: err,
                            }));
                            if !sleep_or_handle_idle(Duration::from_secs(5), &cmd_rx, &mut st, &ui_tx) {
                                break;
                            }
                            st.need_brain_start = st.auto_start_brain;
                            continue;
                        }
                    }
                }
            }

            let _ = ui_tx.send(SessionToUi::Status(SessionStatus::Connecting));
            let transport = match WsTransport::connect(&st.brain_url, Duration::from_secs(3)) {
                Ok(t) => t,
                Err(e) => {
                    let _ = ui_tx.send(SessionToUi::Status(SessionStatus::Reconnecting(e)));
                    if !sleep_or_handle_idle(Duration::from_millis(1500), &cmd_rx, &mut st, &ui_tx) {
                        break;
                    }
                    continue;
                }
            };

            // Resolve capture scope: FullScreen or Private(app_name) with WindowsTerminal refusal.
            let (target_binding, scope) = match &st.capture_scope {
                CaptureScopeSetting::FullScreen => (None, CaptureScope::FullScreen { display: 1 }),
                CaptureScopeSetting::PrivateApp(app_name) => {
                    if is_refused_private_app(app_name) {
                        let _ = ui_tx.send(SessionToUi::Status(SessionStatus::Reconnecting(format!(
                            "Refused Private mode target: {app_name}"
                        ))));
                        if !sleep_or_handle_idle(Duration::from_millis(1500), &cmd_rx, &mut st, &ui_tx) {
                            break;
                        }
                        continue;
                    }
                    match win::find_target(app_name) {
                        Ok(binding) => (
                            Some(binding),
                            CaptureScope::Private {
                                display: 1,
                                binding,
                                name: app_name.clone(),
                            },
                        ),
                        Err(e) => {
                            let _ = ui_tx.send(SessionToUi::Status(SessionStatus::Reconnecting(format!(
                                "Private app '{app_name}': {e}"
                            ))));
                            if !sleep_or_handle_idle(Duration::from_millis(1500), &cmd_rx, &mut st, &ui_tx) {
                                break;
                            }
                            continue;
                        }
                    }
                }
            };

            let backends = match win::backends(target_binding, st.mode == Mode::Background) {
                Ok(b) => b,
                Err(e) => {
                    let _ = ui_tx.send(SessionToUi::Status(SessionStatus::Reconnecting(format!(
                        "backends: {e}"
                    ))));
                    if !sleep_or_handle_idle(Duration::from_millis(1500), &cmd_rx, &mut st, &ui_tx) {
                        break;
                    }
                    continue;
                }
            };

            let mut cfg = ClientConfig::new(freefall_windows::CLIENT_NAME);
            cfg.mode = st.mode;
            cfg.scope = scope;
            cfg.drive_consent = st.mode == Mode::Drive && st.drive_consent;
            cfg.confirm = ConfirmPolicy::Deny;
            cfg.enable_voice_out = true;
            cfg.enable_tts = st.tts_enabled && st.tts_engine == TtsEngine::OpenAi;
            cfg.enable_live = true;
            cfg.enable_draw_visible = st.draw_visible;
            cfg.confirmations = Some(st.confirmations);
            cfg.app_notes = Some(true);
            cfg.owner_token = st.started_brain.as_ref().map(|_| st.owner_token.clone());

            let mut client = Client::new(cfg, transport, backends);
            client.set_opener(Box::new(win::open::WinOpener));
            client.set_overlay(Box::new(ChannelOverlay { tx: ui_tx.clone() }));
            client.set_observer(Box::new(ChannelObserver { tx: ui_tx.clone() }));

            if let Ok(monitor) = win::monitor::Monitor::start() {
                client.set_user_monitor(Box::new(move || monitor.drain()));
            }

            let mut voice_playback = playback.clone();
            let voice_ui_tx = ui_tx.clone();
            client.set_voice_out_handler(Box::new(move |_ts, _seq, pcm16| {
                if !pcm16.is_empty() {
                    let _ = voice_playback.play_pcm16(pcm16);
                    let _ = voice_ui_tx.send(SessionToUi::VoiceOutLevel(rms_level(pcm16)));
                }
            }));

            let taken_confirm_rx = confirm_rx.take().expect("confirm receiver available");
            let confirm_rx_slot = Arc::new(std::sync::Mutex::new(Some(taken_confirm_rx)));
            let confirm_rx_for_handler = confirm_rx_slot.clone();
            let cancel_for_handler = cancel_confirm.clone();
            client.set_confirm_handler(Box::new(move |req| {
                cancel_for_handler.store(false, Ordering::SeqCst);
                let timeout = Duration::from_secs_f64(req.countdown_s.clamp(1.0, 120.0));
                let deadline = Instant::now() + timeout;
                let guard = confirm_rx_for_handler.lock().ok();
                let Some(mut rx_guard) = guard else {
                    return false;
                };
                let Some(rx) = rx_guard.as_mut() else {
                    return false;
                };
                // Drain any stale replies from previous confirmations.
                while rx.try_recv().is_ok() {}
                while Instant::now() < deadline {
                    if cancel_for_handler.load(Ordering::SeqCst) {
                        return false;
                    }
                    match rx.recv_timeout(Duration::from_millis(25)) {
                        Ok((id, approved)) if id == req.confirm_id => return approved,
                        Ok(_) => continue,
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => return false,
                    }
                }
                false
            }));

            if let Err(e) = client.start(Duration::from_secs(5)) {
                let _ = ui_tx.send(SessionToUi::Status(SessionStatus::Reconnecting(e)));
                drop(client);
                confirm_rx = confirm_rx_slot.lock().ok().and_then(|mut g| g.take());
                if !sleep_or_handle_idle(Duration::from_millis(1500), &cmd_rx, &mut st, &ui_tx) {
                    break;
                }
                continue;
            }

            let _ = client.capture_once();
            let _ = ui_tx.send(SessionToUi::Status(SessionStatus::Connected));

            let mut active_streaming = false;
            let mut live_streaming = false;
            let mut last_capture = Instant::now();
            let mut shutdown = false;

            loop {
                let mut reconnect_now = false;
                while let Ok(cmd) = cmd_rx.try_recv() {
                    match cmd {
                        UiToSession::SendText(text) => {
                            cancel_confirm.store(false, Ordering::SeqCst);
                            let _ = client.capture_once();
                            last_capture = Instant::now();
                            active_streaming = true;
                            if let Err(e) = client.send_text(&text) {
                                let _ = ui_tx.send(SessionToUi::ClientEvent(ClientEvent::Error {
                                    code: "send_failed".into(),
                                    message: e,
                                }));
                                reconnect_now = true;
                                break;
                            }
                        }
                        UiToSession::SendAudioChunk(chunk) => {
                            if client.send_audio_chunk(&chunk).is_err() {
                                reconnect_now = true;
                                break;
                            }
                        }
                        UiToSession::EndAudio => {
                            if client.end_audio().is_err() {
                                reconnect_now = true;
                                break;
                            }
                            let _ = client.capture_once();
                            last_capture = Instant::now();
                            active_streaming = true;
                        }
                        UiToSession::LiveStart { speak } => {
                            cancel_confirm.store(false, Ordering::SeqCst);
                            let _ = client.capture_once();
                            last_capture = Instant::now();
                            live_streaming = true;
                            active_streaming = true;
                            if client.live_start(speak).is_err() {
                                reconnect_now = true;
                                break;
                            }
                        }
                        UiToSession::LiveStop => {
                            live_streaming = false;
                            active_streaming = false;
                            let _ = client.live_stop();
                        }
                        UiToSession::SendDrawEvent(payload) => {
                            let _ = client.send_draw_event(&payload);
                        }
                        UiToSession::SendAnswerInsert(text) => {
                            if client.send_answer_insert(&text).is_err() {
                                reconnect_now = true;
                                break;
                            }
                        }
                        UiToSession::ClearMemory => {
                            let _ = client.send_memory_set(&[]);
                        }
                        UiToSession::SetMode {
                            mode: next_mode,
                            drive_consent: next_consent,
                        } => {
                            // Always reconnect on any mode change (or Drive consent change) so a fresh
                            // `session.create` carries the updated mode to the brain (§1.1).
                            let changed =
                                next_mode != st.mode || (next_mode == Mode::Drive && next_consent != st.drive_consent);
                            st.mode = next_mode;
                            st.drive_consent = next_consent;
                            client.cfg.mode = st.mode;
                            client.cfg.drive_consent = st.mode == Mode::Drive && st.drive_consent;
                            if changed {
                                reconnect_now = true;
                                break;
                            }
                        }
                        UiToSession::UpdateConfig {
                            brain_url: next_url,
                            auto_start_brain: next_auto,
                            draw_visible: next_draw_visible,
                            confirmations: next_confirmations,
                            tts_enabled: next_tts_enabled,
                            tts_engine: next_tts_engine,
                            capture_scope: next_scope,
                            brain_opts: next_opts,
                            restart_brain,
                        } => {
                            st.brain_url = next_url;
                            st.auto_start_brain = next_auto;
                            st.draw_visible = next_draw_visible;
                            st.confirmations = next_confirmations;
                            st.tts_enabled = next_tts_enabled;
                            st.tts_engine = next_tts_engine;
                            st.capture_scope = next_scope;
                            st.brain_opts = next_opts;
                            if restart_brain {
                                stop_brain_for_restart(&mut st, &ui_tx);
                            }
                            reconnect_now = true;
                            break;
                        }
                        UiToSession::Stop => {
                            cancel_confirm.store(true, Ordering::SeqCst);
                            live_streaming = false;
                            active_streaming = false;
                            let _ = client.release_input();
                            playback.stop();
                            let _ = client.live_stop();
                            let _ =
                                ui_tx.send(SessionToUi::ClientEvent(ClientEvent::Stopped("Stopped by user".into())));
                        }
                        UiToSession::Shutdown => {
                            cancel_confirm.store(true, Ordering::SeqCst);
                            let _ = client.release_input();
                            playback.stop();
                            shutdown = true;
                            break;
                        }
                    }
                }

                if shutdown || reconnect_now {
                    break;
                }

                match client.poll_user() {
                    Ok(Decision::KillAll) => {
                        cancel_confirm.store(true, Ordering::SeqCst);
                        live_streaming = false;
                        active_streaming = false;
                        playback.stop();
                        let _ = ui_tx.send(SessionToUi::KillSwitchTriggered("Esc pressed twice".into()));
                        reconnect_now = true;
                    }
                    Ok(Decision::Interrupt) => {
                        playback.stop();
                    }
                    Ok(Decision::Ignore) => {}
                    Err(_) => reconnect_now = true,
                }
                if reconnect_now {
                    break;
                }

                if active_streaming && last_capture.elapsed() >= Duration::from_millis(250) {
                    let _ = client.capture_once();
                    last_capture = Instant::now();
                }

                match client.pump(Duration::from_millis(20)) {
                    Ok(Some(ev)) => match ev {
                        freefall_client_core::protocol::BrainEvent::TaskUpdated(upd)
                            if matches!(
                                upd.state.to_ascii_lowercase().as_str(),
                                "done" | "completed" | "failed" | "error" | "stopped" | "cancelled"
                            ) =>
                        {
                            if !live_streaming {
                                active_streaming = false;
                            }
                        }
                        freefall_client_core::protocol::BrainEvent::Error(_) => {
                            if !live_streaming {
                                active_streaming = false;
                            }
                        }
                        freefall_client_core::protocol::BrainEvent::Label(lbl)
                            if matches!(
                                lbl.label.to_ascii_lowercase().as_str(),
                                "listening" | "ready" | "idle" | "done" | "stopped"
                            ) =>
                        {
                            if !live_streaming {
                                active_streaming = false;
                            }
                        }
                        freefall_client_core::protocol::BrainEvent::LiveState(ls) => {
                            live_streaming = ls.on;
                            if !live_streaming {
                                active_streaming = false;
                            }
                        }
                        _ => {}
                    },
                    Ok(None) => {}
                    Err(e) => {
                        let _ = ui_tx.send(SessionToUi::Status(SessionStatus::Reconnecting(e)));
                        break;
                    }
                }
            }

            let _ = client.release_input();
            drop(client);
            confirm_rx = confirm_rx_slot.lock().ok().and_then(|mut g| g.take());
            if shutdown {
                break;
            }
        }
    }

    fn sleep_or_handle_idle(
        total: Duration,
        cmd_rx: &Receiver<UiToSession>,
        st: &mut WorkerConfigState,
        ui_tx: &Sender<SessionToUi>,
    ) -> bool {
        let deadline = Instant::now() + total;
        while Instant::now() < deadline {
            match cmd_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(UiToSession::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => return false,
                Ok(UiToSession::UpdateConfig {
                    brain_url: next_url,
                    auto_start_brain: next_auto,
                    draw_visible: next_draw_visible,
                    confirmations: next_confirmations,
                    tts_enabled: next_tts_enabled,
                    tts_engine: next_tts_engine,
                    capture_scope: next_scope,
                    brain_opts: next_opts,
                    restart_brain,
                }) => {
                    st.brain_url = next_url;
                    st.auto_start_brain = next_auto;
                    st.draw_visible = next_draw_visible;
                    st.confirmations = next_confirmations;
                    st.tts_enabled = next_tts_enabled;
                    st.tts_engine = next_tts_engine;
                    st.capture_scope = next_scope;
                    st.brain_opts = next_opts;
                    if restart_brain {
                        stop_brain_for_restart(st, ui_tx);
                    }
                    return true;
                }
                Ok(UiToSession::SetMode {
                    mode: next_mode,
                    drive_consent: next_consent,
                }) => {
                    st.mode = next_mode;
                    st.drive_consent = next_consent;
                }
                Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
        true
    }

    // ------------------------------------------------------------------ Helpers

    fn settings_path() -> PathBuf {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        base.join("Freefall").join("settings.json")
    }

    fn load_settings() -> AppSettings {
        let path = settings_path();
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| AppSettings::from_json_str(&raw).ok())
            .unwrap_or_default()
    }

    fn save_settings(settings: &AppSettings) {
        let path = settings_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&path, settings.to_json_string());
    }

    fn qpc_now_secs() -> f64 {
        let mut freq = 0i64;
        let mut count = 0i64;
        // SAFETY: valid out-pointers for QPC.
        unsafe {
            let _ = QueryPerformanceFrequency(&mut freq);
            let _ = QueryPerformanceCounter(&mut count);
        }
        if freq > 0 { count as f64 / freq as f64 } else { 0.0 }
    }

    fn now_epoch_secs() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    }

    fn sync_tts_choice(
        voice: &mut VoiceController<WasapiCapture, WasapiPlayback, WinRtSpeechTts>,
        settings: &AppSettings,
    ) {
        let choice = if !settings.tts_enabled {
            TtsEngineChoice::Off
        } else {
            match settings.tts_engine {
                TtsEngine::OpenAi => TtsEngineChoice::OpenAiCloud,
                TtsEngine::WindowsSpeech => TtsEngineChoice::WindowsSpeech,
            }
        };
        let has_openai_key = has_provider_api_key("OPENAI_API_KEY") || std::env::var_os("OPENAI_API_KEY").is_some();
        voice.set_cloud_tts_available(has_openai_key);
        voice.set_tts_choice(choice);
    }

    fn dispatch_voice_actions(actions: Vec<VoiceAction>, ui_to_session: &Sender<UiToSession>) {
        for action in actions {
            match action {
                VoiceAction::SendAudioChunk(chunk) => {
                    let _ = ui_to_session.send(UiToSession::SendAudioChunk(chunk));
                }
                VoiceAction::EndAudio => {
                    let _ = ui_to_session.send(UiToSession::EndAudio);
                }
                VoiceAction::LiveStart { speak } => {
                    let _ = ui_to_session.send(UiToSession::LiveStart { speak });
                }
                VoiceAction::LiveStop => {
                    let _ = ui_to_session.send(UiToSession::LiveStop);
                }
            }
        }
    }

    /// Applies one `WM_CHAR` code point to a single-line text buffer.
    /// Returns `Some(true)` on Return (submit), `Some(false)` on Escape (cancel), `None` otherwise.
    fn apply_text_char(buf: &mut String, ch: char) -> Option<bool> {
        match ch {
            '\r' | '\n' => Some(true),
            '\u{001B}' => Some(false),
            '\u{0008}' => {
                buf.pop();
                None
            }
            '\u{0016}' => {
                if let Some(clip) = clipboard_get_text() {
                    let sanitized: String = clip.chars().filter(|c| !c.is_control()).take(512).collect();
                    buf.push_str(&sanitized);
                }
                None
            }
            c if !c.is_control() => {
                if buf.chars().count() < 512 {
                    buf.push(c);
                }
                None
            }
            _ => None,
        }
    }

    fn next_allowed_mode(current: Mode, drive_consent: bool) -> Mode {
        match current {
            Mode::DryRun => Mode::Background,
            Mode::Background => {
                if drive_consent {
                    Mode::Drive
                } else {
                    Mode::Guide
                }
            }
            Mode::Drive => Mode::Guide,
            Mode::Guide => Mode::DryRun,
        }
    }

    fn send_session_config(
        settings: &AppSettings,
        ask_before_acting: bool,
        restart_brain: bool,
        ui_to_session: &Sender<UiToSession>,
    ) {
        let _ = ui_to_session.send(UiToSession::UpdateConfig {
            brain_url: settings.brain_url.clone(),
            auto_start_brain: settings.auto_start_brain,
            draw_visible: settings.draw_visible,
            confirmations: ask_before_acting,
            tts_enabled: settings.tts_enabled,
            tts_engine: settings.tts_engine,
            capture_scope: settings.capture_scope.clone(),
            brain_opts: format_brain_launch_options(settings),
            restart_brain,
        });
    }

    fn has_active_provider_key(provider: ProviderId) -> bool {
        match provider_cred_key(provider) {
            Some(key_name) => has_provider_api_key(key_name),
            None => true,
        }
    }

    fn save_api_key_and_restart(
        draft: &mut String,
        provider_key_saved: &mut bool,
        settings: &AppSettings,
        ask_before_acting: bool,
        voice: &mut VoiceController<WasapiCapture, WasapiPlayback, WinRtSpeechTts>,
        ui_to_session: &Sender<UiToSession>,
    ) -> bool {
        let trimmed = draft.trim();
        if trimmed.is_empty() {
            return false;
        }
        let Some(key_name) = provider_cred_key(settings.provider) else {
            return false;
        };
        if save_provider_api_key(key_name, trimmed).is_ok() {
            draft.clear();
            *provider_key_saved = true;
            sync_tts_choice(voice, settings);
            send_session_config(settings, ask_before_acting, true, ui_to_session);
            true
        } else {
            false
        }
    }

    #[derive(Debug, Default)]
    struct MicUiState {
        status: String,
        privacy_denied: bool,
        level_test: Option<f32>,
        check_counter: u32,
        device_infos: Vec<AudioDeviceInfo>,
        devices: Vec<String>,
        selected_name: String,
        testing: bool,
    }

    fn resolve_selected_mic_name(
        selected_id: Option<&str>,
        devices: &[AudioDeviceInfo],
        default_name: Option<&str>,
    ) -> String {
        if let Some(id) = selected_id.filter(|s| !s.is_empty())
            && let Some(dev) = devices.iter().find(|d| d.id == id)
        {
            return dev.name.clone();
        }
        if let Some(name) = default_name.filter(|s| !s.trim().is_empty()) {
            return format!("{name} (Default)");
        }
        devices
            .iter()
            .find(|d| d.is_default)
            .or_else(|| devices.first())
            .map(|d| format!("{} (Default)", d.name))
            .unwrap_or_default()
    }

    fn refresh_mic_state(mic: &mut MicUiState, selected_id: Option<&str>, ob_permissions: &mut [bool; 3]) {
        let report = probe_microphone_detail();
        mic.check_counter = mic.check_counter.saturating_add(1);
        mic.privacy_denied = matches!(report.status, MicAccessStatus::Denied)
            || matches!(
                report.privacy,
                MicPrivacyPolicy::DeniedByUser | MicPrivacyPolicy::DeniedByPolicy
            );
        mic.status = format!("{} (checked #{})", report.summary, mic.check_counter);
        if let Ok(devs) = list_capture_devices() {
            mic.selected_name = resolve_selected_mic_name(selected_id, &devs, report.default_device_name.as_deref());
            mic.devices = devs.iter().map(|d| d.name.clone()).collect();
            mic.device_infos = devs;
        } else {
            mic.selected_name = report.default_device_name.unwrap_or_default();
        }
        ob_permissions[1] = matches!(report.status, MicAccessStatus::Granted);
    }

    fn cycle_selected_microphone(
        mic: &mut MicUiState,
        settings: &mut AppSettings,
        voice: &mut VoiceController<WasapiCapture, WasapiPlayback, WinRtSpeechTts>,
    ) {
        if mic.device_infos.is_empty()
            && let Ok(devs) = list_capture_devices()
        {
            mic.devices = devs.iter().map(|d| d.name.clone()).collect();
            mic.device_infos = devs;
        }
        if mic.device_infos.is_empty() {
            return;
        }
        // Cycle: System Default (None) -> device[0] -> device[1] -> ... -> None.
        let next_id = match settings.microphone_id.as_deref() {
            None => Some(mic.device_infos[0].id.clone()),
            Some(cur) => match mic.device_infos.iter().position(|d| d.id == cur) {
                Some(idx) if idx + 1 < mic.device_infos.len() => Some(mic.device_infos[idx + 1].id.clone()),
                _ => None,
            },
        };
        settings.microphone_id = next_id;
        voice.set_device_id(settings.microphone_id.clone());
        save_settings(settings);
        mic.selected_name = resolve_selected_mic_name(settings.microphone_id.as_deref(), &mic.device_infos, None);
        mic.level_test = None;
        mic.status = format!("Selected mic: {}", mic.selected_name);
    }

    fn probe_onboarding_permissions(mic: &mut MicUiState, selected_id: Option<&str>) -> [bool; 3] {
        let wgc_ok = GraphicsCaptureSession::IsSupported().unwrap_or(false);
        let mut perms = [wgc_ok, false, true];
        refresh_mic_state(mic, selected_id, &mut perms);
        perms
    }

    fn handle_mic_error(err: String, mic: &mut MicUiState, bridge: &mut UiBridge, now: f64) {
        let lower = err.to_ascii_lowercase();
        mic.privacy_denied = lower.contains("privacy") || lower.contains("denied");
        mic.status = err.clone();
        bridge
            .buddy
            .set_state(BuddyState::Error, Some("Mic blocked".into()), now);
        bridge.last_answer = Some(err);
    }

    fn suggested_to_rect(suggested: (i32, i32, i32, i32)) -> Option<RECT> {
        (suggested.2 > 0 && suggested.3 > 0).then_some(RECT {
            left: suggested.0,
            top: suggested.1,
            right: suggested.0 + suggested.2,
            bottom: suggested.1 + suggested.3,
        })
    }

    fn format_reconnecting_status(reason: &str, max_chars: usize) -> String {
        let first_line = reason
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("reconnecting");
        let full = if first_line.starts_with("External brain") || first_line.starts_with("Brain error:") {
            first_line.to_string()
        } else {
            format!("Brain error: {first_line}")
        };
        if full.chars().count() <= max_chars {
            full
        } else {
            let truncated: String = full.chars().take(max_chars.saturating_sub(1)).collect();
            format!("{}…", truncated.trim_end())
        }
    }

    fn session_status_brief(status: &SessionStatus) -> String {
        match status {
            SessionStatus::Connecting => "Connecting to brain…".into(),
            SessionStatus::Connected => "Connected".into(),
            SessionStatus::Reconnecting(reason) => format_reconnecting_status(reason, 80),
        }
    }

    #[derive(Debug, Clone, Copy)]
    struct PopoverMicSnapshot {
        listening: bool,
        audio_level: f32,
        time_secs: f32,
        listening_secs: f32,
    }

    fn build_popover_state(
        session_status: &SessionStatus,
        frame_label: Option<&str>,
        bridge: &UiBridge,
        popover_ask_text: &str,
        mic: PopoverMicSnapshot,
    ) -> PopoverVisualState {
        // Match macOS PopoverView.statusText: concise pill label ("Listening" ONLY when mic is open).
        let status_label = if mic.listening {
            "Listening".into()
        } else {
            match session_status {
                SessionStatus::Connecting => "Connecting".into(),
                SessionStatus::Reconnecting(_) => "Not reachable".into(),
                SessionStatus::Connected => match frame_label {
                    Some(label) if !label.trim().is_empty() && !label.trim().eq_ignore_ascii_case("Listening") => {
                        label.to_string()
                    }
                    _ => "Ready".into(),
                },
            }
        };
        PopoverVisualState {
            status_label,
            privacy_banner: Some(privacy_banner_text(&bridge.settings)),
            ask_text: popover_ask_text.to_string(),
            hotkey_ptt: bridge.settings.hotkey_ptt.clone(),
            listening: mic.listening,
            audio_level: mic.audio_level,
            time_secs: mic.time_secs,
            listening_secs: mic.listening_secs,
            live_on: bridge.live_active,
            mode: bridge.settings.mode,
            drive_consent: bridge.settings.drive_consent,
            answer_text: bridge.last_answer.clone(),
            active_task: bridge.tasks.active.clone(),
            recent_tasks: bridge.tasks.recent(3).to_vec(),
        }
    }

    fn over_command_bar_interactive(layout: &CommandBarLayout, x: f32, y: f32) -> bool {
        layout.mic_btn.contains(x, y)
            || layout.mode_badge.contains(x, y)
            || layout.stop_btn.is_some_and(|r| r.contains(x, y))
            || layout.expand_btn.contains(x, y)
    }

    fn over_popover_interactive(layout: &PopoverLayout, x: f32, y: f32) -> bool {
        if layout.settings_btn.contains(x, y)
            || layout.ask_mic_btn.contains(x, y)
            || layout.live_switch.contains(x, y)
            || layout.now_stop_btn.is_some_and(|r| r.contains(x, y))
            || layout.footer_history.contains(x, y)
            || layout.footer_settings.contains(x, y)
            || layout.footer_quit.contains(x, y)
            || layout.mode_segments.iter().any(|r| r.contains(x, y))
        {
            return true;
        }
        if let Some(card) = layout.answer_card {
            let ans = PopoverAnswerHitAreas::from_card(card);
            if ans.dismiss_btn.contains(x, y) || ans.copy_btn.contains(x, y) || ans.insert_btn.contains(x, y) {
                return true;
            }
        }
        false
    }

    fn over_settings_interactive(
        hits: &SettingsHitAreas,
        section: usize,
        x: f32,
        y: f32,
        provider: ProviderId,
        running_apps_len: usize,
    ) -> bool {
        let pane = &hits.pane;
        if hits.nav_items.iter().any(|r| r.contains(x, y)) || pane.close_btn.contains(x, y) {
            return true;
        }
        match section {
            0 => {
                pane.gen_mode_segments.iter().any(|r| r.contains(x, y))
                    || pane.gen_speed_segments.iter().any(|r| r.contains(x, y))
                    || pane.gen_show_buddy_toggle.contains(x, y)
                    || pane.gen_follow_cursor_toggle.contains(x, y)
                    || pane.gen_draw_enabled_toggle.contains(x, y)
                    || pane.gen_draw_visible_toggle.contains(x, y)
                    || pane.gen_autostart_toggle.contains(x, y)
                    || pane.gen_rerun_onboarding_btn.contains(x, y)
            }
            1 => {
                pane.voice_tts_toggle.contains(x, y)
                    || pane.voice_tts_engine_segments.iter().any(|r| r.contains(x, y))
                    || pane.voice_test_reply_btn.contains(x, y)
                    || pane.voice_stt_engine_segments.iter().any(|r| r.contains(x, y))
                    || pane.voice_mic_select_btn.contains(x, y)
                    || pane.voice_allow_mic_btn.contains(x, y)
                    || pane.voice_test_mic_btn.contains(x, y)
                    || pane.voice_refresh_mic_btn.contains(x, y)
            }
            2 => {
                pane.models_provider_pills.iter().any(|r| r.contains(x, y))
                    || pane.models_name_apply_btn.contains(x, y)
                    || (provider_cred_key(provider).is_some() && pane.models_save_key_btn.contains(x, y))
            }
            3 => {
                pane.safety_drive_toggle.contains(x, y)
                    || pane.safety_ask_toggle.contains(x, y)
                    || pane.safety_countdown_minus.contains(x, y)
                    || pane.safety_countdown_plus.contains(x, y)
                    || pane.safety_tolerance_segments.iter().any(|r| r.contains(x, y))
            }
            4 => pane.shortcuts_check_btn.contains(x, y),
            5 => {
                pane.privacy_scope_segments.iter().any(|r| r.contains(x, y))
                    || pane.privacy_refresh_apps_btn.contains(x, y)
                    || pane.privacy_see_freefall_toggle.contains(x, y)
                    || pane.privacy_remember_toggle.contains(x, y)
                    || pane.privacy_clear_memory_btn.contains(x, y)
                    || pane
                        .privacy_app_rows
                        .iter()
                        .take(running_apps_len)
                        .any(|r| r.contains(x, y))
            }
            _ => pane.about_check_updates_btn.contains(x, y),
        }
    }

    fn over_onboarding_interactive(hits: &OnboardingHitAreas, x: f32, y: f32) -> bool {
        hits.save_key_btn.contains(x, y)
            || hits.disclosure_checkbox.contains(x, y)
            || hits.onboarding_allow_mic_btn.contains(x, y)
            || hits.onboarding_refresh_perms_btn.contains(x, y)
            || hits.back_btn.contains(x, y)
            || hits.skip_btn.contains(x, y)
            || hits.primary_btn.contains(x, y)
    }

    fn over_history_interactive(
        layout: &HistoryLayout,
        tasks: &[TaskRecord],
        query: &str,
        now_epoch: i64,
        x: f32,
        y: f32,
    ) -> bool {
        if history_close_btn_rect(layout).contains(x, y)
            || layout.replay_btn.contains(x, y)
            || layout.copy_btn.contains(x, y)
        {
            return true;
        }
        history_list_rows(layout, tasks, query, now_epoch)
            .iter()
            .any(|(_, hit)| hit.rect.contains(x, y))
    }

    fn probe_hotkey_conflicts(settings: &AppSettings) -> String {
        let mut conflicts = Vec::new();
        for (label, raw) in [
            ("Push to talk", settings.hotkey_ptt.as_str()),
            ("Command bar", settings.hotkey_open.as_str()),
            ("Voice/Text", settings.hotkey_voice_toggle.as_str()),
        ] {
            if let Ok(hk) = freefall_windows::voice::parse_hotkey(raw)
                && matches!(check_hotkey_conflict(&hk), Ok(true))
            {
                conflicts.push(format!("{label} ({raw})"));
            }
        }
        if conflicts.is_empty() {
            "All global shortcuts clear — no conflicts detected".to_string()
        } else {
            format!("Conflict detected: {}", conflicts.join(", "))
        }
    }

    fn probe_running_apps() -> Vec<String> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for (_, win_info) in win::probe::windows() {
            if !win_info.on_screen {
                continue;
            }
            let Some(path) = win::probe::image_path(win_info.owner.pid) else {
                continue;
            };
            let exe = path.rsplit(['\\', '/']).next().unwrap_or(&path).to_string();
            let lower = exe.to_ascii_lowercase();
            if exe.is_empty() || lower == "freefall-app.exe" || is_refused_private_app(&exe) || !seen.insert(lower) {
                continue;
            }
            out.push(exe);
        }
        out
    }

    fn spawn_update_check(tx: Sender<String>) {
        let exe = std::env::current_exe().unwrap_or_default();
        let current = env!("CARGO_PKG_VERSION").to_string();
        thread::spawn(move || {
            let python = brain::bundled_python(&exe).unwrap_or_else(|| PathBuf::from("python"));
            let mut cmd = Command::new(&python);
            if brain::bundled_python(&exe).is_some() {
                cmd.args(["-I", "-B"]);
            }
            cmd.args(update::check_arguments(&current));
            let msg = match cmd.output() {
                Ok(out) => {
                    let combined = if out.stdout.is_empty() {
                        &out.stderr
                    } else {
                        &out.stdout
                    };
                    match update::parse_brain_output(combined, &current) {
                        UpdateOutcome::UpToDate(m) => m,
                        UpdateOutcome::Available(offer) => {
                            format!("Update available: v{} ({})", offer.version, offer.asset.name)
                        }
                        UpdateOutcome::Downloaded(offer) => {
                            format!("Update v{} downloaded and ready to install.", offer.version)
                        }
                        UpdateOutcome::NoKey { message, .. }
                        | UpdateOutcome::NoBuild(message)
                        | UpdateOutcome::Failed { message, .. } => message,
                    }
                }
                Err(e) => format!("Update check failed to launch Python: {e}"),
            };
            let _ = tx.send(msg);
        });
    }

    fn privacy_banner_text(settings: &AppSettings) -> String {
        let provider = settings.provider.preset().display_name;
        match &settings.capture_scope {
            CaptureScopeSetting::FullScreen => format!("Sharing Full screen with {provider}"),
            CaptureScopeSetting::PrivateApp(app) => format!("Private mode: {app} only → {provider}"),
        }
    }

    fn format_task_log(task: &TaskRecord) -> String {
        let mut s = format!(
            "Task: {}\nMode: {}\nDuration: {:.2}s\nClocks: See={}ms Send={}ms Think={}ms Act={}ms App={}ms Check={}ms\n",
            task.title,
            mode_display_name(task.mode),
            task.duration_s,
            task.clocks.see_ms,
            task.clocks.send_ms,
            task.clocks.think_ms,
            task.clocks.act_ms,
            task.clocks.app_ms,
            task.clocks.check_ms,
        );
        for (i, step) in task.steps.iter().enumerate() {
            s.push_str(&format!("  {}. {} ({} ms)\n", i + 1, step.label, step.duration_ms));
        }
        s
    }

    fn apply_clock_report(bridge: &mut UiBridge, val: &Value) {
        let src = val.get("clocks").unwrap_or(val);
        let read_ms = |key: &str| -> u64 {
            src.get(key)
                .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.max(0.0).round() as u64)))
                .unwrap_or(0)
        };
        let clocks = ClockBreakdown {
            see_ms: read_ms("see_ms").max(read_ms("see")),
            send_ms: read_ms("send_ms").max(read_ms("send")),
            think_ms: read_ms("think_ms").max(read_ms("think")),
            act_ms: read_ms("act_ms").max(read_ms("act")),
            app_ms: read_ms("app_ms").max(read_ms("app")),
            check_ms: read_ms("check_ms").max(read_ms("check")),
            waited_ms: read_ms("waited_ms").max(read_ms("waited")),
        };
        let target = bridge
            .tasks
            .active
            .as_mut()
            .or_else(|| bridge.tasks.history.first_mut());
        let Some(rec) = target else {
            return;
        };
        rec.clocks.see_ms += clocks.see_ms;
        rec.clocks.send_ms += clocks.send_ms;
        rec.clocks.think_ms += clocks.think_ms;
        rec.clocks.act_ms += clocks.act_ms;
        rec.clocks.app_ms += clocks.app_ms;
        rec.clocks.check_ms += clocks.check_ms;
        rec.clocks.waited_ms += clocks.waited_ms;
        let total_ms = rec.clocks.total_ms();
        if total_ms > 0 {
            rec.duration_s = total_ms as f64 / 1000.0;
        }
        let step_label = val
            .get("label")
            .or_else(|| val.get("step"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("Step {}", rec.steps.len() + 1));
        let step_ms = clocks.total_ms().max(1);
        rec.steps.push(StepRecord {
            label: step_label,
            status: StepStatus::Done,
            duration_ms: step_ms,
            clocks,
        });
    }

    fn apply_ink_draw(bridge: &mut UiBridge, val: &Value, now: f64, theme: ThemeConfig) {
        if !bridge.settings.draw_enabled {
            return;
        }
        let shape_verb = val
            .get("shape")
            .or_else(|| val.get("kind"))
            .and_then(Value::as_str)
            .unwrap_or("circle");
        let Some(shape) = DrawShape::from_verb(shape_verb) else {
            return;
        };
        let mut spec = DrawSpec::new(shape);
        if let Some(arr) = val.get("nums").and_then(Value::as_array) {
            spec.nums = arr
                .iter()
                .filter_map(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f.round() as i64)))
                .collect();
        } else if let (Some(x), Some(y)) = (
            val.get("x").and_then(Value::as_f64),
            val.get("y").and_then(Value::as_f64),
        ) {
            spec.nums.push(x.round() as i64);
            spec.nums.push(y.round() as i64);
            if let Some(r) = val.get("r").or_else(|| val.get("radius")).and_then(Value::as_f64) {
                spec.nums.push(r.round() as i64);
            }
        }
        spec.color = val.get("color").and_then(Value::as_str).map(str::to_string);
        spec.text = val.get("text").and_then(Value::as_str).map(str::to_string);
        spec.id = val.get("id").and_then(Value::as_str).map(str::to_string);
        let palette = Palette::for_config(theme);
        let _ = bridge
            .draw
            .add_command(&DrawCommand::Shape(spec), now, None, None, &[], &palette);
    }

    fn build_history_tasks(bridge: &UiBridge) -> Vec<TaskRecord> {
        let mut all = Vec::with_capacity(bridge.tasks.history.len() + 1);
        if let Some(active) = &bridge.tasks.active {
            all.push(active.clone());
        }
        all.extend(bridge.tasks.history.iter().cloned());
        all
    }

    // ------------------------------------------------------------------ Main GUI Loop

    pub fn run_gui() -> Result<(), String> {
        win::init()?;
        let settings = load_settings();

        let theme = ThemeConfig {
            mode: detect_system_theme_mode(),
            reduce_motion: settings.reduce_motion,
            ..Default::default()
        };
        let ctx = D2dContext::new()?;
        let t0 = qpc_now_secs();
        let mut bridge = UiBridge::new(settings.clone(), theme, 0.0);

        let mut overlay = OverlayPanel::create(None, bridge.settings.let_model_see_freefall)?;
        let mut draw_panel = DrawPanel::create(None, bridge.settings.draw_visible)?;
        let mut command_bar = CommandBarWindow::create(bridge.settings.command_bar_pos, theme)?;
        let mut tray = TrayIcon::install(command_bar.hwnd(), &ctx, theme, false)?;
        let mut popover = PopoverWindow::create(tray.anchor_rect_dips(primary_monitor_dpi()), theme)?;
        let mut settings_dialog =
            ShellDialogWindow::create("Freefall Settings", SETTINGS_W as u32, SETTINGS_H as u32, theme, false)?;
        let mut history_dialog =
            ShellDialogWindow::create("Freefall History", HISTORY_W as u32, HISTORY_H as u32, theme, false)?;
        let show_onboarding = bridge.settings.onboarding_step.is_some();
        let mut onboarding_dialog = ShellDialogWindow::create(
            "Welcome to Freefall",
            ONBOARDING_W as u32,
            ONBOARDING_H as u32,
            theme,
            show_onboarding,
        )?;

        overlay.show();
        draw_panel.show_below(overlay.hwnd());
        command_bar.show();

        let mut hotkey_set = HotkeySet::default();
        if let Ok(hk) = freefall_windows::voice::parse_hotkey(&bridge.settings.hotkey_ptt) {
            hotkey_set.push_to_talk = hk;
        }
        if let Ok(hk) = freefall_windows::voice::parse_hotkey(&bridge.settings.hotkey_open) {
            hotkey_set.open_command_bar = hk;
        }
        if let Ok(hk) = freefall_windows::voice::parse_hotkey(&bridge.settings.hotkey_voice_toggle) {
            hotkey_set.toggle_voice_text = hk;
        }
        let hotkeys = HotkeyManager::start(&hotkey_set).ok();
        let mut ptt_watcher = PttKeyWatcher::new(hotkey_set.push_to_talk.clone());

        let playback = WasapiPlayback::new();
        let playback_for_ui = playback.clone();
        let mut voice = VoiceController::new(
            WasapiCapture::new(),
            playback.clone(),
            WinRtSpeechTts::new(playback.clone()),
        );
        sync_tts_choice(&mut voice, &bridge.settings);
        voice.set_device_id(bridge.settings.microphone_id.clone());

        let (ui_to_session, cmd_rx) = mpsc::channel::<UiToSession>();
        let (session_to_ui_tx, session_to_ui_rx) = mpsc::channel::<SessionToUi>();
        let (confirm_reply_tx, confirm_reply_rx) = mpsc::channel::<(String, bool)>();
        let (update_tx, update_rx) = mpsc::channel::<String>();
        let (mic_test_tx, mic_test_rx) = mpsc::channel::<Result<MicTestResult, String>>();
        let (tts_test_tx, tts_test_rx) = mpsc::channel::<Result<String, String>>();
        let cancel_confirm = Arc::new(AtomicBool::new(false));
        let mut ask_before_acting = true;

        let worker_handle = spawn_session_worker(SessionWorkerArgs {
            brain_url: bridge.settings.brain_url.clone(),
            auto_start_brain: bridge.settings.auto_start_brain,
            mode: bridge.settings.mode,
            drive_consent: bridge.settings.drive_consent,
            draw_visible: bridge.settings.draw_visible,
            confirmations: ask_before_acting,
            tts_enabled: bridge.settings.tts_enabled,
            tts_engine: bridge.settings.tts_engine,
            capture_scope: bridge.settings.capture_scope.clone(),
            brain_opts: format_brain_launch_options(&bridge.settings),
            cmd_rx,
            ui_tx: session_to_ui_tx,
            confirm_reply_rx,
            cancel_confirm: cancel_confirm.clone(),
            playback,
        });

        let mut command_bar_text = String::new();
        let mut popover_ask_text = String::new();
        let mut api_key_draft = String::new();
        let mut model_name_draft = bridge.settings.model.clone();
        let mut history_search_query = String::new();
        let mut history_selected_index: usize = 0;
        let mut dialog_focus = ActiveDialogFocus::None;
        let mut settings_section: usize = 0;
        let mut provider_key_saved = has_active_provider_key(bridge.settings.provider);
        let mut mic_state = MicUiState::default();
        let mut ob_permissions = probe_onboarding_permissions(&mut mic_state, bridge.settings.microphone_id.as_deref());
        let mut mic_btn_hold_start: Option<Instant> = None;
        let mut ptt_press_start: Option<Instant> = None;
        let mut phone_mic_server: Option<PhoneMicServer> = None;
        let mut phone_mic_failed = false;
        let current_exe_path = std::env::current_exe().unwrap_or_default();
        let mut hotkey_status = probe_hotkey_conflicts(&bridge.settings);
        let mut running_apps = probe_running_apps();
        let mut update_status = "Click Check for Updates to query signed GitHub releases.".to_string();
        let mut tts_test_status = "Verify audio playback on default output device".to_string();
        let mut tts_testing = false;

        let mut onboarding_disclosure_accepted = false;
        let initial_ob_step = bridge
            .settings
            .onboarding_step
            .as_deref()
            .and_then(OnboardingStep::from_key)
            .unwrap_or(OnboardingStep::Agent);
        let mut onboarding_flow = OnboardingFlow::new(initial_ob_step);

        let mut session_status = SessionStatus::Connecting;
        let mut voice_out_level = 0.0_f32;
        let mut settings_hover: Option<(f32, f32)> = None;
        let mut onboarding_hover: Option<(f32, f32)> = None;
        let mut overlay_has_content = false;
        let mut draw_has_content = false;
        let mut last_cb_render: Option<Instant> = None;
        let mut last_cb_sig: (String, Mode, bool, bool, Option<(i32, i32)>, ThemeConfig) =
            (String::new(), bridge.settings.mode, false, false, None, theme);
        let mut last_aux_render = Instant::now() - Duration::from_secs(1);
        let mut cached_popover_anchor: Option<Rect> = None;
        let mut last_popover_state: Option<(PopoverVisualState, ThemeConfig, Rect)> = None;
        let mut last_settings_state: Option<(SettingsVisualState, ThemeConfig)> = None;
        let mut last_history_state: Option<(HistoryVisualState, ThemeConfig)> = None;
        let mut last_onboarding_state: Option<(OnboardingVisualState, String, bool, ThemeConfig)> = None;
        overlay.hide();
        draw_panel.hide();
        let settings_hits = SettingsHitAreas::compute();
        let onboarding_hits = OnboardingHitAreas::compute();

        let mut last_t = 0.0f64;
        let mut running = true;
        let mut msg = MSG::default();

        while running {
            // SAFETY: non-blocking Win32 message pump for all windows on this thread.
            unsafe {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    if msg.message == WM_QUIT {
                        running = false;
                        break;
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }

            if !running {
                break;
            }

            let now = (qpc_now_secs() - t0).max(0.0);
            let dt = (now - last_t).clamp(0.0, 0.05);
            last_t = now;
            let now_epoch = now_epoch_secs();

            // Drain async update check results.
            while let Ok(status_msg) = update_rx.try_recv() {
                update_status = status_msg;
            }

            // Drain async "Test Mic" WASAPI probe results.
            while let Ok(res) = mic_test_rx.try_recv() {
                mic_state.testing = false;
                match res {
                    Ok(test) => {
                        let peak = test.peak_rms.clamp(0.0, 1.0);
                        mic_state.level_test = Some(peak);
                        if test.all_silent || peak < 0.005 {
                            mic_state.status =
                                "All silent — check Windows Microphone Privacy (click Allow Microphone…)".to_string();
                        } else {
                            let pct = (peak * 100.0).round() as u32;
                            mic_state.privacy_denied = false;
                            mic_state.status =
                                format!("Mic working! Peak level {pct}% ({} packets)", test.packet_count);
                        }
                    }
                    Err(err) => {
                        mic_state.level_test = None;
                        let lower = err.to_ascii_lowercase();
                        mic_state.privacy_denied = lower.contains("privacy") || lower.contains("denied");
                        mic_state.status = err;
                    }
                }
            }

            // Drain async "Play a test reply" TTS probe results.
            while let Ok(res) = tts_test_rx.try_recv() {
                tts_testing = false;
                match res {
                    Ok(msg) => tts_test_status = msg,
                    Err(err) => tts_test_status = err,
                }
            }

            // 1. Drain live events from the background Brain WebSocket session thread.
            while let Ok(ev) = session_to_ui_rx.try_recv() {
                match ev {
                    SessionToUi::Status(st) => {
                        session_status = st;
                    }
                    SessionToUi::ClientEvent(ce) => {
                        match &ce {
                            ClientEvent::Say(text) => {
                                let _ = voice.on_say(text);
                            }
                            ClientEvent::ClockReport(val) => {
                                apply_clock_report(&mut bridge, val);
                            }
                            ClientEvent::LiveState { state, detail } => {
                                bridge.live_active = state == "on";
                                if let Some(d) = detail {
                                    bridge.buddy.set_state(
                                        if bridge.live_active {
                                            BuddyState::Listening
                                        } else {
                                            BuddyState::Idle
                                        },
                                        Some(d.clone()),
                                        now,
                                    );
                                }
                            }
                            ClientEvent::LiveTranscript { text, final_flag } => {
                                if !text.trim().is_empty() {
                                    bridge.buddy.say(text.clone(), now);
                                    if *final_flag {
                                        bridge.last_answer = Some(text.clone());
                                    }
                                }
                            }
                            ClientEvent::LiveActivity { state, detail } => {
                                let next = match state.to_ascii_lowercase().as_str() {
                                    "listening" => BuddyState::Listening,
                                    "thinking" | "planning" => BuddyState::Thinking,
                                    "speaking" | "working" | "acting" => BuddyState::Working,
                                    _ => BuddyState::Idle,
                                };
                                bridge.buddy.set_state(next, detail.clone(), now);
                            }
                            ClientEvent::InkDraw(val) => {
                                apply_ink_draw(&mut bridge, val, now, theme);
                            }
                            _ => {}
                        }
                        bridge.on_client_event(&ce, now, now_epoch, &[]);
                        if let ClientEvent::Error { code, message } = &ce {
                            let display_msg = if code == "audio" {
                                let stt_spec = format_brain_launch_options(&bridge.settings)
                                    .stt
                                    .unwrap_or_else(|| "openai:gpt-4o-mini-transcribe".to_string());
                                format_no_speech_diagnostic(
                                    message,
                                    voice.last_capture_stats(),
                                    &stt_spec,
                                    &bridge.settings.hotkey_ptt,
                                )
                            } else {
                                format!("Error ({code}): {message}")
                            };
                            bridge.last_answer = Some(display_msg);
                            bridge.buddy.set_state(BuddyState::Error, Some(code.clone()), now);
                        }
                    }
                    SessionToUi::DrawOverlay(cmd) => {
                        if bridge.settings.draw_enabled {
                            let palette = Palette::for_config(theme);
                            let _ = bridge.draw.add_command(&cmd, now, None, None, &[], &palette);
                        }
                    }
                    SessionToUi::ClearOverlay => {
                        let _ = bridge.draw.clear_all();
                    }
                    SessionToUi::VoiceOutLevel(lvl) => {
                        voice_out_level = voice_out_level.max(lvl);
                    }
                    SessionToUi::KillSwitchTriggered(reason) => {
                        voice.interrupt_speech();
                        if bridge.live_active {
                            bridge.live_active = false;
                            let _ = voice.stop_live();
                        }
                        let _ = bridge.buddy.cancel_confirm(now);
                        bridge.buddy.set_state(BuddyState::Paused, Some(reason), now);
                    }
                }
            }
            voice_out_level = (voice_out_level - dt as f32 * 3.0).max(0.0);

            // 2. Global hotkey events.
            if let Some(hk) = &hotkeys {
                for ev in hk.drain() {
                    match ev {
                        HotkeyEvent::OpenCommandBar => command_bar.toggle(),
                        HotkeyEvent::ToggleVoiceText => {
                            let (_, acts) = voice.toggle_voice_typing();
                            dispatch_voice_actions(acts, &ui_to_session);
                        }
                    }
                }
            }

            // 2b. Manage LAN Phone Microphone server & sync iPhone toggle events.
            let want_phone_mic = bridge.settings.microphone_id.as_deref() == Some(PHONE_MIC_DEVICE_ID);
            if want_phone_mic {
                if phone_mic_server.is_none() && !phone_mic_failed {
                    match PhoneMicServer::start(&current_exe_path) {
                        Ok(srv) => {
                            let url = srv.url().to_string();
                            voice.capture.set_phone_mic(Some(srv.handle()));
                            mic_state.privacy_denied = false;
                            mic_state.status = format!("Phone Mic: open {url} on iPhone Safari");
                            bridge.last_answer = Some(format!(
                                "Phone Mic active — open {url} on iPhone Safari (accept the local certificate once), then tap to talk."
                            ));
                            phone_mic_server = Some(srv);
                        }
                        Err(err) => {
                            phone_mic_failed = true;
                            mic_state.status = err.clone();
                            bridge.last_answer = Some(err);
                        }
                    }
                }
            } else {
                phone_mic_failed = false;
                if phone_mic_server.is_some() {
                    voice.capture.set_phone_mic(None);
                    phone_mic_server = None;
                }
            }
            if let Some(srv) = phone_mic_server.as_ref() {
                let url = srv.url().to_string();
                for pev in srv.drain_events() {
                    match pev {
                        PhoneMicEvent::Connected => {
                            mic_state.status = format!("iPhone connected ({url})");
                        }
                        PhoneMicEvent::Disconnected => {
                            mic_state.status = format!("Phone Mic: open {url} on iPhone Safari");
                        }
                        PhoneMicEvent::Toggle(true) => {
                            if !voice.capture.is_running() && matches!(session_status, SessionStatus::Connected) {
                                match voice.on_ptt_press() {
                                    Ok(acts) => {
                                        ptt_press_start = None;
                                        dispatch_voice_actions(acts, &ui_to_session);
                                        if !bridge.settings.follow_cursor {
                                            bridge.buddy.set_cursor(Point2D::new(
                                                f64::from(overlay.bounds_dips().w) * 0.5,
                                                92.0,
                                            ));
                                        }
                                        bridge.buddy.set_state(BuddyState::Listening, None, now);
                                    }
                                    Err(err) => handle_mic_error(err, &mut mic_state, &mut bridge, now),
                                }
                            }
                        }
                        PhoneMicEvent::Toggle(false) => {
                            if voice.capture.is_running() {
                                ptt_press_start = None;
                                let acts = voice.on_ptt_release();
                                dispatch_voice_actions(acts, &ui_to_session);
                                bridge.buddy.set_state(BuddyState::Thinking, None, now);
                            }
                        }
                    }
                }
            }

            // 3. Push-to-Talk hold/release & tap-to-toggle edge detection (`Ctrl+Space`).
            match ptt_watcher.poll() {
                PttTransition::Pressed => {
                    if voice.capture.is_running() {
                        ptt_press_start = None;
                        let acts = voice.on_ptt_release();
                        dispatch_voice_actions(acts, &ui_to_session);
                        bridge.buddy.set_state(BuddyState::Thinking, None, now);
                    } else if !matches!(session_status, SessionStatus::Connected) {
                        bridge.last_answer = Some(format!(
                            "Brain not connected yet — wait for Ready ({})",
                            session_status_brief(&session_status)
                        ));
                        bridge
                            .buddy
                            .set_state(BuddyState::Paused, Some("Waiting for brain".into()), now);
                    } else {
                        match voice.on_ptt_press() {
                            Ok(acts) => {
                                ptt_press_start = Some(Instant::now());
                                dispatch_voice_actions(acts, &ui_to_session);
                                if !bridge.settings.follow_cursor {
                                    bridge
                                        .buddy
                                        .set_cursor(Point2D::new(f64::from(overlay.bounds_dips().w) * 0.5, 92.0));
                                }
                                bridge.buddy.set_state(BuddyState::Listening, None, now);
                            }
                            Err(err) => handle_mic_error(err, &mut mic_state, &mut bridge, now),
                        }
                    }
                }
                PttTransition::Released => {
                    if let Some(started) = ptt_press_start.take()
                        && started.elapsed() >= Duration::from_millis(350)
                        && voice.capture.is_running()
                    {
                        let acts = voice.on_ptt_release();
                        dispatch_voice_actions(acts, &ui_to_session);
                        bridge.buddy.set_state(BuddyState::Thinking, None, now);
                    }
                }
                PttTransition::Unchanged => {}
            }
            let audio_actions = voice.poll_capture(dt as f32);
            dispatch_voice_actions(audio_actions, &ui_to_session);
            if let Some(err) = voice.capture.take_error() {
                mic_btn_hold_start = None;
                bridge.live_active = false;
                let cancel_acts = voice.on_escape();
                dispatch_voice_actions(cancel_acts, &ui_to_session);
                handle_mic_error(err, &mut mic_state, &mut bridge, now);
            }

            // 4. Process CommandBarWindow + System Tray events.
            for ev in command_bar.drain_events() {
                match ev {
                    ShellWindowEvent::LeftDown { x, y } => {
                        let layout = command_bar.layout();
                        if layout.mic_btn.contains(x, y) {
                            if voice.capture.is_running() {
                                mic_btn_hold_start = None;
                                let acts = voice.on_ptt_release();
                                dispatch_voice_actions(acts, &ui_to_session);
                                bridge.buddy.set_state(BuddyState::Thinking, None, now);
                            } else if !matches!(session_status, SessionStatus::Connected) {
                                bridge.last_answer = Some(format!(
                                    "Brain not connected yet — wait for Ready ({})",
                                    session_status_brief(&session_status)
                                ));
                                bridge
                                    .buddy
                                    .set_state(BuddyState::Paused, Some("Waiting for brain".into()), now);
                            } else {
                                match voice.on_ptt_press() {
                                    Ok(acts) => {
                                        mic_btn_hold_start = Some(Instant::now());
                                        dispatch_voice_actions(acts, &ui_to_session);
                                        if !bridge.settings.follow_cursor {
                                            bridge.buddy.set_cursor(Point2D::new(
                                                f64::from(overlay.bounds_dips().w) * 0.5,
                                                92.0,
                                            ));
                                        }
                                        bridge.buddy.set_state(BuddyState::Listening, None, now);
                                    }
                                    Err(err) => handle_mic_error(err, &mut mic_state, &mut bridge, now),
                                }
                            }
                        } else if layout.mode_badge.contains(x, y) {
                            bridge.settings.mode =
                                next_allowed_mode(bridge.settings.mode, bridge.settings.drive_consent);
                            save_settings(&bridge.settings);
                            let _ = ui_to_session.send(UiToSession::SetMode {
                                mode: bridge.settings.mode,
                                drive_consent: bridge.settings.drive_consent,
                            });
                        } else if layout.stop_btn.is_some_and(|r| r.contains(x, y)) {
                            cancel_confirm.store(true, Ordering::SeqCst);
                            voice.interrupt_speech();
                            bridge.live_active = false;
                            let _ = voice.stop_live();
                            let _ = ui_to_session.send(UiToSession::Stop);
                        } else if layout.expand_btn.contains(x, y) {
                            if popover.is_visible() {
                                popover.hide();
                                last_popover_state = None;
                            } else {
                                let anchor = tray.anchor_rect_dips(popover.dpi());
                                cached_popover_anchor = Some(anchor);
                                let pop_state = build_popover_state(
                                    &session_status,
                                    None,
                                    &bridge,
                                    &popover_ask_text,
                                    PopoverMicSnapshot {
                                        listening: bridge.effective_listening(voice.capture.is_running()),
                                        audio_level: voice.active_level().max(voice_out_level),
                                        time_secs: now as f32,
                                        listening_secs: voice.current_capture_secs(),
                                    },
                                );
                                let _ = popover.render(&ctx, anchor, &pop_state, theme);
                                last_popover_state = Some((pop_state, theme, anchor));
                                popover.show();
                            }
                        } else if layout.input.contains(x, y) {
                            command_bar.focus();
                        } else {
                            command_bar.begin_drag();
                        }
                    }
                    ShellWindowEvent::LeftUp { .. } => {
                        if let Some(started) = mic_btn_hold_start.take()
                            && started.elapsed() >= Duration::from_millis(350)
                            && voice.capture.is_running()
                        {
                            let acts = voice.on_ptt_release();
                            dispatch_voice_actions(acts, &ui_to_session);
                            bridge.buddy.set_state(BuddyState::Thinking, None, now);
                        }
                    }
                    ShellWindowEvent::MouseMove { x, y } => {
                        let layout = command_bar.layout();
                        set_hand_cursor(over_command_bar_interactive(&layout, x, y));
                    }
                    ShellWindowEvent::DpiChanged { dpi, .. } => {
                        command_bar.handle_dpi_changed(dpi);
                    }
                    ShellWindowEvent::TrayLeftClick => {
                        if popover.is_visible() {
                            popover.hide();
                            last_popover_state = None;
                        } else {
                            let anchor = tray.anchor_rect_dips(popover.dpi());
                            cached_popover_anchor = Some(anchor);
                            let pop_state = build_popover_state(
                                &session_status,
                                None,
                                &bridge,
                                &popover_ask_text,
                                PopoverMicSnapshot {
                                    listening: bridge.effective_listening(voice.capture.is_running()),
                                    audio_level: voice.active_level().max(voice_out_level),
                                    time_secs: now as f32,
                                    listening_secs: voice.current_capture_secs(),
                                },
                            );
                            let _ = popover.render(&ctx, anchor, &pop_state, theme);
                            last_popover_state = Some((pop_state, theme, anchor));
                            popover.show();
                        }
                    }
                    ShellWindowEvent::TrayRightClick { x, y } => {
                        if let Some(action) = tray.show_context_menu(
                            POINT { x, y },
                            bridge.live_active,
                            bridge.settings.mode,
                            bridge.settings.drive_consent,
                        ) {
                            match action {
                                TrayMenuAction::TogglePopover => {
                                    if popover.is_visible() {
                                        popover.hide();
                                        last_popover_state = None;
                                    } else {
                                        let anchor = tray.anchor_rect_dips(popover.dpi());
                                        cached_popover_anchor = Some(anchor);
                                        let pop_state = build_popover_state(
                                            &session_status,
                                            None,
                                            &bridge,
                                            &popover_ask_text,
                                            PopoverMicSnapshot {
                                                listening: bridge.effective_listening(voice.capture.is_running()),
                                                audio_level: voice.active_level().max(voice_out_level),
                                                time_secs: now as f32,
                                                listening_secs: voice.current_capture_secs(),
                                            },
                                        );
                                        let _ = popover.render(&ctx, anchor, &pop_state, theme);
                                        last_popover_state = Some((pop_state, theme, anchor));
                                        popover.show();
                                    }
                                }
                                TrayMenuAction::OpenCommandBar => command_bar.toggle(),
                                TrayMenuAction::ToggleLive => {
                                    bridge.live_active = !bridge.live_active;
                                    if bridge.live_active {
                                        match voice.start_live(bridge.settings.tts_enabled) {
                                            Ok(acts) => dispatch_voice_actions(acts, &ui_to_session),
                                            Err(err) => {
                                                bridge.live_active = false;
                                                handle_mic_error(err, &mut mic_state, &mut bridge, now);
                                            }
                                        }
                                    } else {
                                        let acts = voice.stop_live();
                                        dispatch_voice_actions(acts, &ui_to_session);
                                    }
                                }
                                TrayMenuAction::SetMode(m) => {
                                    if m != Mode::Drive || bridge.settings.drive_consent {
                                        bridge.settings.mode = m;
                                        save_settings(&bridge.settings);
                                        let _ = ui_to_session.send(UiToSession::SetMode {
                                            mode: bridge.settings.mode,
                                            drive_consent: bridge.settings.drive_consent,
                                        });
                                    }
                                }
                                TrayMenuAction::ClearDrawings => {
                                    if let Some(ev) = draw_panel.handle_escape(&mut bridge.draw) {
                                        let _ = ui_to_session.send(UiToSession::SendDrawEvent(ev.to_json()));
                                    }
                                }
                                TrayMenuAction::OpenSettings => {
                                    provider_key_saved = has_active_provider_key(bridge.settings.provider);
                                    model_name_draft = bridge.settings.model.clone();
                                    running_apps = probe_running_apps();
                                    settings_dialog.show();
                                }
                                TrayMenuAction::OpenHistory => {
                                    history_dialog.show();
                                }
                                TrayMenuAction::CheckUpdates => {
                                    settings_section = 6; // About tab
                                    update_status = "Checking for updates…".to_string();
                                    spawn_update_check(update_tx.clone());
                                    settings_dialog.show();
                                }
                                TrayMenuAction::Quit => running = false,
                            }
                        }
                    }
                    ShellWindowEvent::TaskbarCreated => {
                        let _ = tray.reinstall();
                        cached_popover_anchor = None;
                    }
                    ShellWindowEvent::Char(ch) => {
                        if ch == ' ' && ptt_watcher.is_active() {
                            continue;
                        }
                        match apply_text_char(&mut command_bar_text, ch) {
                            Some(true) => {
                                let submitted = command_bar_text.trim().to_string();
                                command_bar_text.clear();
                                if !submitted.is_empty() {
                                    bridge
                                        .buddy
                                        .set_state(BuddyState::Thinking, Some("Thinking".into()), now);
                                    let _ = ui_to_session.send(UiToSession::SendText(submitted));
                                }
                            }
                            Some(false) => {
                                if command_bar_text.is_empty() {
                                    command_bar.hide();
                                } else {
                                    command_bar_text.clear();
                                }
                            }
                            None => {}
                        }
                    }
                    ShellWindowEvent::Moved { x, y } => {
                        bridge.settings.command_bar_pos = Some((x, y));
                        save_settings(&bridge.settings);
                    }
                    ShellWindowEvent::CloseRequested => command_bar.hide(),
                    ShellWindowEvent::KeyDown { .. } => {}
                }
            }

            // 5. Process PopoverWindow interactive events.
            for ev in popover.drain_events() {
                match ev {
                    ShellWindowEvent::LeftDown { x, y } => {
                        let layout = popover.layout().clone();
                        if layout.settings_btn.contains(x, y) || layout.footer_settings.contains(x, y) {
                            provider_key_saved = has_active_provider_key(bridge.settings.provider);
                            model_name_draft = bridge.settings.model.clone();
                            running_apps = probe_running_apps();
                            settings_dialog.show();
                        } else if layout.ask_mic_btn.contains(x, y) {
                            if voice.capture.is_running() {
                                mic_btn_hold_start = None;
                                let acts = voice.on_ptt_release();
                                dispatch_voice_actions(acts, &ui_to_session);
                                bridge.buddy.set_state(BuddyState::Thinking, None, now);
                            } else if !matches!(session_status, SessionStatus::Connected) {
                                bridge.last_answer = Some(format!(
                                    "Brain not connected yet — wait for Ready ({})",
                                    session_status_brief(&session_status)
                                ));
                                bridge
                                    .buddy
                                    .set_state(BuddyState::Paused, Some("Waiting for brain".into()), now);
                            } else {
                                match voice.on_ptt_press() {
                                    Ok(acts) => {
                                        mic_btn_hold_start = Some(Instant::now());
                                        dispatch_voice_actions(acts, &ui_to_session);
                                        if !bridge.settings.follow_cursor {
                                            bridge.buddy.set_cursor(Point2D::new(
                                                f64::from(overlay.bounds_dips().w) * 0.5,
                                                92.0,
                                            ));
                                        }
                                        bridge.buddy.set_state(BuddyState::Listening, None, now);
                                    }
                                    Err(err) => handle_mic_error(err, &mut mic_state, &mut bridge, now),
                                }
                            }
                        } else if layout.ask_field.contains(x, y) {
                            popover.focus();
                        } else if layout.live_switch.contains(x, y) {
                            bridge.live_active = !bridge.live_active;
                            if bridge.live_active {
                                match voice.start_live(bridge.settings.tts_enabled) {
                                    Ok(acts) => dispatch_voice_actions(acts, &ui_to_session),
                                    Err(err) => {
                                        bridge.live_active = false;
                                        handle_mic_error(err, &mut mic_state, &mut bridge, now);
                                    }
                                }
                            } else {
                                let acts = voice.stop_live();
                                dispatch_voice_actions(acts, &ui_to_session);
                            }
                        } else if layout.now_stop_btn.is_some_and(|r| r.contains(x, y)) {
                            cancel_confirm.store(true, Ordering::SeqCst);
                            voice.interrupt_speech();
                            bridge.live_active = false;
                            let _ = voice.stop_live();
                            let _ = ui_to_session.send(UiToSession::Stop);
                        } else if layout.footer_quit.contains(x, y) {
                            running = false;
                        } else if layout.footer_history.contains(x, y) {
                            history_dialog.show();
                        } else {
                            // Check 4 mode segments.
                            let modes = [Mode::DryRun, Mode::Background, Mode::Drive, Mode::Guide];
                            for (i, &m) in modes.iter().enumerate() {
                                if layout.mode_segments[i].contains(x, y) {
                                    if m == Mode::Drive && !bridge.settings.drive_consent {
                                        settings_section = 3; // Safety tab to grant Drive consent
                                        settings_dialog.show();
                                    } else {
                                        bridge.settings.mode = m;
                                        save_settings(&bridge.settings);
                                        let _ = ui_to_session.send(UiToSession::SetMode {
                                            mode: bridge.settings.mode,
                                            drive_consent: bridge.settings.drive_consent,
                                        });
                                    }
                                    break;
                                }
                            }
                            // Check Answer card Dismiss / Copy / Insert buttons.
                            if let Some(card) = layout.answer_card {
                                let ans_hits = PopoverAnswerHitAreas::from_card(card);
                                if ans_hits.dismiss_btn.contains(x, y) {
                                    bridge.last_answer = None;
                                } else if ans_hits.copy_btn.contains(x, y)
                                    && let Some(ans) = &bridge.last_answer
                                {
                                    let _ = clipboard_set_text(ans);
                                } else if ans_hits.insert_btn.contains(x, y)
                                    && let Some(ans) = &bridge.last_answer
                                {
                                    let _ = ui_to_session.send(UiToSession::SendAnswerInsert(ans.clone()));
                                }
                            }
                        }
                    }
                    ShellWindowEvent::LeftUp { .. } => {
                        if let Some(started) = mic_btn_hold_start.take()
                            && started.elapsed() >= Duration::from_millis(350)
                            && voice.capture.is_running()
                        {
                            let acts = voice.on_ptt_release();
                            dispatch_voice_actions(acts, &ui_to_session);
                            bridge.buddy.set_state(BuddyState::Thinking, None, now);
                        }
                    }
                    ShellWindowEvent::MouseMove { x, y } => {
                        set_hand_cursor(over_popover_interactive(popover.layout(), x, y));
                    }
                    ShellWindowEvent::DpiChanged { dpi, .. } => {
                        popover.handle_dpi_changed(dpi);
                        cached_popover_anchor = Some(tray.anchor_rect_dips(popover.dpi()));
                        last_popover_state = None;
                    }
                    ShellWindowEvent::Char(ch) => {
                        if ch == ' ' && ptt_watcher.is_active() {
                            continue;
                        }
                        match apply_text_char(&mut popover_ask_text, ch) {
                            Some(true) => {
                                let submitted = popover_ask_text.trim().to_string();
                                popover_ask_text.clear();
                                if !submitted.is_empty() {
                                    bridge
                                        .buddy
                                        .set_state(BuddyState::Thinking, Some("Thinking".into()), now);
                                    let _ = ui_to_session.send(UiToSession::SendText(submitted));
                                }
                            }
                            Some(false) => {
                                if popover_ask_text.is_empty() {
                                    popover.hide();
                                } else {
                                    popover_ask_text.clear();
                                }
                            }
                            None => {}
                        }
                    }
                    ShellWindowEvent::CloseRequested => popover.hide(),
                    ShellWindowEvent::KeyDown { .. }
                    | ShellWindowEvent::Moved { .. }
                    | ShellWindowEvent::TrayLeftClick
                    | ShellWindowEvent::TrayRightClick { .. }
                    | ShellWindowEvent::TaskbarCreated => {}
                }
            }

            // 6. Process Settings dialog interactive events (all 7 tabs).
            for ev in settings_dialog.drain_events() {
                match ev {
                    ShellWindowEvent::LeftDown { x, y } => {
                        let pane = &settings_hits.pane;
                        let mut nav_clicked = false;
                        for (i, nav_rect) in settings_hits.nav_items.iter().enumerate() {
                            if nav_rect.contains(x, y) {
                                settings_section = i;
                                dialog_focus = ActiveDialogFocus::None;
                                if i == 1 {
                                    refresh_mic_state(
                                        &mut mic_state,
                                        bridge.settings.microphone_id.as_deref(),
                                        &mut ob_permissions,
                                    );
                                } else if i == 2 {
                                    provider_key_saved = has_active_provider_key(bridge.settings.provider);
                                    model_name_draft = bridge.settings.model.clone();
                                } else if i == 5 {
                                    running_apps = probe_running_apps();
                                }
                                nav_clicked = true;
                                break;
                            }
                        }
                        if nav_clicked {
                            continue;
                        }
                        if pane.close_btn.contains(x, y) {
                            dialog_focus = ActiveDialogFocus::None;
                            settings_hover = None;
                            settings_dialog.hide();
                            continue;
                        }

                        match settings_section {
                            // Tab 0: General
                            0 => {
                                let modes = [Mode::DryRun, Mode::Background, Mode::Drive, Mode::Guide];
                                for (i, &m) in modes.iter().enumerate() {
                                    if pane.gen_mode_segments[i].contains(x, y) {
                                        if m == Mode::Drive && !bridge.settings.drive_consent {
                                            settings_section = 3;
                                        } else {
                                            bridge.settings.mode = m;
                                            save_settings(&bridge.settings);
                                            let _ = ui_to_session.send(UiToSession::SetMode {
                                                mode: bridge.settings.mode,
                                                drive_consent: bridge.settings.drive_consent,
                                            });
                                        }
                                        break;
                                    }
                                }
                                let speeds = [FlightSpeed::Slow, FlightSpeed::Normal, FlightSpeed::Fast];
                                for (i, &spd) in speeds.iter().enumerate() {
                                    if pane.gen_speed_segments[i].contains(x, y) {
                                        bridge.settings.speed = spd;
                                        bridge.buddy.speed = spd;
                                        save_settings(&bridge.settings);
                                        break;
                                    }
                                }
                                if pane.gen_show_buddy_toggle.contains(x, y) {
                                    bridge.settings.show_buddy = !bridge.settings.show_buddy;
                                    bridge.buddy.show_buddy = bridge.settings.show_buddy;
                                    save_settings(&bridge.settings);
                                } else if pane.gen_follow_cursor_toggle.contains(x, y) {
                                    bridge.settings.follow_cursor = !bridge.settings.follow_cursor;
                                    bridge.buddy.follow_cursor = bridge.settings.follow_cursor;
                                    save_settings(&bridge.settings);
                                } else if pane.gen_draw_enabled_toggle.contains(x, y) {
                                    bridge.settings.draw_enabled = !bridge.settings.draw_enabled;
                                    save_settings(&bridge.settings);
                                } else if pane.gen_draw_visible_toggle.contains(x, y) {
                                    bridge.settings.draw_visible = !bridge.settings.draw_visible;
                                    let _ = draw_panel.set_draw_visible(bridge.settings.draw_visible);
                                    save_settings(&bridge.settings);
                                    send_session_config(&bridge.settings, ask_before_acting, false, &ui_to_session);
                                } else if pane.gen_autostart_toggle.contains(x, y) {
                                    let next = !bridge.settings.open_at_login;
                                    let exe = std::env::current_exe().unwrap_or_default();
                                    if set_open_at_login(next, &exe).is_ok() {
                                        bridge.settings.open_at_login = next;
                                        save_settings(&bridge.settings);
                                    }
                                } else if pane.gen_rerun_onboarding_btn.contains(x, y) {
                                    onboarding_flow = OnboardingFlow::new(OnboardingStep::Agent);
                                    onboarding_disclosure_accepted = false;
                                    ob_permissions = probe_onboarding_permissions(
                                        &mut mic_state,
                                        bridge.settings.microphone_id.as_deref(),
                                    );
                                    bridge.settings.onboarding_step = Some(OnboardingStep::Agent.key().to_string());
                                    save_settings(&bridge.settings);
                                    settings_dialog.hide();
                                    onboarding_dialog.show();
                                }
                            }
                            // Tab 1: Voice
                            1 => {
                                if pane.voice_tts_toggle.contains(x, y) {
                                    bridge.settings.tts_enabled = !bridge.settings.tts_enabled;
                                    sync_tts_choice(&mut voice, &bridge.settings);
                                    save_settings(&bridge.settings);
                                    send_session_config(&bridge.settings, ask_before_acting, false, &ui_to_session);
                                } else if pane.voice_tts_engine_segments[0].contains(x, y) {
                                    bridge.settings.tts_enabled = false;
                                    sync_tts_choice(&mut voice, &bridge.settings);
                                    save_settings(&bridge.settings);
                                    send_session_config(&bridge.settings, ask_before_acting, false, &ui_to_session);
                                } else if pane.voice_tts_engine_segments[1].contains(x, y) {
                                    bridge.settings.tts_enabled = true;
                                    bridge.settings.tts_engine = TtsEngine::WindowsSpeech;
                                    sync_tts_choice(&mut voice, &bridge.settings);
                                    save_settings(&bridge.settings);
                                    send_session_config(&bridge.settings, ask_before_acting, false, &ui_to_session);
                                } else if pane.voice_tts_engine_segments[2].contains(x, y) {
                                    bridge.settings.tts_enabled = true;
                                    bridge.settings.tts_engine = TtsEngine::OpenAi;
                                    sync_tts_choice(&mut voice, &bridge.settings);
                                    save_settings(&bridge.settings);
                                    send_session_config(&bridge.settings, ask_before_acting, false, &ui_to_session);
                                } else if pane.voice_test_reply_btn.contains(x, y) {
                                    if !tts_testing {
                                        tts_testing = true;
                                        let mut pb = playback_for_ui.clone();
                                        let exe = std::env::current_exe().unwrap_or_default();
                                        let engine = bridge.settings.tts_engine;
                                        let tts_model = bridge.settings.tts_model.clone();
                                        let tx = tts_test_tx.clone();
                                        tts_test_status = if engine == TtsEngine::OpenAi {
                                            "Synthesizing OpenAI voice…".to_string()
                                        } else {
                                            "Synthesizing Windows Speech…".to_string()
                                        };
                                        thread::spawn(move || {
                                            let res = if engine == TtsEngine::OpenAi {
                                                match synthesize_openai_tts_pcm16(
                                                    &exe,
                                                    "Hi, I'm Freefall. OpenAI voice is ready on Windows.",
                                                    &tts_model,
                                                    "coral",
                                                ) {
                                                    Ok(pcm16) => {
                                                        let dur = pcm16_duration_secs(&pcm16);
                                                        pb.stop();
                                                        pb.play_pcm16(&pcm16)
                                                            .map(|()| format!("Played OpenAI voice ({dur:.1}s)"))
                                                            .map_err(|e| format!("TTS error: {e}"))
                                                    }
                                                    Err(e) => Err(if e.starts_with("No OPENAI_API_KEY") {
                                                        e
                                                    } else {
                                                        format!("TTS error: {e}")
                                                    }),
                                                }
                                            } else {
                                                match synthesize_winrt_tts_pcm16(
                                                    "Hi, I'm Freefall. Windows Speech is ready.",
                                                ) {
                                                    Ok(pcm16) => {
                                                        let dur = pcm16_duration_secs(&pcm16);
                                                        pb.stop();
                                                        pb.play_pcm16(&pcm16)
                                                            .map(|()| format!("Played Windows Speech ({dur:.1}s)"))
                                                            .map_err(|e| format!("TTS error: {e}"))
                                                    }
                                                    Err(e) => Err(format!("TTS error: {e}")),
                                                }
                                            };
                                            let _ = tx.send(res);
                                        });
                                    }
                                } else if pane.voice_stt_engine_segments[0].contains(x, y) {
                                    bridge.settings.stt_engine = SttEngine::Cloud;
                                    bridge.settings.stt_model = "gpt-4o-mini-transcribe".to_string();
                                    save_settings(&bridge.settings);
                                    send_session_config(&bridge.settings, ask_before_acting, true, &ui_to_session);
                                } else if pane.voice_stt_engine_segments[1].contains(x, y) {
                                    bridge.settings.stt_engine = SttEngine::LocalWhisper;
                                    bridge.settings.stt_model = "whisper-local".to_string();
                                    save_settings(&bridge.settings);
                                    send_session_config(&bridge.settings, ask_before_acting, true, &ui_to_session);
                                } else if pane.voice_mic_select_btn.contains(x, y) {
                                    cycle_selected_microphone(&mut mic_state, &mut bridge.settings, &mut voice);
                                } else if pane.voice_allow_mic_btn.contains(x, y) {
                                    match open_microphone_privacy_settings() {
                                        Ok(()) => {
                                            mic_state.status =
                                                "Opened Windows Microphone Privacy Settings — click Refresh after enabling"
                                                    .to_string();
                                        }
                                        Err(err) => {
                                            mic_state.status = err;
                                        }
                                    }
                                } else if pane.voice_test_mic_btn.contains(x, y) {
                                    if !mic_state.testing {
                                        mic_state.testing = true;
                                        mic_state.level_test = Some(0.0);
                                        mic_state.status = "Listening to mic (1.5s)…".to_string();
                                        let selected_dev = bridge.settings.microphone_id.clone();
                                        let tx = mic_test_tx.clone();
                                        thread::spawn(move || {
                                            let res = sample_microphone_peak_rms(
                                                selected_dev.as_deref(),
                                                Duration::from_millis(1500),
                                            );
                                            let _ = tx.send(res);
                                        });
                                    }
                                } else if pane.voice_refresh_mic_btn.contains(x, y) {
                                    refresh_mic_state(
                                        &mut mic_state,
                                        bridge.settings.microphone_id.as_deref(),
                                        &mut ob_permissions,
                                    );
                                }
                            }
                            // Tab 2: Models
                            2 => {
                                let mut picked_provider = false;
                                for (i, &prov) in ProviderId::ALL.iter().enumerate() {
                                    if pane.models_provider_pills[i].contains(x, y) {
                                        let preset = prov.preset();
                                        bridge.settings.provider = prov;
                                        bridge.settings.model = preset.default_model.to_string();
                                        model_name_draft = bridge.settings.model.clone();
                                        api_key_draft.clear();
                                        provider_key_saved = has_active_provider_key(prov);
                                        dialog_focus = ActiveDialogFocus::None;
                                        save_settings(&bridge.settings);
                                        send_session_config(&bridge.settings, ask_before_acting, true, &ui_to_session);
                                        picked_provider = true;
                                        break;
                                    }
                                }
                                if !picked_provider {
                                    if pane.models_name_input.contains(x, y) {
                                        dialog_focus = ActiveDialogFocus::SettingsModel;
                                    } else if pane.models_name_apply_btn.contains(x, y) {
                                        let trimmed = model_name_draft.trim();
                                        if !trimmed.is_empty() {
                                            bridge.settings.model = trimmed.to_string();
                                            save_settings(&bridge.settings);
                                            send_session_config(
                                                &bridge.settings,
                                                ask_before_acting,
                                                true,
                                                &ui_to_session,
                                            );
                                        }
                                        dialog_focus = ActiveDialogFocus::None;
                                    } else if provider_cred_key(bridge.settings.provider).is_some()
                                        && pane.models_key_input.contains(x, y)
                                    {
                                        dialog_focus = ActiveDialogFocus::SettingsKey;
                                    } else if provider_cred_key(bridge.settings.provider).is_some()
                                        && pane.models_save_key_btn.contains(x, y)
                                    {
                                        let _ = save_api_key_and_restart(
                                            &mut api_key_draft,
                                            &mut provider_key_saved,
                                            &bridge.settings,
                                            ask_before_acting,
                                            &mut voice,
                                            &ui_to_session,
                                        );
                                    }
                                }
                            }
                            // Tab 3: Safety
                            3 => {
                                if pane.safety_drive_toggle.contains(x, y) {
                                    bridge.settings.drive_consent = !bridge.settings.drive_consent;
                                    if !bridge.settings.drive_consent && bridge.settings.mode == Mode::Drive {
                                        bridge.settings.mode = Mode::DryRun;
                                    }
                                    save_settings(&bridge.settings);
                                    let _ = ui_to_session.send(UiToSession::SetMode {
                                        mode: bridge.settings.mode,
                                        drive_consent: bridge.settings.drive_consent,
                                    });
                                } else if pane.safety_ask_toggle.contains(x, y) {
                                    ask_before_acting = !ask_before_acting;
                                    send_session_config(&bridge.settings, ask_before_acting, false, &ui_to_session);
                                } else if pane.safety_countdown_minus.contains(x, y) {
                                    bridge.settings.confirm_countdown_s =
                                        bridge.settings.confirm_countdown_s.saturating_sub(1).max(1);
                                    save_settings(&bridge.settings);
                                } else if pane.safety_countdown_plus.contains(x, y) {
                                    bridge.settings.confirm_countdown_s =
                                        (bridge.settings.confirm_countdown_s + 1).min(10);
                                    save_settings(&bridge.settings);
                                } else {
                                    let tols = [
                                        PointerTolerance::Standard,
                                        PointerTolerance::Generous,
                                        PointerTolerance::Strict,
                                    ];
                                    for (i, &tol) in tols.iter().enumerate() {
                                        if pane.safety_tolerance_segments[i].contains(x, y) {
                                            bridge.settings.pointer_tolerance = tol;
                                            save_settings(&bridge.settings);
                                            break;
                                        }
                                    }
                                }
                            }
                            // Tab 4: Shortcuts
                            4 => {
                                if pane.shortcuts_check_btn.contains(x, y) {
                                    hotkey_status = probe_hotkey_conflicts(&bridge.settings);
                                }
                            }
                            // Tab 5: Privacy
                            5 => {
                                if pane.privacy_scope_segments[0].contains(x, y) {
                                    bridge.settings.capture_scope = CaptureScopeSetting::FullScreen;
                                    save_settings(&bridge.settings);
                                    send_session_config(&bridge.settings, ask_before_acting, false, &ui_to_session);
                                } else if pane.privacy_scope_segments[1].contains(x, y) {
                                    running_apps = probe_running_apps();
                                    if let Some(first) = running_apps.first() {
                                        bridge.settings.capture_scope = CaptureScopeSetting::PrivateApp(first.clone());
                                        save_settings(&bridge.settings);
                                        send_session_config(&bridge.settings, ask_before_acting, false, &ui_to_session);
                                    }
                                } else if pane.privacy_refresh_apps_btn.contains(x, y) {
                                    running_apps = probe_running_apps();
                                } else if pane.privacy_see_freefall_toggle.contains(x, y) {
                                    bridge.settings.let_model_see_freefall = !bridge.settings.let_model_see_freefall;
                                    let _ = overlay.set_exclude_from_capture(!bridge.settings.let_model_see_freefall);
                                    save_settings(&bridge.settings);
                                } else if pane.privacy_remember_toggle.contains(x, y) {
                                    bridge.settings.remember_tasks = !bridge.settings.remember_tasks;
                                    save_settings(&bridge.settings);
                                } else if pane.privacy_clear_memory_btn.contains(x, y) {
                                    let _ = ui_to_session.send(UiToSession::ClearMemory);
                                } else {
                                    for (i, row_rect) in pane.privacy_app_rows.iter().enumerate() {
                                        if row_rect.contains(x, y)
                                            && let Some(app) = running_apps.get(i)
                                            && !is_refused_private_app(app)
                                        {
                                            bridge.settings.capture_scope =
                                                CaptureScopeSetting::PrivateApp(app.clone());
                                            save_settings(&bridge.settings);
                                            send_session_config(
                                                &bridge.settings,
                                                ask_before_acting,
                                                false,
                                                &ui_to_session,
                                            );
                                            break;
                                        }
                                    }
                                }
                            }
                            // Tab 6: About
                            _ => {
                                if pane.about_check_updates_btn.contains(x, y) {
                                    update_status = "Checking for updates…".to_string();
                                    spawn_update_check(update_tx.clone());
                                }
                            }
                        }
                    }
                    ShellWindowEvent::MouseMove { x, y } => {
                        settings_hover = Some((x, y));
                        set_hand_cursor(over_settings_interactive(
                            &settings_hits,
                            settings_section,
                            x,
                            y,
                            bridge.settings.provider,
                            running_apps.len(),
                        ));
                    }
                    ShellWindowEvent::DpiChanged { dpi, suggested } => {
                        settings_dialog.handle_dpi_changed(dpi, suggested_to_rect(suggested));
                    }
                    ShellWindowEvent::Char(ch) => {
                        if dialog_focus == ActiveDialogFocus::SettingsModel {
                            match apply_text_char(&mut model_name_draft, ch) {
                                Some(true) => {
                                    let trimmed = model_name_draft.trim();
                                    if !trimmed.is_empty() {
                                        bridge.settings.model = trimmed.to_string();
                                        save_settings(&bridge.settings);
                                        send_session_config(&bridge.settings, ask_before_acting, true, &ui_to_session);
                                    }
                                    dialog_focus = ActiveDialogFocus::None;
                                }
                                Some(false) => {
                                    model_name_draft = bridge.settings.model.clone();
                                    dialog_focus = ActiveDialogFocus::None;
                                }
                                None => {}
                            }
                        } else if settings_section == 2 && provider_cred_key(bridge.settings.provider).is_some() {
                            match apply_text_char(&mut api_key_draft, ch) {
                                Some(true) => {
                                    let _ = save_api_key_and_restart(
                                        &mut api_key_draft,
                                        &mut provider_key_saved,
                                        &bridge.settings,
                                        ask_before_acting,
                                        &mut voice,
                                        &ui_to_session,
                                    );
                                }
                                Some(false) => {
                                    if api_key_draft.is_empty() {
                                        dialog_focus = ActiveDialogFocus::None;
                                        settings_dialog.hide();
                                    } else {
                                        api_key_draft.clear();
                                    }
                                }
                                None => {
                                    dialog_focus = ActiveDialogFocus::SettingsKey;
                                }
                            }
                        } else if ch == '\u{001B}' {
                            dialog_focus = ActiveDialogFocus::None;
                            settings_dialog.hide();
                        }
                    }
                    ShellWindowEvent::CloseRequested => {
                        dialog_focus = ActiveDialogFocus::None;
                        settings_hover = None;
                        settings_dialog.hide();
                    }
                    ShellWindowEvent::LeftUp { .. }
                    | ShellWindowEvent::KeyDown { .. }
                    | ShellWindowEvent::Moved { .. }
                    | ShellWindowEvent::TrayLeftClick
                    | ShellWindowEvent::TrayRightClick { .. }
                    | ShellWindowEvent::TaskbarCreated => {}
                }
            }

            // 7. Process History dialog interactive events.
            for ev in history_dialog.drain_events() {
                let history_tasks = build_history_tasks(&bridge);
                let fracs = history_tasks
                    .get(history_selected_index)
                    .map(|t| t.clocks.fractions())
                    .unwrap_or([0.0; 6]);
                let h_layout = layout_history(fracs);
                match ev {
                    ShellWindowEvent::LeftDown { x, y } => {
                        if history_close_btn_rect(&h_layout).contains(x, y) {
                            dialog_focus = ActiveDialogFocus::None;
                            history_dialog.hide();
                        } else if h_layout.search_box.contains(x, y) {
                            dialog_focus = ActiveDialogFocus::HistorySearch;
                        } else if h_layout.replay_btn.contains(x, y) {
                            if let Some(task) = history_tasks.get(history_selected_index) {
                                bridge.settings.mode = Mode::DryRun;
                                save_settings(&bridge.settings);
                                let _ = ui_to_session.send(UiToSession::SetMode {
                                    mode: Mode::DryRun,
                                    drive_consent: bridge.settings.drive_consent,
                                });
                                let _ = ui_to_session.send(UiToSession::SendText(task.title.clone()));
                            }
                        } else if h_layout.copy_btn.contains(x, y) {
                            if let Some(task) = history_tasks.get(history_selected_index) {
                                let _ = clipboard_set_text(&format_task_log(task));
                            }
                        } else {
                            dialog_focus = ActiveDialogFocus::None;
                            let rows = history_list_rows(&h_layout, &history_tasks, &history_search_query, now_epoch);
                            for (_, hit) in rows {
                                if hit.rect.contains(x, y) {
                                    history_selected_index = hit.task_index;
                                    break;
                                }
                            }
                        }
                    }
                    ShellWindowEvent::MouseMove { x, y } => {
                        set_hand_cursor(over_history_interactive(
                            &h_layout,
                            &history_tasks,
                            &history_search_query,
                            now_epoch,
                            x,
                            y,
                        ));
                    }
                    ShellWindowEvent::DpiChanged { dpi, suggested } => {
                        history_dialog.handle_dpi_changed(dpi, suggested_to_rect(suggested));
                    }
                    ShellWindowEvent::Char(ch) => {
                        if dialog_focus == ActiveDialogFocus::HistorySearch {
                            match apply_text_char(&mut history_search_query, ch) {
                                Some(true) => {}
                                Some(false) => {
                                    if history_search_query.is_empty() {
                                        dialog_focus = ActiveDialogFocus::None;
                                        history_dialog.hide();
                                    } else {
                                        history_search_query.clear();
                                    }
                                }
                                None => {}
                            }
                        } else if ch == '\u{001B}' {
                            history_dialog.hide();
                        }
                    }
                    ShellWindowEvent::CloseRequested => {
                        dialog_focus = ActiveDialogFocus::None;
                        history_dialog.hide();
                    }
                    ShellWindowEvent::LeftUp { .. }
                    | ShellWindowEvent::KeyDown { .. }
                    | ShellWindowEvent::Moved { .. }
                    | ShellWindowEvent::TrayLeftClick
                    | ShellWindowEvent::TrayRightClick { .. }
                    | ShellWindowEvent::TaskbarCreated => {}
                }
            }

            // 8. Process Onboarding dialog interactive events (real probes + Share disclosure gate).
            for ev in onboarding_dialog.drain_events() {
                match ev {
                    ShellWindowEvent::LeftDown { x, y } => {
                        let facts = OnboardingFacts::new(
                            onboarding_disclosure_accepted,
                            ob_permissions[0] && ob_permissions[1] && ob_permissions[2],
                        );
                        if onboarding_hits.key_input.contains(x, y) {
                            dialog_focus = ActiveDialogFocus::OnboardingKey;
                        } else if onboarding_hits.save_key_btn.contains(x, y) {
                            let _ = save_api_key_and_restart(
                                &mut api_key_draft,
                                &mut provider_key_saved,
                                &bridge.settings,
                                ask_before_acting,
                                &mut voice,
                                &ui_to_session,
                            );
                        } else if onboarding_hits.disclosure_checkbox.contains(x, y) {
                            onboarding_disclosure_accepted = !onboarding_disclosure_accepted;
                        } else if onboarding_hits.onboarding_allow_mic_btn.contains(x, y) {
                            match open_microphone_privacy_settings() {
                                Ok(()) => {
                                    mic_state.status =
                                        "Opened Windows Microphone Privacy Settings — click Refresh after enabling"
                                            .to_string();
                                }
                                Err(err) => {
                                    mic_state.status = err;
                                }
                            }
                        } else if onboarding_hits.onboarding_refresh_perms_btn.contains(x, y) {
                            ob_permissions =
                                probe_onboarding_permissions(&mut mic_state, bridge.settings.microphone_id.as_deref());
                        } else if onboarding_hits.back_btn.contains(x, y) {
                            onboarding_flow.back();
                            bridge.settings.onboarding_step = Some(onboarding_flow.step().key().to_string());
                            save_settings(&bridge.settings);
                        } else if onboarding_hits.skip_btn.contains(x, y) {
                            // Route Skip through OnboardingFlow so it stops at the Share disclosure gate (§1.6).
                            if onboarding_flow.skip(facts) {
                                bridge.settings.onboarding_step = Some(onboarding_flow.step().key().to_string());
                                save_settings(&bridge.settings);
                            }
                        } else if onboarding_hits.primary_btn.contains(x, y) {
                            if !api_key_draft.trim().is_empty() {
                                let _ = save_api_key_and_restart(
                                    &mut api_key_draft,
                                    &mut provider_key_saved,
                                    &bridge.settings,
                                    ask_before_acting,
                                    &mut voice,
                                    &ui_to_session,
                                );
                            }
                            ob_permissions =
                                probe_onboarding_permissions(&mut mic_state, bridge.settings.microphone_id.as_deref());
                            let updated_facts = OnboardingFacts::new(
                                onboarding_disclosure_accepted,
                                ob_permissions[0] && ob_permissions[1] && ob_permissions[2],
                            );
                            if onboarding_flow.next(updated_facts) {
                                if onboarding_flow.is_finished() {
                                    bridge.settings.onboarding_step = None;
                                    dialog_focus = ActiveDialogFocus::None;
                                    onboarding_hover = None;
                                    onboarding_dialog.hide();
                                } else {
                                    bridge.settings.onboarding_step = Some(onboarding_flow.step().key().to_string());
                                }
                                save_settings(&bridge.settings);
                            }
                        }
                    }
                    ShellWindowEvent::MouseMove { x, y } => {
                        onboarding_hover = Some((x, y));
                        set_hand_cursor(over_onboarding_interactive(&onboarding_hits, x, y));
                    }
                    ShellWindowEvent::DpiChanged { dpi, suggested } => {
                        onboarding_dialog.handle_dpi_changed(dpi, suggested_to_rect(suggested));
                    }
                    ShellWindowEvent::Char(ch) => match apply_text_char(&mut api_key_draft, ch) {
                        Some(true) => {
                            let _ = save_api_key_and_restart(
                                &mut api_key_draft,
                                &mut provider_key_saved,
                                &bridge.settings,
                                ask_before_acting,
                                &mut voice,
                                &ui_to_session,
                            );
                        }
                        Some(false) => {
                            if api_key_draft.is_empty() {
                                dialog_focus = ActiveDialogFocus::None;
                                onboarding_dialog.hide();
                            } else {
                                api_key_draft.clear();
                            }
                        }
                        None => {
                            dialog_focus = ActiveDialogFocus::OnboardingKey;
                        }
                    },
                    ShellWindowEvent::CloseRequested => {
                        if onboarding_flow.is_finished() {
                            bridge.settings.onboarding_step = None;
                        } else {
                            bridge.settings.onboarding_step = Some(onboarding_flow.step().key().to_string());
                        }
                        save_settings(&bridge.settings);
                        dialog_focus = ActiveDialogFocus::None;
                        onboarding_hover = None;
                        onboarding_dialog.hide();
                    }
                    ShellWindowEvent::LeftUp { .. }
                    | ShellWindowEvent::KeyDown { .. }
                    | ShellWindowEvent::Moved { .. }
                    | ShellWindowEvent::TrayLeftClick
                    | ShellWindowEvent::TrayRightClick { .. }
                    | ShellWindowEvent::TaskbarCreated => {}
                }
            }

            // 9. Process OverlayPanel click & key events (preserving ConfirmPill security invariants).
            for ev in overlay.drain_events() {
                match ev {
                    OverlayWindowEvent::LeftDown { x, y, extra_info } => {
                        if let Some(action) =
                            overlay.handle_click_with_extra(x, y, extra_info, &mut bridge.buddy, now, false)
                        {
                            match action {
                                OverlayAction::ConfirmApproved(id) => {
                                    let _ = confirm_reply_tx.send((id, true));
                                }
                                OverlayAction::ConfirmCancelled(id) => {
                                    let _ = confirm_reply_tx.send((id, false));
                                }
                                OverlayAction::StopRequested => {
                                    cancel_confirm.store(true, Ordering::SeqCst);
                                    voice.interrupt_speech();
                                    bridge.live_active = false;
                                    let _ = voice.stop_live();
                                    let _ = ui_to_session.send(UiToSession::Stop);
                                }
                                OverlayAction::ConfirmRejected(_) => {}
                            }
                        }
                    }
                    OverlayWindowEvent::KeyDown { vk, extra_info } => {
                        let active_confirm_id = bridge.buddy.confirm().map(|c| c.confirm_id.clone());
                        if matches!(
                            overlay.handle_key_with_extra(vk, extra_info, &mut bridge.buddy, now),
                            ConfirmKeyAction::Cancel
                        ) && let Some(id) = active_confirm_id
                        {
                            let _ = confirm_reply_tx.send((id, false));
                        }
                    }
                }
            }

            // 10. Process DrawPanel click & Esc events and forward `draw.event` payloads to the brain (§1.9).
            let draw_origin = draw_panel.bounds();
            let draw_scale = dpi_scale(draw_panel.dpi());
            for ev in draw_panel.drain_events() {
                match ev {
                    DrawWindowEvent::LeftDown { x, y } => {
                        if let Some(payload) =
                            draw_panel.handle_left_click(&mut bridge.draw, f64::from(x), f64::from(y), now)
                        {
                            let _ = ui_to_session.send(UiToSession::SendDrawEvent(payload.to_json()));
                        }
                    }
                    DrawWindowEvent::RightDown { x, y } => {
                        let pt = POINT {
                            x: (x * draw_scale + draw_origin.x).round() as i32,
                            y: (y * draw_scale + draw_origin.y).round() as i32,
                        };
                        for payload in draw_panel.show_context_menu(&mut bridge.draw, pt, now) {
                            let _ = ui_to_session.send(UiToSession::SendDrawEvent(payload.to_json()));
                        }
                    }
                    DrawWindowEvent::KeyDown { vk } if vk == VK_ESCAPE_U16 => {
                        if let Some(payload) = draw_panel.handle_escape(&mut bridge.draw) {
                            let _ = ui_to_session.send(UiToSession::SendDrawEvent(payload.to_json()));
                        }
                    }
                    DrawWindowEvent::KeyDown { .. } => {}
                }
            }

            // 11. Update pointer position (in DIPs) for optional cursor-following and dynamic hit-testing.
            let mut cursor = POINT::default();
            // SAFETY: queries current screen pointer coordinates.
            unsafe {
                let _ = GetCursorPos(&mut cursor);
            }
            let effective_audio_level = voice.active_level().max(voice_out_level);
            let ov_scale = dpi_scale(overlay.dpi());
            let ov_origin = overlay.bounds();
            let cursor_ov_x = (cursor.x as f32 - ov_origin.x) / ov_scale;
            let cursor_ov_y = (cursor.y as f32 - ov_origin.y) / ov_scale;
            if bridge.settings.follow_cursor {
                bridge
                    .buddy
                    .set_cursor(Point2D::new(f64::from(cursor_ov_x), f64::from(cursor_ov_y)));
            }
            bridge.buddy.tick(now, dt, f64::from(effective_audio_level));
            bridge.draw.prune_expired(now);

            overlay.update_hit_test(cursor_ov_x, cursor_ov_y, &mut bridge.buddy, now);
            let cursor_dp_x = f64::from((cursor.x as f32 - draw_origin.x) / draw_scale);
            let cursor_dp_y = f64::from((cursor.y as f32 - draw_origin.y) / draw_scale);
            draw_panel.update_hover(&bridge.draw, cursor_dp_x, cursor_dp_y, now);

            let frame = bridge.buddy.frame(now, f64::from(overlay.bounds_dips().w));
            let mic_listening = bridge.effective_listening(voice.capture.is_running());
            let is_active = mic_listening || !matches!(frame.state, BuddyState::Idle);
            let _ = tray.set_active(&ctx, theme, is_active);

            let wants_overlay =
                frame.visible || frame.confirm.is_some() || frame.label_text.is_some() || frame.bubble.is_some();
            if wants_overlay {
                if !overlay_has_content {
                    overlay.show();
                }
                let _ = overlay.render(&ctx, &frame, theme);
                overlay_has_content = true;
            } else if overlay_has_content {
                overlay.hide();
                overlay_has_content = false;
            }

            let has_drawings = !bridge.draw.items().is_empty();
            if has_drawings {
                if !draw_has_content {
                    draw_panel.show_below(overlay.hwnd());
                }
                let _ = draw_panel.render(&ctx, &bridge.draw, now, theme);
                draw_has_content = true;
            } else if draw_has_content {
                draw_panel.hide();
                draw_has_content = false;
            }

            let cb_pos_key = bridge
                .settings
                .command_bar_pos
                .map(|(x, y)| (x.round() as i32, y.round() as i32));
            let cb_sig = (
                command_bar_text.clone(),
                bridge.settings.mode,
                mic_listening,
                is_active,
                cb_pos_key,
                theme,
            );
            let cb_anim_due =
                (mic_listening || is_active) && last_cb_render.is_none_or(|t| t.elapsed() >= Duration::from_millis(33));
            if command_bar.is_visible() && (last_cb_render.is_none() || cb_sig != last_cb_sig || cb_anim_due) {
                let cb_state = CommandBarVisualState {
                    input_text: command_bar_text.clone(),
                    mode: bridge.settings.mode,
                    listening: mic_listening,
                    active: is_active,
                    audio_level: effective_audio_level,
                    time_secs: now as f32,
                };
                let _ = command_bar.render(&ctx, &cb_state, bridge.settings.command_bar_pos, theme);
                last_cb_sig = cb_sig;
                last_cb_render = Some(Instant::now());
            }

            let aux_due = last_aux_render.elapsed() >= Duration::from_millis(50);
            if aux_due {
                if popover.is_visible() {
                    let pop_state = build_popover_state(
                        &session_status,
                        frame.label_text.as_deref(),
                        &bridge,
                        &popover_ask_text,
                        PopoverMicSnapshot {
                            listening: mic_listening,
                            audio_level: if mic_listening { effective_audio_level } else { 0.0 },
                            time_secs: if mic_listening { now as f32 } else { 0.0 },
                            listening_secs: if mic_listening {
                                voice.current_capture_secs()
                            } else {
                                0.0
                            },
                        },
                    );
                    let anchor = *cached_popover_anchor.get_or_insert_with(|| tray.anchor_rect_dips(popover.dpi()));
                    let needs_render = last_popover_state
                        .as_ref()
                        .is_none_or(|(prev, prev_theme, prev_anchor)| {
                            prev != &pop_state || *prev_theme != theme || *prev_anchor != anchor
                        });
                    if needs_render {
                        let _ = popover.render(&ctx, anchor, &pop_state, theme);
                        last_popover_state = Some((pop_state, theme, anchor));
                    }
                } else {
                    last_popover_state = None;
                }

                if settings_dialog.is_visible() {
                    let st_state = SettingsVisualState {
                        active_section: settings_section,
                        settings: bridge.settings.clone(),
                        provider_key_saved,
                        ask_before_acting,
                        mic_status: mic_state.status.clone(),
                        mic_privacy_denied: mic_state.privacy_denied,
                        mic_level_test: mic_state.level_test,
                        mic_check_counter: mic_state.check_counter,
                        mic_devices: mic_state.devices.clone(),
                        selected_mic_name: mic_state.selected_name.clone(),
                        tts_test_status: tts_test_status.clone(),
                        hotkey_status: hotkey_status.clone(),
                        running_apps: running_apps.clone(),
                        update_status: update_status.clone(),
                        model_draft: model_name_draft.clone(),
                        model_focused: dialog_focus == ActiveDialogFocus::SettingsModel,
                        key_draft: api_key_draft.clone(),
                        key_focused: dialog_focus == ActiveDialogFocus::SettingsKey,
                        hovered_point: settings_hover,
                    };
                    let needs_render = last_settings_state
                        .as_ref()
                        .is_none_or(|(prev, prev_theme)| prev != &st_state || *prev_theme != theme);
                    if needs_render {
                        let _ = settings_dialog.render_settings(&ctx, &st_state, theme);
                        last_settings_state = Some((st_state, theme));
                    }
                } else {
                    last_settings_state = None;
                }

                if history_dialog.is_visible() {
                    let history_tasks = build_history_tasks(&bridge);
                    if !history_tasks.is_empty() && history_selected_index >= history_tasks.len() {
                        history_selected_index = history_tasks.len() - 1;
                    }
                    let h_state = HistoryVisualState {
                        search_query: history_search_query.clone(),
                        search_focused: dialog_focus == ActiveDialogFocus::HistorySearch,
                        now_epoch_s: (now_epoch / 30) * 30,
                        tasks: history_tasks,
                        selected_index: history_selected_index,
                    };
                    let needs_render = last_history_state
                        .as_ref()
                        .is_none_or(|(prev, prev_theme)| prev != &h_state || *prev_theme != theme);
                    if needs_render {
                        let _ = history_dialog.render_history(&ctx, &h_state, theme);
                        last_history_state = Some((h_state, theme));
                    }
                } else {
                    last_history_state = None;
                }

                if onboarding_dialog.is_visible() {
                    let preset = bridge.settings.provider.preset();
                    let key_target = provider_cred_key(bridge.settings.provider)
                        .map(|k| format!("Freefall:{k}"))
                        .unwrap_or_else(|| preset.credential_account.to_string());
                    let primary_label = match onboarding_flow.step() {
                        OnboardingStep::Share => "Accept & Continue".to_string(),
                        OnboardingStep::Practice => "Finish".to_string(),
                        _ => "Continue".to_string(),
                    };
                    let ob_state = OnboardingVisualState {
                        step: onboarding_flow.step(),
                        provider_name: preset.display_name.to_string(),
                        model_name: bridge.settings.model.clone(),
                        data_recipient: preset.data_recipient.to_string(),
                        provider_key_target: key_target,
                        has_saved_key: provider_key_saved,
                        permissions: ob_permissions,
                        mic_detail: mic_state.status.clone(),
                        hotkey_ptt: bridge.settings.hotkey_ptt.clone(),
                        disclosure_accepted: onboarding_disclosure_accepted,
                        can_go_back: onboarding_flow.can_go_back(),
                        can_skip: onboarding_flow.can_skip(),
                        primary_label,
                        hovered_point: onboarding_hover,
                    };
                    let ob_key_focused = dialog_focus == ActiveDialogFocus::OnboardingKey;
                    let needs_render =
                        last_onboarding_state
                            .as_ref()
                            .is_none_or(|(prev, prev_key, prev_focused, prev_theme)| {
                                prev != &ob_state
                                    || prev_key != &api_key_draft
                                    || *prev_focused != ob_key_focused
                                    || *prev_theme != theme
                            });
                    if needs_render {
                        let _ = onboarding_dialog.render_onboarding_interactive(
                            &ctx,
                            &ob_state,
                            &api_key_draft,
                            ob_key_focused,
                            theme,
                        );
                        last_onboarding_state = Some((ob_state, api_key_draft.clone(), ob_key_focused, theme));
                    }
                } else {
                    last_onboarding_state = None;
                }
                last_aux_render = Instant::now();
            }

            thread::sleep(Duration::from_millis(16));
        }

        cancel_confirm.store(true, Ordering::SeqCst);
        let _ = ui_to_session.send(UiToSession::Shutdown);
        let _ = worker_handle.join();
        save_settings(&bridge.settings);
        Ok(())
    }
}

#[cfg(windows)]
fn run_gui() -> Result<(), String> {
    gui::run_gui()
}
