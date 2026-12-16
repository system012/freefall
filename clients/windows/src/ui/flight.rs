//! Quadratic Bezier flight arcs, tangent tilt, 12-dot fading trail, and landing ripple
//! for the animated Drop companion (Section 4.2 of the UI spec).

use std::f64::consts::PI;

use super::theme::Point2D;

/// Delay after landing before the click ripple begins (seconds).
pub const RIPPLE_DELAY_SECS: f64 = 0.05;
/// Duration of the expanding landing ripple (seconds).
pub const RIPPLE_DURATION_SECS: f64 = 0.6;
/// Number of trail samples behind the Drop during flight.
pub const TRAIL_COUNT: usize = 12;
/// Time spacing between trail samples (seconds).
pub const TRAIL_STEP_SECS: f64 = 0.022;
/// Reduce-motion snap callback delay (seconds).
pub const REDUCE_MOTION_DURATION_SECS: f64 = 0.15;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FlightSpeed {
    Slow,
    #[default]
    Normal,
    Fast,
}

impl FlightSpeed {
    pub const fn factor(self) -> f64 {
        match self {
            Self::Slow => 0.65,
            Self::Normal => 1.0,
            Self::Fast => 1.6,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Slow => "slow",
            Self::Normal => "normal",
            Self::Fast => "fast",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "slow" | "deliberate" => Some(Self::Slow),
            "normal" | "balanced" => Some(Self::Normal),
            "fast" => Some(Self::Fast),
            _ => None,
        }
    }
}

/// Cubic ease-in-out in `[0.0, 1.0]`.
pub fn ease_in_out_cubic(u: f64) -> f64 {
    let u = u.clamp(0.0, 1.0);
    if u < 0.5 {
        4.0 * u * u * u
    } else {
        1.0 - (-2.0 * u + 2.0).powi(3) / 2.0
    }
}

/// Wraps an angle in degrees to `(-180.0, 180.0]`.
pub fn wrap180(deg: f64) -> f64 {
    let mut a = (deg + 180.0).rem_euclid(360.0) - 180.0;
    if a <= -180.0 {
        a += 360.0;
    }
    a
}

/// One dot in the Drop's 12-dot fading flight trail.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrailDot {
    pub pos: Point2D,
    pub diameter: f64,
    pub alpha: f32,
}

/// Expanding canopy click ripple after the Drop lands.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LandingRipple {
    pub center: Point2D,
    pub base_diameter: f64,
    pub stroke_width: f64,
    pub scale: f64,
    pub alpha: f32,
}

/// Evaluated state of a flight at a single monotonic timestamp `t`.
#[derive(Debug, Clone, PartialEq)]
pub struct FlightSample {
    pub pos: Point2D,
    pub tilt_deg: f64,
    pub scale: f64,
    pub progress: f64,
    pub landed: bool,
    pub trail: Vec<TrailDot>,
    pub ripple: Option<LandingRipple>,
}

/// A single quadratic Bezier flight from `start` to `end`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Flight {
    pub start: Point2D,
    pub end: Point2D,
    pub control: Point2D,
    pub start_t: f64,
    pub duration: f64,
    pub speed: FlightSpeed,
    pub reduce_motion: bool,
}

impl Flight {
    pub fn new(start: Point2D, end: Point2D, start_t: f64, speed: FlightSpeed, reduce_motion: bool) -> Self {
        let dx = end.x - start.x;
        let dy = end.y - start.y;
        let d = dx.hypot(dy).max(0.001);

        let duration = if reduce_motion {
            REDUCE_MOTION_DURATION_SECS
        } else {
            (d / 900.0).clamp(0.55, 1.2) / speed.factor()
        };

        // Unit normal pointing up-screen (screen Y-down => ny <= 0).
        let mut nx = -dy / d;
        let mut ny = dx / d;
        if ny > 0.0 {
            nx = -nx;
            ny = -ny;
        }
        let lift = (d * 0.22).min(110.0);
        let mid = Point2D::new((start.x + end.x) * 0.5, (start.y + end.y) * 0.5);
        let control = Point2D::new(mid.x + nx * lift, mid.y + ny * lift);

        Self {
            start,
            end,
            control,
            start_t,
            duration,
            speed,
            reduce_motion,
        }
    }

