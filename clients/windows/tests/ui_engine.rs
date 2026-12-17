//! Comprehensive tests for the OS-neutral Skydive-style Windows UI engine (`ui::*`).

use freefall_client_core::lines::{DrawCommand, DrawShape, DrawSpec};
use freefall_client_core::protocol::{ConfirmRequest, Mode, TaskUpdated};
use freefall_client_core::safety::EVENT_TAG;
use freefall_client_core::serde_json::json;
use freefall_client_core::session::{ClientEvent, ClientStateKind};

use freefall_windows::ui::app_state::{
    AppSettings, CaptureScopeSetting, ClockBreakdown, DayGroup, PointerTolerance, SETTINGS_VERSION, SttEngine,
    TaskBook, TrayClickKind, TtsEngine, UiBridge, classify_tray_event, dpi_scale, format_brain_launch_options,
    px_to_dip as app_px_to_dip, scale_dip_to_px,
};
use freefall_windows::ui::buddy::{
    APPROVE_SETTLE_SECS, AUTO_RESET_SECS, BuddyModel, BuddyState, ConfirmKeyAction, ConfirmRejectReason, REST_OFFSET,
    SpeechBubbleKind, VK_ESCAPE, VK_RETURN,
};
use freefall_windows::ui::draw::{
    DEFAULT_LIFETIME_SECS, DrawBoard, DrawError, FADE_OUT_SECS, MAX_ACTIVE_DRAWINGS, MAX_KEPT_DRAWINGS,
    check_secure_overlap, sf_to_segoe_icon, strip_markdown_links,
};
use freefall_windows::ui::flight::{Flight, FlightSpeed, RIPPLE_DELAY_SECS, TRAIL_COUNT, ease_in_out_cubic};
use freefall_windows::ui::layout::{
    COMMAND_BAR_H, COMMAND_BAR_W, CONFIRM_PILL_H, HISTORY_H, HISTORY_LIST_W, HISTORY_W, LABEL_PILL_H, ONBOARDING_H,
    ONBOARDING_W, POPOVER_W, PopoverContentFlags, Rect, SETTINGS_H, SETTINGS_NAV_W, SETTINGS_W, layout_command_bar,
    layout_confirm_pill, layout_history, layout_label_pill, layout_onboarding, layout_popover, layout_settings,
};
use freefall_windows::ui::onboarding::{
    OnboardingFacts, OnboardingFlow, OnboardingStep, PermissionFocus, ProviderId, is_refused_private_app,
};
use freefall_windows::ui::theme::{
    Color, Palette, Point2D, Spring1D, Spring2D, SpringPreset, ThemeConfig, ThemeMode, dip_to_px, px_to_dip,
};

// ------------------------------------------------------------------ 1. Theme & WCAG AA

#[test]
fn wcag_aa_contrast_verified_across_light_dark_and_high_contrast() {
    for mode in [ThemeMode::Light, ThemeMode::Dark] {
        for high_contrast in [false, true] {
            let p = Palette::for_config(ThemeConfig {
                mode,
                high_contrast,
                reduce_motion: false,
                solid_fallback: false,
            });

            // Primary CTA white text on `action` >= 4.5:1.
            assert!(
                Color::WHITE.contrast_ratio(p.action) >= 4.5,
                "mode={mode:?} hc={high_contrast}: white on action"
            );
            // Primary & secondary text on `surface` >= 4.5:1.
            assert!(
                p.ink.contrast_ratio(p.surface) >= 4.5,
                "mode={mode:?} hc={high_contrast}: ink on surface"
            );
            assert!(
                p.ink2.contrast_ratio(p.surface) >= 4.5,
                "mode={mode:?} hc={high_contrast}: ink2 on surface"
            );
            // Accent text on `surface` and `card_on` >= 4.5:1.
            assert!(
                p.accent_text.contrast_ratio(p.surface) >= 4.5,
                "mode={mode:?} hc={high_contrast}: accent_text on surface"
            );
            assert!(
                p.accent_text.contrast_ratio(p.card_on) >= 4.5,
                "mode={mode:?} hc={high_contrast}: accent_text on card_on"
            );
            // Landed text on `surface` >= 4.5:1.
            assert!(
                p.landed_text.contrast_ratio(p.surface) >= 4.5,
                "mode={mode:?} hc={high_contrast}: landed_text on surface"
            );

            if high_contrast {
                assert_eq!(p.material_tint, p.surface);
                assert!((p.hairline_strong.a - 0.35).abs() < 1e-5);
            }
        }
    }

    // Solid fallback forces opaque surface tint.
    let solid = Palette::for_config(ThemeConfig {
        mode: ThemeMode::Dark,
        high_contrast: false,
        reduce_motion: false,
        solid_fallback: true,
    });
    assert_eq!(solid.material_tint, solid.surface);
}

