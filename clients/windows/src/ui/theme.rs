//! Visual design system: Light/Dark/High-Contrast palettes, WCAG contrast math,
//! Windows 11 Fluent typography & spacing tokens, DPI scaling, and spring physics.

/// 96 DPI baseline for Windows DIPs (device-independent pixels).
pub const BASE_DPI: f32 = 96.0;

/// Spacing scale (all in DIPs).
pub const S4: f32 = 4.0;
pub const S6: f32 = 6.0;
pub const S8: f32 = 8.0;
pub const S12: f32 = 12.0;
pub const S16: f32 = 16.0;
pub const S20: f32 = 20.0;
pub const S24: f32 = 24.0;
pub const S32: f32 = 32.0;
pub const POPOVER_PADDING: f32 = 14.0;
pub const PILL_GAP: f32 = 22.0;

/// Corner radii (DIPs).
pub const RADIUS_WINDOW: f32 = 8.0;
pub const RADIUS_COMMAND_BAR: f32 = 14.0;
pub const RADIUS_POPOVER: f32 = 14.0;
pub const RADIUS_BUBBLE: f32 = 14.0;
pub const RADIUS_NOTE_CARD: f32 = 10.0;
pub const RADIUS_ANSWER_CARD: f32 = 14.0;
pub const RADIUS_INPUT: f32 = 8.0;

/// Maximum dt accepted by physics steppers to prevent instability after stalls.
pub const MAX_STEP_DT: f64 = 0.05;

/// Linearized sRGB RGBA color in `[0.0, 1.0]`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Color {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Color {
    pub const WHITE: Color = Color {
        r: 1.0,
        g: 1.0,
        b: 1.0,
        a: 1.0,
    };
    pub const BLACK: Color = Color {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 1.0,
    };
    pub const TRANSPARENT: Color = Color {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 0.0,
    };

    pub const fn rgba(r: f32, g: f32, b: f32, a: f32) -> Self {
        Self { r, g, b, a }
    }

    /// Creates an opaque color from a `0xRRGGBB` hex literal.
    pub fn from_hex(hex: u32) -> Self {
        Self::from_hex_alpha(hex, 1.0)
    }

    /// Creates a color from `0xRRGGBB` and an alpha in `[0.0, 1.0]`.
    pub fn from_hex_alpha(hex: u32, a: f32) -> Self {
        let r = ((hex >> 16) & 0xFF) as f32 / 255.0;
        let g = ((hex >> 8) & 0xFF) as f32 / 255.0;
        let b = (hex & 0xFF) as f32 / 255.0;
        Self {
            r,
            g,
            b,
            a: a.clamp(0.0, 1.0),
        }
    }

    pub fn with_alpha(self, a: f32) -> Self {
        Self {
            a: a.clamp(0.0, 1.0),
            ..self
        }
    }

    /// Converts to 8-bit sRGB `[r, g, b, a]`.
    pub fn to_rgba8(self) -> [u8; 4] {
        [
            (self.r.clamp(0.0, 1.0) * 255.0).round() as u8,
            (self.g.clamp(0.0, 1.0) * 255.0).round() as u8,
            (self.b.clamp(0.0, 1.0) * 255.0).round() as u8,
            (self.a.clamp(0.0, 1.0) * 255.0).round() as u8,
        ]
    }

    /// Standard Porter-Duff source-over compositing against an opaque background.
    pub fn blend_over(self, bg: Color) -> Color {
        let a = self.a.clamp(0.0, 1.0);
        let inv = 1.0 - a;
        Color {
            r: self.r * a + bg.r * inv,
            g: self.g * a + bg.g * inv,
            b: self.b * a + bg.b * inv,
            a: (a + bg.a * inv).clamp(0.0, 1.0),
        }
    }

    /// WCAG 2.1 relative luminance in `[0.0, 1.0]`.
    pub fn relative_luminance(self) -> f64 {
        fn channel(c: f32) -> f64 {
            let v = f64::from(c.clamp(0.0, 1.0));
            if v <= 0.03928 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * channel(self.r) + 0.7152 * channel(self.g) + 0.0722 * channel(self.b)
    }

    /// WCAG 2.1 contrast ratio in `[1.0, 21.0]`.
    /// If `self` is translucent, it is composited over `other` first.
    pub fn contrast_ratio(self, other: Color) -> f64 {
        let fg = if self.a < 1.0 { self.blend_over(other) } else { self };
        let l1 = fg.relative_luminance();
        let l2 = other.relative_luminance();
        let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
        (hi + 0.05) / (lo + 0.05)
    }
}

