//! Deterministic offscreen Direct2D (`IWICBitmap` + DirectWrite + WIC PNG encoder)
//! UI snapshot & flight animation renderer.
//!
//! Works 100% deterministically on headless `windows-latest` CI with zero GPU required.

use std::fs;
use std::path::{Path, PathBuf};

use freefall_client_core::lines::{DrawCommand, DrawShape, DrawSpec};
use freefall_client_core::protocol::{ConfirmRequest, Mode};
use windows::Win32::Graphics::Direct2D::ID2D1RenderTarget;
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
};

use crate::ui::app_state::{AppSettings, ClockBreakdown, StepRecord, StepStatus, TaskRecord, TaskStatus};
use crate::ui::buddy::{BuddyModel, BuddyState};
use crate::ui::draw::DrawBoard;
use crate::ui::flight::FlightSpeed;
use crate::ui::layout::{
    COMMAND_BAR_H, COMMAND_BAR_W, HISTORY_H, HISTORY_W, ONBOARDING_H, ONBOARDING_W, POPOVER_W, PopoverContentFlags,
    Rect, SETTINGS_H, SETTINGS_W, layout_command_bar, layout_confirm_pill, layout_history, layout_label_pill,
    layout_onboarding, layout_popover, layout_settings,
};
use crate::ui::onboarding::OnboardingStep;
use crate::ui::theme::{BASE_DPI, Color, Palette, Point2D, ThemeConfig, ThemeMode, Typography};
use crate::win::d2d::{
    CommandBarVisualState, D2dContext, HistoryVisualState, OnboardingVisualState, PopoverVisualState,
    SettingsVisualState, draw_command_bar, draw_confirm_pill, draw_draw_primitives, draw_drop_shape, draw_history,
    draw_label_pill, draw_onboarding, draw_popover, draw_settings, draw_speech_bubble, draw_text,
    encode_wic_bitmap_png, read_wic_bitmap_bgra, to_d2d_color,
};

/// Metadata & pixel statistics for one rendered PNG snapshot.
#[derive(Debug, Clone)]
pub struct ShotReport {
    pub name: String,
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub bytes: usize,
    pub mean_luminance: f64,
    pub pixel_variance: f64,
}

/// Renders one quick Drop frame offscreen to verify Direct2D + DirectWrite + WIC PNG work.
/// Used by `freefall-app --smoke-test`.
pub fn smoke_render_drop_png() -> Result<Vec<u8>, String> {
    let ctx = D2dContext::new()?;
    let (bitmap, rt) = ctx.create_wic_target(128, 128, BASE_DPI)?;
    let theme = ThemeConfig {
        mode: ThemeMode::Dark,
        ..Default::default()
    };
    let palette = Palette::for_config(theme);
    let mut model = BuddyModel::new(Point2D::new(64.0, 56.0), 0.0);
    model.set_state(BuddyState::Listening, None, 0.0);
    model.tick(0.2, 0.05, 0.75);
    let frame = model.frame(0.2, 128.0);

    // SAFETY: paired BeginDraw/EndDraw.
    unsafe {
        rt.BeginDraw();
        rt.Clear(Some(&to_d2d_color(palette.surface)));
    }
    let res = draw_drop_shape(&rt, &ctx.factory, &ctx.dwrite, &frame, &palette, theme);
    // SAFETY: ends draw batch.
    let end_res = unsafe { rt.EndDraw(None, None) };
    res?;
    end_res.map_err(|e| format!("smoke_render EndDraw: {e}"))?;
    encode_wic_bitmap_png(&ctx.wic, &bitmap)
}

