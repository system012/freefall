//! Application settings schema (`%LOCALAPPDATA%\Freefall\settings.json`),
//! 6-clock telemetry, searchable `TaskBook` history, and `UiBridge` connecting
//! `freefall_client_core::session::ClientEvent` to `BuddyModel`, `DrawBoard`, and `TaskBook`.

use freefall_client_core::protocol::{DEFAULT_BRAIN_URL, Mode, TaskUpdated};
use freefall_client_core::serde_json::{self, Value, json};
use freefall_client_core::session::{ClientEvent, ClientStateKind};

use super::buddy::{BuddyModel, BuddyState};
use super::draw::DrawBoard;
use super::flight::FlightSpeed;
use super::layout::Rect;
use super::onboarding::ProviderId;
use super::theme::{Palette, ThemeConfig};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SttEngine {
    LocalWhisper,
    #[default]
    Cloud,
}

impl SttEngine {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LocalWhisper => "local-whisper",
            Self::Cloud => "cloud",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "local-whisper" => Some(Self::LocalWhisper),
            "cloud" => Some(Self::Cloud),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TtsEngine {
    #[default]
    WindowsSpeech,
    OpenAi,
}

impl TtsEngine {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WindowsSpeech => "windows-speech",
            Self::OpenAi => "openai",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "windows-speech" => Some(Self::WindowsSpeech),
            "openai" => Some(Self::OpenAi),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PointerTolerance {
    #[default]
    Standard,
    Generous,
    Strict,
}

impl PointerTolerance {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Generous => "generous",
            Self::Strict => "strict",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "standard" => Some(Self::Standard),
            "generous" => Some(Self::Generous),
            "strict" => Some(Self::Strict),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum CaptureScopeSetting {
    #[default]
    FullScreen,
    PrivateApp(String),
}

/// Current persisted settings schema version.
/// - Version 1 migrates legacy `follow_cursor: true` installs to `false` once.
/// - Version 2 normalizes ChatGPT plan defaults (`"default"`) and empty STT/TTS defaults.
pub const SETTINGS_VERSION: u32 = 2;

/// DPI scale factor relative to Windows 96 DPI baseline (`>= 1.0`).
pub fn dpi_scale(dpi: f32) -> f32 {
    (dpi / crate::ui::theme::BASE_DPI).max(1.0)
}

/// Converts logical DIPs to rounded physical pixels at `dpi`.
pub fn scale_dip_to_px(dip: f32, dpi: f32) -> i32 {
    (dip * dpi_scale(dpi)).round() as i32
}

/// Converts physical pixels to logical DIPs at `dpi`.
pub fn px_to_dip(px: f32, dpi: f32) -> f32 {
    px / dpi_scale(dpi)
}

/// High-level System Tray click classification for `NOTIFYICON_VERSION_4` messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayClickKind {
    Left,
    Right,
}

/// Classifies the `lparam` of a `WM_TRAY_ICON` message under `NOTIFYICON_VERSION_4`.
///
/// Under `NOTIFYICON_VERSION_4`, a single left-click delivers both `WM_LBUTTONUP` (`0x0202`)
/// and `NIN_SELECT` (`0x0400`), and a single right-click delivers both `WM_RBUTTONUP` (`0x0205`)
/// and `WM_CONTEXTMENU` (`0x007B`). Matching only the v4 semantic events guarantees 1 click = 1 action
/// with zero double-toggle.
pub fn classify_tray_event(lparam: isize) -> Option<TrayClickKind> {
    const NIN_SELECT: u32 = 0x0400;
    const NIN_KEYSELECT: u32 = 0x0401;
    const WM_CONTEXTMENU: u32 = 0x007B;

    let event = (lparam & 0xFFFF) as u32;
    match event {
        NIN_SELECT | NIN_KEYSELECT => Some(TrayClickKind::Left),
        WM_CONTEXTMENU => Some(TrayClickKind::Right),
        _ => None,
    }
}

/// Persisted Windows application settings (`%LOCALAPPDATA%\Freefall\settings.json`).
#[derive(Debug, Clone, PartialEq)]
pub struct AppSettings {
    pub settings_version: u32,
    pub mode: Mode,
    pub drive_consent: bool,
    pub speed: FlightSpeed,
    pub show_buddy: bool,
    pub follow_cursor: bool,
    pub draw_enabled: bool,
    pub draw_visible: bool,
    pub let_model_see_freefall: bool,
    pub stt_engine: SttEngine,
    pub tts_enabled: bool,
    pub tts_engine: TtsEngine,
    pub tts_rate: f32,
    pub provider: ProviderId,
    pub model: String,
    pub stt_model: String,
    pub tts_model: String,
    pub brain_url: String,
    pub auto_start_brain: bool,
    pub hotkey_ptt: String,
    pub hotkey_open: String,
    pub hotkey_voice_toggle: String,
    pub capture_scope: CaptureScopeSetting,
    pub command_bar_pos: Option<(f32, f32)>,
    pub reduce_motion: bool,
    pub confirm_countdown_s: u32,
    pub pointer_tolerance: PointerTolerance,
    pub onboarding_step: Option<String>,
    pub open_at_login: bool,
    pub remember_tasks: bool,
    /// Optional selected WASAPI capture device ID (`None` = Windows system default).
    pub microphone_id: Option<String>,
    /// Optional ISO 639-1 speech-to-text language hint (e.g. `"it"`, `"en"`; `None` = auto-detect).
    pub stt_language: Option<String>,
}

impl Default for AppSettings {
    fn default() -> Self {
        let preset = ProviderId::OpenAi.preset();
        Self {
            settings_version: SETTINGS_VERSION,
            mode: Mode::DryRun,
            drive_consent: false,
            speed: FlightSpeed::Normal,
            show_buddy: true,
            follow_cursor: false,
            draw_enabled: true,
            draw_visible: true,
            let_model_see_freefall: false,
            stt_engine: SttEngine::Cloud,
            tts_enabled: false,
            tts_engine: TtsEngine::WindowsSpeech,
            tts_rate: 1.0,
            provider: ProviderId::OpenAi,
            model: preset.default_model.to_string(),
            stt_model: preset.default_stt_model.to_string(),
            tts_model: preset.default_tts_model.to_string(),
            brain_url: DEFAULT_BRAIN_URL.to_string(),
            auto_start_brain: true,
            hotkey_ptt: "Ctrl+Space".to_string(),
            hotkey_open: "Ctrl+Alt+Space".to_string(),
            hotkey_voice_toggle: "Ctrl+D".to_string(),
            capture_scope: CaptureScopeSetting::FullScreen,
            command_bar_pos: None,
            reduce_motion: false,
            confirm_countdown_s: 5,
            pointer_tolerance: PointerTolerance::Standard,
            onboarding_step: Some("agent".to_string()),
            open_at_login: false,
            remember_tasks: true,
            microphone_id: None,
            stt_language: None,
        }
    }
}

impl AppSettings {
    /// Serializes settings into a pretty JSON string for `%LOCALAPPDATA%\Freefall\settings.json`.
    pub fn to_json_string(&self) -> String {
        let scope_json = match &self.capture_scope {
            CaptureScopeSetting::FullScreen => json!({ "kind": "full_screen" }),
            CaptureScopeSetting::PrivateApp(app) => json!({ "kind": "private_app", "app": app }),
        };
        let bar_pos = self.command_bar_pos.map(|(x, y)| json!([x, y]));
        let val = json!({
            "settings_version": self.settings_version,
            "mode": self.mode.as_str(),
            "drive_consent": self.drive_consent,
            "speed": self.speed.as_str(),
            "show_buddy": self.show_buddy,
            "follow_cursor": self.follow_cursor,
            "draw_enabled": self.draw_enabled,
            "draw_visible": self.draw_visible,
            "let_model_see_freefall": self.let_model_see_freefall,
            "stt_engine": self.stt_engine.as_str(),
            "tts_enabled": self.tts_enabled,
            "tts_engine": self.tts_engine.as_str(),
            "tts_rate": self.tts_rate,
            "provider": self.provider.as_str(),
            "model": self.model,
            "stt_model": self.stt_model,
            "tts_model": self.tts_model,
            "brain_url": self.brain_url,
            "auto_start_brain": self.auto_start_brain,
            "hotkey_ptt": self.hotkey_ptt,
            "hotkey_open": self.hotkey_open,
            "hotkey_voice_toggle": self.hotkey_voice_toggle,
            "capture_scope": scope_json,
            "command_bar_pos": bar_pos,
            "reduce_motion": self.reduce_motion,
            "confirm_countdown_s": self.confirm_countdown_s,
            "pointer_tolerance": self.pointer_tolerance.as_str(),
            "onboarding_step": self.onboarding_step,
            "open_at_login": self.open_at_login,
            "remember_tasks": self.remember_tasks,
            "microphone_id": self.microphone_id,
            "stt_language": self.stt_language,
        });
        serde_json::to_string_pretty(&val).expect("settings serialize")
    }

