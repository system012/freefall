//! Real Win32 E2E UI interaction & HiDPI integration tests.
//!
//! Runs on `windows-latest` in CI, exercising real Win32 HWNDs, `SendMessageW` / `PostMessageW`,
//! Per-Monitor DPI v2 client-rect math, System Tray v4 click deduplication, Popover rendering,
//! idle cursor non-following, and WASAPI microphone probing.

#![cfg(windows)]

use freefall_client_core::protocol::Mode;
use freefall_windows::ui::layout::{ONBOARDING_H, ONBOARDING_W, Rect, SETTINGS_H, SETTINGS_W};
use freefall_windows::ui::{AppSettings, BuddyModel, BuddyState, Point2D, ThemeConfig};
use freefall_windows::voice::WINDOWS_MIC_PRIVACY_URI;
use freefall_windows::win;
use freefall_windows::win::audio::{check_mic_privacy_policy, probe_microphone_detail};
use freefall_windows::win::d2d::{D2dContext, PopoverVisualState};
use freefall_windows::win::shell_win::{
    CommandBarWindow, OnboardingHitAreas, PopoverWindow, SettingsHitAreas, ShellDialogWindow, ShellWindowEvent,
    primary_monitor_dpi, primary_work_area_dips, scale_dip_to_px, window_dpi,
};
use freefall_windows::win::tray::{TrayIcon, WM_TRAY_ICON};
use windows::Win32::Foundation::{LPARAM, RECT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetClientRect, GetWindowRect, MSG, PM_REMOVE, PeekMessageW, PostMessageW, SendMessageW,
    TranslateMessage, WM_CONTEXTMENU, WM_LBUTTONDOWN, WM_LBUTTONUP,
};

const NIN_SELECT_LPARAM: isize = 0x0400;

fn pack_lparam(x: i32, y: i32) -> LPARAM {
    let lx = (x as i16 as u16) as usize;
    let ly = ((y as i16 as u16) as usize) << 16;
    LPARAM((lx | ly) as isize)
}

fn assert_click_hits_rect(dialog: &ShellDialogWindow, dpi: f32, target: Rect, label: &str) {
    let dip_x = target.x + target.w * 0.5;
    let dip_y = target.y + target.h * 0.5;
    let px = scale_dip_to_px(dip_x, dpi);
    let py = scale_dip_to_px(dip_y, dpi);
    // Drain any prior events before sending the synthetic click.
    let _ = dialog.drain_events();
    // SAFETY: sends WM_LBUTTONDOWN directly to our owned Win32 HWND.
    unsafe {
        let _ = SendMessageW(
            dialog.hwnd(),
            WM_LBUTTONDOWN,
            Some(WPARAM(1)),
            Some(pack_lparam(px, py)),
        );
    }
    let events = dialog.drain_events();
    let hit = events.into_iter().find_map(|ev| match ev {
        ShellWindowEvent::LeftDown { x, y } => Some((x, y)),
        _ => None,
    });
    let (got_x, got_y) = hit.unwrap_or_else(|| panic!("{label}: expected LeftDown event"));
    assert!(
        target.contains(got_x, got_y),
        "{label}: DIP ({got_x:.2}, {got_y:.2}) did not land inside {target:?} (dpi={dpi})"
    );
}

