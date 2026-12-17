//! Animated companion ("The Drop") state machine, ConfirmPill security guards,
//! SpeechBubble timing, and deterministic frame evaluation (`BuddyFrame`).

use std::f64::consts::PI;

use freefall_client_core::protocol::{ConfirmReply, ConfirmRequest};
use freefall_client_core::safety::EVENT_TAG;

use super::flight::{Flight, FlightSpeed, LandingRipple, TrailDot};
use super::theme::{MAX_STEP_DT, Point2D, Spring2D, SpringPreset};

/// Minimum time a ConfirmPill must be on screen before `Now` can approve (seconds).
pub const APPROVE_SETTLE_SECS: f64 = 0.5;
/// Automatic return from `Done` / `Error` to `Idle` (seconds).
pub const AUTO_RESET_SECS: f64 = 4.0;
/// Cursor-follow rest offset in DIPs.
pub const REST_OFFSET: (f64, f64) = (24.0, 20.0);
/// Drop bounding box size in DIPs.
pub const DROP_SIZE_DIP: f64 = 28.0;
/// Drop tip hotspot inside the 28 x 28 DIP box.
pub const DROP_HOTSPOT: (f64, f64) = (3.0, 3.0);

/// Windows virtual-key codes relevant to ConfirmPill.
pub const VK_RETURN: u16 = 0x0D;
pub const VK_ESCAPE: u16 = 0x1B;

/// The 8 companion states (7 core + `Waiting` for confirmations).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BuddyState {
    #[default]
    Idle,
    Listening,
    Thinking,
    Working,
    Paused,
    Waiting,
    Error,
    Done,
}

impl BuddyState {
    pub const ALL: [BuddyState; 8] = [
        Self::Idle,
        Self::Listening,
        Self::Thinking,
        Self::Working,
        Self::Paused,
        Self::Waiting,
        Self::Error,
        Self::Done,
    ];

    pub const fn default_label(self) -> Option<&'static str> {
        match self {
            Self::Idle | Self::Waiting => None,
            Self::Listening => Some("Listening"),
            Self::Thinking => Some("Thinking"),
            Self::Working => Some("Working"),
            Self::Paused => Some("Paused"),
            Self::Error => Some("Error"),
            Self::Done => Some("Done"),
        }
    }
}

/// Reason a ConfirmPill approval or key event was rejected by security guards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmRejectReason {
    WithinSettleWindow,
    InjectedInput,
    ExecutorPosting,
    ReturnKeyForbidden,
    NoActiveConfirm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmKeyAction {
    Cancel,
    Ignored(ConfirmRejectReason),
    None,
}

/// Live confirmation state for `ConfirmPill`.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfirmState {
    pub confirm_id: String,
    pub summary: String,
    pub total_secs: f64,
    pub started_at: f64,
    pub hover_start: Option<f64>,
    pub paused_for: f64,
    pub settle_rejects: u32,
    pub injected_rejects: u32,
}

impl ConfirmState {
    pub fn from_request(req: ConfirmRequest, t: f64) -> Self {
        Self {
            confirm_id: req.confirm_id,
            summary: req.summary,
            total_secs: req.countdown_s.max(1.0),
            started_at: t,
            hover_start: None,
            paused_for: 0.0,
            settle_rejects: 0,
            injected_rejects: 0,
        }
    }

    /// Updates hover state, pausing or resuming the countdown timer.
    pub fn set_hovered(&mut self, hovered: bool, t: f64) {
        if hovered {
            if self.hover_start.is_none() {
                self.hover_start = Some(t);
            }
        } else if let Some(hs) = self.hover_start.take() {
            self.paused_for += (t - hs).max(0.0);
        }
    }

    pub fn is_hovered(&self) -> bool {
        self.hover_start.is_some()
    }

    /// Active (unpaused) elapsed seconds since `started_at`.
    pub fn elapsed(&self, t: f64) -> f64 {
        let current_pause = self.hover_start.map_or(0.0, |hs| (t - hs).max(0.0));
        ((t - self.started_at) - self.paused_for - current_pause).max(0.0)
    }

