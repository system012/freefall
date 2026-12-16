//! First-run onboarding state machine porting `FreefallCore/Onboarding.swift`
//! plus Windows provider presets and private-app refusal checks.

use std::collections::BTreeSet;

/// The 5 sub-pages spanning the 3 visible step pills (`Agent`, `Permissions`, `Voice`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OnboardingStep {
    Agent = 0,
    Share = 1,
    Permissions = 2,
    Voice = 3,
    Practice = 4,
}

impl OnboardingStep {
    pub const ALL: [OnboardingStep; 5] = [Self::Agent, Self::Share, Self::Permissions, Self::Voice, Self::Practice];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Agent => "Agent",
            Self::Share => "What is sent",
            Self::Permissions => "Permissions",
            Self::Voice => "Voice",
            Self::Practice => "Practice",
        }
    }

    /// The visible top-bar tab this page belongs to; Practice has none.
    pub const fn tab(self) -> Option<OnboardingTab> {
        match self {
            Self::Agent | Self::Share => Some(OnboardingTab::Agent),
            Self::Permissions => Some(OnboardingTab::Permissions),
            Self::Voice => Some(OnboardingTab::Voice),
            Self::Practice => None,
        }
    }

    /// Stable persistence key saved in settings between launches.
    pub const fn key(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Share => "share",
            Self::Permissions => "permissions",
            Self::Voice => "voice",
            Self::Practice => "practice",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.key() == key)
    }

    /// Skip never moves past a gate (`Share` or `Permissions`).
    pub const fn is_gate(self) -> bool {
        matches!(self, Self::Share | Self::Permissions)
    }

    fn next_step(self) -> Option<Self> {
        match self {
            Self::Agent => Some(Self::Share),
            Self::Share => Some(Self::Permissions),
            Self::Permissions => Some(Self::Voice),
            Self::Voice => Some(Self::Practice),
            Self::Practice => None,
        }
    }

    fn prev_step(self) -> Option<Self> {
        match self {
            Self::Agent => None,
            Self::Share => Some(Self::Agent),
            Self::Permissions => Some(Self::Share),
            Self::Voice => Some(Self::Permissions),
            Self::Practice => Some(Self::Voice),
        }
    }
}

/// The three top-bar step pills shown across onboarding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OnboardingTab {
    Agent = 0,
    Permissions = 1,
    Voice = 2,
}

impl OnboardingTab {
    pub const ALL: [OnboardingTab; 3] = [Self::Agent, Self::Permissions, Self::Voice];
    pub const COUNT: usize = 3;

    pub const fn name(self) -> &'static str {
        match self {
            Self::Agent => "Agent",
            Self::Permissions => "Permissions",
            Self::Voice => "Voice",
        }
    }

    pub const fn number(self) -> usize {
        self as usize + 1
    }
}

/// Live external facts read on every onboarding transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OnboardingFacts {
    /// Accepted disclosure covers every company that would receive data now.
    pub consent_covered: bool,
    /// Screen Capture, Microphone, and Desktop Control checks are all satisfied.
    pub permissions_granted: bool,
}

impl OnboardingFacts {
    pub const fn new(consent_covered: bool, permissions_granted: bool) -> Self {
        Self {
            consent_covered,
            permissions_granted,
        }
    }
}

/// Pure onboarding state machine enforcing the Disclosure Gate invariant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnboardingFlow {
    step: OnboardingStep,
    seen: BTreeSet<OnboardingStep>,
    finished: bool,
}

impl Default for OnboardingFlow {
    fn default() -> Self {
        Self::new(OnboardingStep::Agent)
    }
}

impl OnboardingFlow {
    pub fn new(step: OnboardingStep) -> Self {
        let mut seen = BTreeSet::new();
        seen.insert(step);
        Self {
            step,
            seen,
            finished: false,
        }
    }

    pub const fn step(&self) -> OnboardingStep {
        self.step
    }

    pub fn seen(&self) -> &BTreeSet<OnboardingStep> {
        &self.seen
    }

    pub const fn is_finished(&self) -> bool {
        self.finished
    }

    pub fn position(&self) -> String {
        match self.step.tab() {
            Some(tab) => format!("Step {} of {}", tab.number(), OnboardingTab::COUNT),
            None => "Practice, optional".to_string(),
        }
    }

    pub fn can_go_back(&self) -> bool {
        self.step != OnboardingStep::Agent && !self.finished
    }

    /// Skip is offered on Agent (lands on Share gate) and Voice (lands on Practice).
    /// Never offered on a gate (`Share` / `Permissions`) or on `Practice`.
    pub fn can_skip(&self) -> bool {
        matches!(self.step, OnboardingStep::Agent | OnboardingStep::Voice) && !self.finished
    }

