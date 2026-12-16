//! Guide / Draw overlay board bridging `freefall_client_core::lines::DrawCommand`
//! with caps (24 active / 8 kept), 6.0 s lifetime + 0.8 s fade, password-field
//! overlap rejection, exact hit-testing for `WS_EX_TRANSPARENT` click-through,
//! markdown link stripping, and SF Symbol -> Segoe Fluent icon mapping.

use freefall_client_core::lines::{DRAW_MIN_ALPHA, DRAW_REFUSED_ICONS, DrawCommand, DrawShape, DrawSpec};
use freefall_client_core::serde_json::{Value, json};

use super::layout::Rect;
use super::theme::{Color, Palette, Point2D};

pub const MAX_ACTIVE_DRAWINGS: usize = 24;
pub const MAX_KEPT_DRAWINGS: usize = 8;
pub const DEFAULT_LIFETIME_SECS: f64 = 6.0;
pub const FADE_OUT_SECS: f64 = 0.8;
pub const CLOSE_BUTTON_SIZE_DIP: f32 = 18.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrawError {
    SecureFieldOverlap,
    LimitReached,
    RefusedIcon,
    InvalidGeometry,
}

impl DrawError {
    pub const fn code(self) -> &'static str {
        match self {
            Self::SecureFieldOverlap => "draw_secure_field",
            Self::LimitReached => "draw_limit",
            Self::RefusedIcon => "draw_refused_icon",
            Self::InvalidGeometry => "draw_invalid_geometry",
        }
    }
}

/// Protocol `draw.event` payload returned when drawings are dismissed or cleared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawEventPayload {
    pub kind: String,
    pub id: Option<String>,
    pub by: String,
}

impl DrawEventPayload {
    pub fn to_json(&self) -> Value {
        match &self.id {
            Some(id) => json!({ "kind": self.kind, "id": id, "by": self.by }),
            None => json!({ "kind": self.kind, "by": self.by }),
        }
    }
}

/// Hit-test result for the DrawPanel pointer tracker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawHit {
    pub id: String,
    pub on_close_button: bool,
    pub is_card: bool,
}

/// A live drawing item on the [`DrawBoard`].
#[derive(Debug, Clone, PartialEq)]
pub struct DrawItem {
    pub id: String,
    pub shape: DrawShape,
    pub spec: DrawSpec,
    pub color: Color,
    pub stroke_width: f64,
    pub points: Vec<Point2D>,
    pub bounds: Rect,
    pub card_rect: Option<Rect>,
    pub close_rect: Rect,
    pub created_at: f64,
    pub expires_at: Option<f64>,
    pub window_id: Option<u64>,
    pub element_id: Option<u32>,
    pub icon_glyph: Option<char>,
    pub sanitized_text: Option<String>,
}

impl DrawItem {
    /// Returns opacity in `[0.0, 1.0]` at monotonic time `t` (linear 0.8 s fade at end).
    pub fn opacity_at(&self, t: f64) -> f32 {
        let Some(exp) = self.expires_at else {
            return 1.0;
        };
        if t >= exp {
            return 0.0;
        }
        let fade_start = exp - FADE_OUT_SECS;
        if t <= fade_start {
            1.0
        } else {
            ((exp - t) / FADE_OUT_SECS).clamp(0.0, 1.0) as f32
        }
    }

    pub fn is_expired(&self, t: f64) -> bool {
        self.expires_at.is_some_and(|exp| t >= exp)
    }
}

/// Checks whether a candidate drawing rect overlaps any password/secure UIA field.
pub fn check_secure_overlap(candidate: Rect, secure_rects: &[Rect]) -> Result<(), DrawError> {
    if secure_rects.iter().any(|&sr| candidate.intersects(sr)) {
        Err(DrawError::SecureFieldOverlap)
    } else {
        Ok(())
    }
}

