//! The command lines the brain sends in `computer.commands`, the same grammar
//! as the Python and Swift parsers:
//!
//! ```text
//! move X Y            click X Y [left|right|middle] [xN]    double X Y
//! drag X1 Y1 X2 Y2    scroll X Y DX DY                       type "text"
//! press KEY[+KEY]     hold KEY | release KEY                 wait MS
//! press #N            type #N "text"                         focus #N
//! open "App or folder"
//! inspect/say/done/note/task/point ...   (no input: acknowledged as noop)
//! ```
//!
//! The brain strips bullets, backticks and `click(...)` brackets, then sends
//! most lines as the model wrote them: `hotkey ctrl+t`, `click 10, 20` and
//! `type hello` arrive like that and must mean here what the brain checked.
//! Element lines always arrive in the form above.
//!
//! Draw/guide commands (`box`, `highlight`, `circle`, `ellipse`, `line`, `arrow`,
//! `stroke`, `step`, `label`, `card`, `text`, `pen`, `marker`, `erase`, `clear`,
//! `answer`, `point`) parse into [`Line::Draw`] and never post input.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrawShape {
    Box,
    Highlight,
    Circle,
    Ellipse,
    Line,
    Arrow,
    Stroke,
    Step,
    Label,
    Card,
    Text,
    Pen,
    Marker,
    Erase,
    Answer,
}