    pub fn can_continue(&self, f: OnboardingFacts) -> bool {
        if self.finished {
            return false;
        }
        match self.step {
            OnboardingStep::Share => f.consent_covered,
            OnboardingStep::Practice => self.can_finish(f),
            _ => true,
        }
    }

    /// True only after Share has been shown, consent is covered, and we moved past Share.
    pub fn may_send(&self, f: OnboardingFacts) -> bool {
        f.consent_covered && self.seen.contains(&OnboardingStep::Share) && self.step > OnboardingStep::Share
    }

    /// Finishing requires consent plus having seen both Share and Permissions.
    pub fn can_finish(&self, f: OnboardingFacts) -> bool {
        f.consent_covered
            && self.seen.contains(&OnboardingStep::Share)
            && self.seen.contains(&OnboardingStep::Permissions)
    }

    /// Entering any step past Share requires consent and having seen Share.
    pub fn can_enter(&self, s: OnboardingStep, f: OnboardingFacts) -> bool {
        s <= OnboardingStep::Share || (f.consent_covered && self.seen.contains(&OnboardingStep::Share))
    }

    fn go(&mut self, s: OnboardingStep) {
        self.step = s;
        self.seen.insert(s);
    }

    /// Advances forward; finishes on Practice. Skips Permissions when all permissions are granted.
    pub fn next(&mut self, f: OnboardingFacts) -> bool {
        if !self.can_continue(f) {
            return false;
        }
        let Some(mut next) = self.step.next_step() else {
            self.finished = true;
            return true;
        };
        if !self.can_enter(next, f) {
            return false;
        }
        if next == OnboardingStep::Permissions && f.permissions_granted {
            self.seen.insert(OnboardingStep::Permissions);
            next = OnboardingStep::Voice;
        }
        self.go(next);
        true
    }

    pub fn back(&mut self) -> bool {
        if !self.can_go_back() {
            return false;
        }
        if let Some(prev) = self.step.prev_step() {
            self.go(prev);
            return true;
        }
        false
    }

    /// Next gate after the current step, or Practice if no gate remains.
    pub fn skip_target(&self) -> Option<OnboardingStep> {
        if !self.can_skip() {
            return None;
        }
        OnboardingStep::ALL
            .into_iter()
            .find(|&s| s > self.step && s.is_gate())
            .or(Some(OnboardingStep::Practice))
    }

    pub fn skip(&mut self, f: OnboardingFacts) -> bool {
        let Some(target) = self.skip_target() else {
            return false;
        };
        if !self.can_enter(target, f) {
            return false;
        }
        self.go(target);
        true
    }

    /// Walks deterministically to `target` with consent granted (used for previews/snapshots).
    pub fn walked(target: OnboardingStep) -> Self {
        let mut flow = Self::default();
        let facts = OnboardingFacts::new(true, false);
        while flow.step < target && flow.next(facts) {}
        flow
    }

    /// Resumes from a persisted step key through the same gates as manual navigation.
    pub fn resume(saved: Option<&str>, f: OnboardingFacts) -> Self {
        let mut flow = Self::default();
        let Some(target) = saved.and_then(OnboardingStep::from_key) else {
            return flow;
        };
        while flow.step < target && flow.next(f) {}
        flow
    }
}

/// Visual focus state for each row on the Permissions page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionFocus {
    Done,
    Current,
    Waiting,
}

impl PermissionFocus {
    /// Granted rows fold to `Done`; the first missing row is `Current`; the rest are `Waiting`.
    pub fn rows(granted: &[bool]) -> Vec<Self> {
        let first_missing = granted.iter().position(|&g| !g);
        granted
            .iter()
            .enumerate()
            .map(|(i, &g)| {
                if g {
                    Self::Done
                } else if first_missing == Some(i) {
                    Self::Current
                } else {
                    Self::Waiting
                }
            })
            .collect()
    }
}

/// Supported model/agent providers in Onboarding & Settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ProviderId {
    #[default]
    OpenAi,
    Anthropic,
    Gemini,
    OpenRouter,
    DeepSeek,
    Ollama,
    ChatGptPlan,
    Demo,
}

