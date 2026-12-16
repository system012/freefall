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
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use freefall_client_core::backend::OverlayBackend;
    use freefall_client_core::lines::DrawCommand;
    use freefall_client_core::plan::Mapping;
    use freefall_client_core::protocol::Mode;
    use freefall_client_core::safety::{ConfirmPolicy, Decision};
    use freefall_client_core::session::{Client, ClientConfig, ClientEvent, ClientObserver};
    use freefall_client_core::transport::WsTransport;
    use freefall_windows::brain::{self, StartedBrain};
    use freefall_windows::ui::app_state::TtsEngine;
    use freefall_windows::ui::layout::{ONBOARDING_H, ONBOARDING_W, SETTINGS_H, SETTINGS_W};
    use freefall_windows::ui::onboarding::{OnboardingFacts, OnboardingFlow, OnboardingStep};
    use freefall_windows::ui::{
        AppSettings, BuddyState, ConfirmKeyAction, FlightSpeed, Palette, Point2D, ThemeConfig, UiBridge,
    };
    use freefall_windows::voice::{
        AudioCaptureBackend, AudioPlaybackBackend, HotkeySet, PttTransition, TtsEngineChoice, VoiceAction,
        VoiceController, rms_level,
    };
    use freefall_windows::win;
    use freefall_windows::win::audio::{WasapiCapture, WasapiPlayback, WinRtSpeechTts};
    use freefall_windows::win::d2d::{
        CommandBarVisualState, D2dContext, OnboardingVisualState, PopoverVisualState, SettingsVisualState,
    };
    use freefall_windows::win::draw_win::{DrawPanel, DrawWindowEvent};
    use freefall_windows::win::hotkeys::{HotkeyEvent, HotkeyManager, PttKeyWatcher};
    use freefall_windows::win::overlay_win::{OverlayAction, OverlayPanel, OverlayWindowEvent};
    use freefall_windows::win::shell_win::{
        CommandBarWindow, OnboardingHitAreas, PopoverAnswerHitAreas, PopoverWindow, SettingsHitAreas,
        ShellDialogWindow, ShellWindowEvent, clipboard_get_text, clipboard_set_text, detect_system_theme_mode,
        has_provider_api_key, save_provider_api_key, set_open_at_login,
    };
    use freefall_windows::win::tray::{TrayIcon, TrayMenuAction, WM_TRAY_ICON};
    use windows::Win32::Foundation::POINT;
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetCursorPos, MSG, PM_REMOVE, PeekMessageW, TranslateMessage, WM_LBUTTONUP, WM_QUIT,
        WM_RBUTTONUP,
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
        SetMode {
            mode: Mode,
            drive_consent: bool,
        },
        Stop,
        Reconnect {
            brain_url: String,
            auto_start_brain: bool,
            restart_brain: bool,
        },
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
    enum ActiveDialogKeyFocus {
        None,
        Settings,
        Onboarding,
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
        cmd_rx: Receiver<UiToSession>,
        ui_tx: Sender<SessionToUi>,
        confirm_reply_rx: Receiver<(String, bool)>,
        cancel_confirm: Arc<AtomicBool>,
        playback: WasapiPlayback,
    }

    fn spawn_session_worker(args: SessionWorkerArgs) -> JoinHandle<()> {
        thread::spawn(move || {
            let _com = WorkerComGuard::init();
            run_session_worker(args);
        })
    }

    fn run_session_worker(args: SessionWorkerArgs) {
        let SessionWorkerArgs {
            mut brain_url,
            mut auto_start_brain,
            mut mode,
            mut drive_consent,
            cmd_rx,
            ui_tx,
            confirm_reply_rx,
            cancel_confirm,
            mut playback,
        } = args;

        let exe = std::env::current_exe().unwrap_or_default();
        let mut started_brain: Option<StartedBrain> = None;
        let mut need_brain_start = auto_start_brain;
        let mut confirm_rx = Some(confirm_reply_rx);

        loop {
            if need_brain_start {
                need_brain_start = false;
                let _ = ui_tx.send(SessionToUi::Status(SessionStatus::Connecting));
                if auto_start_brain {
                    started_brain = brain::ensure(&brain_url, &exe, Duration::from_secs(10)).ok().flatten();
                }
            }

            let _ = ui_tx.send(SessionToUi::Status(SessionStatus::Connecting));
            let transport = match WsTransport::connect(&brain_url, Duration::from_secs(3)) {
                Ok(t) => t,
                Err(e) => {
                    let _ = ui_tx.send(SessionToUi::Status(SessionStatus::Reconnecting(e)));
                    if !sleep_or_handle_idle(
                        Duration::from_millis(1500),
                        &cmd_rx,
                        &mut brain_url,
                        &mut auto_start_brain,
                        &mut mode,
                        &mut drive_consent,
                        &mut started_brain,
                        &mut need_brain_start,
                    ) {
                        break;
                    }
                    continue;
                }
            };

            let backends = match win::backends(None, mode == Mode::Background) {
                Ok(b) => b,
                Err(e) => {
                    let _ = ui_tx.send(SessionToUi::Status(SessionStatus::Reconnecting(format!(
                        "backends: {e}"
                    ))));
                    if !sleep_or_handle_idle(
                        Duration::from_millis(1500),
                        &cmd_rx,
                        &mut brain_url,
                        &mut auto_start_brain,
                        &mut mode,
                        &mut drive_consent,
                        &mut started_brain,
                        &mut need_brain_start,
                    ) {
                        break;
                    }
                    continue;
                }
            };

            let mut cfg = ClientConfig::new(freefall_windows::CLIENT_NAME);
            cfg.mode = mode;
            cfg.drive_consent = mode == Mode::Drive && drive_consent;
            cfg.confirm = ConfirmPolicy::Deny;
            cfg.enable_voice_out = true;
            cfg.enable_tts = true;
            cfg.enable_live = true;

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
                if !sleep_or_handle_idle(
                    Duration::from_millis(1500),
                    &cmd_rx,
                    &mut brain_url,
                    &mut auto_start_brain,
                    &mut mode,
                    &mut drive_consent,
                    &mut started_brain,
                    &mut need_brain_start,
                ) {
                    break;
                }
                continue;
            }

            let _ = client.capture_once();
            let _ = ui_tx.send(SessionToUi::Status(SessionStatus::Connected));

            let mut active_streaming = false;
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
                            active_streaming = true;
                            if client.send_audio_chunk(&chunk).is_err() {
                                reconnect_now = true;
                                break;
                            }
                        }
                        UiToSession::EndAudio => {
                            let _ = client.capture_once();
                            last_capture = Instant::now();
                            active_streaming = true;
                            if client.end_audio().is_err() {
                                reconnect_now = true;
                                break;
                            }
                        }
                        UiToSession::LiveStart { speak } => {
                            cancel_confirm.store(false, Ordering::SeqCst);
                            let _ = client.capture_once();
                            last_capture = Instant::now();
                            active_streaming = true;
                            if client.live_start(speak).is_err() {
                                reconnect_now = true;
                                break;
                            }
                        }
                        UiToSession::LiveStop => {
                            active_streaming = false;
                            let _ = client.live_stop();
                        }
                        UiToSession::SetMode {
                            mode: next_mode,
                            drive_consent: next_consent,
                        } => {
                            let bg_changed = (mode == Mode::Background) != (next_mode == Mode::Background);
                            mode = next_mode;
                            drive_consent = next_consent;
                            client.cfg.mode = mode;
                            client.cfg.drive_consent = mode == Mode::Drive && drive_consent;
                            if bg_changed {
                                reconnect_now = true;
                                break;
                            }
                        }
                        UiToSession::Stop => {
                            cancel_confirm.store(true, Ordering::SeqCst);
                            active_streaming = false;
                            let _ = client.release_input();
                            playback.stop();
                            let _ = client.live_stop();
                            let _ =
                                ui_tx.send(SessionToUi::ClientEvent(ClientEvent::Stopped("Stopped by user".into())));
                        }
                        UiToSession::Reconnect {
                            brain_url: next_url,
                            auto_start_brain: next_auto,
                            restart_brain,
                        } => {
                            brain_url = next_url;
                            auto_start_brain = next_auto;
                            if restart_brain {
                                started_brain = None;
                                thread::sleep(Duration::from_millis(200));
                                need_brain_start = auto_start_brain;
                            }
                            reconnect_now = true;
                            break;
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
                    Ok(Some(ev)) => {
                        if let freefall_client_core::protocol::BrainEvent::TaskUpdated(upd) = ev
                            && matches!(
                                upd.state.to_ascii_lowercase().as_str(),
                                "done" | "completed" | "failed" | "error" | "stopped" | "cancelled"
                            )
                        {
                            active_streaming = false;
                        }
                    }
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

    #[allow(clippy::too_many_arguments)]
    fn sleep_or_handle_idle(
        total: Duration,
        cmd_rx: &Receiver<UiToSession>,
        brain_url: &mut String,
        auto_start_brain: &mut bool,
        mode: &mut Mode,
        drive_consent: &mut bool,
        started_brain: &mut Option<StartedBrain>,
        need_brain_start: &mut bool,
    ) -> bool {
        let deadline = Instant::now() + total;
        while Instant::now() < deadline {
            match cmd_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(UiToSession::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => return false,
                Ok(UiToSession::Reconnect {
                    brain_url: next_url,
                    auto_start_brain: next_auto,
                    restart_brain,
                }) => {
                    *brain_url = next_url;
                    *auto_start_brain = next_auto;
                    if restart_brain {
                        *started_brain = None;
                        thread::sleep(Duration::from_millis(200));
                        *need_brain_start = *auto_start_brain;
                    }
                    return true;
                }
                Ok(UiToSession::SetMode {
                    mode: next_mode,
                    drive_consent: next_consent,
                }) => {
                    *mode = next_mode;
                    *drive_consent = next_consent;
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
        voice.set_cloud_tts_available(true);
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

    fn save_api_key_and_restart(
        draft: &mut String,
        openai_key_saved: &mut bool,
        settings: &AppSettings,
        ui_to_session: &Sender<UiToSession>,
    ) -> bool {
        let trimmed = draft.trim();
        if trimmed.is_empty() {
            return false;
        }
        if save_provider_api_key("OPENAI_API_KEY", trimmed).is_ok() {
            draft.clear();
            *openai_key_saved = true;
            let _ = ui_to_session.send(UiToSession::Reconnect {
                brain_url: settings.brain_url.clone(),
                auto_start_brain: settings.auto_start_brain,
                restart_brain: true,
            });
            true
        } else {
            false
        }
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
        let mut popover = PopoverWindow::create(tray.anchor_rect(), theme)?;
        let mut settings_dialog =
            ShellDialogWindow::create("Freefall Settings", SETTINGS_W as u32, SETTINGS_H as u32, theme, false)?;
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
        let mut voice = VoiceController::new(
            WasapiCapture::new(),
            playback.clone(),
            WinRtSpeechTts::new(playback.clone()),
        );
        sync_tts_choice(&mut voice, &bridge.settings);

        let (ui_to_session, cmd_rx) = mpsc::channel::<UiToSession>();
        let (session_to_ui_tx, session_to_ui_rx) = mpsc::channel::<SessionToUi>();
        let (confirm_reply_tx, confirm_reply_rx) = mpsc::channel::<(String, bool)>();
        let cancel_confirm = Arc::new(AtomicBool::new(false));

        let worker_handle = spawn_session_worker(SessionWorkerArgs {
            brain_url: bridge.settings.brain_url.clone(),
            auto_start_brain: bridge.settings.auto_start_brain,
            mode: bridge.settings.mode,
            drive_consent: bridge.settings.drive_consent,
            cmd_rx,
            ui_tx: session_to_ui_tx,
            confirm_reply_rx,
            cancel_confirm: cancel_confirm.clone(),
            playback,
        });

        let mut command_bar_text = String::new();
        let mut popover_ask_text = String::new();
        let mut api_key_draft = String::new();
        let mut dialog_key_focus = ActiveDialogKeyFocus::None;
        let mut settings_section: usize = 3;
        let mut openai_key_saved = has_provider_api_key("OPENAI_API_KEY");
        let initial_ob_step = bridge
            .settings
            .onboarding_step
            .as_deref()
            .and_then(OnboardingStep::from_key)
            .unwrap_or(OnboardingStep::Agent);
        let mut onboarding_flow = OnboardingFlow::new(initial_ob_step);
        let mut session_status = SessionStatus::Connecting;
        let mut voice_out_level = 0.0_f32;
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
                    if msg.message == WM_TRAY_ICON {
                        let event = (msg.lParam.0 & 0xFFFF) as u32;
                        if event == WM_LBUTTONUP {
                            popover.toggle();
                        } else if event == WM_RBUTTONUP {
                            let mut pt = POINT::default();
                            let _ = GetCursorPos(&mut pt);
                            if let Some(action) = tray.show_context_menu(
                                pt,
                                bridge.live_active,
                                bridge.settings.mode,
                                bridge.settings.drive_consent,
                            ) {
                                match action {
                                    TrayMenuAction::OpenCommandBar => command_bar.toggle(),
                                    TrayMenuAction::ToggleLive => {
                                        bridge.live_active = !bridge.live_active;
                                        if bridge.live_active {
                                            if let Ok(acts) = voice.start_live(bridge.settings.tts_enabled) {
                                                dispatch_voice_actions(acts, &ui_to_session);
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
                                        let _ = draw_panel.handle_escape(&mut bridge.draw);
                                    }
                                    TrayMenuAction::OpenSettings => {
                                        openai_key_saved = has_provider_api_key("OPENAI_API_KEY");
                                        settings_dialog.show();
                                    }
                                    TrayMenuAction::Quit => running = false,
                                    TrayMenuAction::OpenHistory | TrayMenuAction::CheckUpdates => {
                                        popover.show();
                                    }
                                }
                            }
                        }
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

            // 1. Drain live events from the background Brain WebSocket session thread.
            while let Ok(ev) = session_to_ui_rx.try_recv() {
                match ev {
                    SessionToUi::Status(st) => {
                        session_status = st;
                    }
                    SessionToUi::ClientEvent(ce) => {
                        if let ClientEvent::Say(ref text) = ce {
                            let _ = voice.on_say(text);
                        }
                        bridge.on_client_event(&ce, now, now_epoch, &[]);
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

            // 3. Push-to-Talk hold/release edge detection (`Ctrl+Space`).
            match ptt_watcher.poll() {
                PttTransition::Pressed => {
                    if let Ok(acts) = voice.on_ptt_press() {
                        dispatch_voice_actions(acts, &ui_to_session);
                        bridge.buddy.set_state(BuddyState::Listening, None, now);
                    }
                }
                PttTransition::Released => {
                    let acts = voice.on_ptt_release();
                    dispatch_voice_actions(acts, &ui_to_session);
                    bridge.buddy.set_state(BuddyState::Thinking, None, now);
                }
                PttTransition::Unchanged => {}
            }
            let audio_actions = voice.poll_capture(dt as f32);
            dispatch_voice_actions(audio_actions, &ui_to_session);

            // 4. Process CommandBarWindow interactive events.
            for ev in command_bar.drain_events() {
                match ev {
                    ShellWindowEvent::LeftDown { x, y } => {
                        let layout = command_bar.layout();
                        if layout.mic_btn.contains(x, y) {
                            if voice.capture.is_running() {
                                let acts = voice.on_ptt_release();
                                dispatch_voice_actions(acts, &ui_to_session);
                                bridge.buddy.set_state(BuddyState::Thinking, None, now);
                            } else if let Ok(acts) = voice.on_ptt_press() {
                                dispatch_voice_actions(acts, &ui_to_session);
                                bridge.buddy.set_state(BuddyState::Listening, None, now);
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
                            popover.toggle();
                        } else if layout.input.contains(x, y) {
                            command_bar.focus();
                        } else {
                            command_bar.begin_drag();
                        }
                    }
                    ShellWindowEvent::Char(ch) => match apply_text_char(&mut command_bar_text, ch) {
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
                    },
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
                            openai_key_saved = has_provider_api_key("OPENAI_API_KEY");
                            settings_dialog.show();
                        } else if layout.ask_mic_btn.contains(x, y) {
                            if voice.capture.is_running() {
                                let acts = voice.on_ptt_release();
                                dispatch_voice_actions(acts, &ui_to_session);
                                bridge.buddy.set_state(BuddyState::Thinking, None, now);
                            } else if let Ok(acts) = voice.on_ptt_press() {
                                dispatch_voice_actions(acts, &ui_to_session);
                                bridge.buddy.set_state(BuddyState::Listening, None, now);
                            }
                        } else if layout.ask_field.contains(x, y) {
                            popover.focus();
                        } else if layout.live_switch.contains(x, y) {
                            bridge.live_active = !bridge.live_active;
                            if bridge.live_active {
                                if let Ok(acts) = voice.start_live(bridge.settings.tts_enabled) {
                                    dispatch_voice_actions(acts, &ui_to_session);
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
                            popover.show();
                        } else {
                            // Check 4 mode segments.
                            let modes = [Mode::DryRun, Mode::Background, Mode::Drive, Mode::Guide];
                            for (i, &m) in modes.iter().enumerate() {
                                if layout.mode_segments[i].contains(x, y) {
                                    if m == Mode::Drive && !bridge.settings.drive_consent {
                                        openai_key_saved = has_provider_api_key("OPENAI_API_KEY");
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
                            // Check Answer card dismiss/copy buttons.
                            if let Some(card) = layout.answer_card {
                                let ans_hits = PopoverAnswerHitAreas::from_card(card);
                                if ans_hits.dismiss_btn.contains(x, y) {
                                    bridge.last_answer = None;
                                } else if ans_hits.copy_btn.contains(x, y)
                                    && let Some(ans) = &bridge.last_answer
                                {
                                    let _ = clipboard_set_text(ans);
                                }
                            }
                        }
                    }
                    ShellWindowEvent::Char(ch) => match apply_text_char(&mut popover_ask_text, ch) {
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
                    },
                    ShellWindowEvent::CloseRequested => popover.hide(),
                    ShellWindowEvent::KeyDown { .. } | ShellWindowEvent::Moved { .. } => {}
                }
            }

            // 6. Process Settings dialog interactive events.
            for ev in settings_dialog.drain_events() {
                match ev {
                    ShellWindowEvent::LeftDown { x, y } => {
                        if settings_hits.close_btn.contains(x, y) {
                            dialog_key_focus = ActiveDialogKeyFocus::None;
                            settings_dialog.hide();
                        } else if settings_hits.drive_toggle.contains(x, y) {
                            bridge.settings.drive_consent = !bridge.settings.drive_consent;
                            if !bridge.settings.drive_consent && bridge.settings.mode == Mode::Drive {
                                bridge.settings.mode = Mode::DryRun;
                            }
                            save_settings(&bridge.settings);
                            let _ = ui_to_session.send(UiToSession::SetMode {
                                mode: bridge.settings.mode,
                                drive_consent: bridge.settings.drive_consent,
                            });
                        } else if settings_hits.autostart_toggle.contains(x, y) {
                            let next = !bridge.settings.open_at_login;
                            let exe = std::env::current_exe().unwrap_or_default();
                            if set_open_at_login(next, &exe).is_ok() {
                                bridge.settings.open_at_login = next;
                                save_settings(&bridge.settings);
                            }
                        } else if settings_hits.key_input.contains(x, y) {
                            dialog_key_focus = ActiveDialogKeyFocus::Settings;
                        } else if settings_hits.save_key_btn.contains(x, y) {
                            let _ = save_api_key_and_restart(
                                &mut api_key_draft,
                                &mut openai_key_saved,
                                &bridge.settings,
                                &ui_to_session,
                            );
                        } else {
                            let speeds = [FlightSpeed::Slow, FlightSpeed::Normal, FlightSpeed::Fast];
                            for (i, &spd) in speeds.iter().enumerate() {
                                if settings_hits.speed_segments[i].contains(x, y) {
                                    bridge.settings.speed = spd;
                                    bridge.buddy.speed = spd;
                                    save_settings(&bridge.settings);
                                    break;
                                }
                            }
                            for (i, nav_rect) in settings_hits.nav_items.iter().enumerate() {
                                if nav_rect.contains(x, y) {
                                    settings_section = i;
                                    break;
                                }
                            }
                        }
                    }
                    ShellWindowEvent::Char(ch) => match apply_text_char(&mut api_key_draft, ch) {
                        Some(true) => {
                            let _ = save_api_key_and_restart(
                                &mut api_key_draft,
                                &mut openai_key_saved,
                                &bridge.settings,
                                &ui_to_session,
                            );
                        }
                        Some(false) => {
                            if api_key_draft.is_empty() {
                                dialog_key_focus = ActiveDialogKeyFocus::None;
                                settings_dialog.hide();
                            } else {
                                api_key_draft.clear();
                            }
                        }
                        None => {
                            dialog_key_focus = ActiveDialogKeyFocus::Settings;
                        }
                    },
                    ShellWindowEvent::CloseRequested => {
                        dialog_key_focus = ActiveDialogKeyFocus::None;
                        settings_dialog.hide();
                    }
                    ShellWindowEvent::KeyDown { .. } | ShellWindowEvent::Moved { .. } => {}
                }
            }

            // 7. Process Onboarding dialog interactive events.
            for ev in onboarding_dialog.drain_events() {
                match ev {
                    ShellWindowEvent::LeftDown { x, y } => {
                        if onboarding_hits.key_input.contains(x, y) {
                            dialog_key_focus = ActiveDialogKeyFocus::Onboarding;
                        } else if onboarding_hits.save_key_btn.contains(x, y) {
                            let _ = save_api_key_and_restart(
                                &mut api_key_draft,
                                &mut openai_key_saved,
                                &bridge.settings,
                                &ui_to_session,
                            );
                        } else if onboarding_hits.back_btn.contains(x, y) {
                            onboarding_flow.back();
                            bridge.settings.onboarding_step = Some(onboarding_flow.step().key().to_string());
                            save_settings(&bridge.settings);
                        } else if onboarding_hits.skip_btn.contains(x, y) {
                            // "Skip / Use Demo" closes onboarding and persists completion.
                            bridge.settings.onboarding_step = None;
                            save_settings(&bridge.settings);
                            dialog_key_focus = ActiveDialogKeyFocus::None;
                            onboarding_dialog.hide();
                        } else if onboarding_hits.primary_btn.contains(x, y) {
                            if !api_key_draft.trim().is_empty() {
                                let _ = save_api_key_and_restart(
                                    &mut api_key_draft,
                                    &mut openai_key_saved,
                                    &bridge.settings,
                                    &ui_to_session,
                                );
                            }
                            let facts = OnboardingFacts::new(true, true);
                            onboarding_flow.next(facts);
                            if onboarding_flow.is_finished() {
                                bridge.settings.onboarding_step = None;
                                dialog_key_focus = ActiveDialogKeyFocus::None;
                                onboarding_dialog.hide();
                            } else {
                                bridge.settings.onboarding_step = Some(onboarding_flow.step().key().to_string());
                            }
                            save_settings(&bridge.settings);
                        }
                    }
                    ShellWindowEvent::Char(ch) => match apply_text_char(&mut api_key_draft, ch) {
                        Some(true) => {
                            let _ = save_api_key_and_restart(
                                &mut api_key_draft,
                                &mut openai_key_saved,
                                &bridge.settings,
                                &ui_to_session,
                            );
                        }
                        Some(false) => {
                            if api_key_draft.is_empty() {
                                dialog_key_focus = ActiveDialogKeyFocus::None;
                                onboarding_dialog.hide();
                            } else {
                                api_key_draft.clear();
                            }
                        }
                        None => {
                            dialog_key_focus = ActiveDialogKeyFocus::Onboarding;
                        }
                    },
                    ShellWindowEvent::CloseRequested => {
                        bridge.settings.onboarding_step = None;
                        save_settings(&bridge.settings);
                        dialog_key_focus = ActiveDialogKeyFocus::None;
                        onboarding_dialog.hide();
                    }
                    ShellWindowEvent::KeyDown { .. } | ShellWindowEvent::Moved { .. } => {}
                }
            }

            // 8. Process OverlayPanel click & key events (preserving ConfirmPill security invariants).
            let overlay_origin = overlay.bounds();
            for ev in overlay.drain_events() {
                match ev {
                    OverlayWindowEvent::LeftDown { x, y, extra_info } => {
                        let sx = x + overlay_origin.x;
                        let sy = y + overlay_origin.y;
                        if let Some(action) =
                            overlay.handle_click_with_extra(sx, sy, extra_info, &mut bridge.buddy, now, false)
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

            // 9. Process DrawPanel click & Esc events.
            let draw_origin = draw_panel.bounds();
            for ev in draw_panel.drain_events() {
                match ev {
                    DrawWindowEvent::LeftDown { x, y } => {
                        let _ = draw_panel.handle_left_click(
                            &mut bridge.draw,
                            f64::from(x + draw_origin.x),
                            f64::from(y + draw_origin.y),
                            now,
                        );
                    }
                    DrawWindowEvent::RightDown { x, y } => {
                        let pt = POINT {
                            x: (x + draw_origin.x) as i32,
                            y: (y + draw_origin.y) as i32,
                        };
                        let _ = draw_panel.show_context_menu(&mut bridge.draw, pt, now);
                    }
                    DrawWindowEvent::KeyDown { vk } if vk == VK_ESCAPE_U16 => {
                        let _ = draw_panel.handle_escape(&mut bridge.draw);
                    }
                    DrawWindowEvent::KeyDown { .. } => {}
                }
            }

            // 10. Update pointer position for cursor-following and dynamic hit-testing.
            let mut cursor = POINT::default();
            // SAFETY: queries current screen pointer coordinates.
            unsafe {
                let _ = GetCursorPos(&mut cursor);
            }
            let effective_audio_level = voice.active_level().max(voice_out_level);
            bridge
                .buddy
                .set_cursor(Point2D::new(f64::from(cursor.x), f64::from(cursor.y)));
            bridge.buddy.tick(now, dt, f64::from(effective_audio_level));
            bridge.draw.prune_expired(now);

            overlay.update_hit_test(cursor.x as f32, cursor.y as f32, &mut bridge.buddy, now);
            draw_panel.update_hover(&bridge.draw, f64::from(cursor.x), f64::from(cursor.y), now);

            let frame = bridge.buddy.frame(now, f64::from(overlay.bounds().w));
            let is_active = !matches!(frame.state, BuddyState::Idle);
            let _ = tray.set_active(&ctx, theme, is_active);
            let _ = overlay.render(&ctx, &frame, theme);
            let _ = draw_panel.render(&ctx, &bridge.draw, now, theme);

            if command_bar.is_visible() {
                let cb_state = CommandBarVisualState {
                    input_text: command_bar_text.clone(),
                    mode: bridge.settings.mode,
                    listening: matches!(frame.state, BuddyState::Listening),
                    active: is_active,
                    audio_level: effective_audio_level,
                    time_secs: now as f32,
                };
                let _ = command_bar.render(&ctx, &cb_state, bridge.settings.command_bar_pos, theme);
            }

            if popover.is_visible() {
                let status_label = match &session_status {
                    SessionStatus::Connecting => "Connecting to brain…".into(),
                    SessionStatus::Reconnecting(_) => "Reconnecting…".into(),
                    SessionStatus::Connected => frame.label_text.clone().unwrap_or_else(|| "Ready".into()),
                };
                let pop_state = PopoverVisualState {
                    status_label,
                    privacy_banner: None,
                    ask_text: popover_ask_text.clone(),
                    hotkey_ptt: bridge.settings.hotkey_ptt.clone(),
                    live_on: bridge.live_active,
                    mode: bridge.settings.mode,
                    drive_consent: bridge.settings.drive_consent,
                    answer_text: bridge.last_answer.clone(),
                    active_task: bridge.tasks.active.clone(),
                    recent_tasks: bridge.tasks.recent(3).to_vec(),
                };
                let _ = popover.render(&ctx, tray.anchor_rect(), &pop_state, theme);
            }

            if settings_dialog.is_visible() {
                let st_state = SettingsVisualState {
                    active_section: settings_section,
                    settings: bridge.settings.clone(),
                    openai_key_saved,
                };
                let _ = settings_dialog.render_settings_interactive(
                    &ctx,
                    &st_state,
                    &api_key_draft,
                    dialog_key_focus == ActiveDialogKeyFocus::Settings,
                    theme,
                );
            }

            if onboarding_dialog.is_visible() {
                let ob_state = OnboardingVisualState {
                    step: onboarding_flow.step(),
                    provider_name: bridge.settings.provider.preset().display_name.to_string(),
                    model_name: bridge.settings.model.clone(),
                    data_recipient: bridge.settings.provider.preset().data_recipient.to_string(),
                    has_saved_key: openai_key_saved,
                    permissions: [true, true, true],
                    hotkey_ptt: bridge.settings.hotkey_ptt.clone(),
                };
                let _ = onboarding_dialog.render_onboarding_interactive(
                    &ctx,
                    &ob_state,
                    &api_key_draft,
                    dialog_key_focus == ActiveDialogKeyFocus::Onboarding,
                    theme,
                );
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