#[test]
fn test_hidpi_dialog_client_rect_and_click_hit_testing() {
    win::init().expect("win::init");
    let theme = ThemeConfig::default();

    let settings = ShellDialogWindow::create(
        "Freefall Settings Test",
        SETTINGS_W as u32,
        SETTINGS_H as u32,
        theme,
        false,
    )
    .expect("create settings dialog");
    let s_dpi = window_dpi(settings.hwnd());
    let mut s_rc = RECT::default();
    // SAFETY: queries exact client rect of our owned Settings dialog HWND.
    unsafe {
        GetClientRect(settings.hwnd(), &mut s_rc).expect("GetClientRect settings");
    }
    let exp_sw = scale_dip_to_px(SETTINGS_W, s_dpi);
    let exp_sh = scale_dip_to_px(SETTINGS_H, s_dpi);
    assert!(
        ((s_rc.right - s_rc.left) - exp_sw).abs() <= 1 && ((s_rc.bottom - s_rc.top) - exp_sh).abs() <= 1,
        "Settings client rect {}x{} != expected {exp_sw}x{exp_sh} at dpi={s_dpi}",
        s_rc.right - s_rc.left,
        s_rc.bottom - s_rc.top
    );

    let s_hits = SettingsHitAreas::compute();
    let pane = &s_hits.pane;
    for (name, rect) in [
        ("voice_test_reply_btn", pane.voice_test_reply_btn),
        ("voice_refresh_mic_btn", pane.voice_refresh_mic_btn),
        ("voice_allow_mic_btn", pane.voice_allow_mic_btn),
        ("voice_test_mic_btn", pane.voice_test_mic_btn),
        ("gen_follow_cursor_toggle", pane.gen_follow_cursor_toggle),
        ("models_save_key_btn", pane.models_save_key_btn),
        ("close_btn", pane.close_btn),
    ] {
        assert_click_hits_rect(&settings, s_dpi, rect, name);
    }

    let onboarding = ShellDialogWindow::create(
        "Freefall Onboarding Test",
        ONBOARDING_W as u32,
        ONBOARDING_H as u32,
        theme,
        false,
    )
    .expect("create onboarding dialog");
    let o_dpi = window_dpi(onboarding.hwnd());
    let mut o_rc = RECT::default();
    // SAFETY: queries exact client rect of our owned Onboarding dialog HWND.
    unsafe {
        GetClientRect(onboarding.hwnd(), &mut o_rc).expect("GetClientRect onboarding");
    }
    let exp_ow = scale_dip_to_px(ONBOARDING_W, o_dpi);
    let exp_oh = scale_dip_to_px(ONBOARDING_H, o_dpi);
    assert!(
        ((o_rc.right - o_rc.left) - exp_ow).abs() <= 1 && ((o_rc.bottom - o_rc.top) - exp_oh).abs() <= 1,
        "Onboarding client rect {}x{} != expected {exp_ow}x{exp_oh} at dpi={o_dpi}",
        o_rc.right - o_rc.left,
        o_rc.bottom - o_rc.top
    );

    let o_hits = OnboardingHitAreas::compute();
    for (name, rect) in [
        ("onboarding_allow_mic_btn", o_hits.onboarding_allow_mic_btn),
        ("onboarding_refresh_perms_btn", o_hits.onboarding_refresh_perms_btn),
        ("disclosure_checkbox", o_hits.disclosure_checkbox),
    ] {
        assert_click_hits_rect(&onboarding, o_dpi, rect, name);
    }
}