#[test]
fn all_spring_presets_converge_and_clamp_large_dt() {
    for preset in [
        SpringPreset::Follow,
        SpringPreset::Snappy,
        SpringPreset::Buddy,
        SpringPreset::Soft,
        SpringPreset::Pop,
    ] {
        let mut s = Spring1D::new(0.0, preset);
        s.target = 100.0;
        // Large stall dt (10.0s) is clamped to 0.05s and never diverges.
        s.step(10.0);
        assert!(s.pos.is_finite() && s.vel.is_finite());
        for _ in 0..300 {
            s.step(1.0 / 60.0);
        }
        assert!(
            s.is_settled(0.1),
            "preset {preset:?} did not settle: pos={}, vel={}",
            s.pos,
            s.vel
        );
    }

    let mut s2 = Spring2D::new(Point2D::ZERO, SpringPreset::Follow);
    s2.set_target(Point2D::new(50.0, -30.0));
    for _ in 0..240 {
        s2.step(1.0 / 120.0);
    }
    assert!(s2.is_settled(0.1));
}

#[test]
fn dpi_scaling_across_1x_1_5x_and_2x() {
    for (dpi, scale) in [(96.0_f32, 1.0_f32), (144.0, 1.5), (192.0, 2.0)] {
        assert!((dip_to_px(100.0, dpi) - 100.0 * scale).abs() < 1e-4);
        assert!((px_to_dip(dip_to_px(42.0, dpi), dpi) - 42.0).abs() < 1e-4);
    }
}

// ------------------------------------------------------------------ 2. Flight Arc Physics

#[test]
fn flight_arc_bezier_tilt_scale_trail_ripple_and_reduce_motion() {
    let start = Point2D::new(100.0, 400.0);
    let end = Point2D::new(700.0, 400.0);
    let slow = Flight::new(start, end, 0.0, FlightSpeed::Slow, false);
    let normal = Flight::new(start, end, 0.0, FlightSpeed::Normal, false);
    let fast = Flight::new(start, end, 0.0, FlightSpeed::Fast, false);

    assert!(slow.duration > normal.duration && normal.duration > fast.duration);
    assert!((slow.duration * 0.65 - normal.duration).abs() < 1e-9);
    assert!((fast.duration * 1.6 - normal.duration).abs() < 1e-9);

    // Control point lifts upward (smaller Y in screen coordinates).
    assert!(normal.control.y < start.y);
    assert!(((start.y - normal.control.y) - 110.0).abs() < 1e-6);

    // Endpoints & midpoint scale/tilt.
    let s0 = normal.sample(0.0);
    assert!((s0.pos.x - start.x).abs() < 1e-6 && (s0.pos.y - start.y).abs() < 1e-6);
    assert_eq!(s0.scale, 1.0);
    assert!(!s0.landed);

    let mid_t = normal.duration * 0.5;
    let sm = normal.sample(mid_t);
    assert!((sm.scale - 1.12).abs() < 1e-6, "peak scale is 1.12 at u=0.5");
    assert!((-40.0..=40.0).contains(&sm.tilt_deg));
    assert!(sm.pos.y < start.y, "Bezier arc rises above chord");
    assert!(!sm.trail.is_empty() && sm.trail.len() <= TRAIL_COUNT);
    for w in sm.trail.windows(2) {
        assert!(w[0].diameter >= w[1].diameter);
        assert!(w[0].alpha >= w[1].alpha);
    }

    // Landing ripple at T + 0.05..T + 0.65.
    let sr = normal.sample(normal.duration + RIPPLE_DELAY_SECS + 0.3);
    let ripple = sr.ripple.expect("ripple active 0.3s after T+0.05");
    assert!((ripple.scale - 1.0).abs() < 1e-6);
    assert!((ripple.alpha - 0.35).abs() < 1e-4);
    assert!(normal.is_complete(normal.duration + 0.7));

    // Reduce motion snaps immediately with no trail or ripple.
    let rm = Flight::new(start, end, 1.0, FlightSpeed::Normal, true);
    let s_rm = rm.sample(1.01);
    assert_eq!(s_rm.pos, end);
    assert_eq!(s_rm.tilt_deg, 0.0);
    assert_eq!(s_rm.scale, 1.0);
    assert!(s_rm.trail.is_empty());
    assert!(s_rm.ripple.is_none());
    assert!((ease_in_out_cubic(0.5) - 0.5).abs() < 1e-9);
}

// ------------------------------------------------------------------ 3. Buddy & ConfirmPill Security