/// Renders the complete deterministic suite of Freefall Windows UI PNG snapshots and
/// 12-frame Bezier flight animation into `out_dir`.
pub fn render_all_shots(out_dir: &Path) -> Result<Vec<ShotReport>, String> {
    fs::create_dir_all(out_dir).map_err(|e| format!("create shots dir {}: {e}", out_dir.display()))?;
    let ctx = D2dContext::new()?;
    let dark = ThemeConfig {
        mode: ThemeMode::Dark,
        ..Default::default()
    };
    let light = ThemeConfig {
        mode: ThemeMode::Light,
        ..Default::default()
    };

    let mut reports = Vec::with_capacity(28);
    reports.push(render_buddy_states(&ctx, out_dir, "buddy_states_dark.png", dark)?);
    reports.push(render_buddy_states(&ctx, out_dir, "buddy_states_light.png", light)?);
    reports.push(render_command_bar_shot(&ctx, out_dir, "command_bar_dark.png", dark)?);
    reports.push(render_command_bar_floating_shot(
        &ctx,
        out_dir,
        "command_bar_floating_dark.png",
        dark,
    )?);
    reports.push(render_command_bar_shot(&ctx, out_dir, "command_bar_light.png", light)?);
    reports.push(render_popover_shot(&ctx, out_dir, "popover_dark.png", dark)?);
    reports.push(render_popover_shot(&ctx, out_dir, "popover_light.png", light)?);
    reports.push(render_confirm_pill_shot(&ctx, out_dir, "confirm_pill_dark.png", dark)?);
    reports.push(render_confirm_pill_shot(
        &ctx,
        out_dir,
        "confirm_pill_light.png",
        light,
    )?);
    reports.push(render_draw_overlay_shot(&ctx, out_dir, "draw_overlay_dark.png", dark)?);
    reports.push(render_onboarding_shot(&ctx, out_dir, "onboarding_dark.png", dark)?);
    reports.push(render_settings_shot(&ctx, out_dir, "settings_dark.png", dark)?);
    reports.push(render_settings_voice_shot(
        &ctx,
        out_dir,
        "settings_voice_dark.png",
        dark,
        BASE_DPI,
    )?);
    reports.push(render_settings_voice_shot(
        &ctx,
        out_dir,
        "settings_hidpi_200_dark.png",
        dark,
        BASE_DPI * 2.0,
    )?);
    reports.push(render_settings_models_shot(
        &ctx,
        out_dir,
        "settings_models_dark.png",
        dark,
    )?);
    reports.push(render_history_shot(&ctx, out_dir, "history_dark.png", dark)?);

    // 12-frame Bezier flight arc + 12-dot trail + landing ripple animation.
    for idx in 0..12 {
        let name = format!("flight_{idx:02}.png");
        reports.push(render_flight_frame(&ctx, out_dir, &name, idx, dark)?);
    }

    Ok(reports)
}

fn finish_and_save<F>(
    ctx: &D2dContext,
    out_dir: &Path,
    name: &str,
    width: u32,
    height: u32,
    bg: Color,
    draw_fn: F,
) -> Result<ShotReport, String>
where
    F: FnOnce(&ID2D1RenderTarget) -> Result<(), String>,
{
    finish_and_save_dpi(ctx, out_dir, name, width, height, BASE_DPI, bg, draw_fn)
}

#[allow(clippy::too_many_arguments)]
fn finish_and_save_dpi<F>(
    ctx: &D2dContext,
    out_dir: &Path,
    name: &str,
    width: u32,
    height: u32,
    dpi: f32,
    bg: Color,
    draw_fn: F,
) -> Result<ShotReport, String>
where
    F: FnOnce(&ID2D1RenderTarget) -> Result<(), String>,
{
    let (bitmap, rt) = ctx.create_wic_target(width, height, dpi)?;
    // SAFETY: paired BeginDraw/EndDraw on offscreen WIC render target.
    unsafe {
        rt.BeginDraw();
        rt.Clear(Some(&to_d2d_color(bg)));
    }
    let res = draw_fn(&rt);
    // SAFETY: finishes D2D draw batch.
    let end_res = unsafe { rt.EndDraw(None, None) };
    res?;
    end_res.map_err(|e| format!("shot {name} EndDraw: {e}"))?;

    let (bw, bh, bgra) = read_wic_bitmap_bgra(&bitmap)?;
    let (mean_luminance, pixel_variance) = compute_luma_stats(&bgra);
    let png = encode_wic_bitmap_png(&ctx.wic, &bitmap)?;
    let path = out_dir.join(name);
    fs::write(&path, &png).map_err(|e| format!("write {}: {e}", path.display()))?;

    Ok(ShotReport {
        name: name.to_string(),
        path,
        width: bw,
        height: bh,
        bytes: png.len(),
        mean_luminance,
        pixel_variance,
    })
}