    /// Evaluates the quadratic Bezier curve at eased parameter `e in [0, 1]`.
    pub fn position_at_e(&self, e: f64) -> Point2D {
        let inv = 1.0 - e;
        let x = inv * inv * self.start.x + 2.0 * inv * e * self.control.x + e * e * self.end.x;
        let y = inv * inv * self.start.y + 2.0 * inv * e * self.control.y + e * e * self.end.y;
        Point2D::new(x, y)
    }

    /// First derivative `dP/de` at eased parameter `e`.
    pub fn tangent_at_e(&self, e: f64) -> Point2D {
        let inv = 1.0 - e;
        let x = 2.0 * inv * (self.control.x - self.start.x) + 2.0 * e * (self.end.x - self.control.x);
        let y = 2.0 * inv * (self.control.y - self.start.y) + 2.0 * e * (self.end.y - self.control.y);
        Point2D::new(x, y)
    }

    /// Returns true once both the flight and any landing ripple have finished.
    pub fn is_complete(&self, t: f64) -> bool {
        if self.reduce_motion {
            t >= self.start_t + self.duration
        } else {
            t >= self.start_t + self.duration + RIPPLE_DELAY_SECS + RIPPLE_DURATION_SECS
        }
    }

    /// Samples position, tilt, scale, trail, and landing ripple at monotonic time `t`.
    pub fn sample(&self, t: f64) -> FlightSample {
        let u = ((t - self.start_t) / self.duration).clamp(0.0, 1.0);
        let landed = u >= 1.0;

        if self.reduce_motion {
            return FlightSample {
                pos: self.end,
                tilt_deg: 0.0,
                scale: 1.0,
                progress: u,
                landed,
                trail: Vec::new(),
                ripple: None,
            };
        }

        let e = ease_in_out_cubic(u);
        let pos = self.position_at_e(e);
        let tan = self.tangent_at_e(e);
        let raw_angle = wrap180(tan.y.atan2(tan.x).to_degrees() + 135.0);
        let sin_pi_u = (PI * u).sin();
        let tilt_deg = (raw_angle * sin_pi_u).clamp(-40.0, 40.0);
        let scale = 1.0 + 0.12 * sin_pi_u;

        let mut trail = Vec::with_capacity(TRAIL_COUNT);
        for i in 1..=TRAIL_COUNT {
            let st = t - (i as f64) * TRAIL_STEP_SECS;
            if st < self.start_t || st > self.start_t + self.duration {
                continue;
            }
            let su = ((st - self.start_t) / self.duration).clamp(0.0, 1.0);
            let se = ease_in_out_cubic(su);
            let k = (i - 1) as f64 / (TRAIL_COUNT - 1) as f64;
            trail.push(TrailDot {
                pos: self.position_at_e(se),
                diameter: 7.0 - 6.0 * k,
                alpha: (0.45 * (1.0 - k)) as f32,
            });
        }

        let ripple_start = self.start_t + self.duration + RIPPLE_DELAY_SECS;
        let ripple = if t >= ripple_start && t <= ripple_start + RIPPLE_DURATION_SECS {
            let k = ((t - ripple_start) / RIPPLE_DURATION_SECS).clamp(0.0, 1.0);
            Some(LandingRipple {
                center: self.end,
                base_diameter: 26.0,
                stroke_width: 2.0,
                scale: 0.4 + 1.2 * k,
                alpha: (0.7 * (1.0 - k)) as f32,
            })
        } else {
            None
        };

        FlightSample {
            pos,
            tilt_deg,
            scale,
            progress: u,
            landed,
            trail,
            ripple,
        }
    }
}