#[test]
fn buddy_state_machine_animations_and_auto_reset() {
    let mut b = BuddyModel::new(Point2D::new(100.0, 100.0), 0.0);
    b.follow_cursor = true;

    // Idle cursor follow with (24, 20) rest offset.
    b.set_cursor(Point2D::new(300.0, 200.0));
    for i in 1..=180 {
        b.tick(i as f64 / 60.0, 1.0 / 60.0, 0.0);
    }
    let pos = b.position();
    assert!((pos.x - (300.0 + REST_OFFSET.0)).abs() < 1.0);
    assert!((pos.y - (200.0 + REST_OFFSET.1)).abs() < 1.0);

    // Idle breathing starts after 2.0 s.
    let f_breath = b.frame(3.8, 1920.0);
    assert!(f_breath.breath_offset_y < 0.0);
    assert!(f_breath.scale > 1.0);

    // Listening audio-reactive smoothing (tau = 0.04 rising vs 0.18 falling).
    b.set_state(BuddyState::Listening, None, 10.0);
    b.tick(10.04, 0.04, 1.0);
    let rising = b.mic_level_smooth();
    assert!(rising > 0.6, "fast attack tau=0.04: got {rising}");
    b.tick(10.08, 0.04, 0.0);
    let falling = b.mic_level_smooth();
    assert!(falling > rising * 0.7, "slower release tau=0.18: got {falling}");
    let f_listen = b.frame(10.08, 1920.0);
    assert!(f_listen.listening_rings[0].is_some() && f_listen.listening_rings[1].is_some());

    // Thinking shimmer.
    b.set_state(BuddyState::Thinking, None, 12.0);
    assert!(b.frame(12.55, 1920.0).shimmer_phase.is_some());

    // Error 3-cycle damped shake + 4.0 s auto-reset.
    b.set_state(BuddyState::Error, Some("Network lost".into()), 20.0);
    assert!(b.frame(20.03, 1920.0).shake_x.abs() > 0.5);
    b.tick(20.0 + AUTO_RESET_SECS, 0.016, 0.0);
    assert_eq!(b.state(), BuddyState::Idle);

    // Done burst + 4.0 s auto-reset.
    b.set_state(BuddyState::Done, None, 30.0);
    assert!(b.frame(30.2, 1920.0).done_burst.is_some());
    b.tick(30.0 + AUTO_RESET_SECS, 0.016, 0.0);
    assert_eq!(b.state(), BuddyState::Idle);

    // SpeechBubble reveal/hold/fade + left-flip near right monitor edge.
    b.say("Hello world from Freefall", 40.0);
    let b_mid = b.frame(40.1, 1920.0).bubble.expect("say visible");
    assert_eq!(b_mid.kind, SpeechBubbleKind::Say);
    assert!(!b_mid.flip_left);
    assert!(b_mid.visible_text.len() < "Hello world from Freefall".len());
    // Flip left when drop center + 264 > monitor_width.
    let b_flip = b.frame(40.5, 350.0).bubble.expect("say flipped");
    assert!(b_flip.flip_left);
    // Expired after reveal + hold + fade.
    assert!(b.frame(50.0, 1920.0).bubble.is_none());
}

#[test]
fn confirm_pill_enforces_settle_event_tag_hover_pause_no_return_and_waiting_exit() {
    let mut b = BuddyModel::default();
    let req = ConfirmRequest {
        confirm_id: "cfm_1".into(),
        cmd_id: Some("cmd_1".into()),
        summary: "Send email".into(),
        countdown_s: 5.0,
    };
    b.request_confirm(req, 100.0);
    assert_eq!(b.state(), BuddyState::Waiting);

    // 1. Hover-pause freezes countdown.
    b.confirm_mut().unwrap().set_hovered(true, 101.0);
    assert!((b.confirm().unwrap().remaining(104.0) - 4.0).abs() < 1e-6);
    assert!(!b.confirm().unwrap().is_expired(120.0));
    b.confirm_mut().unwrap().set_hovered(false, 104.0);
    assert!((b.confirm().unwrap().remaining(105.0) - 3.0).abs() < 1e-6);

    // 2. 0.5 s settle window rejects early approval.
    assert_eq!(
        b.approve_confirm(100.0 + APPROVE_SETTLE_SECS - 0.05, 0, false),
        Err(ConfirmRejectReason::WithinSettleWindow)
    );

    // 3. Injected input (`EVENT_TAG`) rejected.
    assert_eq!(
        b.approve_confirm(101.0, EVENT_TAG, false),
        Err(ConfirmRejectReason::InjectedInput)
    );

    // 4. Executor posting rejected.
    assert_eq!(
        b.approve_confirm(101.0, 0, true),
        Err(ConfirmRejectReason::ExecutorPosting)
    );

    // 5. Return key NEVER approves.
    assert_eq!(
        b.handle_confirm_key(VK_RETURN, 101.0, 0),
        ConfirmKeyAction::Ignored(ConfirmRejectReason::ReturnKeyForbidden)
    );
    assert_eq!(b.state(), BuddyState::Waiting);

    // 6. Esc cancels and emits confirm.reply { approved: false }.
    assert_eq!(b.handle_confirm_key(VK_ESCAPE, 101.0, 0), ConfirmKeyAction::Cancel);
    assert_eq!(b.state(), BuddyState::Idle);
    let replies = b.drain_confirm_replies();
    assert_eq!(replies.len(), 1);
    assert!(!replies[0].approved && replies[0].confirm_id == "cfm_1");

    // 7. Leaving Waiting for any non-Working state auto-emits confirm.reply { approved: false }.
    b.request_confirm(
        ConfirmRequest {
            confirm_id: "cfm_2".into(),
            cmd_id: None,
            summary: "Delete file".into(),
            countdown_s: 5.0,
        },
        200.0,
    );
    b.set_state(BuddyState::Paused, None, 200.2);
    let replies = b.drain_confirm_replies();
    assert_eq!(replies.len(), 1);
    assert!(!replies[0].approved && replies[0].confirm_id == "cfm_2");

    // 8. Valid approval after settle window succeeds and transitions to Working.
    b.request_confirm(
        ConfirmRequest {
            confirm_id: "cfm_3".into(),
            cmd_id: None,
            summary: "Submit form".into(),
            countdown_s: 5.0,
        },
        300.0,
    );
    let reply = b.approve_confirm(300.6, 0, false).expect("valid approval");
    assert!(reply.approved && reply.confirm_id == "cfm_3");
    assert_eq!(b.state(), BuddyState::Working);
}