impl ProviderId {
    pub const ALL: [ProviderId; 8] = [
        Self::OpenAi,
        Self::Anthropic,
        Self::Gemini,
        Self::OpenRouter,
        Self::DeepSeek,
        Self::Ollama,
        Self::ChatGptPlan,
        Self::Demo,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
            Self::OpenRouter => "openrouter",
            Self::DeepSeek => "deepseek",
            Self::Ollama => "ollama",
            Self::ChatGptPlan => "chatgpt-plan",
            Self::Demo => "demo",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "openai" => Some(Self::OpenAi),
            "anthropic" => Some(Self::Anthropic),
            "gemini" => Some(Self::Gemini),
            "openrouter" => Some(Self::OpenRouter),
            "deepseek" => Some(Self::DeepSeek),
            "ollama" => Some(Self::Ollama),
            "chatgpt-plan" | "chatgpt" | "codex" => Some(Self::ChatGptPlan),
            "demo" => Some(Self::Demo),
            _ => None,
        }
    }

    pub const fn preset(self) -> ProviderPreset {
        match self {
            Self::OpenAi => ProviderPreset {
                id: self,
                display_name: "OpenAI",
                default_model: "gpt-6-luna",
                default_stt_model: "gpt-4o-mini-transcribe",
                default_tts_model: "gpt-4o-mini-tts",
                data_recipient: "OpenAI",
                requires_api_key: true,
                credential_account: "freefall/OPENAI_API_KEY",
            },
            Self::Anthropic => ProviderPreset {
                id: self,
                display_name: "Anthropic",
                default_model: "claude-sonnet-4-5",
                default_stt_model: "gpt-4o-mini-transcribe",
                default_tts_model: "gpt-4o-mini-tts",
                data_recipient: "Anthropic",
                requires_api_key: true,
                credential_account: "freefall/ANTHROPIC_API_KEY",
            },
            Self::Gemini => ProviderPreset {
                id: self,
                display_name: "Gemini",
                default_model: "gemini-2.5-pro",
                default_stt_model: "gpt-4o-mini-transcribe",
                default_tts_model: "gpt-4o-mini-tts",
                data_recipient: "Google",
                requires_api_key: true,
                credential_account: "freefall/GEMINI_API_KEY",
            },
            Self::OpenRouter => ProviderPreset {
                id: self,
                display_name: "OpenRouter",
                default_model: "openai/gpt-5",
                default_stt_model: "gpt-4o-mini-transcribe",
                default_tts_model: "gpt-4o-mini-tts",
                data_recipient: "OpenRouter",
                requires_api_key: true,
                credential_account: "freefall/OPENROUTER_API_KEY",
            },
            Self::DeepSeek => ProviderPreset {
                id: self,
                display_name: "DeepSeek",
                default_model: "deepseek-chat",
                default_stt_model: "gpt-4o-mini-transcribe",
                default_tts_model: "gpt-4o-mini-tts",
                data_recipient: "DeepSeek",
                requires_api_key: true,
                credential_account: "freefall/DEEPSEEK_API_KEY",
            },
            Self::Ollama => ProviderPreset {
                id: self,
                display_name: "Ollama (local)",
                default_model: "qwen2.5vl:7b",
                default_stt_model: "whisper-local",
                default_tts_model: "windows-speech",
                data_recipient: "this PC only (Ollama)",
                requires_api_key: false,
                credential_account: "freefall/OLLAMA",
            },
            Self::ChatGptPlan => ProviderPreset {
                id: self,
                display_name: "ChatGPT plan",
                default_model: "gpt-6-luna",
                default_stt_model: "gpt-4o-mini-transcribe",
                default_tts_model: "gpt-4o-mini-tts",
                data_recipient: "OpenAI (ChatGPT)",
                requires_api_key: false,
                credential_account: "freefall/CODEX_AUTH",
            },
            Self::Demo => ProviderPreset {
                id: self,
                display_name: "Demo",
                default_model: "demo",
                default_stt_model: "whisper-local",
                default_tts_model: "windows-speech",
                data_recipient: "this PC only (Demo)",
                requires_api_key: false,
                credential_account: "freefall/DEMO",
            },
        }
    }
}

/// Static configuration defaults for a provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderPreset {
    pub id: ProviderId,
    pub display_name: &'static str,
    pub default_model: &'static str,
    pub default_stt_model: &'static str,
    pub default_tts_model: &'static str,
    pub data_recipient: &'static str,
    pub requires_api_key: bool,
    pub credential_account: &'static str,
}

/// Returns true if an executable name is excluded/refused as a Private-mode target
/// (`freefall-windows.exe` itself and `WindowsTerminal.exe`).
pub fn is_refused_private_app(exe_name: &str) -> bool {
    let base = exe_name
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(exe_name)
        .to_ascii_lowercase();
    matches!(base.as_str(), "freefall-windows.exe" | "windowsterminal.exe")
}