/// 2D point in DIPs.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Point2D {
    pub x: f64,
    pub y: f64,
}

impl Point2D {
    pub const ZERO: Point2D = Point2D { x: 0.0, y: 0.0 };

    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }

    pub fn distance_to(self, other: Point2D) -> f64 {
        (other.x - self.x).hypot(other.y - self.y)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeMode {
    #[default]
    Light,
    Dark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ThemeConfig {
    pub mode: ThemeMode,
    pub high_contrast: bool,
    pub reduce_motion: bool,
    pub solid_fallback: bool,
}

/// Complete Skydive/Freefall color palette matching Section 2.1 of the UI spec.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Palette {
    pub canopy: Color,
    pub canopy_hi: Color,
    pub canopy_deep: Color,
    pub canopy_soft: Color,
    pub action: Color,
    pub accent_text: Color,
    pub sky: Color,
    pub hold: Color,
    pub hold_deep: Color,
    pub cutaway: Color,
    pub landed: Color,
    pub landed_text: Color,
    pub ink: Color,
    pub ink2: Color,
    pub ink2_ob: Color,
    pub ink3: Color,
    pub surface: Color,
    pub surface_ob: Color,
    pub surface_sunken: Color,
    pub surface_sunken_ob: Color,
    pub card_on: Color,
    pub material_tint: Color,
    pub hairline: Color,
    pub hairline_strong: Color,
    pub altitude_sky: [Color; 4],
}

impl Palette {
    pub fn light() -> Self {
        Self {
            canopy: Color::from_hex(0xFF6233),
            canopy_hi: Color::from_hex(0xFF8F61),
            canopy_deep: Color::from_hex(0xE34A1C),
            canopy_soft: Color::from_hex_alpha(0xFF6233, 0.12),
            action: Color::from_hex(0xC93C12),
            accent_text: Color::from_hex(0xB33A10),
            sky: Color::from_hex(0x5E9BFF),
            hold: Color::from_hex(0xF2A600),
            hold_deep: Color::from_hex(0xD48A00),
            cutaway: Color::from_hex(0xE3365A),
            landed: Color::from_hex(0x1FA971),
            landed_text: Color::from_hex(0x137A50),
            ink: Color::from_hex(0x15171C),
            ink2: Color::from_hex(0x5A606C),
            ink2_ob: Color::from_hex(0x50555F),
            ink3: Color::from_hex(0x8C919C),
            surface: Color::from_hex(0xFFFFFF),
            surface_ob: Color::from_hex(0xFFFFFF),
            surface_sunken: Color::from_hex(0xF2F3F5),
            surface_sunken_ob: Color::from_hex(0xF6F7F9),
            card_on: Color::from_hex(0xFFF3EE),
            material_tint: Color::from_hex_alpha(0xFFFFFF, 0.72),
            hairline: Color::from_hex_alpha(0x15171C, 0.10),
            hairline_strong: Color::from_hex_alpha(0x15171C, 0.16),
            altitude_sky: [
                Color::from_hex(0xA9C6F2),
                Color::from_hex(0xD3DCEF),
                Color::from_hex(0xF8D9C2),
                Color::from_hex(0xF6BE9E),
            ],
        }
    }

    pub fn dark() -> Self {
        Self {
            canopy: Color::from_hex(0xFF7246),
            canopy_hi: Color::from_hex(0xFF9C73),
            canopy_deep: Color::from_hex(0xF0582B),
            canopy_soft: Color::from_hex_alpha(0xFF7246, 0.16),
            action: Color::from_hex(0xC93C12),
            accent_text: Color::from_hex(0xFF9A78),
            sky: Color::from_hex(0x7EAFFF),
            hold: Color::from_hex(0xFFBB2E),
            hold_deep: Color::from_hex(0xE8A010),
            cutaway: Color::from_hex(0xFF5577),
            landed: Color::from_hex(0x38C98B),
            landed_text: Color::from_hex(0x4FD39A),
            ink: Color::from_hex(0xF3F4F7),
            ink2: Color::from_hex(0xA4A9B5),
            ink2_ob: Color::from_hex(0xB4B9C4),
            ink3: Color::from_hex(0x6D7380),
            surface: Color::from_hex(0x1D1F26),
            surface_ob: Color::from_hex(0x17191F),
            surface_sunken: Color::from_hex(0x15171C),
            surface_sunken_ob: Color::from_hex(0x22252D),
            card_on: Color::from_hex(0x3A2620),
            material_tint: Color::from_hex_alpha(0x1E2028, 0.78),
            hairline: Color::from_hex_alpha(0xFFFFFF, 0.09),
            hairline_strong: Color::from_hex_alpha(0xFFFFFF, 0.16),
            altitude_sky: [
                Color::from_hex(0x121A33),
                Color::from_hex(0x1E2747),
                Color::from_hex(0x3B2E4A),
                Color::from_hex(0x5A3542),
            ],
        }
    }

    pub fn for_config(cfg: ThemeConfig) -> Self {
        let mut p = match cfg.mode {
            ThemeMode::Light => Self::light(),
            ThemeMode::Dark => Self::dark(),
        };
        if cfg.high_contrast {
            let hc_border = p.ink.with_alpha(0.35);
            p.hairline = hc_border;
            p.hairline_strong = hc_border;
            p.material_tint = p.surface;
        } else if cfg.solid_fallback {
            p.material_tint = p.surface;
        }
        p
    }
}

/// DirectWrite typography token.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextStyle {
    pub family: &'static str,
    pub fallback: &'static str,
    pub size_dip: f32,
    pub weight: u16,
    pub tabular_nums: bool,
    pub tracking_dip: f32,
}