// ------------------------------------------------------------------ 4. DrawBoard

#[test]
fn draw_board_caps_lifetime_password_rejection_and_hit_testing() {
    let palette = Palette::light();
    let mut board = DrawBoard::new();

    // Password/secure field overlap rejection -> "draw_secure_field".
    let pw_rect = Rect::new(200.0, 200.0, 180.0, 32.0);
    assert_eq!(
        check_secure_overlap(Rect::new(190.0, 190.0, 40.0, 40.0), &[pw_rect]),
        Err(DrawError::SecureFieldOverlap)
    );
    let mut pw_box = DrawSpec::new(DrawShape::Box);
    pw_box.nums = vec![190, 190, 50, 50];
    let err = board
        .add_command(&DrawCommand::Shape(pw_box), 0.0, None, Some(1), &[pw_rect], &palette)
        .unwrap_err();
    assert_eq!(err.code(), "draw_secure_field");

    // Refused icons (apple.logo).
    assert_eq!(sf_to_segoe_icon("apple.logo"), Err(DrawError::RefusedIcon));
    assert!(sf_to_segoe_icon("checkmark").unwrap().is_some());

    // Markdown link stripping.
    assert_eq!(
        strip_markdown_links("Click [here](https://evil.example) or https://phish.test now"),
        "Click here or  now"
    );

    // Hit-testing: Card, Close-X (18x18 upper-left), and stroked Box band.
    let mut box_spec = DrawSpec::new(DrawShape::Box);
    box_spec.id = Some("b1".into());
    box_spec.nums = vec![50, 50, 100, 80];
    box_spec.width = Some(4);
    board
        .add_command(&DrawCommand::Shape(box_spec), 1.0, None, Some(42), &[], &palette)
        .unwrap();

    // Interior of stroked box is click-through!
    assert!(board.should_be_click_through(100.0, 90.0, 1.5));
    // Edge of stroked box is hit-testable!
    let edge_hit = board.hit_test(50.0, 90.0, 1.5).expect("box stroke hit");
    assert_eq!(edge_hit.id, "b1");
    assert!(!edge_hit.on_close_button);
    // Upper-left 18x18 close button hit!
    let close_hit = board.hit_test(48.0, 48.0, 1.5).expect("close button hit");
    assert!(close_hit.on_close_button);

    // Fade out during last 0.8 s of 6.0 s lifetime.
    let item = &board.items()[0];
    assert_eq!(item.opacity_at(1.0 + DEFAULT_LIFETIME_SECS - FADE_OUT_SECS), 1.0);
    assert!(item.opacity_at(1.0 + DEFAULT_LIFETIME_SECS - FADE_OUT_SECS * 0.5) < 0.6);
    assert_eq!(item.opacity_at(1.0 + DEFAULT_LIFETIME_SECS + 0.01), 0.0);

    // Dismiss & window dismiss payloads.
    let ev = board.dismiss("b1").expect("dismissed");
    assert_eq!(ev.to_json(), json!({"kind": "dismissed", "id": "b1", "by": "user"}));

    // Kept cap (8) & active cap (24).
    for i in 0..MAX_KEPT_DRAWINGS {
        let mut s = DrawSpec::new(DrawShape::Step);
        s.nums = vec![10 + i as i64 * 30, 10];
        s.keep = true;
        board
            .add_command(&DrawCommand::Shape(s), 10.0, None, Some(7), &[], &palette)
            .unwrap();
    }
    let mut extra_kept = DrawSpec::new(DrawShape::Step);
    extra_kept.nums = vec![400, 10];
    extra_kept.keep = true;
    assert_eq!(
        board
            .add_command(&DrawCommand::Shape(extra_kept), 10.0, None, Some(7), &[], &palette)
            .unwrap_err()
            .code(),
        "draw_limit"
    );

    // Fill remaining up to 24 active.
    for i in MAX_KEPT_DRAWINGS..MAX_ACTIVE_DRAWINGS {
        let mut s = DrawSpec::new(DrawShape::Step);
        s.nums = vec![10 + i as i64 * 30, 60];
        board
            .add_command(&DrawCommand::Shape(s), 10.0, None, Some(9), &[], &palette)
            .unwrap();
    }
    let mut over = DrawSpec::new(DrawShape::Step);
    over.nums = vec![500, 100];
    assert_eq!(
        board
            .add_command(&DrawCommand::Shape(over), 10.0, None, Some(9), &[], &palette)
            .unwrap_err(),
        DrawError::LimitReached
    );

    let win7 = board.dismiss_window(7);
    assert_eq!(win7.len(), MAX_KEPT_DRAWINGS);
    let cleared = board.clear_all();
    assert_eq!(cleared.to_json(), json!({"kind": "cleared", "by": "user"}));
    assert!(board.is_empty());
}