    pub fn remaining(&self, t: f64) -> f64 {
        (self.total_secs - self.elapsed(t)).max(0.0)
    }

    pub fn fraction(&self, t: f64) -> f32 {
        (self.remaining(t) / self.total_secs).clamp(0.0, 1.0) as f32
    }

    /// True once countdown hits zero while the pointer is not hovering over the pill.
    pub fn is_expired(&self, t: f64) -> bool {
        !self.is_hovered() && self.remaining(t) <= 0.0
    }

    /// Enforces the 0.5 s settle window, `EVENT_TAG` injection guard, and executor-posting guard.
    pub fn check_approve(
        &mut self,
        t: f64,
        extra_info: i64,
        executor_posting: bool,
    ) -> Result<(), ConfirmRejectReason> {
        if extra_info == EVENT_TAG {
            self.injected_rejects += 1;
            return Err(ConfirmRejectReason::InjectedInput);
        }
        if executor_posting {
            self.injected_rejects += 1;
            return Err(ConfirmRejectReason::ExecutorPosting);
        }
        if (t - self.started_at) < APPROVE_SETTLE_SECS {
            self.settle_rejects += 1;
            return Err(ConfirmRejectReason::WithinSettleWindow);
        }
        Ok(())
    }

    /// Keyboard handler: `Return` NEVER approves; `Esc` always cancels (unless agent-injected).
    pub fn handle_key(&mut self, vk: u16, extra_info: i64) -> ConfirmKeyAction {
        if extra_info == EVENT_TAG {
            self.injected_rejects += 1;
            return ConfirmKeyAction::Ignored(ConfirmRejectReason::InjectedInput);
        }
        match vk {
            VK_RETURN => ConfirmKeyAction::Ignored(ConfirmRejectReason::ReturnKeyForbidden),
            VK_ESCAPE => ConfirmKeyAction::Cancel,
            _ => ConfirmKeyAction::None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConfirmFrame {
    pub confirm_id: String,
    pub summary: String,
    pub remaining_secs: f64,
    pub fraction: f32,
    pub hovered: bool,
    pub settled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeechBubbleKind {
    Say,
    Transcript,
}

/// Speech bubble attached beside the Drop for `say` replies or live `transcript`.
#[derive(Debug, Clone, PartialEq)]
pub struct SpeechBubbleState {
    pub kind: SpeechBubbleKind,
    pub full_text: String,
    pub started_at: f64,
    pub reveal_duration: f64,
    pub hold_duration: f64,
    pub fade_duration: f64,
}

impl SpeechBubbleState {
    pub fn say(text: impl Into<String>, t: f64) -> Self {
        let full_text = text.into();
        let char_count = full_text.chars().count();
        let word_count = full_text.split_whitespace().count();
        let reveal_duration = (char_count as f64 * 0.022).min(0.9);
        let hold_duration = 3.0 + 0.04 * word_count as f64;
        Self {
            kind: SpeechBubbleKind::Say,
            full_text,
            started_at: t,
            reveal_duration,
            hold_duration,
            fade_duration: 0.4,
        }
    }

    pub fn transcript(text: impl Into<String>, t: f64) -> Self {
        Self {
            kind: SpeechBubbleKind::Transcript,
            full_text: text.into(),
            started_at: t,
            reveal_duration: 0.0,
            hold_duration: f64::INFINITY,
            fade_duration: 0.0,
        }
    }

    pub fn sample(&self, t: f64, drop_center_x: f64, monitor_width: f64) -> Option<SpeechBubbleFrame> {
        let dt = (t - self.started_at).max(0.0);
        let flip_left = drop_center_x + 264.0 > monitor_width;

        match self.kind {
            SpeechBubbleKind::Say => {
                let fade_start = self.reveal_duration + self.hold_duration;
                let end = fade_start + self.fade_duration;
                if dt >= end {
                    return None;
                }
                let visible_chars = if self.reveal_duration <= 0.0 || dt >= self.reveal_duration {
                    self.full_text.chars().count()
                } else {
                    let frac = (dt / self.reveal_duration).clamp(0.0, 1.0);
                    ((self.full_text.chars().count() as f64) * frac).ceil() as usize
                };
                let visible_text: String = self.full_text.chars().take(visible_chars).collect();
                let opacity = if dt <= fade_start {
                    1.0
                } else {
                    (1.0 - (dt - fade_start) / self.fade_duration).clamp(0.0, 1.0) as f32
                };
                Some(SpeechBubbleFrame {
                    kind: self.kind,
                    visible_text,
                    opacity,
                    caret_visible: false,
                    flip_left,
                })
            }
            SpeechBubbleKind::Transcript => {
                let caret_visible = ((dt / 0.5).floor() as i64) % 2 == 0;
                Some(SpeechBubbleFrame {
                    kind: self.kind,
                    visible_text: self.full_text.clone(),
                    opacity: 1.0,
                    caret_visible,
                    flip_left,
                })
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SpeechBubbleFrame {
    pub kind: SpeechBubbleKind,
    pub visible_text: String,
    pub opacity: f32,
    pub caret_visible: bool,
    pub flip_left: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ListeningRing {
    pub base_diameter: f64,
    pub stroke_width: f64,
    pub scale: f64,
    pub alpha: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DoneBurst {
    pub base_diameter: f64,
    pub stroke_width: f64,
    pub scale: f64,
    pub alpha: f32,
}

/// Pure, deterministic snapshot rendered by Direct2D or asserted in CI tests.
#[derive(Debug, Clone, PartialEq)]
pub struct BuddyFrame {
    pub state: BuddyState,
    pub visible: bool,
    pub center: Point2D,
    pub scale: f64,
    pub tilt_deg: f64,
    pub shake_x: f64,
    pub breath_offset_y: f64,
    pub shimmer_phase: Option<f32>,
    pub listening_rings: [Option<ListeningRing>; 2],
    pub pill_dot_alpha: f32,
    pub done_burst: Option<DoneBurst>,
    pub trail: Vec<TrailDot>,
    pub ripple: Option<LandingRipple>,
    pub label_text: Option<String>,
    pub confirm: Option<ConfirmFrame>,
    pub bubble: Option<SpeechBubbleFrame>,
}

/// Complete OS-neutral companion state machine & animation driver.
#[derive(Debug, Clone)]
pub struct BuddyModel {
    state: BuddyState,
    last_state_change: f64,
    detail: Option<String>,
    confirm: Option<ConfirmState>,
    bubble: Option<SpeechBubbleState>,
    flight: Option<Flight>,
    follow_spring: Spring2D,
    cursor_pos: Point2D,
    pub follow_cursor: bool,
    pub show_buddy: bool,
    pub speed: FlightSpeed,
    pub reduce_motion: bool,
    hold_until: Option<f64>,
    mic_level_smooth: f64,
    pending_confirm_replies: Vec<ConfirmReply>,
}

impl Default for BuddyModel {
    fn default() -> Self {
        Self::new(Point2D::new(200.0, 200.0), 0.0)
    }
}

impl BuddyModel {
    pub fn new(initial_pos: Point2D, t: f64) -> Self {
        Self {
            state: BuddyState::Idle,
            last_state_change: t,
            detail: None,
            confirm: None,
            bubble: None,
            flight: None,
            follow_spring: Spring2D::new(initial_pos, SpringPreset::Follow),
            cursor_pos: initial_pos,
            follow_cursor: false,
            show_buddy: true,
            speed: FlightSpeed::Normal,
            reduce_motion: false,
            hold_until: None,
            mic_level_smooth: 0.0,
            pending_confirm_replies: Vec::new(),
        }
    }

    pub const fn state(&self) -> BuddyState {
        self.state
    }

    pub fn detail(&self) -> Option<&str> {
        self.detail.as_deref()
    }

    pub fn confirm(&self) -> Option<&ConfirmState> {
        self.confirm.as_ref()
    }

    pub fn confirm_mut(&mut self) -> Option<&mut ConfirmState> {
        self.confirm.as_mut()
    }

    pub fn position(&self) -> Point2D {
        self.follow_spring.pos()
    }

    pub fn mic_level_smooth(&self) -> f64 {
        self.mic_level_smooth
    }

    /// Drains any `confirm.reply` messages emitted by state transitions or timeouts.
    pub fn drain_confirm_replies(&mut self) -> Vec<ConfirmReply> {
        std::mem::take(&mut self.pending_confirm_replies)
    }

    /// Updates the hardware pointer location in DIPs.
    pub fn set_cursor(&mut self, pos: Point2D) {
        self.cursor_pos = pos;
    }

    /// Transitions state while enforcing the invariant:
    /// leaving `Waiting` for any state other than `Working` sends `confirm.reply { approved: false }`.
    pub fn set_state(&mut self, next: BuddyState, detail: Option<String>, t: f64) {
        if self.state == BuddyState::Waiting
            && next != BuddyState::Working
            && let Some(c) = self.confirm.take()
        {
            self.pending_confirm_replies.push(ConfirmReply {
                confirm_id: c.confirm_id,
                approved: false,
            });
        }
        if next != BuddyState::Waiting {
            self.confirm = None;
        }
        self.state = next;
        self.detail = detail;
        self.last_state_change = t;
    }

    /// Enters `Waiting` with a new `confirm.request`.
    pub fn request_confirm(&mut self, req: ConfirmRequest, t: f64) {
        if let Some(prev) = self.confirm.take() {
            self.pending_confirm_replies.push(ConfirmReply {
                confirm_id: prev.confirm_id,
                approved: false,
            });
        }
        self.confirm = Some(ConfirmState::from_request(req, t));
        self.state = BuddyState::Waiting;
        self.detail = None;
        self.last_state_change = t;
    }

    /// Attempts to approve the active confirmation via the `Now` button.
    pub fn approve_confirm(
        &mut self,
        t: f64,
        extra_info: i64,
        executor_posting: bool,
    ) -> Result<ConfirmReply, ConfirmRejectReason> {
        let Some(confirm) = self.confirm.as_mut() else {
            return Err(ConfirmRejectReason::NoActiveConfirm);
        };
        confirm.check_approve(t, extra_info, executor_posting)?;
        let confirm = self.confirm.take().expect("checked above");
        let reply = ConfirmReply {
            confirm_id: confirm.confirm_id,
            approved: true,
        };
        self.state = BuddyState::Working;
        self.last_state_change = t;
        Ok(reply)
    }

    /// Cancels the active confirmation (e.g. Cancel button or Esc key).
    pub fn cancel_confirm(&mut self, t: f64) -> Option<ConfirmReply> {
        let confirm = self.confirm.take()?;
        let reply = ConfirmReply {
            confirm_id: confirm.confirm_id,
            approved: false,
        };
        self.state = BuddyState::Idle;
        self.detail = None;
        self.last_state_change = t;
        Some(reply)
    }

    /// Routes a key event to the active `ConfirmPill`.
    pub fn handle_confirm_key(&mut self, vk: u16, t: f64, extra_info: i64) -> ConfirmKeyAction {
        let Some(confirm) = self.confirm.as_mut() else {
            return ConfirmKeyAction::None;
        };
        let action = confirm.handle_key(vk, extra_info);
        if action == ConfirmKeyAction::Cancel
            && let Some(reply) = self.cancel_confirm(t)
        {
            self.pending_confirm_replies.push(reply);
        }
        action
    }

    /// Launches a Bezier flight from the Drop's current position to `target`.
    pub fn fly_to(&mut self, target: Point2D, t: f64) {
        let start = self
            .flight
            .as_ref()
            .map_or_else(|| self.follow_spring.pos(), |f| f.sample(t).pos);
        self.flight = Some(Flight::new(start, target, t, self.speed, self.reduce_motion));
        self.follow_spring.snap(start);
    }

    /// Flies to `target` and suppresses idle cursor-following for `hold_secs` (Guide `point`).
    pub fn point_at(&mut self, target: Point2D, hold_secs: f64, t: f64) {
        self.fly_to(target, t);
        self.hold_until = Some(t + hold_secs.max(0.0));
    }

    pub fn say(&mut self, text: impl Into<String>, t: f64) {
        self.bubble = Some(SpeechBubbleState::say(text, t));
    }

    pub fn set_transcript(&mut self, text: impl Into<String>, t: f64) {
        self.bubble = Some(SpeechBubbleState::transcript(text, t));
    }

    pub fn clear_bubble(&mut self) {
        self.bubble = None;
    }

    /// Advances timers, audio smoothing, and spring physics by `dt` at monotonic time `t`.
    pub fn tick(&mut self, t: f64, dt: f64, raw_mic_rms: f64) {
        let dt = dt.clamp(0.0, MAX_STEP_DT);

        // 4.0 s auto-reset from Done / Error -> Idle.
        if matches!(self.state, BuddyState::Done | BuddyState::Error) && (t - self.last_state_change) >= AUTO_RESET_SECS
        {
            self.set_state(BuddyState::Idle, None, t);
        }

        // Confirm countdown expiration -> safe deny.
        if self.state == BuddyState::Waiting && self.confirm.as_ref().is_some_and(|c| c.is_expired(t)) {
            if let Some(reply) = self.cancel_confirm(t) {
                self.pending_confirm_replies.push(reply);
            }
        }

        // Listening audio-reactive smoothing: tau = 0.04 rising, 0.18 falling.
        let raw = if self.state == BuddyState::Listening {
            raw_mic_rms.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if dt > 0.0 {
            let tau = if raw > self.mic_level_smooth { 0.04 } else { 0.18 };
            let alpha = 1.0 - (-dt / tau).exp();
            self.mic_level_smooth += (raw - self.mic_level_smooth) * alpha;
        }

        // Finish flight once flight + ripple complete.
        if let Some(f) = &self.flight
            && f.is_complete(t)
        {
            let end = f.end;
            self.flight = None;
            self.follow_spring.snap(end);
        }

        // Clear expired hold_until.
        if self.hold_until.is_some_and(|h| t >= h) {
            self.hold_until = None;
        }

        // Follow hardware cursor only when Idle, follow_cursor is on, no flight, no hold_until.
        let can_follow =
            self.state == BuddyState::Idle && self.follow_cursor && self.flight.is_none() && self.hold_until.is_none();
        if can_follow {
            let target = Point2D::new(self.cursor_pos.x + REST_OFFSET.0, self.cursor_pos.y + REST_OFFSET.1);
            if self.reduce_motion {
                self.follow_spring.snap(target);
            } else {
                self.follow_spring.set_target(target);
                self.follow_spring.step(dt);
            }
        }
    }

    /// Evaluates the pure render snapshot for monotonic timestamp `t`.
    pub fn frame(&self, t: f64, monitor_width: f64) -> BuddyFrame {
        let mut center = self.follow_spring.pos();
        let mut scale = 1.0;
        let mut tilt_deg = 0.0;
        let mut trail = Vec::new();
        let mut ripple = None;

        if let Some(f) = &self.flight {
            let s = f.sample(t);
            center = s.pos;
            scale = s.scale;
            tilt_deg = s.tilt_deg;
            trail = s.trail;
            ripple = s.ripple;
        }

        // Idle breathing (3.6 s cosine starting 2.0 s after lastStateChange when not flying).
        let mut breath_offset_y = 0.0;
        if self.state == BuddyState::Idle && self.flight.is_none() && !self.reduce_motion {
            let idle_dt = t - self.last_state_change - 2.0;
            if idle_dt > 0.0 {
                let breath = (1.0 - (2.0 * PI * idle_dt / 3.6).cos()) * 0.5;
                scale *= 1.0 + 0.035 * breath;
                breath_offset_y = -1.5 * breath;
            }
        }

        // Error 3-cycle damped horizontal shake (6 DIP over 0.4 s).
        let shake_x = if self.state == BuddyState::Error && !self.reduce_motion {
            let dt = t - self.last_state_change;
            if (0.0..=0.4).contains(&dt) {
                let p = dt / 0.4;
                6.0 * (p * 3.0 * 2.0 * PI).sin() * (1.0 - p)
            } else {
                0.0
            }
        } else {
            0.0
        };

        // Thinking shimmer (1.1 s cycle).
        let shimmer_phase = if self.state == BuddyState::Thinking && !self.reduce_motion {
            Some(((t.rem_euclid(1.1)) / 1.1) as f32)
        } else {
            None
        };

        // Listening audio-reactive rings.
        let listening_rings = if self.state == BuddyState::Listening {
            let lv = self.mic_level_smooth;
            let ring1 = Some(ListeningRing {
                base_diameter: 22.0,
                stroke_width: 1.6,
                scale: 1.0 + lv * 0.9,
                alpha: 0.55,
            });
            let ring2 = if self.reduce_motion {
                None
            } else {
                Some(ListeningRing {
                    base_diameter: 22.0,
                    stroke_width: 1.2,
                    scale: 1.3 + lv * 1.3,
                    alpha: 0.22,
                })
            };
            [ring1, ring2]
        } else {
            [None, None]
        };

        // Listening pill status dot pulse (1.2 s period).
        let pill_dot_alpha = if self.state == BuddyState::Listening && !self.reduce_motion {
            (0.55 + 0.45 * (2.0 * PI * t / 1.2).cos()) as f32
        } else {
            1.0
        };

        // Done expanding burst ring (0.6 s).
        let done_burst = if self.state == BuddyState::Done {
            let dt = t - self.last_state_change;
            if (0.0..=0.6).contains(&dt) {
                let k = dt / 0.6;
                Some(DoneBurst {
                    base_diameter: 22.0,
                    stroke_width: 2.0,
                    scale: 0.6 + 1.6 * k,
                    alpha: (0.5 * (1.0 - k)) as f32,
                })
            } else {
                None
            }
        } else {
            None
        };

        let label_text = match self.state {
            BuddyState::Idle | BuddyState::Waiting => None,
            BuddyState::Working => {
                let raw = self.detail.as_deref().unwrap_or("Working");
                Some(truncate_chars(raw, 28))
            }
            BuddyState::Error => {
                let raw = self.detail.as_deref().unwrap_or("Something went wrong");
                Some(truncate_chars(raw, 40))
            }
            other => other.default_label().map(str::to_string),
        };

        let confirm = self.confirm.as_ref().map(|c| ConfirmFrame {
            confirm_id: c.confirm_id.clone(),
            summary: c.summary.clone(),
            remaining_secs: c.remaining(t),
            fraction: c.fraction(t),
            hovered: c.is_hovered(),
            settled: (t - c.started_at) >= APPROVE_SETTLE_SECS,
        });

        let bubble = self.bubble.as_ref().and_then(|b| b.sample(t, center.x, monitor_width));

        let idle_hidden = !self.follow_cursor
            && self.state == BuddyState::Idle
            && self.flight.is_none()
            && self.confirm.is_none()
            && bubble.is_none();

        BuddyFrame {
            state: self.state,
            visible: self.show_buddy && !idle_hidden,
            center,
            scale,
            tilt_deg,
            shake_x,
            breath_offset_y,
            shimmer_phase,
            listening_rings,
            pill_dot_alpha,
            done_burst,
            trail,
            ripple,
            label_text,
            confirm,
            bubble,
        }
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}