fn compute_luma_stats(bgra: &[u8]) -> (f64, f64) {
    let n = bgra.len() / 4;
    if n == 0 {
        return (0.0, 0.0);
    }
    let mut sum = 0.0f64;
    let mut sum_sq = 0.0f64;
    for px in bgra.chunks_exact(4) {
        let b = f64::from(px[0]) / 255.0;
        let g = f64::from(px[1]) / 255.0;
        let r = f64::from(px[2]) / 255.0;
        let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        sum += y;
        sum_sq += y * y;
    }
    let mean = sum / n as f64;
    let var = (sum_sq / n as f64 - mean * mean).max(0.0);
    (mean, var)
}

fn render_buddy_states(ctx: &D2dContext, out_dir: &Path, name: &str, theme: ThemeConfig) -> Result<ShotReport, String> {
    let palette = Palette::for_config(theme);
    let (w, h) = (1100u32, 440u32);
    let bg = palette.surface;

    finish_and_save(ctx, out_dir, name, w, h, bg, |rt| {
        draw_text(
            rt,
            &ctx.dwrite,
            "Freefall Companion — 8 States (Direct2D 1.1)",
            Rect::new(18.0, 14.0, 600.0, 26.0),
            Typography::TITLE,
            palette.ink,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;

        let cols = 4usize;
        let cell_w = 260.0f32;
        let cell_h = 180.0f32;
        let states: [(BuddyState, &str); 8] = [
            (BuddyState::Idle, "Idle"),
            (BuddyState::Listening, "Listening"),
            (BuddyState::Thinking, "Thinking"),
            (BuddyState::Working, "Working"),
            (BuddyState::Paused, "Paused"),
            (BuddyState::Waiting, "Waiting"),
            (BuddyState::Error, "Error"),
            (BuddyState::Done, "Done"),
        ];

        for (idx, (st, caption)) in states.iter().enumerate() {
            let col = idx % cols;
            let row = idx / cols;
            let cx = 18.0 + col as f32 * (cell_w + 8.0);
            let cy = 50.0 + row as f32 * (cell_h + 10.0);
            let card = Rect::new(cx, cy, cell_w, cell_h);

            // Card backdrop.
            let card_brush = unsafe {
                rt.CreateSolidColorBrush(&to_d2d_color(palette.surface_sunken), None)
                    .map_err(|e| format!("card brush: {e}"))?
            };
            let rr = crate::win::d2d::to_d2d_rounded(card, 12.0);
            unsafe {
                rt.FillRoundedRectangle(&rr, &card_brush);
            }

            let center = Point2D::new(f64::from(card.x + card.w * 0.5), f64::from(card.y + 56.0));
            let mut model = BuddyModel::new(center, 0.0);
            let sample_t = match st {
                BuddyState::Idle => {
                    model.set_state(BuddyState::Idle, None, 0.0);
                    3.0
                }
                BuddyState::Listening => {
                    model.set_state(BuddyState::Listening, None, 0.0);
                    for step in 0..8 {
                        model.tick(step as f64 * 0.04, 0.04, 0.85);
                    }
                    0.32
                }
                BuddyState::Thinking => {
                    model.set_state(BuddyState::Thinking, None, 0.0);
                    0.55
                }
                BuddyState::Working => {
                    model.set_state(BuddyState::Working, Some("Clicking Search".into()), 0.0);
                    model.fly_to(Point2D::new(center.x + 36.0, center.y - 12.0), 0.0);
                    0.35
                }
                BuddyState::Paused => {
                    model.set_state(BuddyState::Paused, None, 0.0);
                    0.2
                }
                BuddyState::Waiting => {
                    model.request_confirm(
                        ConfirmRequest {
                            confirm_id: "c1".into(),
                            cmd_id: Some("cmd1".into()),
                            summary: "Send email".into(),
                            countdown_s: 5.0,
                        },
                        0.0,
                    );
                    1.2
                }
                BuddyState::Error => {
                    model.set_state(BuddyState::Error, Some("Window closed".into()), 0.0);
                    0.06
                }
                BuddyState::Done => {
                    model.set_state(BuddyState::Done, None, 0.0);
                    0.18
                }
            };

            let frame = model.frame(sample_t, f64::from(w));
            draw_drop_shape(rt, &ctx.factory, &ctx.dwrite, &frame, &palette, theme)?;

            if let Some(confirm) = &frame.confirm {
                let layout = layout_confirm_pill(frame.center, card, 70.0);
                draw_confirm_pill(rt, &ctx.factory, &ctx.dwrite, &layout, confirm, &palette)?;
            } else if let Some(label) = &frame.label_text {
                let layout = layout_label_pill(frame.center, card, (label.len() as f32 * 6.5).clamp(48.0, 120.0));
                draw_label_pill(rt, &ctx.dwrite, &layout, &frame, &palette)?;
            }

            draw_text(
                rt,
                &ctx.dwrite,
                caption,
                Rect::new(card.x, card.bottom() - 24.0, card.w, 20.0),
                Typography::CAPTION,
                palette.ink2,
                DWRITE_TEXT_ALIGNMENT_CENTER,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                false,
            )?;
        }
        Ok(())
    })
}

fn render_command_bar_shot(
    ctx: &D2dContext,
    out_dir: &Path,
    name: &str,
    theme: ThemeConfig,
) -> Result<ShotReport, String> {
    let palette = Palette::for_config(theme);
    let (w, h) = (520u32, 160u32);
    let bg = palette.surface_sunken;

    finish_and_save(ctx, out_dir, name, w, h, bg, |rt| {
        // Row 1: Idle Command Bar.
        let idle_layout = layout_command_bar(
            Rect::new(0.0, 0.0, COMMAND_BAR_W, COMMAND_BAR_H),
            Some((0.0, 0.0)),
            false,
        );
        let idle_state = CommandBarVisualState {
            input_text: String::new(),
            mode: Mode::Guide,
            listening: false,
            active: false,
            audio_level: 0.0,
            time_secs: 0.0,
        };
        crate::win::d2d::set_rt_transform(rt, [1.0, 0.0, 0.0, 1.0, 50.0, 24.0]);
        draw_command_bar(rt, &ctx.dwrite, &idle_layout, &idle_state, &palette)?;

        // Row 2: Active Listening Command Bar with animated 4-bar waveform + Stop button.
        let active_layout = layout_command_bar(
            Rect::new(0.0, 0.0, COMMAND_BAR_W, COMMAND_BAR_H),
            Some((0.0, 0.0)),
            true,
        );
        let active_state = CommandBarVisualState {
            input_text: "Highlight the export button".to_string(),
            mode: Mode::Guide,
            listening: true,
            active: true,
            audio_level: 0.85,
            time_secs: 0.42,
        };
        crate::win::d2d::set_rt_transform(rt, [1.0, 0.0, 0.0, 1.0, 50.0, 90.0]);
        draw_command_bar(rt, &ctx.dwrite, &active_layout, &active_state, &palette)?;
        crate::win::d2d::set_rt_transform(rt, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
        Ok(())
    })
}

/// Renders the idle Command Bar pill at 200% HiDPI floating over a dark-blue Windows desktop
/// background (matching a per-pixel-alpha layered window with DWM backdrop/corners disabled).
fn render_command_bar_floating_shot(
    ctx: &D2dContext,
    out_dir: &Path,
    name: &str,
    theme: ThemeConfig,
) -> Result<ShotReport, String> {
    let palette = Palette::for_config(theme);
    let dpi = BASE_DPI * 2.0;
    let pad_x = 18.0f32;
    let pad_y = 15.0f32;
    let w_dip = COMMAND_BAR_W + pad_x * 2.0;
    let h_dip = COMMAND_BAR_H + pad_y * 2.0;
    let w_px = (w_dip * 2.0).round() as u32;
    let h_px = (h_dip * 2.0).round() as u32;
    let desktop_blue = Color::from_hex(0x06256E);

    finish_and_save_dpi(ctx, out_dir, name, w_px, h_px, dpi, desktop_blue, |rt| {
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
        crate::win::d2d::set_rt_transform(rt, [1.0, 0.0, 0.0, 1.0, pad_x, pad_y]);
        draw_command_bar(rt, &ctx.dwrite, &layout, &state, &palette)?;
        crate::win::d2d::set_rt_transform(rt, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
        Ok(())
    })
}

fn render_popover_shot(ctx: &D2dContext, out_dir: &Path, name: &str, theme: ThemeConfig) -> Result<ShotReport, String> {
    let palette = Palette::for_config(theme);
    let (w, h) = (POPOVER_W as u32, 620u32);
    let bg = palette.surface;

    let state = PopoverVisualState {
        status_label: "Working".into(),
        privacy_banner: Some("Sharing Full screen with OpenAI".into()),
        ask_text: "Export Q4 report to PDF".into(),
        hotkey_ptt: "Ctrl+Space".into(),
        listening: true,
        audio_level: 0.72,
        time_secs: 0.42,
        listening_secs: 1.4,
        live_on: true,
        mode: Mode::Guide,
        drive_consent: false,
        answer_text: Some("I highlighted the Export button in the upper-right toolbar.".into()),
        active_task: Some(TaskRecord {
            id: "t1".into(),
            title: "Export Q4 report to PDF".into(),
            mode: Mode::Guide,
            status: TaskStatus::Running,
            started_at_epoch_s: 1_765_900_000,
            duration_s: 2.4,
            steps: vec![
                StepRecord {
                    label: "Inspect toolbar elements".into(),
                    status: StepStatus::Done,
                    duration_ms: 420,
                    clocks: ClockBreakdown::default(),
                },
                StepRecord {
                    label: "Highlight Export menu".into(),
                    status: StepStatus::Active,
                    duration_ms: 190,
                    clocks: ClockBreakdown::default(),
                },
                StepRecord {
                    label: "Confirm PDF path".into(),
                    status: StepStatus::Todo,
                    duration_ms: 0,
                    clocks: ClockBreakdown::default(),
                },
            ],
            clocks: ClockBreakdown::default(),
            notes: None,
        }),
        recent_tasks: vec![
            TaskRecord {
                id: "t0".into(),
                title: "Summarize release notes".into(),
                mode: Mode::DryRun,
                status: TaskStatus::Done,
                started_at_epoch_s: 1_765_899_000,
                duration_s: 3.1,
                steps: Vec::new(),
                clocks: ClockBreakdown::default(),
                notes: None,
            },
            TaskRecord {
                id: "t_prev".into(),
                title: "Find dark mode toggle".into(),
                mode: Mode::Guide,
                status: TaskStatus::Done,
                started_at_epoch_s: 1_765_890_000,
                duration_s: 1.8,
                steps: Vec::new(),
                clocks: ClockBreakdown::default(),
                notes: None,
            },
        ],
    };

    let flags = PopoverContentFlags {
        has_banner: true,
        has_answer: true,
        has_active_task: true,
        recent_count: state.recent_tasks.len(),
    };
    let mut layout = layout_popover(
        Rect::new(0.0, 0.0, POPOVER_W, 620.0),
        Rect::new(300.0, 610.0, 24.0, 24.0),
        flags,
    );
    layout.window = Rect::new(0.0, 0.0, POPOVER_W, 620.0);

    finish_and_save(ctx, out_dir, name, w, h, bg, |rt| {
        draw_popover(rt, &ctx.factory, &ctx.dwrite, &layout, &state, &palette)
    })
}

fn render_confirm_pill_shot(
    ctx: &D2dContext,
    out_dir: &Path,
    name: &str,
    theme: ThemeConfig,
) -> Result<ShotReport, String> {
    let palette = Palette::for_config(theme);
    let (w, h) = (480u32, 180u32);
    let bg = palette.surface;

    let center = Point2D::new(240.0, 62.0);
    let mut model = BuddyModel::new(center, 0.0);
    model.request_confirm(
        ConfirmRequest {
            confirm_id: "confirm_42".into(),
            cmd_id: Some("cmd_42".into()),
            summary: "Send email to team?".into(),
            countdown_s: 5.0,
        },
        0.0,
    );
    model.say("Ready to send when you are.", 0.0);
    let frame = model.frame(1.4, f64::from(w));

    finish_and_save(ctx, out_dir, name, w, h, bg, |rt| {
        draw_drop_shape(rt, &ctx.factory, &ctx.dwrite, &frame, &palette, theme)?;
        if let Some(confirm) = &frame.confirm {
            let layout = layout_confirm_pill(frame.center, Rect::new(0.0, 0.0, w as f32, h as f32), 148.0);
            draw_confirm_pill(rt, &ctx.factory, &ctx.dwrite, &layout, confirm, &palette)?;
        }
        if let Some(bubble) = &frame.bubble {
            draw_speech_bubble(rt, &ctx.dwrite, frame.center, bubble, &palette)?;
        }
        Ok(())
    })
}

fn make_spec(shape: DrawShape, id: &str, color: &str, nums: Vec<i64>) -> DrawSpec {
    DrawSpec {
        shape,
        nums,
        element: None,
        step: None,
        text: None,
        id: Some(id.into()),
        color: Some(color.into()),
        keep: true,
        icon: None,
        width: None,
        speed: None,
        straight: false,
    }
}

fn render_draw_overlay_shot(
    ctx: &D2dContext,
    out_dir: &Path,
    name: &str,
    theme: ThemeConfig,
) -> Result<ShotReport, String> {
    let palette = Palette::for_config(theme);
    let (w, h) = (960u32, 540u32);
    let bg = palette.surface;

    let mut board = DrawBoard::new();
    let mut arrow = make_spec(DrawShape::Arrow, "a1", "green", vec![345, 160, 400, 165]);
    arrow.width = Some(4);
    let mut step = make_spec(DrawShape::Step, "s1", "orange", vec![80, 90]);
    step.step = Some(1);
    let mut label = make_spec(DrawShape::Label, "l1", "orange", vec![105, 52]);
    label.text = Some("Click Export PDF".into());
    let mut card = make_spec(DrawShape::Card, "k1", "blue", vec![570, 110]);
    card.text = Some("Step 1: Choose Export PDF from the toolbar. Press Esc anytime to clear these guides.".into());

    let cmds = [
        DrawCommand::Shape(make_spec(DrawShape::Box, "b1", "orange", vec![80, 90, 260, 140])),
        DrawCommand::Shape(make_spec(DrawShape::Circle, "c1", "blue", vec![460, 170, 58])),
        DrawCommand::Shape(arrow),
        DrawCommand::Shape(step),
        DrawCommand::Shape(label),
        DrawCommand::Shape(card),
    ];
    for cmd in &cmds {
        let _ = board.add_command(cmd, 0.0, None, None, &[], &palette);
    }

    finish_and_save(ctx, out_dir, name, w, h, bg, |rt| {
        draw_draw_primitives(rt, &ctx.factory, &ctx.dwrite, board.items(), Some("c1"), 0.5, &palette)
    })
}

fn render_onboarding_shot(
    ctx: &D2dContext,
    out_dir: &Path,
    name: &str,
    theme: ThemeConfig,
) -> Result<ShotReport, String> {
    let palette = Palette::for_config(theme);
    let layout = layout_onboarding(110.0);
    let state = OnboardingVisualState {
        step: OnboardingStep::Agent,
        permissions: [true, false, true],
        mic_detail: "Microphone denied in Windows Privacy Settings — click Allow Mic…".to_string(),
        ..Default::default()
    };
    finish_and_save(
        ctx,
        out_dir,
        name,
        ONBOARDING_W as u32,
        ONBOARDING_H as u32,
        palette.surface_ob,
        |rt| draw_onboarding(rt, &ctx.factory, &ctx.dwrite, &layout, &state, &palette),
    )
}

fn render_settings_shot(
    ctx: &D2dContext,
    out_dir: &Path,
    name: &str,
    theme: ThemeConfig,
) -> Result<ShotReport, String> {
    let palette = Palette::for_config(theme);
    let layout = layout_settings();
    let state = SettingsVisualState {
        active_section: 3,
        settings: AppSettings::default(),
        provider_key_saved: true,
        ..Default::default()
    };
    finish_and_save(
        ctx,
        out_dir,
        name,
        SETTINGS_W as u32,
        SETTINGS_H as u32,
        palette.surface,
        |rt| draw_settings(rt, &ctx.dwrite, &layout, &state, &palette),
    )
}

fn render_settings_voice_shot(
    ctx: &D2dContext,
    out_dir: &Path,
    name: &str,
    theme: ThemeConfig,
    dpi: f32,
) -> Result<ShotReport, String> {
    let palette = Palette::for_config(theme);
    let layout = layout_settings();
    let state = SettingsVisualState {
        active_section: 1,
        settings: AppSettings::default(),
        provider_key_saved: true,
        mic_status: "Mic active (peak 42%) — checked #1".to_string(),
        mic_privacy_denied: false,
        mic_level_test: Some(0.42),
        mic_check_counter: 1,
        mic_devices: vec!["USB Studio Microphone".to_string()],
        selected_mic_name: "USB Studio Microphone".to_string(),
        tts_test_status: "Played OpenAI voice (2.3s) — gpt-4o-mini-tts".to_string(),
        ..Default::default()
    };
    let scale = (dpi / BASE_DPI).max(1.0);
    let px_w = (SETTINGS_W * scale).round() as u32;
    let px_h = (SETTINGS_H * scale).round() as u32;
    finish_and_save_dpi(ctx, out_dir, name, px_w, px_h, dpi, palette.surface, |rt| {
        draw_settings(rt, &ctx.dwrite, &layout, &state, &palette)
    })
}

fn render_settings_models_shot(
    ctx: &D2dContext,
    out_dir: &Path,
    name: &str,
    theme: ThemeConfig,
) -> Result<ShotReport, String> {
    let palette = Palette::for_config(theme);
    let layout = layout_settings();
    let state = SettingsVisualState {
        active_section: 2,
        settings: AppSettings::default(),
        provider_key_saved: true,
        ..Default::default()
    };
    finish_and_save(
        ctx,
        out_dir,
        name,
        SETTINGS_W as u32,
        SETTINGS_H as u32,
        palette.surface,
        |rt| draw_settings(rt, &ctx.dwrite, &layout, &state, &palette),
    )
}

fn render_history_shot(ctx: &D2dContext, out_dir: &Path, name: &str, theme: ThemeConfig) -> Result<ShotReport, String> {
    let palette = Palette::for_config(theme);
    let now_epoch = 1_765_900_000;
    let selected_clocks = ClockBreakdown {
        see_ms: 140,
        send_ms: 48,
        think_ms: 820,
        act_ms: 110,
        app_ms: 190,
        check_ms: 92,
        waited_ms: 0,
    };
    let tasks = vec![
        TaskRecord {
            id: "h1".into(),
            title: "Export Q4 report to PDF".into(),
            mode: Mode::Guide,
            status: TaskStatus::Done,
            started_at_epoch_s: now_epoch - 300,
            duration_s: 1.40,
            steps: vec![
                StepRecord {
                    label: "Capture toolbar & inspect UIA tree".into(),
                    status: StepStatus::Done,
                    duration_ms: 410,
                    clocks: ClockBreakdown {
                        see_ms: 70,
                        send_ms: 24,
                        think_ms: 240,
                        act_ms: 20,
                        app_ms: 36,
                        check_ms: 20,
                        waited_ms: 0,
                    },
                },
                StepRecord {
                    label: "Highlight Export PDF button".into(),
                    status: StepStatus::Done,
                    duration_ms: 520,
                    clocks: ClockBreakdown {
                        see_ms: 40,
                        send_ms: 14,
                        think_ms: 310,
                        act_ms: 50,
                        app_ms: 74,
                        check_ms: 32,
                        waited_ms: 0,
                    },
                },
                StepRecord {
                    label: "Verify PDF save dialog".into(),
                    status: StepStatus::Done,
                    duration_ms: 470,
                    clocks: ClockBreakdown {
                        see_ms: 30,
                        send_ms: 10,
                        think_ms: 270,
                        act_ms: 40,
                        app_ms: 80,
                        check_ms: 40,
                        waited_ms: 0,
                    },
                },
            ],
            clocks: selected_clocks,
            notes: None,
        },
        TaskRecord {
            id: "h2".into(),
            title: "Summarize release notes".into(),
            mode: Mode::DryRun,
            status: TaskStatus::Done,
            started_at_epoch_s: now_epoch - 90_000,
            duration_s: 2.85,
            steps: Vec::new(),
            clocks: selected_clocks,
            notes: None,
        },
        TaskRecord {
            id: "h3".into(),
            title: "Check inbox for travel confirmation".into(),
            mode: Mode::Background,
            status: TaskStatus::Done,
            started_at_epoch_s: now_epoch - 260_000,
            duration_s: 4.10,
            steps: Vec::new(),
            clocks: selected_clocks,
            notes: None,
        },
    ];
    let state = HistoryVisualState {
        search_query: String::new(),
        search_focused: false,
        now_epoch_s: now_epoch,
        tasks,
        selected_index: 0,
    };
    let layout = layout_history(selected_clocks.fractions());
    finish_and_save(
        ctx,
        out_dir,
        name,
        HISTORY_W as u32,
        HISTORY_H as u32,
        palette.surface,
        |rt| draw_history(rt, &ctx.dwrite, &layout, &state, &palette),
    )
}

fn render_flight_frame(
    ctx: &D2dContext,
    out_dir: &Path,
    name: &str,
    frame_idx: usize,
    theme: ThemeConfig,
) -> Result<ShotReport, String> {
    let palette = Palette::for_config(theme);
    let (w, h) = (640u32, 320u32);
    let bg = palette.surface;

    let start = Point2D::new(90.0, 220.0);
    let end = Point2D::new(530.0, 140.0);
    let mut model = BuddyModel::new(start, 0.0);
    model.speed = FlightSpeed::Normal;
    model.set_state(BuddyState::Working, Some("Flying to target".into()), 0.0);
    model.fly_to(end, 0.0);
    // Sample across flight duration + landing ripple (~1.25s total across 12 frames).
    let t = (frame_idx as f64) * (1.25 / 11.0);
    let frame = model.frame(t, f64::from(w));

    finish_and_save(ctx, out_dir, name, w, h, bg, |rt| {
        draw_drop_shape(rt, &ctx.factory, &ctx.dwrite, &frame, &palette, theme)?;
        if frame.label_text.is_some() {
            let layout = layout_label_pill(frame.center, Rect::new(0.0, 0.0, w as f32, h as f32), 110.0);
            draw_label_pill(rt, &ctx.dwrite, &layout, &frame, &palette)?;
        }
        Ok(())
    })
}
