//! Native Skydive-style Windows 11 GUI application (`freefall-app.exe`).
//!
//! Zero `cmd.exe` console flash in release builds via `#![cfg_attr(..., windows_subsystem = "windows")]`.
//! Supports:
//! - `--version`: prints version and exits 0.
//! - `--smoke-test`: verifies `win::init`, Direct2D+WIC offscreen Drop render, `CredStore`, and `Hotkey` parsing.
//! - `--shots-dir <PATH>`: renders deterministic Direct2D PNG UI snapshots & flight frames into `<PATH>`.
//! - Default GUI launch: initializes per-monitor DPI v2 + COM, ensures bundled brain is running with
//!   Windows Credential Manager keys, loads `%LOCALAPPDATA%\Freefall\settings.json`, creates System Tray,
//!   Command Bar, OverlayPanel, and DrawPanel, wires VoiceController (`Ctrl+Space` PTT, `Ctrl+D` toggle),
//!   and runs a 60fps Win32 message & QPC animation loop.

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
fn settings_path() -> std::path::PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("Freefall").join("settings.json")
}

#[cfg(windows)]
fn load_settings() -> freefall_windows::ui::AppSettings {
    let path = settings_path();
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| freefall_windows::ui::AppSettings::from_json_str(&raw).ok())
        .unwrap_or_default()
}

#[cfg(windows)]
fn save_settings(settings: &freefall_windows::ui::AppSettings) {
    let path = settings_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&path, settings.to_json_string());
}

#[cfg(windows)]
fn qpc_now_secs() -> f64 {
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    let mut freq = 0i64;
    let mut count = 0i64;
    // SAFETY: valid out-pointers for QPC.
    unsafe {
        let _ = QueryPerformanceFrequency(&mut freq);
        let _ = QueryPerformanceCounter(&mut count);
    }
    if freq > 0 { count as f64 / freq as f64 } else { 0.0 }
}

#[cfg(windows)]
fn run_gui() -> Result<(), String> {
    use std::thread;
    use std::time::Duration;

    use freefall_windows::brain;
    use freefall_windows::ui::{BuddyState, Point2D, ThemeConfig, UiBridge};
    use freefall_windows::voice::{HotkeySet, PttTransition, VoiceController};
    use freefall_windows::win;
    use freefall_windows::win::audio::{WasapiCapture, WasapiPlayback, WinRtSpeechTts};
    use freefall_windows::win::d2d::{CommandBarVisualState, D2dContext, PopoverVisualState};
    use freefall_windows::win::draw_win::DrawPanel;
    use freefall_windows::win::hotkeys::{HotkeyEvent, HotkeyManager, PttKeyWatcher};
    use freefall_windows::win::overlay_win::OverlayPanel;
    use freefall_windows::win::shell_win::{CommandBarWindow, PopoverWindow, detect_system_theme_mode};
    use freefall_windows::win::tray::{TrayIcon, TrayMenuAction, WM_TRAY_ICON};
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetCursorPos, MSG, PM_REMOVE, PeekMessageW, TranslateMessage, WM_LBUTTONUP, WM_QUIT,
        WM_RBUTTONUP,
    };

    win::init()?;
    let settings = load_settings();

    // Ensure bundled brain is running with Windows Credential Manager API keys when enabled.
    let _started_brain = if settings.auto_start_brain {
        let exe = std::env::current_exe().unwrap_or_default();
        brain::ensure(&settings.brain_url, &exe, Duration::from_secs(10))
            .ok()
            .flatten()
    } else {
        None
    };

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
    let mut voice = VoiceController::new(WasapiCapture::new(), playback.clone(), WinRtSpeechTts::new(playback));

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
                                        let _ = voice.start_live(bridge.settings.tts_enabled);
                                    } else {
                                        let _ = voice.stop_live();
                                    }
                                }
                                TrayMenuAction::SetMode(m) => {
                                    if m != freefall_client_core::protocol::Mode::Drive || bridge.settings.drive_consent
                                    {
                                        bridge.settings.mode = m;
                                        save_settings(&bridge.settings);
                                    }
                                }
                                TrayMenuAction::ClearDrawings => {
                                    let _ = draw_panel.handle_escape(&mut bridge.draw);
                                }
                                TrayMenuAction::Quit => running = false,
                                TrayMenuAction::OpenHistory
                                | TrayMenuAction::OpenSettings
                                | TrayMenuAction::CheckUpdates => {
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

        // Global hotkey events.
        if let Some(hk) = &hotkeys {
            for ev in hk.drain() {
                match ev {
                    HotkeyEvent::OpenCommandBar => command_bar.toggle(),
                    HotkeyEvent::ToggleVoiceText => {
                        let _ = voice.toggle_voice_typing();
                    }
                }
            }
        }

        // Push-to-Talk hold/release edge detection (`Ctrl+Space`).
        match ptt_watcher.poll() {
            PttTransition::Pressed => {
                if voice.on_ptt_press().is_ok() {
                    bridge.buddy.set_state(BuddyState::Listening, None, now);
                }
            }
            PttTransition::Released => {
                let _ = voice.on_ptt_release();
                bridge.buddy.set_state(BuddyState::Thinking, None, now);
            }
            PttTransition::Unchanged => {}
        }
        let _audio_actions = voice.poll_capture(dt as f32);

        // Update pointer position for cursor-following and dynamic hit-testing.
        let mut cursor = POINT::default();
        // SAFETY: queries current screen pointer coordinates.
        unsafe {
            let _ = GetCursorPos(&mut cursor);
        }
        bridge
            .buddy
            .set_cursor(Point2D::new(f64::from(cursor.x), f64::from(cursor.y)));
        bridge.buddy.tick(now, dt, f64::from(voice.active_level()));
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
                input_text: String::new(),
                mode: bridge.settings.mode,
                listening: matches!(frame.state, BuddyState::Listening),
                active: is_active,
                audio_level: voice.active_level(),
                time_secs: now as f32,
            };
            let _ = command_bar.render(&ctx, &cb_state, bridge.settings.command_bar_pos, theme);
        }

        if popover.is_visible() {
            let pop_state = PopoverVisualState {
                status_label: frame.label_text.clone().unwrap_or_else(|| "Ready".into()),
                privacy_banner: None,
                ask_text: String::new(),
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

        thread::sleep(Duration::from_millis(16));
    }

    save_settings(&bridge.settings);
    Ok(())
}