// ------------------------------------------------------------------ 5. Layout Engine (1x / 1.5x / 2x DPI)

#[test]
fn layout_rects_and_clamping_across_dpi_scales() {
    let monitor = Rect::new(0.0, 0.0, 1920.0, 1040.0);

    // Command bar centered at top + 16 DIP, clamped when dragged off-screen.
    let bar = layout_command_bar(monitor, None, true);
    assert_eq!(bar.window.w, COMMAND_BAR_W);
    assert_eq!(bar.window.h, COMMAND_BAR_H);
    assert_eq!(bar.window.y, 16.0);
    assert!(bar.stop_btn.is_some());
    let clamped_bar = layout_command_bar(monitor, Some((-100.0, 5000.0)), false);
    assert_eq!(clamped_bar.window.x, 0.0);
    assert_eq!(clamped_bar.window.bottom(), monitor.bottom());
    assert!(clamped_bar.stop_btn.is_none());

    // Popover anchored above tray icon.
    let tray = Rect::new(1820.0, 1040.0, 24.0, 40.0);
    let pop = layout_popover(
        monitor,
        tray,
        PopoverContentFlags {
            has_banner: true,
            has_answer: true,
            has_active_task: true,
            recent_count: 3,
        },
    );
    assert_eq!(pop.window.w, POPOVER_W);
    assert!(pop.window.right() <= monitor.right());
    assert!(pop.window.bottom() <= monitor.bottom());
    assert_eq!(pop.recent_rows.len(), 3);

    // ConfirmPill & LabelPill clamped near bottom-right corner.
    let corner = Point2D::new(1910.0, 1030.0);
    let c_pill = layout_confirm_pill(corner, monitor, 140.0);
    assert_eq!(c_pill.pill.h, CONFIRM_PILL_H);
    assert!(c_pill.pill.right() <= monitor.right() && c_pill.pill.bottom() <= monitor.bottom());

    let l_pill = layout_label_pill(corner, monitor, 80.0);
    assert_eq!(l_pill.pill.h, LABEL_PILL_H);
    assert!(l_pill.pill.right() <= monitor.right() && l_pill.pill.bottom() <= monitor.bottom());

    // Onboarding, Settings, History exact dimensions + DPI scaling.
    let ob = layout_onboarding(160.0);
    assert_eq!((ob.window.w, ob.window.h), (ONBOARDING_W, ONBOARDING_H));

    let set = layout_settings();
    assert_eq!(
        (set.window.w, set.window.h, set.nav_rail.w),
        (SETTINGS_W, SETTINGS_H, SETTINGS_NAV_W)
    );

    let hist = layout_history([0.1, 0.1, 0.4, 0.2, 0.1, 0.1]);
    assert_eq!(
        (hist.window.w, hist.window.h, hist.list_rail.w),
        (HISTORY_W, HISTORY_H, HISTORY_LIST_W)
    );
    let seg_sum: f32 = hist.clock_segments.iter().map(|r| r.w).sum();
    assert!((seg_sum - hist.clock_bar.w).abs() < 1e-3);

    // Verify 1x, 1.5x, 2x physical pixel conversion.
    for (dpi, factor) in [(96.0, 1.0), (144.0, 1.5), (192.0, 2.0)] {
        let px = bar.window.to_px(dpi);
        assert!((px.w - COMMAND_BAR_W * factor).abs() < 1e-3);
        assert!((px.h - COMMAND_BAR_H * factor).abs() < 1e-3);
    }
}

// ------------------------------------------------------------------ 6. Onboarding & Disclosure Gate