/// Typography tokens matching Section 2.3 (`Segoe UI Variable` + `Cascadia Mono`).
pub struct Typography;

impl Typography {
    pub const DISPLAY: TextStyle = TextStyle {
        family: "Segoe UI Variable Display",
        fallback: "Segoe UI",
        size_dip: 26.0,
        weight: 600,
        tabular_nums: false,
        tracking_dip: 0.0,
    };
    pub const DISPLAY_OB: TextStyle = TextStyle {
        family: "Segoe UI Variable Display",
        fallback: "Segoe UI",
        size_dip: 28.0,
        weight: 700,
        tabular_nums: false,
        tracking_dip: -0.5,
    };
    pub const TITLE: TextStyle = TextStyle {
        family: "Segoe UI Variable Display",
        fallback: "Segoe UI",
        size_dip: 15.0,
        weight: 600,
        tabular_nums: false,
        tracking_dip: 0.0,
    };
    pub const HEADLINE: TextStyle = TextStyle {
        family: "Segoe UI Variable Text",
        fallback: "Segoe UI",
        size_dip: 13.0,
        weight: 600,
        tabular_nums: false,
        tracking_dip: 0.0,
    };
    pub const BODY: TextStyle = TextStyle {
        family: "Segoe UI Variable Text",
        fallback: "Segoe UI",
        size_dip: 13.0,
        weight: 400,
        tabular_nums: false,
        tracking_dip: 0.0,
    };
    pub const BUBBLE: TextStyle = TextStyle {
        family: "Segoe UI Variable Text",
        fallback: "Segoe UI",
        size_dip: 13.5,
        weight: 500,
        tabular_nums: false,
        tracking_dip: 0.0,
    };
    pub const LABEL: TextStyle = TextStyle {
        family: "Segoe UI Variable Text",
        fallback: "Segoe UI",
        size_dip: 12.0,
        weight: 600,
        tabular_nums: false,
        tracking_dip: 0.0,
    };
    pub const CALLOUT: TextStyle = TextStyle {
        family: "Segoe UI Variable Text",
        fallback: "Segoe UI",
        size_dip: 12.0,
        weight: 400,
        tabular_nums: false,
        tracking_dip: 0.0,
    };
    pub const CAPTION: TextStyle = TextStyle {
        family: "Segoe UI Variable Small",
        fallback: "Segoe UI",
        size_dip: 11.0,
        weight: 500,
        tabular_nums: false,
        tracking_dip: 0.0,
    };
    pub const MONO: TextStyle = TextStyle {
        family: "Cascadia Mono",
        fallback: "Consolas",
        size_dip: 11.0,
        weight: 400,
        tabular_nums: true,
        tracking_dip: 0.0,
    };
    pub const MONO_STRONG: TextStyle = TextStyle {
        family: "Cascadia Mono",
        fallback: "Consolas",
        size_dip: 11.0,
        weight: 600,
        tabular_nums: true,
        tracking_dip: 0.0,
    };
}