#[test]
fn test_tray_icon_send_and_post_messages_toggle_popover() {
    win::init().expect("win::init");
    let theme = ThemeConfig::default();
    let ctx = D2dContext::new().expect("D2dContext::new");
    let cmd_bar = CommandBarWindow::create(None, theme).expect("CommandBarWindow::create");
    let tray = TrayIcon::install(cmd_bar.hwnd(), &ctx, theme, false).ok();
    let init_dpi = primary_monitor_dpi();
    let anchor = tray.as_ref().map(|t| t.anchor_rect_dips(init_dpi)).unwrap_or_else(|| {
        let work = primary_work_area_dips(init_dpi);
        Rect::new(work.right() - 48.0, work.bottom() - 24.0, 24.0, 24.0)
    });
    let mut popover = PopoverWindow::create(anchor, theme).expect("PopoverWindow::create");

    // Clear initial events.
    let _ = cmd_bar.drain_events();

    // 1. SendMessageW with NIN_SELECT -> exactly 1 TrayLeftClick.
    // SAFETY: dispatches WM_TRAY_ICON to our owned CommandBar HWND.
    unsafe {
        let _ = SendMessageW(
            cmd_bar.hwnd(),
            WM_TRAY_ICON,
            Some(WPARAM(0)),
            Some(LPARAM(NIN_SELECT_LPARAM)),
        );
    }
    let send_events = cmd_bar.drain_events();
    let send_left_clicks = send_events
        .iter()
        .filter(|e| matches!(e, ShellWindowEvent::TrayLeftClick))
        .count();
    assert_eq!(
        send_left_clicks, 1,
        "SendMessageW(NIN_SELECT) must emit 1 TrayLeftClick"
    );

    // 2. PostMessageW pair (WM_LBUTTONUP + NIN_SELECT) in same tick -> still exactly 1 TrayLeftClick (zero double-toggle).
    // SAFETY: posts WM_TRAY_ICON pair and pumps the thread message queue.
    unsafe {
        let _ = PostMessageW(
            Some(cmd_bar.hwnd()),
            WM_TRAY_ICON,
            WPARAM(0),
            LPARAM(WM_LBUTTONUP as isize),
        );
        let _ = PostMessageW(Some(cmd_bar.hwnd()), WM_TRAY_ICON, WPARAM(0), LPARAM(NIN_SELECT_LPARAM));
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, Some(cmd_bar.hwnd()), 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    let post_events = cmd_bar.drain_events();
    let post_left_clicks = post_events
        .iter()
        .filter(|e| matches!(e, ShellWindowEvent::TrayLeftClick))
        .count();
    assert_eq!(
        post_left_clicks, 1,
        "PostMessageW(WM_LBUTTONUP + NIN_SELECT) must emit exactly 1 TrayLeftClick (no double-toggle)"
    );

    // 3. Render-before-show PopoverWindow and verify it is visible and on-screen.
    let pop_state = PopoverVisualState {
        status_label: "Ready".into(),
        privacy_banner: Some("Sharing Full screen with OpenAI".into()),
        ask_text: String::new(),
        hotkey_ptt: "Ctrl+Space".into(),
        listening: false,
        audio_level: 0.0,
        time_secs: 0.0,
        listening_secs: 0.0,
        live_on: false,
        mode: Mode::Guide,
        drive_consent: false,
        answer_text: None,
        active_task: None,
        recent_tasks: Vec::new(),
    };
    let pop_anchor = tray
        .as_ref()
        .map(|t| t.anchor_rect_dips(popover.dpi()))
        .unwrap_or(anchor);
    popover
        .render(&ctx, pop_anchor, &pop_state, theme)
        .expect("popover.render");
    popover.show();
    assert!(popover.is_visible(), "PopoverWindow must be visible after show()");

    let mut wrc = RECT::default();
    // SAFETY: queries screen bounds of our owned PopoverWindow HWND.
    unsafe {
        GetWindowRect(popover.hwnd(), &mut wrc).expect("GetWindowRect popover");
    }
    assert!(
        wrc.right > wrc.left && wrc.bottom > wrc.top,
        "PopoverWindow GetWindowRect must have positive on-screen dimensions: {wrc:?}"
    );

    // 4. Right-click WM_CONTEXTMENU -> TrayRightClick.
    // SAFETY: dispatches WM_TRAY_ICON(WM_CONTEXTMENU) to our owned CommandBar HWND.
    unsafe {
        let _ = SendMessageW(
            cmd_bar.hwnd(),
            WM_TRAY_ICON,
            Some(WPARAM(((200usize) << 16) | 120usize)),
            Some(LPARAM(WM_CONTEXTMENU as isize)),
        );
    }
    let right_events = cmd_bar.drain_events();
    assert!(
        right_events
            .iter()
            .any(|e| matches!(e, ShellWindowEvent::TrayRightClick { x: 120, y: 200 })),
        "WM_CONTEXTMENU must emit ShellWindowEvent::TrayRightClick {{ x: 120, y: 200 }}, got {right_events:?}"
    );
}

#[test]
fn test_follow_cursor_off_by_default_and_idle_overlay_hidden() {
    let defaults = AppSettings::default();
    assert!(!defaults.follow_cursor, "follow_cursor must default to false");

    let migrated = AppSettings::from_json_str(r#"{"follow_cursor": true}"#).expect("migrate v0 settings");
    assert!(
        !migrated.follow_cursor,
        "legacy v0 settings with follow_cursor: true must migrate to false"
    );

    let origin = Point2D::new(300.0, 200.0);
    let mut buddy = BuddyModel::new(origin, 0.0);
    buddy.follow_cursor = defaults.follow_cursor;
    buddy.set_state(BuddyState::Idle, None, 0.0);

    for (step, (cx, cy)) in [(50.0, 50.0), (600.0, 400.0), (1200.0, 750.0), (1800.0, 1000.0)]
        .into_iter()
        .enumerate()
    {
        let t = (step + 1) as f64 * 0.1;
        buddy.set_cursor(Point2D::new(cx, cy));
        buddy.tick(t, 0.1, 0.0);
        let frame = buddy.frame(t, 1920.0);
        assert!(
            !frame.visible,
            "BuddyModel must stay hidden while Idle with follow_cursor=false (step {step})"
        );
        assert!(
            (frame.center.x - origin.x).abs() < 1e-3 && (frame.center.y - origin.y).abs() < 1e-3,
            "BuddyModel must stay stationary while Idle with follow_cursor=false: got {:?}, expected {:?}",
            frame.center,
            origin
        );
    }
}

#[test]
fn test_microphone_probe_and_privacy_uri_on_windows() {
    win::init().expect("win::init");
    let _policy = check_mic_privacy_policy();
    let report = probe_microphone_detail();
    assert!(
        !report.summary.trim().is_empty(),
        "probe_microphone_detail() must return a non-empty summary"
    );
    assert_eq!(WINDOWS_MIC_PRIVACY_URI, "ms-settings:privacy-microphone");
}

#[test]
fn test_popover_idle_vs_listening_pixels_and_left_up_events() {
    use freefall_windows::ui::layout::{POPOVER_W, PopoverContentFlags, layout_popover};
    use freefall_windows::ui::theme::Palette;
    use freefall_windows::win::d2d::{draw_popover, read_wic_bitmap_bgra};

    win::init().expect("win::init");
    let ctx = D2dContext::new().expect("D2dContext::new");
    let theme = ThemeConfig::default();
    let palette = Palette::for_config(theme);

    let render_popover_bgra = |listening: bool, level: f32| -> Vec<u8> {
        let state = PopoverVisualState {
            status_label: if listening { "Listening".into() } else { "Ready".into() },
            privacy_banner: Some("Sharing Full screen with OpenAI".into()),
            ask_text: String::new(),
            hotkey_ptt: "Ctrl+Space".into(),
            listening,
            audio_level: level,
            time_secs: 0.42,
            listening_secs: if listening { 1.4 } else { 0.0 },
            live_on: false,
            mode: Mode::DryRun,
            drive_consent: false,
            answer_text: None,
            active_task: None,
            recent_tasks: Vec::new(),
        };
        let layout = layout_popover(
            Rect::new(0.0, 0.0, 1920.0, 1040.0),
            Rect::new(1700.0, 1040.0, 24.0, 24.0),
            PopoverContentFlags {
                has_banner: true,
                has_answer: false,
                has_active_task: false,
                recent_count: 0,
            },
        );
        let w = POPOVER_W as u32;
        let h = layout.window.h.ceil() as u32;
        let (bmp, rt) = ctx.create_wic_target(w, h, 96.0).expect("wic target");
        // SAFETY: paired BeginDraw/EndDraw on owned WIC render target.
        unsafe {
            rt.BeginDraw();
            draw_popover(&rt, &ctx.factory, &ctx.dwrite, &layout, &state, &palette).expect("draw_popover");
            rt.EndDraw(None, None).expect("EndDraw");
        }
        let (_, _, pixels) = read_wic_bitmap_bgra(&bmp).expect("read_wic_bitmap_bgra");
        pixels
    };

    let idle_px = render_popover_bgra(false, 0.0);
    let listening_px = render_popover_bgra(true, 0.58);
    assert_eq!(idle_px.len(), listening_px.len());
    let changed_pixels = idle_px
        .chunks_exact(4)
        .zip(listening_px.chunks_exact(4))
        .filter(|(a, b)| a != b)
        .count();
    assert!(
        changed_pixels > 400,
        "Popover idle vs listening must visibly change mic button, waveform, meter, and status pill (changed_pixels={changed_pixels})"
    );

    // Verify real Win32 WM_LBUTTONDOWN + WM_LBUTTONUP emit paired LeftDown + LeftUp DIP events.
    let work = primary_work_area_dips(primary_monitor_dpi());
    let anchor = Rect::new(work.right() - 40.0, work.bottom(), 24.0, 24.0);
    let popover = PopoverWindow::create(anchor, theme).expect("PopoverWindow::create");
    let dpi = window_dpi(popover.hwnd());
    let px = scale_dip_to_px(30.0, dpi);
    let py = scale_dip_to_px(100.0, dpi);
    let _ = popover.drain_events();
    // SAFETY: sends WM_LBUTTONDOWN and WM_LBUTTONUP to our owned PopoverWindow HWND.
    unsafe {
        let _ = SendMessageW(
            popover.hwnd(),
            WM_LBUTTONDOWN,
            Some(WPARAM(1)),
            Some(pack_lparam(px, py)),
        );
        let _ = SendMessageW(popover.hwnd(), WM_LBUTTONUP, Some(WPARAM(0)), Some(pack_lparam(px, py)));
    }
    let evs = popover.drain_events();
    assert!(
        evs.iter().any(|e| matches!(e, ShellWindowEvent::LeftDown { .. })),
        "expected LeftDown in {evs:?}"
    );
    assert!(
        evs.iter().any(|e| matches!(e, ShellWindowEvent::LeftUp { .. })),
        "expected LeftUp in {evs:?}"
    );
}

#[test]
fn test_command_bar_pill_has_transparent_corners_and_no_dwm_rect_backdrop() {
    use freefall_windows::ui::layout::{COMMAND_BAR_H, COMMAND_BAR_W, layout_command_bar};
    use freefall_windows::ui::theme::Palette;
    use freefall_windows::win::d2d::{CommandBarVisualState, draw_command_bar, read_wic_bitmap_bgra};
    use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;
    use windows::Win32::Graphics::Dwm::{
        DWM_SYSTEMBACKDROP_TYPE, DWM_WINDOW_CORNER_PREFERENCE, DWMNCRENDERINGPOLICY, DWMNCRP_DISABLED, DWMSBT_NONE,
        DWMWA_NCRENDERING_POLICY, DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
        DwmGetWindowAttribute,
    };

    win::init().expect("win::init");
    let theme = ThemeConfig {
        mode: freefall_windows::ui::ThemeMode::Dark,
        ..Default::default()
    };

    // 1. Real Win32 CommandBarWindow must NOT have rectangular Win11 Acrylic backdrop or 8px DWM rounding.
    let bar = CommandBarWindow::create(None, theme).expect("CommandBarWindow::create");
    // SAFETY: querying DWM attributes on our owned CommandBarWindow HWND.
    unsafe {
        let mut sb = DWM_SYSTEMBACKDROP_TYPE(99);
        if DwmGetWindowAttribute(
            bar.hwnd(),
            DWMWA_SYSTEMBACKDROP_TYPE,
            (&raw mut sb).cast(),
            std::mem::size_of::<DWM_SYSTEMBACKDROP_TYPE>() as u32,
        )
        .is_ok()
        {
            assert_eq!(
                sb, DWMSBT_NONE,
                "CommandBarWindow must disable DWM system backdrop so no gray rectangle appears behind pill corners"
            );
        }

        let mut corner = DWM_WINDOW_CORNER_PREFERENCE(99);
        if DwmGetWindowAttribute(
            bar.hwnd(),
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw mut corner).cast(),
            std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        )
        .is_ok()
        {
            assert_eq!(
                corner, DWMWCP_DONOTROUND,
                "CommandBarWindow must disable DWM 8px corner rounding on its per-pixel-alpha HWND"
            );
        }

        let mut ncrp = DWMNCRENDERINGPOLICY(99);
        if DwmGetWindowAttribute(
            bar.hwnd(),
            DWMWA_NCRENDERING_POLICY,
            (&raw mut ncrp).cast(),
            std::mem::size_of::<DWMNCRENDERINGPOLICY>() as u32,
        )
        .is_ok()
        {
            assert_eq!(
                ncrp, DWMNCRP_DISABLED,
                "CommandBarWindow must disable DWM non-client frame rendering"
            );
        }
    }

    // 2. Direct2D per-pixel-alpha render must leave all 4 outer corners strictly transparent (alpha == 0)
    //    while the pill interior is opaque enough (>= 230/255) to float cleanly without DWM Acrylic.
    let ctx = D2dContext::new().expect("D2dContext::new");
    let palette = Palette::for_config(theme);
    let layout = layout_command_bar(
        Rect::new(0.0, 0.0, COMMAND_BAR_W, COMMAND_BAR_H),
        Some((0.0, 0.0)),
        false,
    );
    let state = CommandBarVisualState {
        input_text: String::new(),
        mode: Mode::DryRun,
        listening: false,
        active: false,
        audio_level: 0.0,
        time_secs: 0.0,
    };
    let w = COMMAND_BAR_W as u32;
    let h = COMMAND_BAR_H as u32;
    let (bmp, rt) = ctx.create_wic_target(w, h, 96.0).expect("wic target");
    // SAFETY: paired BeginDraw/EndDraw with transparent clear matching CommandBarWindow::render.
    unsafe {
        rt.BeginDraw();
        rt.Clear(Some(&D2D1_COLOR_F {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        }));
        draw_command_bar(&rt, &ctx.dwrite, &layout, &state, &palette).expect("draw_command_bar");
        rt.EndDraw(None, None).expect("EndDraw");
    }
    let (bw, bh, pixels) = read_wic_bitmap_bgra(&bmp).expect("read_wic_bitmap_bgra");
    let alpha_at = |x: u32, y: u32| -> u8 { pixels[((y * bw + x) * 4 + 3) as usize] };

    for (cx, cy) in [(0, 0), (bw - 1, 0), (0, bh - 1), (bw - 1, bh - 1), (2, 2), (bw - 3, 2)] {
        assert_eq!(
            alpha_at(cx, cy),
            0,
            "outer corner ({cx}, {cy}) must be 100% transparent (alpha == 0)"
        );
    }
    let center_alpha = alpha_at(bw / 2, bh / 2);
    assert!(
        center_alpha >= 230,
        "pill interior must stay crisp and opaque without DWM Acrylic (got alpha={center_alpha})"
    );
}