    /// Parses settings JSON, falling back to safe defaults for missing or unknown fields.
    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        let v: Value = serde_json::from_str(raw).map_err(|e| format!("invalid settings json: {e}"))?;
        let mut s = Self::default();
        let loaded_version = v.get("settings_version").and_then(Value::as_u64).unwrap_or(0) as u32;

        if let Some(m) = v.get("mode").and_then(Value::as_str).and_then(Mode::parse) {
            s.mode = m;
        }
        if let Some(b) = v.get("drive_consent").and_then(Value::as_bool) {
            s.drive_consent = b;
        }
        // Invariant: Drive mode cannot remain selected without drive_consent.
        if s.mode == Mode::Drive && !s.drive_consent {
            s.mode = Mode::DryRun;
        }
        if let Some(sp) = v.get("speed").and_then(Value::as_str).and_then(FlightSpeed::parse) {
            s.speed = sp;
        }
        if let Some(b) = v.get("show_buddy").and_then(Value::as_bool) {
            s.show_buddy = b;
        }
        if let Some(b) = v.get("follow_cursor").and_then(Value::as_bool) {
            s.follow_cursor = b;
        }
        if let Some(b) = v.get("draw_enabled").and_then(Value::as_bool) {
            s.draw_enabled = b;
        }
        if let Some(b) = v.get("draw_visible").and_then(Value::as_bool) {
            s.draw_visible = b;
        }
        if let Some(b) = v.get("let_model_see_freefall").and_then(Value::as_bool) {
            s.let_model_see_freefall = b;
        }
        if let Some(e) = v.get("stt_engine").and_then(Value::as_str).and_then(SttEngine::parse) {
            s.stt_engine = e;
        }
        if let Some(b) = v.get("tts_enabled").and_then(Value::as_bool) {
            s.tts_enabled = b;
        }
        if let Some(e) = v.get("tts_engine").and_then(Value::as_str).and_then(TtsEngine::parse) {
            s.tts_engine = e;
        }
        if let Some(r) = v.get("tts_rate").and_then(Value::as_f64) {
            s.tts_rate = (r as f32).clamp(0.5, 2.0);
        }
        if let Some(p) = v.get("provider").and_then(Value::as_str).and_then(ProviderId::parse) {
            s.provider = p;
        }
        if let Some(m) = v.get("model").and_then(Value::as_str) {
            s.model = m.to_string();
        }
        if let Some(m) = v.get("stt_model").and_then(Value::as_str) {
            s.stt_model = m.to_string();
        }
        if let Some(m) = v.get("tts_model").and_then(Value::as_str) {
            s.tts_model = m.to_string();
        }
        if let Some(u) = v.get("brain_url").and_then(Value::as_str) {
            s.brain_url = u.to_string();
        }
        if let Some(b) = v.get("auto_start_brain").and_then(Value::as_bool) {
            s.auto_start_brain = b;
        }
        if let Some(h) = v.get("hotkey_ptt").and_then(Value::as_str) {
            s.hotkey_ptt = h.to_string();
        }
        if let Some(h) = v.get("hotkey_open").and_then(Value::as_str) {
            s.hotkey_open = h.to_string();
        }
        if let Some(h) = v.get("hotkey_voice_toggle").and_then(Value::as_str) {
            s.hotkey_voice_toggle = h.to_string();
        }
        if let Some(sc) = v.get("capture_scope").and_then(Value::as_object) {
            if sc.get("kind").and_then(Value::as_str) == Some("private_app")
                && let Some(app) = sc.get("app").and_then(Value::as_str)
            {
                s.capture_scope = CaptureScopeSetting::PrivateApp(app.to_string());
            } else {
                s.capture_scope = CaptureScopeSetting::FullScreen;
            }
        }
        if let Some(arr) = v.get("command_bar_pos").and_then(Value::as_array)
            && arr.len() == 2
            && let (Some(x), Some(y)) = (arr[0].as_f64(), arr[1].as_f64())
        {
            s.command_bar_pos = Some((x as f32, y as f32));
        }
        if let Some(b) = v.get("reduce_motion").and_then(Value::as_bool) {
            s.reduce_motion = b;
        }
        if let Some(c) = v.get("confirm_countdown_s").and_then(Value::as_u64) {
            s.confirm_countdown_s = (c as u32).clamp(1, 10);
        }
        if let Some(pt) = v
            .get("pointer_tolerance")
            .and_then(Value::as_str)
            .and_then(PointerTolerance::parse)
        {
            s.pointer_tolerance = pt;
        }
        if let Some(ob) = v.get("onboarding_step") {
            s.onboarding_step = ob.as_str().map(str::to_string);
        }
        if let Some(b) = v.get("open_at_login").and_then(Value::as_bool) {
            s.open_at_login = b;
        }
        if let Some(b) = v.get("remember_tasks").and_then(Value::as_bool) {
            s.remember_tasks = b;
        }
        if let Some(mic) = v.get("microphone_id") {
            s.microphone_id = mic
                .as_str()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string);
        }
        if let Some(lang) = v.get("stt_language") {
            s.stt_language = lang
                .as_str()
                .map(str::trim)
                .filter(|code| !code.is_empty() && !code.eq_ignore_ascii_case("auto"))
                .map(|code| code.to_ascii_lowercase());
        }