/// Strips markdown links `[label](url)` -> `label` and bare `http(s)://...` URLs
/// so `card` and `answer` overlays never present clickable phishing links.
pub fn strip_markdown_links(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'['
            && let Some(close_bracket) = input[i + 1..].find(']')
        {
            let after_bracket = i + 1 + close_bracket + 1;
            if after_bracket < bytes.len()
                && bytes[after_bracket] == b'('
                && let Some(close_paren) = input[after_bracket + 1..].find(')')
            {
                let label = &input[i + 1..i + 1 + close_bracket];
                out.push_str(label);
                i = after_bracket + 1 + close_paren + 1;
                continue;
            }
        }
        if input[i..].starts_with("http://") || input[i..].starts_with("https://") {
            let end = input[i..]
                .find(|c: char| c.is_whitespace() || matches!(c, ')' | ']' | '>' | '"' | '\''))
                .map_or(bytes.len(), |rel| i + rel);
            i = end;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Maps common SF Symbol names used by the brain to Segoe Fluent Icons glyphs.
/// Refuses brand-protected icons listed in `DRAW_REFUSED_ICONS`.
pub fn sf_to_segoe_icon(name: &str) -> Result<Option<char>, DrawError> {
    let lower = name.trim().to_ascii_lowercase();
    if DRAW_REFUSED_ICONS.contains(&lower.as_str()) {
        return Err(DrawError::RefusedIcon);
    }
    let glyph = match lower.as_str() {
        "checkmark" | "checkmark.circle" | "checkmark.circle.fill" => Some('\u{E73E}'),
        "xmark" | "xmark.circle" => Some('\u{E711}'),
        "exclamationmark.triangle" | "exclamationmark.circle" => Some('\u{E7BA}'),
        "info.circle" | "info" => Some('\u{E946}'),
        "magnifyingglass" | "search" => Some('\u{E721}'),
        "gear" | "gearshape" => Some('\u{E713}'),
        "arrow.right" => Some('\u{E72A}'),
        "arrow.left" => Some('\u{E72B}'),
        "arrow.up" => Some('\u{E74A}'),
        "arrow.down" => Some('\u{E74B}'),
        "cursorarrow" | "hand.point.up" => Some('\u{E8B0}'),
        "mic" | "mic.fill" => Some('\u{E720}'),
        "lock" | "lock.fill" => Some('\u{E72E}'),
        "doc" | "doc.text" => Some('\u{E8A5}'),
        "folder" => Some('\u{E8B7}'),
        "star" | "star.fill" => Some('\u{E734}'),
        _ => None,
    };
    Ok(glyph)
}

/// Resolves a named x-draw color or `#RRGGBB`/`#RRGGBBAA` hex into a `Color`.
pub fn resolve_draw_color(name: Option<&str>, palette: &Palette) -> Color {
    let Some(raw) = name.map(str::trim).filter(|s| !s.is_empty()) else {
        return palette.canopy;
    };
    if let Some(hex) = raw.strip_prefix('#') {
        if hex.len() == 6
            && let Ok(v) = u32::from_str_radix(hex, 16)
        {
            return Color::from_hex(v);
        }
        if hex.len() == 8
            && let Ok(v) = u32::from_str_radix(hex, 16)
        {
            let rgb = v >> 8;
            let a = ((v & 0xFF) as u8).max(DRAW_MIN_ALPHA) as f32 / 255.0;
            return Color::from_hex_alpha(rgb, a);
        }
    }
    match raw.to_ascii_lowercase().as_str() {
        "red" => palette.cutaway,
        "orange" => palette.canopy,
        "yellow" => palette.hold,
        "green" => palette.landed,
        "mint" => Color::from_hex(0x00C7BE),
        "teal" => Color::from_hex(0x30B0C7),
        "cyan" => Color::from_hex(0x32ADE6),
        "blue" => palette.sky,
        "indigo" => Color::from_hex(0x5856D6),
        "purple" => Color::from_hex(0xAF52DE),
        "pink" => Color::from_hex(0xFF2D55),
        "brown" => Color::from_hex(0xA2845E),
        "gray" => palette.ink3,
        "white" => Color::WHITE,
        "black" => Color::BLACK,
        _ => palette.canopy,
    }
}

/// Active on-screen drawings board with caps, lifetime pruning, security checks, and hit-testing.
#[derive(Debug, Clone, Default)]
pub struct DrawBoard {
    items: Vec<DrawItem>,
    next_serial: u64,
}

impl DrawBoard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn items(&self) -> &[DrawItem] {
        &self.items
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn kept_count(&self) -> usize {
        self.items.iter().filter(|it| it.spec.keep).count()
    }

    /// Removes all drawings whose lifetime has elapsed at monotonic time `t`.
    pub fn prune_expired(&mut self, t: f64) {
        self.items.retain(|it| !it.is_expired(t));
    }

    /// Applies a `DrawCommand` from `freefall_client_core::lines`.
    /// Returns `Ok(Some(id))` for created/erased item IDs or `Ok(None)` for `Clear`/`Point`.
    pub fn add_command(
        &mut self,
        cmd: &DrawCommand,
        t: f64,
        element_rect: Option<Rect>,
        window_id: Option<u64>,
        secure_rects: &[Rect],
        palette: &Palette,
    ) -> Result<Option<String>, DrawError> {
        self.prune_expired(t);

        match cmd {
            DrawCommand::Clear => {
                self.items.clear();
                Ok(None)
            }
            DrawCommand::Point { .. } => Ok(None),
            DrawCommand::Shape(spec) => {
                if spec.shape == DrawShape::Erase {
                    if let Some(target_id) = spec.id.as_deref() {
                        self.items.retain(|it| it.id != target_id);
                        return Ok(Some(target_id.to_string()));
                    }
                    return Ok(None);
                }

                // Icon refusal check.
                let icon_glyph = match spec.icon.as_deref() {
                    Some(name) => sf_to_segoe_icon(name)?,
                    None => None,
                };

                // Enforce active and kept caps (replacing an existing id does not increase count).
                let replacing = spec
                    .id
                    .as_deref()
                    .is_some_and(|id| self.items.iter().any(|it| it.id == id));
                if !replacing {
                    if self.items.len() >= MAX_ACTIVE_DRAWINGS {
                        return Err(DrawError::LimitReached);
                    }
                    if spec.keep && self.kept_count() >= MAX_KEPT_DRAWINGS {
                        return Err(DrawError::LimitReached);
                    }
                }

                let (bounds, points, card_rect) = compute_geometry(spec, element_rect)?;
                check_secure_overlap(bounds, secure_rects)?;

                let id = spec.id.clone().unwrap_or_else(|| {
                    self.next_serial += 1;
                    format!("draw_{}", self.next_serial)
                });
                let stroke_width = spec.width.map_or_else(
                    || match spec.shape {
                        DrawShape::Marker => 16.0,
                        _ => 3.0,
                    },
                    |w| w.clamp(1, 24) as f64,
                );
                let color = resolve_draw_color(spec.color.as_deref(), palette);
                let close_rect = Rect::new(
                    (bounds.x - 4.0).max(0.0),
                    (bounds.y - 4.0).max(0.0),
                    CLOSE_BUTTON_SIZE_DIP,
                    CLOSE_BUTTON_SIZE_DIP,
                );
                let sanitized_text = spec.text.as_deref().map(strip_markdown_links);

                let item = DrawItem {
                    id: id.clone(),
                    shape: spec.shape,
                    spec: spec.clone(),
                    color,
                    stroke_width,
                    points,
                    bounds,
                    card_rect,
                    close_rect,
                    created_at: t,
                    expires_at: if spec.keep {
                        None
                    } else {
                        Some(t + DEFAULT_LIFETIME_SECS)
                    },
                    window_id,
                    element_id: spec.element,
                    icon_glyph,
                    sanitized_text,
                };

                if replacing && let Some(slot) = self.items.iter_mut().find(|it| it.id == id) {
                    *slot = item;
                } else {
                    self.items.push(item);
                }
                Ok(Some(id))
            }
        }
    }

    /// Hit-tests `(x, y)` in DIPs against active non-expired drawings in reverse Z-order.
    pub fn hit_test(&self, x: f64, y: f64, t: f64) -> Option<DrawHit> {
        let px = x as f32;
        let py = y as f32;
        for item in self.items.iter().rev() {
            if item.is_expired(t) {
                continue;
            }
            if item.close_rect.contains(px, py) {
                return Some(DrawHit {
                    id: item.id.clone(),
                    on_close_button: true,
                    is_card: item.card_rect.is_some(),
                });
            }
            if let Some(card) = item.card_rect
                && card.contains(px, py)
            {
                return Some(DrawHit {
                    id: item.id.clone(),
                    on_close_button: false,
                    is_card: true,
                });
            }
            if matches!(item.shape, DrawShape::Step | DrawShape::Label | DrawShape::Text) {
                if item.bounds.contains(px, py) {
                    return Some(DrawHit {
                        id: item.id.clone(),
                        on_close_button: false,
                        is_card: false,
                    });
                }
                continue;
            }
            // Stroked shapes: hit band = max(12.0, stroke_width + 8.0) DIPs.
            let half_band = (item.stroke_width + 8.0).max(12.0) * 0.5;
            if hit_stroked_shape(item, x, y, half_band) {
                return Some(DrawHit {
                    id: item.id.clone(),
                    on_close_button: false,
                    is_card: false,
                });
            }
        }
        None
    }

    /// True when the pointer is not over any drawing, so `DrawPanel` should enable `WS_EX_TRANSPARENT`.
    pub fn should_be_click_through(&self, x: f64, y: f64, t: f64) -> bool {
        self.hit_test(x, y, t).is_none()
    }

    /// Dismisses a single drawing by ID and returns its protocol `draw.event` payload.
    pub fn dismiss(&mut self, id: &str) -> Option<DrawEventPayload> {
        let before = self.items.len();
        self.items.retain(|it| it.id != id);
        if self.items.len() < before {
            Some(DrawEventPayload {
                kind: "dismissed".into(),
                id: Some(id.to_string()),
                by: "user".into(),
            })
        } else {
            None
        }
    }

    /// Dismisses all drawings anchored to a given window handle (`hwnd`).
    pub fn dismiss_window(&mut self, hwnd: u64) -> Vec<DrawEventPayload> {
        let mut events = Vec::new();
        self.items.retain(|it| {
            if it.window_id == Some(hwnd) {
                events.push(DrawEventPayload {
                    kind: "dismissed".into(),
                    id: Some(it.id.clone()),
                    by: "user".into(),
                });
                false
            } else {
                true
            }
        });
        events
    }

    /// Clears all drawings and returns the protocol `draw.event` payload.
    pub fn clear_all(&mut self) -> DrawEventPayload {
        self.items.clear();
        DrawEventPayload {
            kind: "cleared".into(),
            id: None,
            by: "user".into(),
        }
    }
}

fn compute_geometry(
    spec: &DrawSpec,
    element_rect: Option<Rect>,
) -> Result<(Rect, Vec<Point2D>, Option<Rect>), DrawError> {
    let n = &spec.nums;
    match spec.shape {
        DrawShape::Box | DrawShape::Highlight | DrawShape::Ellipse => {
            let rect = if n.len() >= 4 {
                Rect::new(n[0] as f32, n[1] as f32, (n[2] as f32).max(1.0), (n[3] as f32).max(1.0))
            } else if let Some(er) = element_rect {
                er
            } else {
                return Err(DrawError::InvalidGeometry);
            };
            Ok((rect, Vec::new(), None))
        }
        DrawShape::Circle => {
            let rect = if n.len() >= 3 {
                let r = (n[2] as f32).max(1.0);
                Rect::new(n[0] as f32 - r, n[1] as f32 - r, r * 2.0, r * 2.0)
            } else if let Some(er) = element_rect {
                er
            } else {
                return Err(DrawError::InvalidGeometry);
            };
            Ok((rect, Vec::new(), None))
        }
        DrawShape::Line | DrawShape::Arrow => {
            let (p0, p1) = if n.len() >= 4 {
                (
                    Point2D::new(n[0] as f64, n[1] as f64),
                    Point2D::new(n[2] as f64, n[3] as f64),
                )
            } else if n.len() >= 2
                && let Some(er) = element_rect
            {
                (Point2D::new(n[0] as f64, n[1] as f64), er.center())
            } else if let Some(er) = element_rect {
                let c = er.center();
                (Point2D::new((c.x - 48.0).max(0.0), (c.y - 32.0).max(0.0)), c)
            } else {
                return Err(DrawError::InvalidGeometry);
            };
            let bounds = bounds_of_points(&[p0, p1]);
            Ok((bounds, vec![p0, p1], None))
        }
        DrawShape::Stroke | DrawShape::Pen | DrawShape::Marker => {
            if n.len() < 4 || n.len() % 2 != 0 {
                return Err(DrawError::InvalidGeometry);
            }
            let pts: Vec<Point2D> = n
                .chunks_exact(2)
                .map(|c| Point2D::new(c[0] as f64, c[1] as f64))
                .collect();
            let bounds = bounds_of_points(&pts);
            Ok((bounds, pts, None))
        }
        DrawShape::Step => {
            let (cx, cy) = if n.len() >= 2 {
                (n[0] as f32, n[1] as f32)
            } else if let Some(er) = element_rect {
                (er.x + er.w * 0.5, er.y + er.h * 0.5)
            } else {
                return Err(DrawError::InvalidGeometry);
            };
            let rect = Rect::new(cx - 13.0, cy - 13.0, 26.0, 26.0);
            Ok((rect, Vec::new(), None))
        }
        DrawShape::Label | DrawShape::Text => {
            let (x, y) = if n.len() >= 2 {
                (n[0] as f32, n[1] as f32)
            } else if let Some(er) = element_rect {
                (er.right() + 8.0, er.y)
            } else {
                return Err(DrawError::InvalidGeometry);
            };
            let chars = spec.text.as_deref().map_or(6, |t| t.chars().count()) as f32;
            let w = (chars * 7.5 + 28.0).clamp(48.0, 280.0);
            let h = 26.0;
            Ok((Rect::new(x, y, w, h), Vec::new(), None))
        }
        DrawShape::Card | DrawShape::Answer => {
            let (x, y) = if n.len() >= 2 {
                (n[0] as f32, n[1] as f32)
            } else if let Some(er) = element_rect {
                (er.right() + 12.0, er.y)
            } else {
                (40.0, 40.0)
            };
            let w = if spec.shape == DrawShape::Answer { 340.0 } else { 260.0 };
            let lines = spec
                .text
                .as_deref()
                .map_or(2, |t| (t.chars().count() / 36 + 1).clamp(2, 10)) as f32;
            let h = (lines * 18.0 + 36.0).clamp(64.0, 260.0);
            let card = Rect::new(x, y, w, h);
            Ok((card, Vec::new(), Some(card)))
        }
        DrawShape::Erase => Err(DrawError::InvalidGeometry),
    }
}

fn bounds_of_points(pts: &[Point2D]) -> Rect {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for p in pts {
        min_x = min_x.min(p.x);
        min_y = min_y.min(p.y);
        max_x = max_x.max(p.x);
        max_y = max_y.max(p.y);
    }
    Rect::new(
        min_x as f32,
        min_y as f32,
        ((max_x - min_x) as f32).max(1.0),
        ((max_y - min_y) as f32).max(1.0),
    )
}

fn hit_stroked_shape(item: &DrawItem, x: f64, y: f64, half_band: f64) -> bool {
    match item.shape {
        DrawShape::Box | DrawShape::Highlight => {
            let b = item.bounds;
            let x0 = f64::from(b.x);
            let y0 = f64::from(b.y);
            let x1 = f64::from(b.right());
            let y1 = f64::from(b.bottom());
            let corners = [
                Point2D::new(x0, y0),
                Point2D::new(x1, y0),
                Point2D::new(x1, y1),
                Point2D::new(x0, y1),
            ];
            for i in 0..4 {
                let a = corners[i];
                let c = corners[(i + 1) % 4];
                if point_to_segment_distance(Point2D::new(x, y), a, c) <= half_band {
                    return true;
                }
            }
            false
        }
        DrawShape::Circle | DrawShape::Ellipse => {
            let b = item.bounds;
            let rx = (f64::from(b.w) * 0.5).max(0.5);
            let ry = (f64::from(b.h) * 0.5).max(0.5);
            let cx = f64::from(b.x) + rx;
            let cy = f64::from(b.y) + ry;
            let dx = x - cx;
            let dy = y - cy;
            let norm = ((dx / rx).powi(2) + (dy / ry).powi(2)).sqrt();
            // Approximate radial distance to ellipse perimeter.
            let avg_r = (rx + ry) * 0.5;
            (norm - 1.0).abs() * avg_r <= half_band
        }
        DrawShape::Line | DrawShape::Arrow | DrawShape::Stroke | DrawShape::Pen | DrawShape::Marker => {
            for win in item.points.windows(2) {
                if point_to_segment_distance(Point2D::new(x, y), win[0], win[1]) <= half_band {
                    return true;
                }
            }
            false
        }
        _ => item.bounds.contains(x as f32, y as f32),
    }
}

fn point_to_segment_distance(p: Point2D, a: Point2D, b: Point2D) -> f64 {
    let abx = b.x - a.x;
    let aby = b.y - a.y;
    let len_sq = abx * abx + aby * aby;
    if len_sq <= 1e-9 {
        return p.distance_to(a);
    }
    let t = (((p.x - a.x) * abx + (p.y - a.y) * aby) / len_sq).clamp(0.0, 1.0);
    let proj = Point2D::new(a.x + t * abx, a.y + t * aby);
    p.distance_to(proj)
}