#[test]
fn onboarding_enforces_disclosure_gate_and_presets() {
    let mut flow = OnboardingFlow::default();
    let no_consent = OnboardingFacts::new(false, false);
    let with_consent = OnboardingFacts::new(true, false);

    // Skip on Agent lands on Share (the disclosure gate), NEVER past it.
    assert!(flow.can_skip());
    assert!(flow.skip(no_consent));
    assert_eq!(flow.step(), OnboardingStep::Share);
    assert!(!flow.can_skip(), "Share gate cannot be skipped");
    assert!(!flow.next(no_consent), "Cannot leave Share without consent");
    assert!(!flow.may_send(no_consent));

    // Consent granted + permissions already granted skips Permissions straight to Voice.
    let all_granted = OnboardingFacts::new(true, true);
    assert!(flow.next(all_granted));
    assert_eq!(flow.step(), OnboardingStep::Voice);
    assert!(flow.seen().contains(&OnboardingStep::Permissions));
    assert!(flow.may_send(all_granted));

    // Resume without consent stops at Share even if saved at Voice.
    let resumed = OnboardingFlow::resume(Some("voice"), no_consent);
    assert_eq!(resumed.step(), OnboardingStep::Share);

    // Walking with consent (permissions not yet granted) visits Permissions, Voice, Practice, then finishes.
    let mut manual = OnboardingFlow::default();
    assert!(manual.next(with_consent)); // Share
    assert!(manual.next(with_consent)); // Permissions
    assert_eq!(manual.step(), OnboardingStep::Permissions);
    assert!(!manual.can_skip(), "Permissions gate cannot be skipped");
    assert!(manual.next(with_consent)); // Voice
    assert!(manual.skip(with_consent)); // Practice
    assert_eq!(manual.step(), OnboardingStep::Practice);
    assert!(manual.can_finish(with_consent));
    assert!(manual.next(with_consent)); // Finish
    assert!(manual.is_finished());

    // PermissionFocus rows.
    assert_eq!(
        PermissionFocus::rows(&[true, false, false]),
        vec![
            PermissionFocus::Done,
            PermissionFocus::Current,
            PermissionFocus::Waiting
        ]
    );

    // OpenAI preset defaults & private-app refusal.
    let openai = ProviderId::OpenAi.preset();
    assert_eq!(openai.default_model, "gpt-6-luna");
    assert_eq!(openai.default_stt_model, "gpt-4o-mini-transcribe");
    assert_eq!(openai.default_tts_model, "gpt-4o-mini-tts");
    assert_eq!(ProviderId::ChatGptPlan.preset().default_model, "default");
    assert!(is_refused_private_app("freefall-windows.exe"));
    assert!(is_refused_private_app(
        r"C:\Program Files\WindowsApps\WindowsTerminal.exe"
    ));
    assert!(!is_refused_private_app("notepad.exe"));
}

// ------------------------------------------------------------------ 7. AppSettings, TaskBook, UiBridge

#[test]
fn app_settings_json_roundtrip_taskbook_and_ui_bridge() {
    let settings = AppSettings {
        mode: Mode::Drive,
        drive_consent: true,
        speed: FlightSpeed::Fast,
        stt_engine: SttEngine::LocalWhisper,
        tts_enabled: true,
        tts_engine: TtsEngine::OpenAi,
        tts_rate: 1.25,
        provider: ProviderId::OpenAi,
        capture_scope: CaptureScopeSetting::PrivateApp("notepad.exe".into()),
        command_bar_pos: Some((120.0, 24.0)),
        pointer_tolerance: PointerTolerance::Generous,
        ..AppSettings::default()
    };
    let json_text = settings.to_json_string();
    let parsed = AppSettings::from_json_str(&json_text).expect("valid settings json");
    assert_eq!(parsed, settings);

    // Drive mode without consent is downgraded to DryRun on load.
    let unsafe_json = r#"{"mode":"drive","drive_consent":false}"#;
    let safe = AppSettings::from_json_str(unsafe_json).unwrap();
    assert_eq!(safe.mode, Mode::DryRun);

    // 6-clock telemetry + TaskBook Today/Yesterday/Earlier grouping.
    let clocks = ClockBreakdown {
        see_ms: 100,
        send_ms: 50,
        think_ms: 500,
        act_ms: 150,
        app_ms: 100,
        check_ms: 100,
        waited_ms: 200,
    };
    assert_eq!(clocks.total_active_ms(), 1000);
    assert_eq!(clocks.total_ms(), 1200);
    assert!((clocks.fractions()[2] - 0.5).abs() < 1e-6);

    let now = 10 * 86_400 + 3600;
    let mut book = TaskBook::new();
    book.upsert_from_protocol(
        &TaskUpdated {
            task_id: json!("t1"),
            state: "done".into(),
            title: "Open Notepad".into(),
        },
        Mode::Guide,
        now,
    );
    book.upsert_from_protocol(
        &TaskUpdated {
            task_id: json!("t2"),
            state: "done".into(),
            title: "Check Mail".into(),
        },
        Mode::Guide,
        now - 86_400,
    );
    book.upsert_from_protocol(
        &TaskUpdated {
            task_id: json!("t3"),
            state: "done".into(),
            title: "Old Notepad note".into(),
        },
        Mode::Guide,
        now - 3 * 86_400,
    );
    let hits = book.search("notepad", now);
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].0, DayGroup::Earlier);
    assert_eq!(hits[1].0, DayGroup::Today);

    // UiBridge drives BuddyModel, DrawBoard, and TaskBook from ClientEvents.
    let mut bridge = UiBridge::default();
    bridge.on_client_event(&ClientEvent::StateChanged(ClientStateKind::Thinking), 1.0, now, &[]);
    assert_eq!(bridge.buddy.state(), BuddyState::Thinking);

    bridge.on_client_event(&ClientEvent::Say("All set!".into()), 1.5, now, &[]);
    assert_eq!(bridge.last_answer.as_deref(), Some("All set!"));
    assert!(bridge.buddy.frame(1.6, 1920.0).bubble.is_some());

    let mut step = DrawSpec::new(DrawShape::Step);
    step.nums = vec![80, 80];
    bridge.on_client_event(&ClientEvent::Draw(DrawCommand::Shape(step)), 2.0, now, &[]);
    assert_eq!(bridge.draw.len(), 1);
}

