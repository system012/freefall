//! DIP layout engine producing exact hit-testable rectangles for all Skydive-style
//! Windows surfaces: CommandBar, Tray Popover, ConfirmPill, LabelPill, Onboarding,
//! Settings, and History.

use super::theme::{PILL_GAP, POPOVER_PADDING, Point2D, S8, S12, S16, dip_to_px};

/// Axis-aligned rectangle in DIPs (or physical pixels after [`Rect::to_px`]).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const ZERO: Rect = Rect {
        x: 0.0,
        y: 0.0,
        w: 0.0,
        h: 0.0,
    };

    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn right(self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(self) -> f32 {
        self.y + self.h
    }

    pub fn center(self) -> Point2D {
        Point2D::new(f64::from(self.x + self.w * 0.5), f64::from(self.y + self.h * 0.5))
    }

    pub fn contains(self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.right() && py >= self.y && py <= self.bottom()
    }

    pub fn intersects(self, other: Rect) -> bool {
        self.x < other.right() && self.right() > other.x && self.y < other.bottom() && self.bottom() > other.y
    }

    pub fn inset(self, dx: f32, dy: f32) -> Rect {
        Rect {
            x: self.x + dx,
            y: self.y + dy,
            w: (self.w - 2.0 * dx).max(0.0),
            h: (self.h - 2.0 * dy).max(0.0),
        }
    }

    /// Clamps this rectangle's position so it stays completely inside `bounds`
    /// (if larger than `bounds`, aligns top-left with `bounds`).
    pub fn clamp_inside(self, bounds: Rect) -> Rect {
        let max_x = (bounds.right() - self.w).max(bounds.x);
        let max_y = (bounds.bottom() - self.h).max(bounds.y);
        Rect {
            x: self.x.clamp(bounds.x, max_x),
            y: self.y.clamp(bounds.y, max_y),
            w: self.w.min(bounds.w),
            h: self.h.min(bounds.h),
        }
    }

    /// Scales DIP rect into physical pixels at `dpi`.
    pub fn to_px(self, dpi: f32) -> Rect {
        Rect {
            x: dip_to_px(self.x, dpi),
            y: dip_to_px(self.y, dpi),
            w: dip_to_px(self.w, dpi),
            h: dip_to_px(self.h, dpi),
        }
    }
}

// ------------------------------------------------------------------ Floating Command Bar

pub const COMMAND_BAR_W: f32 = 420.0;
pub const COMMAND_BAR_H: f32 = 46.0;
pub const COMMAND_BAR_TOP_MARGIN: f32 = 16.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CommandBarLayout {
    pub window: Rect,
    pub mic_btn: Rect,
    pub input: Rect,
    pub mode_badge: Rect,
    pub stop_btn: Option<Rect>,
    pub expand_btn: Rect,
}

/// Computes the Skydive-style floating command bar layout (`420 x 46` DIP capsule).
/// Coordinates of child rects are in window-local DIPs; `window` is in screen DIPs.
pub fn layout_command_bar(work_area: Rect, saved_pos: Option<(f32, f32)>, active: bool) -> CommandBarLayout {
    let default_x = work_area.x + (work_area.w - COMMAND_BAR_W) * 0.5;
    let default_y = work_area.y + COMMAND_BAR_TOP_MARGIN;
    let (wx, wy) = saved_pos.unwrap_or((default_x, default_y));
    let window = Rect::new(wx, wy, COMMAND_BAR_W, COMMAND_BAR_H).clamp_inside(work_area);

    let pad = 9.0;
    let mic_size = 28.0;
    let mic_btn = Rect::new(pad, (window.h - mic_size) * 0.5, mic_size, mic_size);

    let expand_size = 26.0;
    let expand_btn = Rect::new(
        window.w - pad - expand_size,
        (window.h - expand_size) * 0.5,
        expand_size,
        expand_size,
    );

    let stop_w = 26.0;
    let stop_btn = if active {
        Some(Rect::new(
            expand_btn.x - 6.0 - stop_w,
            (window.h - stop_w) * 0.5,
            stop_w,
            stop_w,
        ))
    } else {
        None
    };

    let mode_w = 72.0;
    let mode_h = 24.0;
    let right_anchor = stop_btn.map_or(expand_btn.x, |s| s.x) - 6.0;
    let mode_badge = Rect::new(right_anchor - mode_w, (window.h - mode_h) * 0.5, mode_w, mode_h);

    let input_x = mic_btn.right() + S8;
    let input_w = (mode_badge.x - S8 - input_x).max(40.0);
    let input = Rect::new(input_x, 8.0, input_w, window.h - 16.0);

    CommandBarLayout {
        window,
        mic_btn,
        input,
        mode_badge,
        stop_btn,
        expand_btn,
    }
}