impl DrawShape {
    pub fn from_verb(v: &str) -> Option<Self> {
        Some(match v {
            "box" => Self::Box,
            "highlight" => Self::Highlight,
            "circle" => Self::Circle,
            "ellipse" => Self::Ellipse,
            "line" => Self::Line,
            "arrow" => Self::Arrow,
            "stroke" => Self::Stroke,
            "step" => Self::Step,
            "label" => Self::Label,
            "card" => Self::Card,
            "text" => Self::Text,
            "pen" => Self::Pen,
            "marker" => Self::Marker,
            "erase" => Self::Erase,
            "answer" => Self::Answer,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Box => "box",
            Self::Highlight => "highlight",
            Self::Circle => "circle",
            Self::Ellipse => "ellipse",
            Self::Line => "line",
            Self::Arrow => "arrow",
            Self::Stroke => "stroke",
            Self::Step => "step",
            Self::Label => "label",
            Self::Card => "card",
            Self::Text => "text",
            Self::Pen => "pen",
            Self::Marker => "marker",
            Self::Erase => "erase",
            Self::Answer => "answer",
        }
    }

    pub fn takes_element(self) -> bool {
        matches!(
            self,
            Self::Box
                | Self::Highlight
                | Self::Circle
                | Self::Ellipse
                | Self::Arrow
                | Self::Step
                | Self::Label
                | Self::Card
                | Self::Answer
        )
    }

    fn takes_label(self) -> bool {
        matches!(
            self,
            Self::Box | Self::Highlight | Self::Circle | Self::Ellipse | Self::Arrow | Self::Step
        )
    }

    fn needs_text(self) -> bool {
        matches!(self, Self::Label | Self::Card | Self::Text | Self::Answer)
    }

    fn takes_width(self) -> bool {
        matches!(
            self,
            Self::Line
                | Self::Arrow
                | Self::Stroke
                | Self::Pen
                | Self::Marker
                | Self::Box
                | Self::Highlight
                | Self::Circle
                | Self::Ellipse
        )
    }

    fn takes_icon(self) -> bool {
        matches!(self, Self::Label | Self::Card | Self::Step | Self::Answer)
    }

    fn paced(self) -> bool {
        matches!(self, Self::Stroke | Self::Pen | Self::Marker)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawSpec {
    pub shape: DrawShape,
    pub nums: Vec<i64>,
    pub element: Option<u32>,
    pub step: Option<i64>,
    pub text: Option<String>,
    pub id: Option<String>,
    pub color: Option<String>,
    pub keep: bool,
    pub icon: Option<String>,
    pub width: Option<i64>,
    pub speed: Option<i64>,
    pub straight: bool,
}

impl DrawSpec {
    pub fn new(shape: DrawShape) -> Self {
        DrawSpec {
            shape,
            nums: Vec::new(),
            element: None,
            step: None,
            text: None,
            id: None,
            color: None,
            keep: false,
            icon: None,
            width: None,
            speed: None,
            straight: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrawCommand {
    Point {
        x: Option<i64>,
        y: Option<i64>,
        element: Option<u32>,
        label: Option<String>,
    },
    Shape(DrawSpec),
    Clear,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Line {
    Move {
        x: i64,
        y: i64,
    },
    Click {
        x: i64,
        y: i64,
        button: Button,
        count: u32,
    },
    Double {
        x: i64,
        y: i64,
    },
    Drag {
        x1: i64,
        y1: i64,
        x2: i64,
        y2: i64,
    },
    Scroll {
        x: i64,
        y: i64,
        dx: i64,
        dy: i64,
    },
    Type {
        text: String,
    },
    Press {
        keys: Vec<String>,
    },
    Hold {
        key: String,
    },
    Release {
        key: String,
    },
    Wait {
        ms: u64,
    },
    PressElement {
        n: u32,
    },
    TypeElement {
        n: u32,
        text: String,
    },
    FocusElement {
        n: u32,
    },
    /// Open or bring forward an app, or open a folder, by name. Posts no input
    /// events, but it acts.
    Open {
        target: String,
    },
    /// On-screen guide/draw command: routed to the overlay backend, never acts.
    Draw(DrawCommand),
    /// say, done, note, task, inspect: nothing is posted.
    NoInput {
        verb: String,
    },
}

pub const MAX_TYPE_CHARS: usize = 2_000;
pub const MAX_WAIT_MS: u64 = 10_000;
pub const MAX_OPEN_CHARS: usize = 200;

pub const DRAW_MAX_LABEL: usize = 120;
pub const DRAW_MAX_TEXT: usize = 120;
pub const DRAW_MAX_CARD: usize = 600;
pub const DRAW_MAX_ANSWER: usize = 4_000;
pub const DRAW_MAX_STROKE_POINTS: usize = 48;
pub const DRAW_MAX_INK_MOVES: usize = 64;
pub const DRAW_MAX_STEP: i64 = 99;
pub const DRAW_MAX_WIDTH: i64 = 24;
pub const DRAW_MIN_SPEED: i64 = 50;
pub const DRAW_MAX_SPEED: i64 = 4_000;
pub const DRAW_MIN_ALPHA: u8 = 0x40;
pub const DRAW_COLORS: &[&str] = &[
    "red", "orange", "yellow", "green", "mint", "teal", "cyan", "blue", "indigo", "purple", "pink", "brown", "gray",
    "white", "black",
];
pub const DRAW_REFUSED_ICONS: &[&str] = &["apple.logo", "applelogo"];

impl Line {
    pub fn is_element(&self) -> bool {
        matches!(
            self,
            Line::PressElement { .. } | Line::TypeElement { .. } | Line::FocusElement { .. }
        )
    }
    /// The frame-pixel point a pointer line acts on (first point for drag).
    pub fn point(&self) -> Option<(i64, i64)> {
        match *self {
            Line::Move { x, y } | Line::Click { x, y, .. } | Line::Double { x, y } | Line::Scroll { x, y, .. } => {
                Some((x, y))
            }
            Line::Drag { x1, y1, .. } => Some((x1, y1)),
            _ => None,
        }
    }
    pub fn posts_input(&self) -> bool {
        !matches!(self, Line::NoInput { .. } | Line::Wait { .. } | Line::Draw(_))
    }
}

/// Arguments, separated by spaces or commas.
fn tokens(rest: &str) -> impl Iterator<Item = &str> {
    rest.split(|c: char| c.is_whitespace() || c == ',')
        .filter(|t| !t.is_empty())
}

/// A whole or decimal number in the i32 range, rounded half to even like the
/// Python and Swift parsers. No exponents.
fn int(tok: Option<&str>) -> Result<i64, String> {
    let t = tok.ok_or("missing number")?;
    let unsigned = t.strip_prefix('-').unwrap_or(t);
    let (whole, part) = unsigned.split_once('.').unwrap_or((unsigned, "0"));
    if [whole, part]
        .iter()
        .any(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err("not a number".into());
    }
    let v = t.parse::<f64>().map_err(|_| "not a number")?;
    if !(i32::MIN as f64..=i32::MAX as f64).contains(&v) {
        return Err("number out of range".into());
    }
    Ok(v.round_ties_even() as i64)
}

/// `#N` and what follows it.
fn element_id(rest: &str) -> Result<(u32, &str), String> {
    let digits = rest.strip_prefix('#').ok_or("missing #N")?;
    let end = digits.find(|c: char| !c.is_ascii_digit()).unwrap_or(digits.len());
    let (n, tail) = digits.split_at(end);
    match n.parse::<u32>() {
        Ok(n) if (1..=100_000).contains(&n) && !tail.starts_with(is_word) => Ok((n, tail.trim())),
        _ => Err("bad element id".into()),
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_quoted(s: &str) -> bool {
    s.len() >= 2 && s.starts_with(['"', '\'']) && s.chars().next() == s.chars().last()
}

/// The text of a line: quoted (`"` or `'`, with `\\ \" \' \n \t` escapes) or as
/// written. An unknown escape stays as it is, so the client types exactly the
/// text the brain checked.
fn unquote(s: &str) -> Result<String, String> {
    let s = s.trim();
    let Some(quote) = s.chars().next().filter(|c| matches!(c, '"' | '\'')) else {
        return Ok(s.into());
    };
    let mut escaped = false;
    let closed = s[1..].chars().any(|c| {
        let end = !escaped && c == quote;
        escaped = !escaped && c == '\\';
        end
    });
    if !closed {
        return Err("unterminated string".into());
    }
    if !is_quoted(s) {
        return Ok(s.into());
    }
    let mut out = String::new();
    let mut chars = s[1..s.len() - 1].chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(c @ ('"' | '\'' | '\\')) => out.push(c),
            Some(c) => out.extend(['\\', c]),
            None => out.push('\\'),
        }
    }
    Ok(out)
}

fn typed(text: String) -> Result<String, String> {
    match text.chars().count() {
        0 => Err("type needs text".into()),
        n if n > MAX_TYPE_CHARS => Err("text too long".into()),
        _ => Ok(text),
    }
}

/// `cmd+shift+t`, `ctrl + t`, `cmd++` (cmd and "+").
fn combo(rest: &str) -> Result<Vec<String>, String> {
    if !rest.contains('+') {
        return Ok(vec![tokens(rest).next().ok_or("missing key")?.to_ascii_lowercase()]);
    }
    let text = rest.split_whitespace().collect::<String>().to_ascii_lowercase();
    let mut keys: Vec<String> = text.split('+').map(String::from).collect();
    if text.ends_with("++") {
        keys.truncate(keys.len() - 2);
        keys.push("+".into());
    }
    if keys.iter().any(String::is_empty) {
        return Err("empty key in combo".into());
    }
    Ok(keys)
}

/// Other names the brain accepts for a verb and sends on unchanged.
fn canonical(verb: &str) -> &str {
    match verb {
        "doubleclick" | "double_click" | "dblclick" => "double",
        "rightclick" | "right_click" => "click",
        "mouse_move" | "hover" => "move",
        "key" | "hotkey" | "keypress" => "press",
        "sleep" => "wait",
        "finish" => "done",
        "write" => "type",
        "rect" | "rectangle" => "box",
        "oval" => "ellipse",
        "polyline" => "stroke",
        "highlighter" => "marker",
        "badge" => "step",
        "eraser" => "erase",
        "callout" => "card",
        v => v,
    }
}

pub fn parse(line: &str) -> Result<Line, String> {
    let line = line.trim();
    let end = line
        .find(|c: char| !(c.is_ascii_alphabetic() || c == '_'))
        .unwrap_or(line.len());
    let (word, rest) = line.split_at(end);
    if rest.starts_with(is_word) {
        return Err(format!(
            "unknown verb {}",
            line.split_whitespace().next().unwrap_or_default()
        ));
    }
    let word = word.to_ascii_lowercase();
    let right = matches!(word.as_str(), "rightclick" | "right_click");
    let verb = canonical(&word);
    let rest = rest.trim();
    if verb == "focus" || (matches!(verb, "press" | "click" | "type") && rest.starts_with('#')) {
        return element(verb, right, rest);
    }
    if verb == "clear" {
        if rest.is_empty() {
            return Ok(Line::Draw(DrawCommand::Clear));
        }
        return Err("clear takes no arguments".into());
    }
    if verb == "point" {
        return parse_point(rest);
    }
    if let Some(shape) = DrawShape::from_verb(verb) {
        return parse_draw(shape, rest).map(|spec| Line::Draw(DrawCommand::Shape(spec)));
    }
    let quoted = rest.strip_prefix(':').unwrap_or(rest); // `type: "text"` is accepted too
    let mut toks = tokens(rest);
    Ok(match verb {
        "move" => Line::Move {
            x: int(toks.next())?,
            y: int(toks.next())?,
        },
        "click" => {
            let (x, y) = (int(toks.next())?, int(toks.next())?);
            let mut button = if right { Button::Right } else { Button::Left };
            let mut count = 1;
            for t in toks {
                match t.to_ascii_lowercase().as_str() {
                    "left" => button = Button::Left,
                    "right" => button = Button::Right,
                    "middle" => button = Button::Middle,
                    "x1" => count = 1,
                    "x2" => count = 2,
                    "x3" => count = 3,
                    _ => return Err(format!("unknown click option {t}")),
                }
            }
            Line::Click { x, y, button, count }
        }
        "double" => Line::Double {
            x: int(toks.next())?,
            y: int(toks.next())?,
        },
        "drag" => Line::Drag {
            x1: int(toks.next())?,
            y1: int(toks.next())?,
            x2: int(toks.next())?,
            y2: int(toks.next())?,
        },
        "scroll" => Line::Scroll {
            x: int(toks.next())?,
            y: int(toks.next())?,
            dx: int(toks.next())?,
            dy: int(toks.next())?,
        },
        "type" => Line::Type {
            text: typed(unquote(quoted)?)?,
        },
        "press" => Line::Press { keys: combo(rest)? },
        "hold" | "release" => {
            let mut key = toks.next().ok_or("missing key")?.to_ascii_lowercase();
            if key == "mouse" {
                // hold mouse [left|right|middle] / release mouse [...]: a button, left by default.
                let button = toks
                    .next()
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_else(|| "left".into());
                if !matches!(button.as_str(), "left" | "right" | "middle") {
                    return Err(format!("unknown mouse button {button:?}"));
                }
                key = format!("mouse_{button}");
            }
            if verb == "hold" {
                Line::Hold { key }
            } else {
                Line::Release { key }
            }
        }
        "wait" => match int(toks.next())? {
            ms if (0..=MAX_WAIT_MS as i64).contains(&ms) => Line::Wait { ms: ms as u64 },
            _ => return Err("wait out of range".into()),
        },
        "open" => {
            let target = unquote(quoted)?;
            if target.trim().is_empty()
                || target.chars().count() > MAX_OPEN_CHARS
                || target.chars().any(char::is_control)
            {
                return Err("open needs an app or folder name".into());
            }
            Line::Open { target }
        }
        "inspect" | "say" | "done" | "note" | "task" => Line::NoInput { verb: verb.into() },
        "" => return Err("empty line".into()),
        other => return Err(format!("unknown verb {other}")),
    })
}

/// `press #N`, `click #N`, `type #N "text"`, `focus #N`.
fn element(verb: &str, right: bool, rest: &str) -> Result<Line, String> {
    let (n, tail) = element_id(rest)?;
    if verb == "type" {
        if !is_quoted(tail) {
            return Err("type #N needs quoted text".into());
        }
        return Ok(Line::TypeElement {
            n,
            text: typed(unquote(tail)?)?,
        });
    }
    if right || !tail.is_empty() {
        return Err(format!("{verb} #N takes no options"));
    }
    Ok(if verb == "focus" {
        Line::FocusElement { n }
    } else {
        Line::PressElement { n }
    })
}

/// Split draw arguments on spaces/commas outside quoted strings.
fn draw_tokens(rest: &str) -> Result<Vec<String>, String> {
    let chars: Vec<char> = rest.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    loop {
        while i < chars.len() && (chars[i].is_whitespace() || chars[i] == ',') {
            i += 1;
        }
        if i >= chars.len() {
            return Ok(out);
        }
        let start = i;
        let q = chars[i];
        if q == '"' || q == '\'' {
            i += 1;
            let mut closed = false;
            while i < chars.len() {
                if chars[i] == '\\' {
                    if i + 1 < chars.len() && chars[i + 1] != '\n' {
                        i += 2;
                        continue;
                    }
                    return Err("unterminated quoted string".into());
                }
                if chars[i] == q {
                    i += 1;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err("unterminated quoted string".into());
            }
        } else {
            while i < chars.len() && !(chars[i].is_whitespace() || matches!(chars[i], ',' | '"' | '\'')) {
                i += 1;
            }
        }
        out.push(chars[start..i].iter().collect());
    }
}

/// `[text](url)` becomes `text` and `<scheme:...>` becomes `scheme:...`.
pub fn strip_links(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'['
            && let Some(close_br) = s[i + 1..].find([']', '\n'])
            && bytes[i + 1 + close_br] == b']'
            && bytes.get(i + 1 + close_br + 1) == Some(&b'(')
        {
            let url_start = i + 1 + close_br + 2;
            if let Some(close_par) = s[url_start..].find([')', '\n'])
                && bytes[url_start + close_par] == b')'
            {
                out.push_str(&s[i + 1..i + 1 + close_br]);
                i = url_start + close_par + 1;
                continue;
            }
        }
        if bytes[i] == b'<'
            && let Some(close_gt) = s[i + 1..].find(|c: char| c == '>' || c.is_whitespace())
            && bytes[i + 1 + close_gt] == b'>'
        {
            let inner = &s[i + 1..i + 1 + close_gt];
            if let Some((scheme, _)) = inner.split_once(':')
                && !scheme.is_empty()
                && scheme.as_bytes()[0].is_ascii_alphabetic()
                && scheme
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'))
            {
                out.push_str(inner);
                i = i + 1 + close_gt + 1;
                continue;
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Returns true when on-screen draw text asks the user for a password or code.
pub fn asks_for_secret(s: &str) -> bool {
    const VERBS: &[&str] = &[
        "enter", "type", "give", "send", "share", "tell", "provide", "paste", "input", "write", "reenter", "re-enter",
        "confirm", "submit", "say", "read out", "what's", "what is",
    ];
    const SECRETS: &[&str] = &[
        "password",
        "passwords",
        "passcode",
        "passcodes",
        "passphrase",
        "passphrases",
        "pin",
        "pins",
        "verification code",
        "verification codes",
        "security code",
        "security codes",
        "one-time code",
        "one-time codes",
        "one time code",
        "one time codes",
        "2fa code",
        "2fa codes",
        "login code",
        "login codes",
        "sms code",
        "sms codes",
        "authentication code",
        "authentication codes",
    ];
    let lower = s.to_ascii_lowercase();
    let is_boundary = |bytes: &[u8], idx: usize| {
        idx == 0 || idx >= bytes.len() || !(bytes[idx].is_ascii_alphanumeric() || bytes[idx] == b'_')
    };
    let bytes = lower.as_bytes();
    for line in lower.split(['\n', '.']) {
        let lb = line.as_bytes();
        for verb in VERBS {
            let mut pos = 0;
            while let Some(rel) = line[pos..].find(verb) {
                let start = pos + rel;
                let end = start + verb.len();
                let left_ok = start == 0 || is_boundary(lb, start - 1);
                let right_ok = is_boundary(lb, end);
                if left_ok && right_ok {
                    let window_end = line[end..]
                        .char_indices()
                        .nth(30)
                        .map_or(line.len(), |(idx, _)| end + idx);
                    let tail = &line[end..];
                    for secret in SECRETS {
                        if let Some(srel) = tail.find(secret) {
                            let s_abs = end + srel;
                            let s_end = s_abs + secret.len();
                            if s_abs <= window_end
                                && (s_abs == 0 || is_boundary(lb, s_abs - 1))
                                && is_boundary(lb, s_end)
                            {
                                let _ = bytes;
                                return true;
                            }
                        }
                    }
                }
                pos = end;
            }
        }
    }
    false
}

fn draw_element_ref(tok: &str) -> Option<u32> {
    let digits = tok.strip_prefix('#')?;
    if digits.is_empty() || digits.len() > 6 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u32>().ok().filter(|&n| (1..=100_000).contains(&n))
}

fn draw_text(raw: &str, shape: DrawShape) -> Result<String, String> {
    let verb = shape.as_str();
    let t = unquote(raw)?;
    if matches!(shape, DrawShape::Card | DrawShape::Answer) {
        let limit = if shape == DrawShape::Card {
            DRAW_MAX_CARD
        } else {
            DRAW_MAX_ANSWER
        };
        let s = t.trim();
        if s.is_empty() {
            return Err(format!("{verb} needs text"));
        }
        if s.chars().count() > limit {
            return Err(format!("{verb} text longer than {limit} chars"));
        }
        if s.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\t')) {
            return Err(format!("{verb} text has control characters"));
        }
        let plain = strip_links(s);
        if asks_for_secret(&plain) {
            return Err(format!(
                "{verb} text asks for a password or code: Freefall never asks for one on screen"
            ));
        }
        return Ok(plain);
    }
    let s: String = t.split_whitespace().collect::<Vec<_>>().join(" ");
    let limit = if shape == DrawShape::Text {
        DRAW_MAX_TEXT
    } else {
        DRAW_MAX_LABEL
    };
    if shape.needs_text() && s.is_empty() {
        return Err(format!("{verb} needs text"));
    }
    if s.chars().count() > limit || s.chars().any(char::is_control) {
        return Err(format!("{verb} text must be 1-{limit} printable chars on one line"));
    }
    if asks_for_secret(&s) {
        return Err(format!(
            "{verb} text asks for a password or code: Freefall never asks for one on screen"
        ));
    }
    Ok(s)
}

fn parse_point(rest: &str) -> Result<Line, String> {
    if rest.is_empty() {
        return Ok(Line::NoInput { verb: "point".into() });
    }
    let toks = draw_tokens(rest)?;
    if toks.is_empty() {
        return Ok(Line::NoInput { verb: "point".into() });
    }
    let (x, y, element, mut i) = if let Some(n) = draw_element_ref(&toks[0]) {
        (None, None, Some(n), 1)
    } else {
        let x = int(toks.first().map(String::as_str))?;
        let y = int(toks.get(1).map(String::as_str))?;
        (Some(x), Some(y), None, 2)
    };
    let label = if i < toks.len() && is_quoted(&toks[i]) {
        let t = unquote(&toks[i])?;
        let s: String = t.split_whitespace().collect::<Vec<_>>().join(" ");
        if s.chars().count() > DRAW_MAX_LABEL || s.chars().any(char::is_control) {
            return Err(format!("point label must be 1-{DRAW_MAX_LABEL} printable chars"));
        }
        if asks_for_secret(&s) {
            return Err("point text asks for a password or code: Freefall never asks for one on screen".into());
        }
        i += 1;
        if s.is_empty() { None } else { Some(s) }
    } else {
        None
    };
    if i < toks.len() {
        return Err(format!("unknown point option '{}'", toks[i]));
    }
    Ok(Line::Draw(DrawCommand::Point { x, y, element, label }))
}

fn is_valid_draw_id(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 24
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn is_valid_hex_color(c: &str) -> bool {
    let Some(hex) = c.strip_prefix('#') else {
        return false;
    };
    (hex.len() == 6 || hex.len() == 8) && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_valid_icon(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 48
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.')
}

fn parse_draw_options(spec: &mut DrawSpec, opts: &[String]) -> Result<(), String> {
    let verb = spec.shape.as_str();
    for o in opts {
        let (key_raw, eq, value) = match o.split_once('=') {
            Some((k, v)) => (k, true, v),
            None => (o.as_str(), false, ""),
        };
        let key = key_raw.to_ascii_lowercase();
        if o.starts_with('@') || (key == "id" && eq) {
            let name = o.strip_prefix('@').unwrap_or(value);
            if !is_valid_draw_id(name) {
                return Err(format!("bad id '{o}': 1-24 letters, digits, - or _"));
            }
            spec.id = Some(name.to_string());
        } else if key == "keep" && !eq {
            spec.keep = true;
        } else if key == "straight" && !eq && spec.shape == DrawShape::Arrow {
            spec.straight = true;
        } else if ((key == "color" || key == "colour") && eq) || (!eq && DRAW_COLORS.contains(&key.as_str())) {
            let c = if eq { value } else { key.as_str() };
            let low = c.to_ascii_lowercase();
            if DRAW_COLORS.contains(&low.as_str()) {
                spec.color = Some(low);
            } else if is_valid_hex_color(c) {
                if c.len() == 9 && u8::from_str_radix(&c[7..9], 16).unwrap_or(0) < DRAW_MIN_ALPHA {
                    return Err(format!(
                        "color '{c}' is nearly invisible: alpha at least {DRAW_MIN_ALPHA:02x}"
                    ));
                }
                spec.color = Some(low);
            } else {
                return Err(format!("unknown color '{c}'"));
            }
        } else if key == "icon" && eq && spec.shape.takes_icon() {
            if !is_valid_icon(value) {
                return Err(format!("bad icon '{value}'"));
            }
            if DRAW_REFUSED_ICONS.contains(&value) {
                return Err(format!(
                    "icon '{value}' is not allowed: a drawing never wears the system's marks"
                ));
            }
            spec.icon = Some(value.to_string());
        } else if key == "width" && eq && spec.shape.takes_width() {
            match int(Some(value)) {
                Ok(w) if (1..=DRAW_MAX_WIDTH).contains(&w) => spec.width = Some(w),
                _ => return Err(format!("width must be 1-{DRAW_MAX_WIDTH}")),
            }
        } else if key == "speed" && eq && spec.shape.paced() {
            let s = match value.to_ascii_lowercase().as_str() {
                "slow" => Ok(300),
                "normal" => Ok(700),
                "fast" => Ok(1600),
                _ => int(Some(value)),
            };
            match s {
                Ok(v) if (DRAW_MIN_SPEED..=DRAW_MAX_SPEED).contains(&v) => spec.speed = Some(v),
                _ => {
                    return Err(format!(
                        "speed must be slow, normal, fast or {DRAW_MIN_SPEED}-{DRAW_MAX_SPEED}"
                    ));
                }
            }
        } else {
            return Err(format!("unknown {verb} option '{o}'"));
        }
    }
    Ok(())
}

fn parse_draw(shape: DrawShape, rest: &str) -> Result<DrawSpec, String> {
    let verb = shape.as_str();
    let mut toks = draw_tokens(rest)?;
    if shape == DrawShape::Answer
        && let Some(first) = toks.first_mut()
        && let Some(stripped) = first.strip_prefix(':')
    {
        *first = stripped.to_string();
        if first.is_empty() {
            toks.remove(0);
        }
    }
    if toks.is_empty() {
        return Err(format!("{verb} needs arguments"));
    }
    let first = &toks[0];
    let starts_structured = int(Some(first)).is_ok()
        || draw_element_ref(first).is_some()
        || is_quoted(first)
        || (shape == DrawShape::Erase && first.starts_with('@'));
    if shape == DrawShape::Answer && !starts_structured {
        let body = rest.trim().strip_prefix(':').unwrap_or(rest).trim();
        toks = vec![format!("\"{}\"", body.replace('"', "\\\""))];
    } else if !starts_structured {
        return Err(format!("{verb} needs coordinates, #N, or quoted text"));
    }

    let mut spec = DrawSpec::new(shape);
    let mut i = 0;
    if shape == DrawShape::Step {
        let k = int(toks.first().map(String::as_str)).map_err(|_| "step needs K X Y or K #N")?;
        if !(1..=DRAW_MAX_STEP).contains(&k) {
            return Err(format!("step number must be 1-{DRAW_MAX_STEP}"));
        }
        spec.step = Some(k);
        i = 1;
    }
    if i < toks.len()
        && let Some(n) = draw_element_ref(&toks[i])
    {
        if !shape.takes_element() {
            return Err(format!("{verb} takes coordinates, not #N"));
        }
        spec.element = Some(n);
        i += 1;
    } else {
        while i < toks.len()
            && let Ok(v) = int(Some(&toks[i]))
        {
            spec.nums.push(v);
            i += 1;
        }
    }
    if i < toks.len() && is_quoted(&toks[i]) {
        let t = draw_text(&toks[i], shape)?;
        if !shape.takes_label() && !shape.needs_text() {
            return Err(format!("{verb} takes no text"));
        }
        if !t.is_empty() {
            spec.text = Some(t);
        }
        i += 1;
    }
    parse_draw_options(&mut spec, &toks[i..])?;
    if shape.needs_text() && spec.text.is_none() {
        return Err(format!("{verb} needs text"));
    }
    if spec.element.is_none() {
        let n = spec.nums.len();
        match shape {
            DrawShape::Box | DrawShape::Highlight | DrawShape::Ellipse => {
                if n != 4 {
                    return Err(format!("{verb} needs X Y W H or #N"));
                }
                if spec.nums[2] <= 0 || spec.nums[3] <= 0 {
                    return Err(format!("{verb} needs positive W H"));
                }
            }
            DrawShape::Circle => {
                if n != 3 {
                    return Err("circle needs X Y R".into());
                }
                if spec.nums[2] <= 0 {
                    return Err("circle needs a positive R".into());
                }
            }
            DrawShape::Line | DrawShape::Arrow => {
                if n != 4 {
                    return Err(format!("{verb} needs X1 Y1 X2 Y2"));
                }
                if spec.nums[0] == spec.nums[2] && spec.nums[1] == spec.nums[3] {
                    return Err(format!("{verb} needs two different points"));
                }
            }
            DrawShape::Label | DrawShape::Card | DrawShape::Text | DrawShape::Step => {
                if n != 2 {
                    return Err(format!("{verb} needs X Y"));
                }
            }
            DrawShape::Stroke => {
                if n % 2 != 0 || !(4..=2 * DRAW_MAX_STROKE_POINTS).contains(&n) {
                    return Err("stroke needs 2-48 points: X1 Y1 X2 Y2 ...".into());
                }
            }
            DrawShape::Pen | DrawShape::Marker => {
                if n % 2 != 0 || !(4..=2 + 2 * DRAW_MAX_INK_MOVES).contains(&n) {
                    return Err(format!("{verb} needs X Y then 1-{DRAW_MAX_INK_MOVES} moves DX DY"));
                }
            }
            DrawShape::Erase => {
                let by_id = n == 0 && spec.id.is_some() && spec.color.is_none() && !spec.keep && spec.icon.is_none();
                let by_rect = n == 4
                    && spec.id.is_none()
                    && spec.color.is_none()
                    && !spec.keep
                    && spec.nums[2] > 0
                    && spec.nums[3] > 0;
                if !by_id && !by_rect {
                    return Err("erase needs @id or X Y W H".into());
                }
            }
            DrawShape::Answer => {
                if n != 0 && n != 2 {
                    return Err("answer needs \"text\" (answer \"...\", answer #N \"...\", answer X Y \"...\")".into());
                }
            }
        }
    }
    Ok(spec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_demo_script_and_elements() {
        assert_eq!(parse("move 640 360").unwrap(), Line::Move { x: 640, y: 360 });
        assert_eq!(
            parse("click 640 360 right x2").unwrap(),
            Line::Click {
                x: 640,
                y: 360,
                button: Button::Right,
                count: 2
            }
        );
        assert_eq!(
            parse(r#"type "hello \"you\"\n""#).unwrap(),
            Line::Type {
                text: "hello \"you\"\n".into()
            }
        );
        assert_eq!(
            parse("press cmd+Space").unwrap(),
            Line::Press {
                keys: vec!["cmd".into(), "space".into()]
            }
        );
        assert_eq!(parse("press #3").unwrap(), Line::PressElement { n: 3 });
        assert_eq!(parse("click #3").unwrap(), Line::PressElement { n: 3 });
        assert_eq!(
            parse(r#"type #2 "Jev""#).unwrap(),
            Line::TypeElement {
                n: 2,
                text: "Jev".into()
            }
        );
        assert_eq!(parse("focus #9").unwrap(), Line::FocusElement { n: 9 });
        assert_eq!(
            parse(r#"say "This is a dry run.""#).unwrap(),
            Line::NoInput { verb: "say".into() }
        );
        assert_eq!(parse("drag 1 2 3 4").unwrap().point(), Some((1, 2)));
        assert_eq!(parse("hold Control").unwrap(), Line::Hold { key: "control".into() });
        assert_eq!(
            parse("hold mouse").unwrap(),
            Line::Hold {
                key: "mouse_left".into()
            }
        );
        assert_eq!(
            parse("hold mouse right").unwrap(),
            Line::Hold {
                key: "mouse_right".into()
            }
        );
        assert_eq!(
            parse("release mouse").unwrap(),
            Line::Release {
                key: "mouse_left".into()
            }
        );
        assert_eq!(parse("release all").unwrap(), Line::Release { key: "all".into() });
        assert!(parse("hold mouse sideways").is_err());
    }

    /// Lines the Python parser accepts and sends on unchanged.
    #[test]
    fn reads_lines_as_models_write_them() {
        let click = |x, y, button| Line::Click { x, y, button, count: 1 };
        assert_eq!(parse("CLICK 10, 20").unwrap(), click(10, 20, Button::Left));
        assert_eq!(parse("click 10.6 20.5").unwrap(), click(11, 20, Button::Left)); // half to even
        assert_eq!(parse("right_click 3 4").unwrap(), click(3, 4, Button::Right));
        assert_eq!(parse("double_click 3 4").unwrap(), Line::Double { x: 3, y: 4 });
        assert_eq!(parse("hover 3 4").unwrap(), Line::Move { x: 3, y: 4 });
        assert_eq!(parse("sleep 250 ms").unwrap(), Line::Wait { ms: 250 });
        for (line, keys) in [
            ("hotkey ctrl + t", ["ctrl", "t"]),
            ("press cmd++", ["cmd", "+"]),
            ("press cmd+,", ["cmd", ","]),
        ] {
            assert_eq!(
                parse(line).unwrap(),
                Line::Press {
                    keys: keys.map(String::from).into()
                },
                "{line}"
            );
        }
        for (line, text) in [
            ("type hello", "hello"),
            ("write 'hi'", "hi"),
            (r#"type: "a""#, "a"),
            (r#"type "it\'s""#, "it's"),
            (r#"type "C:\dir""#, r"C:\dir"),
            (r#"type "a" b"#, r#""a" b"#),
        ] {
            assert_eq!(parse(line).unwrap(), Line::Type { text: text.into() }, "{line}");
        }
    }

    #[test]
    fn parses_open() {
        let open = parse(r#"open "Notepad""#).unwrap();
        assert_eq!(
            open,
            Line::Open {
                target: "Notepad".into()
            }
        );
        assert!(open.posts_input(), "open acts, so the mode gate applies");
    }

    #[test]
    fn rejects_malformed_lines() {
        for bad in [
            "",
            "click",
            "click 1",
            "click 1 2 sideways",
            "click 1 2 x9",
            "click 1e3 2",
            "click1 2",
            r#"type "cut off"#,
            r#"type """#,
            "press",
            "press a++b",
            "press +",
            "focus 3",
            "press #0",
            "press #3 x2",
            "right_click #3",
            "type #2 hello",
            "hold mouse sideways",
            "wait 99999",
            "scroll 0 0 0 2147483648",
            r#"open """#,
            "open \"a\nb\"",
            "rm -rf /",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        let long = format!("type \"{}\"", "a".repeat(MAX_TYPE_CHARS + 1));
        assert!(parse(&long).is_err());
    }

    #[test]
    fn parses_draw_and_guide_commands() {
        let b = parse(r#"box 10 20 100 50 "Click here" @btn1 color=blue width=3 keep"#).unwrap();
        assert!(!b.posts_input());
        let Line::Draw(DrawCommand::Shape(spec)) = b else {
            panic!("expected draw shape");
        };
        assert_eq!(spec.shape, DrawShape::Box);
        assert_eq!(spec.nums, vec![10, 20, 100, 50]);
        assert_eq!(spec.text.as_deref(), Some("Click here"));
        assert_eq!(spec.id.as_deref(), Some("btn1"));
        assert_eq!(spec.color.as_deref(), Some("blue"));
        assert_eq!(spec.width, Some(3));
        assert!(spec.keep);

        assert_eq!(
            parse(r#"point 320 180 "Look""#).unwrap(),
            Line::Draw(DrawCommand::Point {
                x: Some(320),
                y: Some(180),
                element: None,
                label: Some("Look".into()),
            })
        );
        assert_eq!(
            parse("point #4").unwrap(),
            Line::Draw(DrawCommand::Point {
                x: None,
                y: None,
                element: Some(4),
                label: None,
            })
        );
        assert_eq!(parse("clear").unwrap(), Line::Draw(DrawCommand::Clear));

        // Circle, arrow, step, label, card, pen, highlight, eraser/erase, answer
        let Line::Draw(DrawCommand::Shape(c)) = parse("circle 50 60 25 red").unwrap() else {
            panic!("expected circle");
        };
        assert_eq!(
            (c.shape, c.nums, c.color.as_deref()),
            (DrawShape::Circle, vec![50, 60, 25], Some("red"))
        );

        let Line::Draw(DrawCommand::Shape(a)) = parse("arrow 10 20 80 90 straight").unwrap() else {
            panic!("expected arrow");
        };
        assert_eq!(a.shape, DrawShape::Arrow);
        assert!(a.straight);

        let Line::Draw(DrawCommand::Shape(s)) = parse(r#"step 2 100 200 "Next""#).unwrap() else {
            panic!("expected step");
        };
        assert_eq!((s.shape, s.step, s.nums), (DrawShape::Step, Some(2), vec![100, 200]));

        let Line::Draw(DrawCommand::Shape(l)) = parse(r#"label #3 "Save" icon=star.fill"#).unwrap() else {
            panic!("expected label");
        };
        assert_eq!(
            (l.shape, l.element, l.icon.as_deref()),
            (DrawShape::Label, Some(3), Some("star.fill"))
        );

        let Line::Draw(DrawCommand::Shape(card)) =
            parse(r#"card 10 20 "See [docs](https://example.com) and <https://a.test>""#).unwrap()
        else {
            panic!("expected card");
        };
        assert_eq!(card.text.as_deref(), Some("See docs and https://a.test"));

        let Line::Draw(DrawCommand::Shape(pen)) = parse("pen 10 10 5 5 10 -3 speed=fast").unwrap() else {
            panic!("expected pen");
        };
        assert_eq!((pen.shape, pen.speed), (DrawShape::Pen, Some(1600)));

        let Line::Draw(DrawCommand::Shape(hl)) = parse("highlight 5 5 40 20 yellow").unwrap() else {
            panic!("expected highlight");
        };
        assert_eq!((hl.shape, hl.color.as_deref()), (DrawShape::Highlight, Some("yellow")));

        let Line::Draw(DrawCommand::Shape(er)) = parse("eraser @btn1").unwrap() else {
            panic!("expected erase");
        };
        assert_eq!((er.shape, er.id.as_deref()), (DrawShape::Erase, Some("btn1")));

        let Line::Draw(DrawCommand::Shape(ans)) = parse(r#"answer "Done""#).unwrap() else {
            panic!("expected answer");
        };
        assert_eq!((ans.shape, ans.text.as_deref()), (DrawShape::Answer, Some("Done")));
    }

    #[test]
    fn rejects_invalid_or_unsafe_draw_commands() {
        for bad in [
            "box 10 20 0 10",
            "circle 10 10 -5",
            "arrow 5 5 5 5",
            "clear extra",
            r#"label 10 20 "Please enter your password""#,
            r#"card 10 20 "Share the 2fa code""#,
            r#"label 10 20 "ok" icon=apple.logo"#,
            "box 10 20 30 40 color=#ff000010",
            "erase",
            "step 0 10 20",
            "pen 10 10",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }
}