#[test]
fn settings_default_follow_cursor_is_false_and_migrates_v0_to_v1() {
    let defaults = AppSettings::default();
    assert!(!defaults.follow_cursor);
    assert_eq!(defaults.settings_version, SETTINGS_VERSION);

    // Legacy v0 settings (no settings_version) with follow_cursor: true migrate once to false.
    let v0_json = r#"{"follow_cursor": true, "mode": "guide"}"#;
    let migrated = AppSettings::from_json_str(v0_json).expect("v0 json");
    assert!(!migrated.follow_cursor);
    assert_eq!(migrated.settings_version, SETTINGS_VERSION);
    assert_eq!(migrated.mode, Mode::Guide);

    // Explicit v0 settings_version: 0 also migrates to false.
    let v0_explicit = r#"{"settings_version": 0, "follow_cursor": true}"#;
    let migrated2 = AppSettings::from_json_str(v0_explicit).expect("v0 explicit json");
    assert!(!migrated2.follow_cursor);
    assert_eq!(migrated2.settings_version, SETTINGS_VERSION);

    // v1 settings respect an explicit user opt-in to follow_cursor: true.
    let v1_opt_in = AppSettings {
        follow_cursor: true,
        ..AppSettings::default()
    };
    let roundtrip = AppSettings::from_json_str(&v1_opt_in.to_json_string()).expect("v1 json");
    assert!(roundtrip.follow_cursor);
    assert_eq!(roundtrip.settings_version, SETTINGS_VERSION);
}

#[test]
fn buddy_stays_hidden_and_stationary_while_idle_when_follow_cursor_is_false() {
    let start = Point2D::new(200.0, 200.0);
    let mut b = BuddyModel::new(start, 0.0);
    assert!(!b.follow_cursor);

    // Move hardware cursor across the screen while Idle.
    b.set_cursor(Point2D::new(1400.0, 800.0));
    for i in 1..=120 {
        b.tick(i as f64 / 60.0, 1.0 / 60.0, 0.0);
    }
    assert_eq!(
        b.position(),
        start,
        "must not chase cursor while follow_cursor is false"
    );
    assert!(!b.frame(2.0, 1920.0).visible, "must stay hidden while Idle");

    // Becoming active makes the Drop visible.
    b.set_state(BuddyState::Listening, None, 2.5);
    assert!(b.frame(2.6, 1920.0).visible);

    // Returning to Idle hides it again.
    b.set_state(BuddyState::Idle, None, 3.0);
    assert!(!b.frame(3.1, 1920.0).visible);

    // Speech bubble while Idle makes it visible until expired, then hides again.
    b.say("Done", 4.0);
    assert!(b.frame(4.2, 1920.0).visible);
    assert!(!b.frame(20.0, 1920.0).visible);
}

#[test]
fn dpi_helper_math_across_standard_and_4k_scales() {
    for (dpi, expected_scale) in [(96.0_f32, 1.0_f32), (144.0, 1.5), (192.0, 2.0), (216.0, 2.25)] {
        assert!((dpi_scale(dpi) - expected_scale).abs() < 1e-5);
        let px_w = scale_dip_to_px(700.0, dpi);
        assert_eq!(px_w, (700.0 * expected_scale).round() as i32);
        let back = app_px_to_dip(px_w as f32, dpi);
        assert!((back - 700.0).abs() < 0.5);
    }
    // Never scales below 1.0x even if DPI is invalid/0.
    assert_eq!(dpi_scale(0.0), 1.0);
    assert_eq!(dpi_scale(48.0), 1.0);
}

#[test]
fn tray_event_classification_never_double_fires_under_v4() {
    const NIN_SELECT: isize = 0x0400;
    const NIN_KEYSELECT: isize = 0x0401;
    const WM_CONTEXTMENU: isize = 0x007B;
    const WM_LBUTTONUP: isize = 0x0202;
    const WM_RBUTTONUP: isize = 0x0205;
    const WM_LBUTTONDBLCLK: isize = 0x0203;

    // Semantic v4 events classify cleanly (including with non-zero HIWORD icon ID).
    assert_eq!(classify_tray_event(NIN_SELECT | (1 << 16)), Some(TrayClickKind::Left));
    assert_eq!(classify_tray_event(NIN_KEYSELECT), Some(TrayClickKind::Left));
    assert_eq!(
        classify_tray_event(WM_CONTEXTMENU | (1 << 16)),
        Some(TrayClickKind::Right)
    );

    // Raw mouse-up/double-click messages are ignored under v4 so 1 click = 1 toggle.
    assert_eq!(classify_tray_event(WM_LBUTTONUP), None);
    assert_eq!(classify_tray_event(WM_RBUTTONUP), None);
    assert_eq!(classify_tray_event(WM_LBUTTONDBLCLK), None);
}