        // One-time migration from pre-v1 installs: disable idle cursor-following by default.
        if loaded_version < 1 {
            s.follow_cursor = false;
        }
        // One-time migration from pre-v2 installs: ChatGPT plan uses "default".
        if loaded_version < 2 && s.provider == ProviderId::ChatGptPlan && s.model == "gpt-6-luna" {
            s.model = "default".to_string();
        }
        s.settings_version = loaded_version.max(SETTINGS_VERSION);

        if s.stt_model.trim().is_empty() {
            s.stt_model = "gpt-4o-mini-transcribe".to_string();
        }
        if s.tts_model.trim().is_empty() {
            s.tts_model = "gpt-4o-mini-tts".to_string();
        }
        Ok(s)
    }
}

/// Converts persisted Windows [`AppSettings`] into valid [`crate::brain::BrainLaunchOptions`]
/// matching `src/freefall/cli.py`, `src/freefall/audio/stt.py`, and `src/freefall/audio/tts.py`.
pub fn format_brain_launch_options(settings: &AppSettings) -> crate::brain::BrainLaunchOptions {
    let raw_model = settings.model.trim();
    let model = if raw_model.is_empty() {
        settings.provider.preset().default_model
    } else {
        raw_model
    };
    let provider = match settings.provider {
        ProviderId::OpenAi => format!("openai:{model}"),
        ProviderId::Anthropic => format!("anthropic:{model}"),
        ProviderId::Gemini => format!("gemini:{model}"),
        ProviderId::OpenRouter => format!("openrouter:{model}"),
        ProviderId::DeepSeek => format!("deepseek:{model}"),
        ProviderId::Ollama => format!("ollama:{model}"),
        ProviderId::ChatGptPlan => format!("chatgpt:{model}"),
        ProviderId::Demo => "fake:demo".to_string(),
    };
    let stt = match settings.stt_engine {
        SttEngine::LocalWhisper => Some("whisper-local".to_string()),
        SttEngine::Cloud => {
            let sm = settings.stt_model.trim();
            if sm.contains(':') {
                Some(sm.to_string())
            } else if sm.is_empty() {
                Some("openai:gpt-4o-mini-transcribe".to_string())
            } else {
                Some(format!("openai:{sm}"))
            }
        }
    };
    let live_provider = match settings.provider {
        ProviderId::Gemini => Some("gemini-live:gemini-4-live".to_string()),
        ProviderId::OpenAi | ProviderId::ChatGptPlan => Some("openai-realtime:gpt-realtime-2.1".to_string()),
        _ => Some("openai-realtime:gpt-realtime-2.1".to_string()),
    };
    let tm = settings.tts_model.trim();
    let tts = Some(if tm.contains(':') {
        tm.to_string()
    } else if tm.is_empty() {
        "openai:gpt-4o-mini-tts".to_string()
    } else {
        format!("openai:{tm}")
    });
    // Leave `decider` as `None` so `freefall serve` uses its native OpenAI Decisions
    // model (`openai:gpt-6-luna`) when `OPENAI_API_KEY` is present and automatically
    // falls back to `local` when no OpenAI key is set.
    crate::brain::BrainLaunchOptions {
        provider: Some(provider),
        decider: None,
        stt,
        stt_language: settings
            .stt_language
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
            .map(|s| s.to_ascii_lowercase()),
        live_provider,
        tts,
        owner_token: None,
    }
}