/// Converts DIPs (96 DPI logical pixels) to physical pixels at `dpi`.
pub fn dip_to_px(dip: f32, dpi: f32) -> f32 {
    dip * (dpi.max(1.0) / BASE_DPI)
}

/// Converts DIPs to rounded physical pixels.
pub fn dip_to_px_round(dip: f32, dpi: f32) -> i32 {
    dip_to_px(dip, dpi).round() as i32
}

/// Converts physical pixels at `dpi` back to DIPs.
pub fn px_to_dip(px: f32, dpi: f32) -> f32 {
    px * (BASE_DPI / dpi.max(1.0))
}

/// Continuous spring presets matching Section 4.1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpringPreset {
    Follow,
    Snappy,
    Buddy,
    Soft,
    Pop,
}

impl SpringPreset {
    /// Returns `(stiffness k, damping c)`.
    pub const fn params(self) -> (f64, f64) {
        match self {
            Self::Follow => (120.0, 15.774),
            Self::Snappy => (503.5, 36.80),
            Self::Buddy => (223.8, 21.54),
            Self::Soft => (130.5, 20.56),
            Self::Pop => (385.5, 23.56),
        }
    }
}

/// 1D damped harmonic oscillator stepped via sub-stepped semi-implicit Euler.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spring1D {
    pub pos: f64,
    pub vel: f64,
    pub target: f64,
    pub preset: SpringPreset,
}

impl Spring1D {
    pub fn new(initial: f64, preset: SpringPreset) -> Self {
        Self {
            pos: initial,
            vel: 0.0,
            target: initial,
            preset,
        }
    }

    pub fn snap(&mut self, value: f64) {
        self.pos = value;
        self.target = value;
        self.vel = 0.0;
    }

    /// Advances the spring by `dt` seconds (`dt` clamped to `[0.0, 0.05]`).
    pub fn step(&mut self, dt: f64) {
        let dt = dt.clamp(0.0, MAX_STEP_DT);
        if dt <= 0.0 {
            return;
        }
        let (k, c) = self.preset.params();
        // Sub-step at <= 1/240 s so stiff presets (k = 503.5) stay unconditionally stable.
        const MAX_SUBSTEP: f64 = 1.0 / 240.0;
        let steps = (dt / MAX_SUBSTEP).ceil().max(1.0) as u32;
        let h = dt / f64::from(steps);
        for _ in 0..steps {
            let acc = -k * (self.pos - self.target) - c * self.vel;
            self.vel += acc * h;
            self.pos += self.vel * h;
        }
    }

    pub fn is_settled(&self, eps: f64) -> bool {
        (self.pos - self.target).abs() <= eps && self.vel.abs() <= eps
    }
}

/// 2D damped spring built from two independent `Spring1D` axes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spring2D {
    pub x: Spring1D,
    pub y: Spring1D,
}

impl Spring2D {
    pub fn new(initial: Point2D, preset: SpringPreset) -> Self {
        Self {
            x: Spring1D::new(initial.x, preset),
            y: Spring1D::new(initial.y, preset),
        }
    }

    pub fn pos(&self) -> Point2D {
        Point2D::new(self.x.pos, self.y.pos)
    }

    pub fn set_target(&mut self, target: Point2D) {
        self.x.target = target.x;
        self.y.target = target.y;
    }

    pub fn snap(&mut self, p: Point2D) {
        self.x.snap(p.x);
        self.y.snap(p.y);
    }

    pub fn step(&mut self, dt: f64) {
        self.x.step(dt);
        self.y.step(dt);
    }

    pub fn is_settled(&self, eps: f64) -> bool {
        self.x.is_settled(eps) && self.y.is_settled(eps)
    }
}