#[test]
fn settings_v1_to_v2_migration_and_brain_launch_options() {
    assert_eq!(SETTINGS_VERSION, 2);

    // v1 OpenAI install preserves "gpt-6-luna" and normalizes empty stt/tts.
    let v1_openai = r#"{
        "settings_version": 1,
        "provider": "openai",
        "model": "gpt-6-luna",
        "stt_model": "",
        "tts_model": "   ",
        "follow_cursor": true
    }"#;
    let migrated = AppSettings::from_json_str(v1_openai).expect("v1 openai json");
    assert_eq!(migrated.settings_version, 2);
    assert_eq!(migrated.model, "gpt-6-luna");
    assert_eq!(migrated.stt_model, "gpt-4o-mini-transcribe");
    assert_eq!(migrated.tts_model, "gpt-4o-mini-tts");
    assert!(migrated.follow_cursor, "v1 opt-in preserved on v1->v2 migration");

    // v1 ChatGPT plan install with legacy "gpt-6-luna" upgrades to "default".
    let v1_chatgpt = r#"{"settings_version": 1, "provider": "chatgpt-plan", "model": "gpt-6-luna"}"#;
    let migrated_cg = AppSettings::from_json_str(v1_chatgpt).expect("v1 chatgpt json");
    assert_eq!(migrated_cg.settings_version, 2);
    assert_eq!(migrated_cg.model, "default");

    // Default settings -> valid OpenAI brain launch options with official GPT-6 Luna & Realtime 2.1 slugs.
    let opts = format_brain_launch_options(&AppSettings::default());
    assert_eq!(opts.provider.as_deref(), Some("openai:gpt-6-luna"));
    assert_eq!(opts.decider, None);
    assert_eq!(opts.stt.as_deref(), Some("openai:gpt-4o-mini-transcribe"));
    assert_eq!(opts.live_provider.as_deref(), Some("openai-realtime:gpt-realtime-2.1"));
    assert_eq!(opts.tts.as_deref(), Some("openai:gpt-4o-mini-tts"));

    // LocalWhisper -> whisper-local.
    let local_stt = format_brain_launch_options(&AppSettings {
        stt_engine: SttEngine::LocalWhisper,
        ..AppSettings::default()
    });
    assert_eq!(local_stt.stt.as_deref(), Some("whisper-local"));

    // Demo -> fake:demo.
    let demo = format_brain_launch_options(&AppSettings {
        provider: ProviderId::Demo,
        model: "demo".into(),
        ..AppSettings::default()
    });
    assert_eq!(demo.provider.as_deref(), Some("fake:demo"));

    // ChatGptPlan with empty model -> chatgpt:default.
    let chatgpt = format_brain_launch_options(&AppSettings {
        provider: ProviderId::ChatGptPlan,
        model: "".into(),
        ..AppSettings::default()
    });
    assert_eq!(chatgpt.provider.as_deref(), Some("chatgpt:default"));
    assert_eq!(
        chatgpt.live_provider.as_deref(),
        Some("openai-realtime:gpt-realtime-2.1")
    );

    // Gemini -> gemini-live + custom vendor-prefixed STT/TTS preserved.
    let gemini = format_brain_launch_options(&AppSettings {
        provider: ProviderId::Gemini,
        model: "gemini-2.5-pro".into(),
        stt_model: "groq:whisper-large-v3".into(),
        tts_model: "openai-compatible:kokoro".into(),
        ..AppSettings::default()
    });
    assert_eq!(gemini.provider.as_deref(), Some("gemini:gemini-2.5-pro"));
    assert_eq!(gemini.live_provider.as_deref(), Some("gemini-live:gemini-4-live"));
    assert_eq!(gemini.stt.as_deref(), Some("groq:whisper-large-v3"));
    assert_eq!(gemini.tts.as_deref(), Some("openai-compatible:kokoro"));
}

#[test]
fn brain_idle_listening_label_does_not_show_fake_listening_when_mic_closed() {
    let mut bridge = UiBridge::default();
    let now = 1_765_900_000;

    // On connect, the brain sends label="Listening" meaning idle/ready between tasks.
    // With mic closed and Live off, Buddy must stay Idle (macOS MenuBarActivity parity).
    bridge.on_client_event(&ClientEvent::Label("Listening".into()), 1.0, now, &[]);
    assert_eq!(bridge.buddy.state(), BuddyState::Idle);
    assert!(!bridge.effective_listening(false));
    assert!(bridge.effective_listening(true));

    bridge.on_client_event(&ClientEvent::StateChanged(ClientStateKind::Listening), 1.5, now, &[]);
    assert_eq!(bridge.buddy.state(), BuddyState::Idle);

    // When Live mode turns on, brain "Listening" maps to Listening and effective_listening is true.
    bridge.on_client_event(
        &ClientEvent::LiveState {
            state: "on".into(),
            detail: None,
        },
        2.0,
        now,
        &[],
    );
    bridge.on_client_event(&ClientEvent::Label("Listening".into()), 2.1, now, &[]);
    assert_eq!(bridge.buddy.state(), BuddyState::Listening);
    assert!(bridge.effective_listening(false));

    // Settings JSON persists selected WASAPI microphone_id cleanly.
    let s = AppSettings {
        microphone_id: Some("{0.0.1.00000000}.{usb-mic-1}".into()),
        ..AppSettings::default()
    };
    let parsed = AppSettings::from_json_str(&s.to_json_string()).unwrap();
    assert_eq!(parsed.microphone_id.as_deref(), Some("{0.0.1.00000000}.{usb-mic-1}"));
}