// ------------------------------------------------------------------ 6-Clock Telemetry & TaskBook

/// Six-clock breakdown for History detail stacked bars (`See`, `Send`, `Think`, `Act`, `App`, `Check`)
/// plus `waited_ms` (amber diagonal hatch).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ClockBreakdown {
    pub see_ms: u64,
    pub send_ms: u64,
    pub think_ms: u64,
    pub act_ms: u64,
    pub app_ms: u64,
    pub check_ms: u64,
    pub waited_ms: u64,
}

impl ClockBreakdown {
    pub fn total_active_ms(self) -> u64 {
        self.see_ms + self.send_ms + self.think_ms + self.act_ms + self.app_ms + self.check_ms
    }

    pub fn total_ms(self) -> u64 {
        self.total_active_ms() + self.waited_ms
    }

    /// Normalized `[See, Send, Think, Act, App, Check]` fractions summing to `<= 1.0`.
    pub fn fractions(self) -> [f32; 6] {
        let total = self.total_active_ms();
        if total == 0 {
            return [0.0; 6];
        }
        let denom = total as f32;
        [
            self.see_ms as f32 / denom,
            self.send_ms as f32 / denom,
            self.think_ms as f32 / denom,
            self.act_ms as f32 / denom,
            self.app_ms as f32 / denom,
            self.check_ms as f32 / denom,
        ]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepStatus {
    Todo,
    Active,
    Waiting,
    Done,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepRecord {
    pub label: String,
    pub status: StepStatus,
    pub duration_ms: u64,
    pub clocks: ClockBreakdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatus {
    Running,
    Done,
    Failed,
    Stopped,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TaskRecord {
    pub id: String,
    pub title: String,
    pub mode: Mode,
    pub status: TaskStatus,
    pub started_at_epoch_s: i64,
    pub duration_s: f64,
    pub steps: Vec<StepRecord>,
    pub clocks: ClockBreakdown,
    pub notes: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DayGroup {
    Today,
    Yesterday,
    Earlier,
}

impl DayGroup {
    pub fn classify(task_epoch_s: i64, now_epoch_s: i64) -> Self {
        let day_secs = 86_400;
        let now_day = now_epoch_s.div_euclid(day_secs);
        let task_day = task_epoch_s.div_euclid(day_secs);
        if task_day >= now_day {
            Self::Today
        } else if task_day == now_day - 1 {
            Self::Yesterday
        } else {
            Self::Earlier
        }
    }
}

/// Active task + searchable history grouped into Today / Yesterday / Earlier.
#[derive(Debug, Clone, Default)]
pub struct TaskBook {
    pub active: Option<TaskRecord>,
    pub history: Vec<TaskRecord>,
}

impl TaskBook {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn upsert_from_protocol(&mut self, upd: &TaskUpdated, mode: Mode, now_epoch_s: i64) {
        let id = match &upd.task_id {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let status = match upd.state.to_ascii_lowercase().as_str() {
            "done" | "completed" => TaskStatus::Done,
            "failed" | "error" => TaskStatus::Failed,
            "stopped" | "cancelled" | "dismissed" => TaskStatus::Stopped,
            _ => TaskStatus::Running,
        };

        if status == TaskStatus::Running {
            if let Some(act) = self.active.as_mut()
                && act.id == id
            {
                act.title = upd.title.clone();
                return;
            }
            if let Some(mut prev) = self.active.take() {
                prev.status = TaskStatus::Stopped;
                self.history.insert(0, prev);
            }
            self.active = Some(TaskRecord {
                id,
                title: upd.title.clone(),
                mode,
                status,
                started_at_epoch_s: now_epoch_s,
                duration_s: 0.0,
                steps: Vec::new(),
                clocks: ClockBreakdown::default(),
                notes: None,
            });
        } else {
            let mut finished = if self.active.as_ref().is_some_and(|a| a.id == id) {
                self.active.take().unwrap()
            } else {
                TaskRecord {
                    id,
                    title: upd.title.clone(),
                    mode,
                    status,
                    started_at_epoch_s: now_epoch_s,
                    duration_s: 0.0,
                    steps: Vec::new(),
                    clocks: ClockBreakdown::default(),
                    notes: None,
                }
            };
            finished.title = upd.title.clone();
            finished.status = status;
            self.history.insert(0, finished);
        }
    }

    /// Returns up to `n` most recent completed tasks (Popover shows top 3).
    pub fn recent(&self, n: usize) -> &[TaskRecord] {
        let end = self.history.len().min(n);
        &self.history[..end]
    }

    /// Searches history case-insensitively and groups results into Today / Yesterday / Earlier.
    pub fn search(&self, query: &str, now_epoch_s: i64) -> Vec<(DayGroup, &TaskRecord)> {
        let q = query.trim().to_ascii_lowercase();
        self.history
            .iter()
            .filter(|rec| q.is_empty() || rec.title.to_ascii_lowercase().contains(&q))
            .map(|rec| (DayGroup::classify(rec.started_at_epoch_s, now_epoch_s), rec))
            .collect()
    }
}

// ------------------------------------------------------------------ UiBridge

/// Unified OS-neutral UI state coordinator driven by `ClientEvent`s.
#[derive(Debug, Clone)]
pub struct UiBridge {
    pub buddy: BuddyModel,
    pub draw: DrawBoard,
    pub settings: AppSettings,
    pub tasks: TaskBook,
    pub theme: ThemeConfig,
    pub last_answer: Option<String>,
    pub last_error: Option<String>,
    pub live_active: bool,
}

impl Default for UiBridge {
    fn default() -> Self {
        Self::new(AppSettings::default(), ThemeConfig::default(), 0.0)
    }
}

impl UiBridge {
    pub fn new(settings: AppSettings, theme: ThemeConfig, t: f64) -> Self {
        let mut buddy = BuddyModel::default();
        buddy.show_buddy = settings.show_buddy;
        buddy.follow_cursor = settings.follow_cursor;
        buddy.speed = settings.speed;
        buddy.reduce_motion = settings.reduce_motion || theme.reduce_motion;
        buddy.set_state(BuddyState::Idle, None, t);
        Self {
            buddy,
            draw: DrawBoard::new(),
            settings,
            tasks: TaskBook::new(),
            theme,
            last_answer: None,
            last_error: None,
            live_active: false,
        }
    }

    /// True only when the local microphone is actually capturing (PTT or Live),
    /// matching macOS `MenuBarActivity.displayLabel`. The brain sends
    /// `label="Listening"` whenever idle between tasks even with the mic closed.
    pub fn effective_listening(&self, mic_capturing: bool) -> bool {
        mic_capturing || self.live_active
    }

    /// Applies one `ClientEvent` from `freefall_client_core::session` at monotonic time `t`.
    pub fn on_client_event(&mut self, event: &ClientEvent, t: f64, now_epoch_s: i64, secure_rects: &[Rect]) {
        match event {
            ClientEvent::StateChanged(kind) => {
                let next = match kind {
                    ClientStateKind::Idle => BuddyState::Idle,
                    // Brain sends "Listening" between tasks even when the mic is closed
                    // (see macOS AppState.swift MenuBarActivity). Keep Idle unless Live is on.
                    ClientStateKind::Listening => {
                        if self.live_active {
                            BuddyState::Listening
                        } else {
                            BuddyState::Idle
                        }
                    }
                    ClientStateKind::Thinking => BuddyState::Thinking,
                    ClientStateKind::Working => BuddyState::Working,
                    ClientStateKind::Confirming => BuddyState::Waiting,
                    ClientStateKind::Paused => BuddyState::Paused,
                    ClientStateKind::Error => BuddyState::Error,
                    ClientStateKind::Done => BuddyState::Done,
                };
                self.buddy.set_state(next, None, t);
            }
            ClientEvent::Label(label) => {
                if let Some(kind) = ClientStateKind::from_label(label) {
                    let (next, detail) = match kind {
                        ClientStateKind::Idle => (BuddyState::Idle, None),
                        ClientStateKind::Listening => {
                            if self.live_active {
                                (BuddyState::Listening, Some(label.clone()))
                            } else {
                                (BuddyState::Idle, None)
                            }
                        }
                        ClientStateKind::Thinking => (BuddyState::Thinking, Some(label.clone())),
                        ClientStateKind::Working => (BuddyState::Working, Some(label.clone())),
                        ClientStateKind::Confirming => (BuddyState::Waiting, Some(label.clone())),
                        ClientStateKind::Paused => (BuddyState::Paused, Some(label.clone())),
                        ClientStateKind::Error => (BuddyState::Error, Some(label.clone())),
                        ClientStateKind::Done => (BuddyState::Done, Some(label.clone())),
                    };
                    self.buddy.set_state(next, detail, t);
                } else {
                    self.buddy.set_state(BuddyState::Working, Some(label.clone()), t);
                }
            }
            ClientEvent::Say(text) => {
                self.last_answer = Some(text.clone());
                self.buddy.say(text.clone(), t);
            }
            ClientEvent::TaskUpdated(upd) => {
                self.tasks.upsert_from_protocol(upd, self.settings.mode, now_epoch_s);
                if upd.state.eq_ignore_ascii_case("done") {
                    self.buddy.set_state(BuddyState::Done, None, t);
                }
            }
            ClientEvent::ConfirmRequest(req) => {
                self.buddy.request_confirm(req.clone(), t);
            }
            ClientEvent::Draw(cmd) => {
                if self.settings.draw_enabled {
                    let palette = Palette::for_config(self.theme);
                    let _ = self.draw.add_command(cmd, t, None, None, secure_rects, &palette);
                }
            }
            ClientEvent::Error { code: _, message } => {
                self.last_error = Some(message.clone());
                self.buddy.set_state(BuddyState::Error, Some(message.clone()), t);
            }
            ClientEvent::Stopped(reason) => {
                self.live_active = false;
                self.buddy.set_state(BuddyState::Idle, Some(reason.clone()), t);
            }
            ClientEvent::VoiceOut { .. } => {
                // Routed to the Windows voice playback pipeline (`voice` / `win::audio`).
            }
            ClientEvent::ClockReport(_) => {}
            ClientEvent::LiveState { state, .. } => {
                self.live_active = state == "on";
            }
            ClientEvent::LiveTranscript { .. } => {}
            ClientEvent::LiveActivity { .. } => {}
            ClientEvent::InkDraw(_) => {}
        }
    }
}