// ------------------------------------------------------------------ System Tray Popover

pub const POPOVER_W: f32 = 360.0;

#[derive(Debug, Clone, PartialEq)]
pub struct PopoverLayout {
    pub window: Rect,
    pub header: Rect,
    pub settings_btn: Rect,
    pub banners: Rect,
    pub ask_field: Rect,
    pub ask_mic_btn: Rect,
    pub live_switch: Rect,
    pub mode_segments: [Rect; 4],
    pub answer_card: Option<Rect>,
    pub now_card: Option<Rect>,
    pub now_stop_btn: Option<Rect>,
    pub recent_rows: Vec<Rect>,
    pub footer_history: Rect,
    pub footer_settings: Rect,
    pub footer_quit: Rect,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PopoverContentFlags {
    pub has_banner: bool,
    pub has_answer: bool,
    pub has_active_task: bool,
    pub recent_count: usize,
}

/// Computes the `360` DIP System Tray Popover layout anchored above/beside `tray_rect`,
/// clamped to `work_area`. Child rects are window-local DIPs.
pub fn layout_popover(work_area: Rect, tray_rect: Rect, flags: PopoverContentFlags) -> PopoverLayout {
    let p = POPOVER_PADDING;
    let inner_w = POPOVER_W - 2.0 * p;
    let mut y = p;

    let header = Rect::new(p, y, inner_w, 28.0);
    let settings_btn = Rect::new(header.right() - 28.0, y, 28.0, 28.0);
    y = header.bottom() + S8;

    let banners = if flags.has_banner {
        let r = Rect::new(p, y, inner_w, 34.0);
        y = r.bottom() + S8;
        r
    } else {
        Rect::new(p, y, inner_w, 0.0)
    };

    let ask_field = Rect::new(p, y, inner_w, 40.0);
    let ask_mic_btn = Rect::new(ask_field.x + 6.0, ask_field.y + 6.0, 28.0, 28.0);
    y = ask_field.bottom() + 24.0; // includes talk hint line

    let live_switch = Rect::new(p + inner_w - 40.0, y, 40.0, 22.0);
    y += 32.0;

    let seg_w = inner_w / 4.0;
    let mode_segments = [
        Rect::new(p, y, seg_w, 28.0),
        Rect::new(p + seg_w, y, seg_w, 28.0),
        Rect::new(p + seg_w * 2.0, y, seg_w, 28.0),
        Rect::new(p + seg_w * 3.0, y, seg_w, 28.0),
    ];
    y += 28.0 + 22.0; // includes 1-line mode description

    let answer_card = if flags.has_answer {
        let r = Rect::new(p, y, inner_w, 96.0);
        y = r.bottom() + S8;
        Some(r)
    } else {
        None
    };

    let (now_card, now_stop_btn) = if flags.has_active_task {
        let r = Rect::new(p, y, inner_w, 88.0);
        let stop = Rect::new(r.right() - 56.0, r.y + 8.0, 48.0, 22.0);
        y = r.bottom() + S8;
        (Some(r), Some(stop))
    } else {
        (None, None)
    };

    let recent_n = flags.recent_count.min(3);
    let mut recent_rows = Vec::with_capacity(recent_n);
    for _ in 0..recent_n {
        let r = Rect::new(p, y, inner_w, 30.0);
        y = r.bottom() + 4.0;
        recent_rows.push(r);
    }
    if recent_n > 0 {
        y += S8;
    }

    let footer_h = 30.0;
    let footer_y = y;
    let footer_history = Rect::new(p, footer_y, 64.0, footer_h);
    let footer_settings = Rect::new(footer_history.right() + S8, footer_y, 68.0, footer_h);
    let footer_quit = Rect::new(p + inner_w - 48.0, footer_y, 48.0, footer_h);

    let total_h = (footer_y + footer_h + p).min((work_area.h - 24.0).max(200.0));
    let desired_x = tray_rect.x + (tray_rect.w - POPOVER_W) * 0.5;
    let desired_y = if tray_rect.y - total_h - 8.0 >= work_area.y {
        tray_rect.y - total_h - 8.0
    } else {
        tray_rect.bottom() + 8.0
    };
    let window = Rect::new(desired_x, desired_y, POPOVER_W, total_h).clamp_inside(work_area);

    PopoverLayout {
        window,
        header,
        settings_btn,
        banners,
        ask_field,
        ask_mic_btn,
        live_switch,
        mode_segments,
        answer_card,
        now_card,
        now_stop_btn,
        recent_rows,
        footer_history,
        footer_settings,
        footer_quit,
    }
}

// ------------------------------------------------------------------ ConfirmPill & LabelPill

pub const CONFIRM_PILL_H: f32 = 34.0;
pub const LABEL_PILL_H: f32 = 26.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConfirmPillLayout {
    pub pill: Rect,
    pub countdown_ring: Rect,
    pub summary: Rect,
    pub divider: Rect,
    pub cancel_btn: Rect,
    pub now_btn: Rect,
}

/// Computes `ConfirmPill` (`34` DIP capsule) below Drop center, clamped to `monitor`.
/// All returned rects are in screen DIPs.
pub fn layout_confirm_pill(drop_center: Point2D, monitor: Rect, summary_w: f32) -> ConfirmPillLayout {
    let ring_size = 22.0;
    let cancel_w = 54.0;
    let now_w = 40.0;
    let summary_clamped = summary_w.clamp(60.0, 220.0);
    let pill_w = 6.0 + ring_size + 8.0 + summary_clamped + 8.0 + 1.0 + 8.0 + cancel_w + 6.0 + now_w + 6.0;

    let desired_x = drop_center.x as f32 - pill_w * 0.5;
    let desired_y = drop_center.y as f32 + PILL_GAP;
    let pill = Rect::new(desired_x, desired_y, pill_w, CONFIRM_PILL_H).clamp_inside(monitor);

    let ring_y = pill.y + (pill.h - ring_size) * 0.5;
    let countdown_ring = Rect::new(pill.x + 6.0, ring_y, ring_size, ring_size);
    let summary = Rect::new(
        countdown_ring.right() + 8.0,
        pill.y + 6.0,
        summary_clamped,
        pill.h - 12.0,
    );
    let divider = Rect::new(summary.right() + 8.0, pill.y + 8.0, 1.0, 18.0);
    let cancel_btn = Rect::new(divider.right() + 8.0, pill.y + 5.0, cancel_w, pill.h - 10.0);
    let now_btn = Rect::new(cancel_btn.right() + 6.0, pill.y + 5.0, now_w, pill.h - 10.0);

    ConfirmPillLayout {
        pill,
        countdown_ring,
        summary,
        divider,
        cancel_btn,
        now_btn,
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LabelPillLayout {
    pub pill: Rect,
    pub dot: Rect,
    pub label: Rect,
    pub stop_btn: Rect,
}

/// Computes `LabelPill` (`26` DIP capsule) centered below Drop, clamped to `monitor`.
/// All returned rects are in screen DIPs.
pub fn layout_label_pill(drop_center: Point2D, monitor: Rect, label_w: f32) -> LabelPillLayout {
    let dot_size = 6.0;
    let stop_size = 18.0;
    let text_w = label_w.clamp(36.0, 240.0);
    let pill_w = 10.0 + dot_size + 7.0 + text_w + 7.0 + stop_size + 4.0;

    let desired_x = drop_center.x as f32 - pill_w * 0.5;
    let desired_y = drop_center.y as f32 + PILL_GAP + 2.0;
    let pill = Rect::new(desired_x, desired_y, pill_w, LABEL_PILL_H).clamp_inside(monitor);

    let dot = Rect::new(pill.x + 10.0, pill.y + (pill.h - dot_size) * 0.5, dot_size, dot_size);
    let label = Rect::new(dot.right() + 7.0, pill.y + 4.0, text_w, pill.h - 8.0);
    let stop_btn = Rect::new(
        label.right() + 7.0,
        pill.y + (pill.h - stop_size) * 0.5,
        stop_size,
        stop_size,
    );

    LabelPillLayout {
        pill,
        dot,
        label,
        stop_btn,
    }
}

// ------------------------------------------------------------------ Onboarding, Settings, History

pub const ONBOARDING_W: f32 = 720.0;
pub const ONBOARDING_H: f32 = 700.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OnboardingLayout {
    pub window: Rect,
    pub top_bar: Rect,
    pub step_pills: [Rect; 3],
    pub hero: Rect,
    pub content: Rect,
    pub footer: Rect,
    pub back_btn: Rect,
    pub skip_btn: Rect,
    pub primary_btn: Rect,
}

/// Computes the `720 x 700` DIP Onboarding window layout.
pub fn layout_onboarding(hero_h: f32) -> OnboardingLayout {
    let window = Rect::new(0.0, 0.0, ONBOARDING_W, ONBOARDING_H);
    let top_bar = Rect::new(0.0, 0.0, ONBOARDING_W, 52.0);
    let pill_w = 112.0;
    let pill_h = 28.0;
    let gap = 8.0;
    let total_pills = pill_w * 3.0 + gap * 2.0;
    let px = (ONBOARDING_W - total_pills) * 0.5;
    let py = (top_bar.h - pill_h) * 0.5;
    let step_pills = [
        Rect::new(px, py, pill_w, pill_h),
        Rect::new(px + pill_w + gap, py, pill_w, pill_h),
        Rect::new(px + (pill_w + gap) * 2.0, py, pill_w, pill_h),
    ];

    let hero = Rect::new(0.0, top_bar.bottom(), ONBOARDING_W, hero_h.clamp(0.0, 220.0));
    let footer_h = 60.0;
    let footer = Rect::new(0.0, ONBOARDING_H - footer_h, ONBOARDING_W, footer_h);
    let content = Rect::new(
        24.0,
        hero.bottom() + S16,
        ONBOARDING_W - 48.0,
        (footer.y - hero.bottom() - 32.0).max(120.0),
    );

    let btn_h = 34.0;
    let btn_y = footer.y + (footer.h - btn_h) * 0.5;
    let back_btn = Rect::new(24.0, btn_y, 84.0, btn_h);
    let primary_btn = Rect::new(ONBOARDING_W - 24.0 - 124.0, btn_y, 124.0, btn_h);
    let skip_btn = Rect::new(primary_btn.x - S12 - 76.0, btn_y, 76.0, btn_h);

    OnboardingLayout {
        window,
        top_bar,
        step_pills,
        hero,
        content,
        footer,
        back_btn,
        skip_btn,
        primary_btn,
    }
}

pub const SETTINGS_W: f32 = 700.0;
pub const SETTINGS_H: f32 = 520.0;
pub const SETTINGS_NAV_W: f32 = 170.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SettingsLayout {
    pub window: Rect,
    pub nav_rail: Rect,
    pub nav_items: [Rect; 7],
    pub pane: Rect,
}

/// Computes the `700 x 520` DIP Settings split-view layout (`170` DIP nav rail + `530` DIP pane).
pub fn layout_settings() -> SettingsLayout {
    let window = Rect::new(0.0, 0.0, SETTINGS_W, SETTINGS_H);
    let nav_rail = Rect::new(0.0, 0.0, SETTINGS_NAV_W, SETTINGS_H);
    let mut nav_items = [Rect::ZERO; 7];
    let item_h = 34.0;
    for (i, slot) in nav_items.iter_mut().enumerate() {
        *slot = Rect::new(10.0, 14.0 + i as f32 * (item_h + 4.0), SETTINGS_NAV_W - 20.0, item_h);
    }
    let pane = Rect::new(SETTINGS_NAV_W, 0.0, SETTINGS_W - SETTINGS_NAV_W, SETTINGS_H);
    SettingsLayout {
        window,
        nav_rail,
        nav_items,
        pane,
    }
}

pub const HISTORY_W: f32 = 780.0;
pub const HISTORY_H: f32 = 520.0;
pub const HISTORY_LIST_W: f32 = 230.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HistoryLayout {
    pub window: Rect,
    pub list_rail: Rect,
    pub search_box: Rect,
    pub list_area: Rect,
    pub detail_pane: Rect,
    pub clock_bar: Rect,
    pub clock_segments: [Rect; 6],
    pub replay_btn: Rect,
    pub copy_btn: Rect,
}

/// Computes the `780 x 520` DIP History split-view layout with 6-clock stacked bar segments.
pub fn layout_history(clock_fractions: [f32; 6]) -> HistoryLayout {
    let window = Rect::new(0.0, 0.0, HISTORY_W, HISTORY_H);
    let list_rail = Rect::new(0.0, 0.0, HISTORY_LIST_W, HISTORY_H);
    let search_box = Rect::new(12.0, 12.0, HISTORY_LIST_W - 24.0, 32.0);
    let list_area = Rect::new(
        8.0,
        search_box.bottom() + S8,
        HISTORY_LIST_W - 16.0,
        HISTORY_H - search_box.bottom() - 16.0,
    );

    let detail_pane = Rect::new(HISTORY_LIST_W, 0.0, HISTORY_W - HISTORY_LIST_W, HISTORY_H);
    let pad = 20.0;
    let bar_w = detail_pane.w - 2.0 * pad;
    let clock_bar = Rect::new(detail_pane.x + pad, 120.0, bar_w, 16.0);

    let mut clock_segments = [Rect::ZERO; 6];
    let mut cx = clock_bar.x;
    for (i, &frac) in clock_fractions.iter().enumerate() {
        let sw = (frac.clamp(0.0, 1.0) * clock_bar.w).min(clock_bar.right() - cx);
        clock_segments[i] = Rect::new(cx, clock_bar.y, sw, clock_bar.h);
        cx += sw;
    }

    let copy_btn = Rect::new(
        detail_pane.right() - pad - 86.0,
        detail_pane.bottom() - 48.0,
        86.0,
        32.0,
    );
    let replay_btn = Rect::new(copy_btn.x - S8 - 128.0, copy_btn.y, 128.0, 32.0);

    HistoryLayout {
        window,
        list_rail,
        search_box,
        list_area,
        detail_pane,
        clock_bar,
        clock_segments,
        replay_btn,
        copy_btn,
    }
}
