//! One client session with the brain: send frames and element tables, run the
//! brain's commands through the mode gate, answer confirmations and queries.
//!
//! Defaults are the safe ones: dry-run mode (plan, post nothing), full-screen
//! capture unless the user picks Private mode, confirmations denied by a
//! client without UI, Esc twice stops everything.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{Value, json};

use crate::backend::{AxAction, Backends, NoopOverlay, OverlayBackend, SystemOpen, UnsupportedOpener};
use crate::lines::{self, DrawCommand, Line};
use crate::media::{self, MediaKind};
use crate::plan::{self, Mapping};
use crate::privacy::{self, CaptureScope, FrameGuard, TargetBinding};
use crate::protocol::*;
use crate::safety::{self, ConfirmHandler, ConfirmPolicy, Decision, InputArbiter, UserEvent};
use crate::transport::{Incoming, Transport};

#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// `client` in session.create, e.g. "freefall-windows/0.2".
    pub client_name: String,
    pub mode: Mode,
    pub scope: CaptureScope,
    pub drive_consent: bool,
    pub confirm: ConfirmPolicy,
    /// `platform` in session.create (macos, windows, linux): the brain plans
    /// ctrl shortcuts on Windows and Linux. From the client name by default.
    pub platform: Option<String>,
    /// Advertise `"voice.out"` in `session.create` (opt-in binary PCM16 24 kHz
    /// agent voice playback).
    pub enable_voice_out: bool,
    /// Advertise `"tts"` in `session.create` so the brain synthesizes `say`
    /// lines into `voice_out` binary frames.
    pub enable_tts: bool,
    /// Advertise `"live"` in `session.create` for continuous Live audio sessions.
    pub enable_live: bool,
    /// Advertise `"draw.visible"` in `session.create` when the client lets its
    /// drawing layer appear in captured frames.
    pub enable_draw_visible: bool,
    /// Optional `"confirmations"` flag in `session.create` (`Some(false)` turns
    /// off brain confirmation prompts; deny rules still apply).
    pub confirmations: Option<bool>,
    /// Optional `"app_notes"` flag in `session.create` (`Some(false)` prevents
    /// per-app notes from being sent to the model).
    pub app_notes: Option<bool>,
    /// Optional owner secret shared with a brain process started by this app.
    /// Never sent on the wire: used to compute a per-session HMAC-SHA256 proof.
    pub owner_token: Option<String>,
}

impl ClientConfig {
    pub fn new(client_name: &str) -> Self {
        ClientConfig {
            client_name: client_name.to_string(),
            mode: Mode::DryRun,
            scope: CaptureScope::FullScreen { display: 1 },
            drive_consent: false,
            confirm: ConfirmPolicy::Deny,
            platform: platform_of(client_name).map(str::to_string),
            enable_voice_out: false,
            enable_tts: false,
            enable_live: false,
            enable_draw_visible: false,
            confirmations: None,
            app_notes: None,
            owner_token: None,
        }
    }
}

/// High-level client state for UI/tray/overlay observers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientStateKind {
    Idle,
    Listening,
    Thinking,
    Working,
    Confirming,
    Paused,
    Error,
    Done,
}

impl ClientStateKind {
    pub fn from_label(label: &str) -> Option<Self> {
        match label.to_ascii_lowercase().as_str() {
            "idle" => Some(Self::Idle),
            "listening" => Some(Self::Listening),
            "thinking" | "planning" => Some(Self::Thinking),
            "working" | "acting" | "running" | "guiding" => Some(Self::Working),
            "confirming" | "waiting" => Some(Self::Confirming),
            "paused" | "stopped" => Some(Self::Paused),
            "error" => Some(Self::Error),
            "done" => Some(Self::Done),
            _ => None,
        }
    }
}

/// Live session events pushed to a [`ClientObserver`] (GUI, tray, overlay).
#[derive(Debug, Clone)]
pub enum ClientEvent {
    StateChanged(ClientStateKind),
    Label(String),
    Say(String),
    TaskUpdated(TaskUpdated),
    ConfirmRequest(ConfirmRequest),
    Draw(DrawCommand),
    /// Binary `voice_out` (kind 3) PCM16LE 24 kHz mono audio chunk from the brain.
    VoiceOut {
        ts: f64,
        seq: u32,
        pcm16: Vec<u8>,
    },
    /// Six-clock latency breakdown (`clock.report`).
    ClockReport(Value),
    /// Live mode state transition (`live.state`).
    LiveState {
        state: String,
        detail: Option<String>,
    },
    /// Live speech transcript update (`live.transcript`).
    LiveTranscript {
        text: String,
        final_flag: bool,
    },
    /// Live voice/agent activity transition (`live.activity`).
    LiveActivity {
        state: String,
        detail: Option<String>,
    },
    /// Ephemeral ink highlight (`ink.draw`).
    InkDraw(Value),
    Error {
        code: String,
        message: String,
    },
    Stopped(String),
}

/// Receives live session transitions and draw/say/confirm events.
pub trait ClientObserver {
    fn on_event(&mut self, event: &ClientEvent);
}

/// Zero-copy callback invoked immediately when a binary `voice_out` PCM16LE
/// 24 kHz mono frame arrives, avoiding extra buffering or allocation delay.
pub type VoiceOutHandler = Box<dyn FnMut(f64, u32, &[u8])>;

/// Drains the user's input since the last call (the OS monitor).
pub type UserMonitor = Box<dyn FnMut() -> Vec<UserEvent>>;

const KEEP_FRAMES: usize = 16;
const KEEP_TABLES: usize = 8;

const POINTER_REFUSAL_HINT: &str =
    "Background pointer input refused. Check that the requested point is inside the target window and unobstructed.";
const KEYBOARD_REFUSAL_HINT: &str = "Background keyboard/text input refused. Check that the target window is still open and the intended field is selected.";

struct InputRefusal {
    cmd_id: String,
    hint: &'static str,
}

/// Only attribute refusals when the plan identifies exactly one input family.
fn refusal_hint(events: &[plan::PlannedEvent]) -> Option<&'static str> {
    let (mut pointer, mut keys) = (false, false);
    for e in events {
        match e {
            plan::PlannedEvent::MouseMove { .. }
            | plan::PlannedEvent::MouseDown { .. }
            | plan::PlannedEvent::MouseUp { .. }
            | plan::PlannedEvent::Scroll { .. } => pointer = true,
            plan::PlannedEvent::KeyDown { .. }
            | plan::PlannedEvent::KeyUp { .. }
            | plan::PlannedEvent::Unicode { .. } => keys = true,
            plan::PlannedEvent::Sleep { .. } => {}
        }
    }
    match (pointer, keys) {
        (true, false) => Some(POINTER_REFUSAL_HINT),
        (false, true) => Some(KEYBOARD_REFUSAL_HINT),
        _ => None,
    }
}

pub struct Client<T: Transport> {
    pub cfg: ClientConfig,
    t: T,
    b: Backends,
    opener: Box<dyn SystemOpen>,
    overlay: Box<dyn OverlayBackend>,
    confirm_handler: Option<ConfirmHandler>,
    observer: Option<Box<dyn ClientObserver>>,
    voice_out_handler: Option<VoiceOutHandler>,
    started: Instant,
    ids: u64,
    pub session: Option<String>,
    seq: u32,
    audio_seq: u32,
    frames: VecDeque<(u32, Mapping)>,
    guard: FrameGuard,
    tables: VecDeque<(String, Vec<AxElement>)>,
    last_table: Option<(Vec<AxElement>, [u32; 2])>,
    table_serial: u32,
    arbiter: InputArbiter,
    /// Commands not finished yet, the running one first.
    queue: VecDeque<WireCommand>,
    /// When the `wait` at the front of the queue is over.
    wake: Option<Instant>,
    /// Results not sent yet.
    finished: Vec<CommandResult>,
    stopped: bool,
    /// The OS user-input monitor (low-level hooks on Windows), polled between
    /// brain messages and before every command, so takeover and Esc twice
    /// fire while a batch runs.
    monitor: Option<UserMonitor>,
    /// Local-only notes (never sent to the brain or a model).
    pub log: Vec<String>,
    pub said: Vec<String>,
    pub labels: Vec<String>,
    pub results: Vec<CommandResult>,
    /// Local Windows diagnostics, kept separate from the session log and wire results.
    refusals: Vec<InputRefusal>,
}

impl<T: Transport> Client<T> {
    pub fn new(cfg: ClientConfig, t: T, b: Backends) -> Self {
        let guard = FrameGuard::new(&cfg.scope);
        Client {
            cfg,
            t,
            b,
            opener: Box::new(UnsupportedOpener),
            overlay: Box::new(NoopOverlay),
            confirm_handler: None,
            observer: None,
            voice_out_handler: None,
            started: Instant::now(),
            ids: 0,
            session: None,
            seq: 0,
            audio_seq: 0,
            frames: VecDeque::new(),
            guard,
            tables: VecDeque::new(),
            last_table: None,
            table_serial: 0,
            arbiter: InputArbiter::new(),
            queue: VecDeque::new(),
            wake: None,
            finished: Vec::new(),
            stopped: false,
            monitor: None,
            log: Vec::new(),
            said: Vec::new(),
            labels: Vec::new(),
            results: Vec::new(),
            refusals: Vec::new(),
        }
    }

    pub fn set_opener(&mut self, opener: Box<dyn SystemOpen>) {
        self.opener = opener;
    }

    pub fn set_overlay(&mut self, overlay: Box<dyn OverlayBackend>) {
        self.overlay = overlay;
    }

    pub fn set_confirm_handler(&mut self, handler: ConfirmHandler) {
        self.confirm_handler = Some(handler);
    }

    pub fn set_observer(&mut self, observer: Box<dyn ClientObserver>) {
        self.observer = Some(observer);
    }

    /// Register a zero-delay callback for incoming binary `voice_out` frames.
    pub fn set_voice_out_handler(&mut self, handler: VoiceOutHandler) {
        self.voice_out_handler = Some(handler);
    }

    fn emit(&mut self, event: ClientEvent) {
        if let Some(obs) = self.observer.as_mut() {
            obs.on_event(&event);
        }
    }

    pub fn now(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    pub fn stopped(&self) -> bool {
        self.stopped
    }

    fn send(&mut self, kind: &str, data: &impl Serialize) -> Result<(), String> {
        self.ids += 1;
        let text = encode(kind, self.session.as_deref(), self.now(), self.ids, data);
        self.t.send_text(text)
    }

    fn binding(&self) -> Option<TargetBinding> {
        self.cfg.scope.binding()
    }

    /// Send `session.create` and wait for `session.created`.
    pub fn start(&mut self, timeout: Duration) -> Result<SessionCreated, String> {
        let mut modes = vec![Mode::DryRun];
        if self.cfg.mode != Mode::DryRun {
            modes.push(self.cfg.mode);
        }
        let target_app = match &self.cfg.scope {
            CaptureScope::Private { name, .. } => Some(name.clone()),
            CaptureScope::FullScreen { .. } => None,
        };
        let mut capabilities = vec![CAPABILITIES[0].to_string()];
        if target_app.is_some() {
            capabilities.push(CAPABILITIES[1].to_string()); // element tables need a bound target
        }
        if self.overlay.supports_draw() {
            capabilities.push("draw".to_string());
        }
        if self.cfg.enable_draw_visible {
            capabilities.push("draw.visible".to_string());
        }
        if self.cfg.enable_voice_out {
            capabilities.push("voice.out".to_string());
        }
        if self.cfg.enable_tts {
            capabilities.push("tts".to_string());
        }
        if self.cfg.enable_live {
            capabilities.push("live".to_string());
        }
        let capture = match &self.cfg.scope {
            CaptureScope::Private { .. } => Some("app".to_string()),
            CaptureScope::FullScreen { .. } => Some("screen".to_string()),
        };
        // The brain uses the first display until the frame metadata arrives.
        let mut displays = self.b.capture.displays();
        if self.cfg.platform.as_deref() == Some("windows")
            && let CaptureScope::Private { display, .. } = self.cfg.scope
            && let Some(index) = displays.iter().position(|d| d.id == display)
        {
            displays[..=index].rotate_right(1);
        }
        let (owner_nonce, owner_proof, expected_brain_proof) = match self
            .cfg
            .owner_token
            .as_deref()
            .map(str::trim)
            .filter(|s| s.len() >= 32)
        {
            Some(tok) => {
                let nonce = next_owner_nonce();
                let app_proof = owner_proof_hex(tok, OWNER_APP_ROLE, &nonce);
                let brain_proof = owner_proof_hex(tok, OWNER_BRAIN_ROLE, &nonce);
                (Some(nonce), Some(app_proof), Some(brain_proof))
            }
            None => (None, None, None),
        };
        let create = SessionCreate {
            client: self.cfg.client_name.clone(),
            displays,
            modes,
            mode: self.cfg.mode,
            input_backend: if self.cfg.mode.posts_nothing() {
                "dry-run".into()
            } else {
                self.b.input.name().into()
            },
            target_app,
            capabilities,
            drive_consent: (self.cfg.mode == Mode::Drive).then_some(self.cfg.drive_consent),
            capture,
            confirmations: self.cfg.confirmations,
            platform: self.cfg.platform.clone(),
            app_notes: self.cfg.app_notes,
            owner_nonce,
            owner_proof,
        };
        self.send(ev::SESSION_CREATE, &create)?;
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(BrainEvent::SessionCreated(c)) = self.pump(deadline - Instant::now())? {
                if let Some(expected) = expected_brain_proof.as_deref()
                    && c.owner_proof.as_deref() != Some(expected)
                {
                    return Err("brain failed owner verification".into());
                }
                return Ok(c);
            }
        }
        Err("no session.created from the brain".into())
    }

    pub fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.send(ev::INPUT_TEXT_APPEND, &json!({ "text": text }))
    }

    /// Stream one PCM16LE 24 kHz mono microphone chunk as a binary `AudioIn`
    /// (kind 2) WebSocket frame. Returns the monotonic audio sequence number.
    pub fn send_audio_chunk(&mut self, pcm16_24k_mono: &[u8]) -> Result<u32, String> {
        self.audio_seq = self.audio_seq.wrapping_add(1);
        let seq = self.audio_seq;
        let frame = media::encode(MediaKind::AudioIn, self.now(), seq, pcm16_24k_mono);
        self.t.send_binary(frame)?;
        Ok(seq)
    }

    /// Signal end of a push-to-talk audio utterance (`input.audio.end`).
    pub fn end_audio(&mut self) -> Result<(), String> {
        self.send(ev::INPUT_AUDIO_END, &json!({}))
    }

    /// Start a Live audio session (`live.start`). Spoken replies are opt-in (`speak`).
    pub fn live_start(&mut self, speak: bool) -> Result<(), String> {
        self.send(ev::LIVE_START, &json!({ "speak": speak }))
    }

    /// Stop the active Live audio session (`live.stop`).
    pub fn live_stop(&mut self) -> Result<(), String> {
        self.send(ev::LIVE_STOP, &json!({}))
    }

    /// Notify the brain about a user or client drawing change (`draw.event`).
    pub fn send_draw_event(&mut self, payload: &Value) -> Result<(), String> {
        self.send(ev::DRAW_EVENT, payload)
    }

    /// Request typing an answer into the focused field (`answer.insert`).
    pub fn send_answer_insert(&mut self, text: &str) -> Result<(), String> {
        self.send(ev::ANSWER_INSERT, &json!({ "text": text }))
    }

    /// Replace the session's in-memory planner context (`memory.set`).
    /// Entries are joined with newlines into the protocol's `text` field.
    pub fn send_memory_set(&mut self, entries: &[String]) -> Result<(), String> {
        let mut text = entries.join("\n");
        if text.chars().count() > 2000 {
            text = text.chars().take(2000).collect();
        }
        self.send(ev::MEMORY_SET, &json!({ "text": text }))
    }

    /// Replace the session's in-memory routines (`routines.set`).
    /// Accepts either a JSON array of routines or a `{"routines": [...]}` object.
    pub fn send_routines_set(&mut self, routines: &Value) -> Result<(), String> {
        if routines.is_object() && routines.get("routines").is_some() {
            self.send(ev::ROUTINES_SET, routines)
        } else {
            self.send(ev::ROUTINES_SET, &json!({ "routines": routines }))
        }
    }

    /// Capture and send one frame if the scope allows it, then the target's
    /// element table (Private mode). Returns whether a frame was sent.
    pub fn capture_once(&mut self) -> Result<bool, String> {
        if self.stopped || self.guard.tripped().is_some() {
            return Ok(false);
        }
        // Live layout first (#748): bounds, windows and input must agree
        // with the OS right now, not with startup coordinates.
        self.b.capture.refresh();
        let display = self.cfg.scope.display();
        let bounds = self.b.capture.display_bounds(display).ok_or("unknown display")?;
        let windows = self.b.capture.windows();
        let plan = match privacy::plan_capture(&self.cfg.scope, bounds, &windows) {
            Ok(p) => p,
            Err(why) => {
                self.log.push(format!("no frame: {why:?}"));
                return Ok(false);
            }
        };
        // Commands run in this same loop, so every input acknowledged so far
        // was posted before this instant and none during the grab.
        let captured = self.now();
        let frame = self.b.capture.grab(display, &plan)?;
        if !self.guard.allow(frame.owner, self.b.probe.as_ref()) {
            self.log
                .push(format!("capture stopped: {}", self.guard.tripped().unwrap_or("guard")));
            return Ok(false);
        }
        self.seq += 1;
        let seq = self.seq;
        let size = [frame.width, frame.height];
        self.t
            .send_binary(media::encode(MediaKind::ScreenFrame, self.now(), seq, &frame.jpeg))?;
        let private = plan.keep.is_some();
        let meta = FrameMeta {
            seq,
            width: frame.width,
            height: frame.height,
            display,
            scale: frame.width as f64 / plan.region[2],
            changed_rect: None,
            region: private.then_some(plan.region),
            windows: plan.windows,
            captured: Some(captured),
        };
        self.send(ev::FRAME_META, &meta)?;
        self.frames.push_back((
            seq,
            Mapping {
                region: plan.region,
                frame: size,
            },
        ));
        while self.frames.len() > KEEP_FRAMES {
            self.frames.pop_front();
        }
        if let Some(target) = self.binding() {
            self.send_table(target, seq, plan.region, size)?;
        }
        Ok(true)
    }

    fn send_table(&mut self, target: TargetBinding, seq: u32, region: [f64; 4], size: [u32; 2]) -> Result<(), String> {
        let tree = self.b.ax.tree(target, region, size)?;
        let (elements, truncated) = privacy::element_table(&tree, target, size);
        if self.last_table.as_ref() == Some(&(elements.clone(), size))
            && let Some((table, _)) = self.tables.back()
        {
            let table = table.clone();
            return self.send(
                ev::AX_ELEMENTS,
                &AxElements {
                    table,
                    frame_seq: seq,
                    frame: size,
                    elements: None,
                    truncated: None,
                    unchanged: Some(true),
                },
            );
        }
        self.table_serial += 1;
        let table = format!("t{}", self.table_serial);
        self.tables.push_back((table.clone(), elements.clone()));
        while self.tables.len() > KEEP_TABLES {
            self.tables.pop_front();
        }
        self.last_table = Some((elements.clone(), size));
        self.send(
            ev::AX_ELEMENTS,
            &AxElements {
                table,
                frame_seq: seq,
                frame: size,
                elements: Some(elements),
                truncated: truncated.then_some(true),
                unchanged: None,
            },
        )
    }

    /// Receive and handle at most one message, and carry on after a `wait`
    /// that is over. Returns early when a `wait` ends before `timeout`.
    pub fn pump(&mut self, timeout: Duration) -> Result<Option<BrainEvent>, String> {
        let left = |t: Instant| t.saturating_duration_since(Instant::now());
        let timeout = self.wake.map_or(timeout, |t| timeout.min(left(t)));
        let text = match self.t.recv(timeout)? {
            // Only when nothing has arrived: a stop already sent comes first.
            None => return self.run_queue().map(|_| None),
            Some(Incoming::Binary(buf)) => {
                match media::decode(&buf) {
                    Ok((MediaKind::VoiceOut, ts, seq, payload)) => {
                        if let Some(handler) = self.voice_out_handler.as_mut() {
                            handler(ts, seq, payload);
                        }
                        if self.observer.is_some() {
                            self.emit(ClientEvent::VoiceOut {
                                ts,
                                seq,
                                pcm16: payload.to_vec(),
                            });
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        self.log.push(format!("bad binary frame: {e}"));
                    }
                }
                return Ok(None);
            }
            Some(Incoming::Closed) => return Err("brain closed the session".into()),
            Some(Incoming::Text(t)) => t,
        };
        let event = BrainEvent::parse(&text)?;
        self.handle(&event)?;
        Ok(Some(event))
    }

    fn handle(&mut self, event: &BrainEvent) -> Result<(), String> {
        match event {
            BrainEvent::SessionCreated(c) => {
                self.session = Some(c.session.clone());
                self.emit(ClientEvent::StateChanged(ClientStateKind::Idle));
            }
            BrainEvent::Label(l) => {
                if matches!(l.label.as_str(), "Paused" | "Listening") {
                    // The task ended. As on macOS, what is left never runs and
                    // nothing stays held; the brain forgets its holds here too.
                    self.queue.clear();
                    self.wake = None;
                    self.release_input();
                }
                self.labels.push(l.label.clone());
                self.emit(ClientEvent::Label(l.label.clone()));
                if let Some(state) = ClientStateKind::from_label(&l.label) {
                    self.emit(ClientEvent::StateChanged(state));
                }
            }
            BrainEvent::Say(s) => {
                self.said.push(s.text.clone());
                self.emit(ClientEvent::Say(s.text.clone()));
            }
            BrainEvent::Error(e) => {
                self.log.push(format!("brain error {}: {}", e.code, e.message));
                self.emit(ClientEvent::Error {
                    code: e.code.clone(),
                    message: e.message.clone(),
                });
                self.emit(ClientEvent::StateChanged(ClientStateKind::Error));
            }
            BrainEvent::Commands(c) => {
                self.queue.extend(c.cmds.iter().cloned());
                self.run_queue()?;
            }
            BrainEvent::ConfirmRequest(r) => {
                self.emit(ClientEvent::StateChanged(ClientStateKind::Confirming));
                self.emit(ClientEvent::ConfirmRequest(r.clone()));
                let approved = if self.stopped {
                    false
                } else if let Some(handler) = self.confirm_handler.as_mut() {
                    handler(r)
                } else {
                    self.cfg.confirm == ConfirmPolicy::Approve
                };
                self.log.push(format!("confirm {:?}: {}", approved, r.summary));
                self.send(
                    ev::CONFIRM_REPLY,
                    &ConfirmReply {
                        confirm_id: r.confirm_id.clone(),
                        approved,
                    },
                )?;
            }
            BrainEvent::AxQuery(q) => {
                // Only the bound target's elements; without one, nothing (no other app is read).
                let (elements, frame) = match (self.binding(), self.frames.back().map(|(_, m)| *m)) {
                    (Some(target), Some(m)) => {
                        let tree = self.b.ax.tree(target, m.region, m.frame)?;
                        (privacy::element_table(&tree, target, m.frame).0, Some(m.frame))
                    }
                    _ => (Vec::new(), None),
                };
                let app = match &self.cfg.scope {
                    CaptureScope::Private { name, .. } => Some(name.clone()),
                    CaptureScope::FullScreen { .. } => None,
                };
                self.send(
                    ev::AX_RESULT,
                    &AxResult {
                        query_id: q.query_id.clone(),
                        app,
                        elements,
                        frame,
                    },
                )?;
            }
            BrainEvent::TaskUpdated(t) => {
                self.emit(ClientEvent::TaskUpdated(t.clone()));
                if t.state == "done" {
                    self.emit(ClientEvent::StateChanged(ClientStateKind::Done));
                }
            }
            BrainEvent::ClockReport(report) => {
                self.emit(ClientEvent::ClockReport(report.clone()));
            }
            BrainEvent::LiveState(ls) => {
                let state = if ls.on { "on" } else { "off" }.to_string();
                let detail = if ls.on {
                    ls.provider.clone()
                } else {
                    ls.error.clone().or_else(|| ls.provider.clone())
                };
                self.emit(ClientEvent::LiveState { state, detail });
            }
            BrainEvent::LiveTranscript(lt) => {
                self.emit(ClientEvent::LiveTranscript {
                    text: lt.text.clone(),
                    final_flag: lt.is_final,
                });
            }
            BrainEvent::LiveActivity(la) => {
                let state = if la.interrupted == Some(true) {
                    "interrupted"
                } else if la.active {
                    "active"
                } else {
                    "idle"
                }
                .to_string();
                self.emit(ClientEvent::LiveActivity {
                    state,
                    detail: Some(la.who.clone()),
                });
            }
            BrainEvent::InkDraw(ink) => {
                self.emit(ClientEvent::InkDraw(ink.clone()));
            }
            BrainEvent::Other(_) => {}
        }
        Ok(())
    }

    /// Run queued commands up to a `wait` that is not over, and send their
    /// results. It never sleeps: frames, queries and stop go on meanwhile.
    fn run_queue(&mut self) -> Result<(), String> {
        while let Some(c) = self.queue.front().cloned() {
            // The user moves first: a takeover or Esc twice since the last
            // command NACKs the rest, which then never run.
            if self.poll_user()? != Decision::Ignore {
                break;
            }
            if let Ok(Line::Wait { ms }) = lines::parse(&c.line)
                && !self.stopped
            {
                let now = Instant::now();
                if now < *self.wake.get_or_insert(now + Duration::from_millis(ms)) {
                    break;
                }
                self.wake = None;
            }
            let result = self.execute(&c);
            self.finished.push(result);
            self.queue.pop_front();
        }
        self.send_results()
    }

    fn send_results(&mut self) -> Result<(), String> {
        if self.finished.is_empty() {
            return Ok(());
        }
        let results = std::mem::take(&mut self.finished);
        self.results.extend(results.iter().cloned());
        self.send(ev::COMMAND_RESULTS, &CommandResults { results })
    }

    fn execute(&mut self, c: &WireCommand) -> CommandResult {
        let outcome = self.run(c);
        let at = self.now();
        match outcome {
            Ok(observed) => CommandResult {
                cmd_id: c.cmd_id.clone(),
                ok: true,
                at,
                error: None,
                observed: Some(observed),
            },
            Err(error) => CommandResult {
                cmd_id: c.cmd_id.clone(),
                ok: false,
                at,
                error: Some(error),
                observed: None,
            },
        }
    }

    fn run(&mut self, c: &WireCommand) -> Result<Value, String> {
        if self.stopped {
            return Err("bad_command: stopped by the user".into());
        }
        let line = lines::parse(&c.line).map_err(|e| format!("bad_command: {e}"))?;
        if let Line::Draw(cmd) = line {
            let mapping = c
                .frame_seq
                .or(c.seq)
                .and_then(|seq| self.frames.iter().find(|(s, _)| *s == seq).map(|(_, m)| *m))
                .or_else(|| self.frames.back().map(|(_, m)| *m));
            if matches!(cmd, DrawCommand::Clear) {
                self.overlay.clear()?;
            } else {
                self.overlay.draw(&cmd, mapping)?;
            }
            self.emit(ClientEvent::Draw(cmd));
            let via = if self.overlay.supports_draw() { "draw" } else { "noop" };
            return Ok(json!({ "via": via }));
        }
        if !line.posts_input() {
            return Ok(json!({ "via": "noop" }));
        }
        let target = self.binding();
        let bound_for_mode = target.is_some() || matches!(&line, Line::Open { .. });
        safety::check_mode(self.cfg.mode, c.mode, self.cfg.drive_consent, bound_for_mode)?;
        if line.is_element() {
            return self.run_element(c, &line);
        }
        if matches!(&line, Line::Release { key } if key == "all") {
            if self.cfg.mode == Mode::DryRun {
                return Ok(json!({ "via": "dry-run", "planned": ["release all"] }));
            }
            // The brain's own `release all` ends a drag where the pointer is.
            let released = self.release(false);
            return Ok(json!({ "via": "hid-events", "released": released }));
        }
        if let Line::Open { target } = &line {
            return self.open(target);
        }
        let seq = c.frame_seq.or(c.seq).ok_or("no_frame_mapping")?;
        let mapping = self
            .frames
            .iter()
            .find(|(s, _)| *s == seq)
            .map(|(_, m)| *m)
            .ok_or("no_frame_mapping")?;
        let events = plan::plan(&line, &mapping)?;
        if self.cfg.mode == Mode::DryRun {
            let planned: Vec<String> = events.iter().map(ToString::to_string).collect();
            return Ok(json!({ "via": "dry-run", "planned": planned }));
        }
        match self.b.input.post(&events, self.cfg.mode, target) {
            Ok(via) => Ok(json!({ "via": via })),
            Err(e) => {
                // Part of the events may have gone out: let go of anything
                // the agent still holds before reporting the failure.
                let released = self.release_input();
                if !released.is_empty() {
                    self.log.push(format!("released after a failed post: {released:?}"));
                }
                if self.cfg.platform.as_deref() == Some("windows")
                    && self.cfg.mode == Mode::Background
                    && e == "off_target_window"
                    && let Some(hint) = refusal_hint(&events)
                {
                    self.refusals.push(InputRefusal {
                        cmd_id: c.cmd_id.clone(),
                        hint,
                    });
                }
                Err(e)
            }
        }
    }

    /// Let go of every key and button the agent holds (drive mode), as a stop
    /// does: a held mouse button goes back to where it went down first.
    /// Returns the names released; a failure is logged, never fatal.
    pub fn release_input(&mut self) -> Vec<String> {
        self.release(true)
    }

    fn release(&mut self, back: bool) -> Vec<String> {
        if self.cfg.mode.posts_nothing() {
            return Vec::new();
        }
        let res = if back {
            self.b.input.let_go()
        } else {
            self.b.input.release_all()
        };
        match res {
            Ok(names) => names,
            Err(e) => {
                self.log.push(format!("release failed: {e}"));
                Vec::new()
            }
        }
    }

    /// The OS user-input monitor, polled between brain messages and before
    /// every command.
    pub fn set_user_monitor(&mut self, monitor: UserMonitor) {
        self.monitor = Some(monitor);
    }

    /// Feed everything the user did since the last poll to the session.
    /// Returns the strongest decision (KillAll over Interrupt over Ignore).
    pub fn poll_user(&mut self) -> Result<Decision, String> {
        let events = match self.monitor.as_mut() {
            Some(m) => m(),
            None => return Ok(Decision::Ignore),
        };
        let mut strongest = Decision::Ignore;
        for e in events {
            match self.on_user_event(e)? {
                Decision::KillAll => strongest = Decision::KillAll,
                Decision::Interrupt if strongest == Decision::Ignore => strongest = Decision::Interrupt,
                _ => {}
            }
        }
        Ok(strongest)
    }

    /// `open "name"`: no input events. A session with a target app opens only
    /// that app (`Notepad` is `notepad.exe`). Dry-run plans it; otherwise the
    /// platform [`SystemOpen`] backend launches it.
    fn open(&mut self, name: &str) -> Result<Value, String> {
        let app = |s: &str| s.trim().to_lowercase().trim_end_matches(".exe").to_string();
        let private_app = match &self.cfg.scope {
            CaptureScope::Private { name: target, .. } => {
                if app(name) != app(target) {
                    return Err("off_target_app".into());
                }
                Some(target.clone())
            }
            CaptureScope::FullScreen { .. } => None,
        };
        if self.cfg.mode == Mode::DryRun {
            return Ok(json!({ "via": "dry-run", "planned": ["open"] }));
        }
        let via = self.opener.open(name, private_app.as_deref())?;
        Ok(json!({ "via": via }))
    }

    fn run_element(&mut self, c: &WireCommand, line: &Line) -> Result<Value, String> {
        let target = self.binding().ok_or("no_target_app")?;
        let r = c.element.as_ref().ok_or("bad_command: element line without a table")?;
        let n = match line {
            Line::PressElement { n } | Line::TypeElement { n, .. } | Line::FocusElement { n } => *n,
            _ => unreachable!(),
        };
        if n != r.n {
            return Err("bad_command: element id differs from the table reference".into());
        }
        let (_, table) = self.tables.iter().find(|(t, _)| *t == r.table).ok_or("stale_target")?;
        let el = table.iter().find(|e| e.n == Some(n)).cloned().ok_or("stale_target")?;
        // Re-read: the element must still be there with the same role, name and frame.
        let m = self.frames.back().map(|(_, m)| *m).ok_or("no_frame_mapping")?;
        let tree = self.b.ax.tree(target, m.region, m.frame)?;
        let (now, _) = privacy::element_table(&tree, target, m.frame);
        let same = |e: &AxElement| {
            e.role == el.role
                && (
                    e.title.as_ref(),
                    e.label.as_ref(),
                    e.placeholder.as_ref(),
                    e.id.as_ref(),
                ) == (
                    el.title.as_ref(),
                    el.label.as_ref(),
                    el.placeholder.as_ref(),
                    el.id.as_ref(),
                )
                && (e.x - el.x).abs() <= 1
                && (e.y - el.y).abs() <= 1
                && (e.w - el.w).abs() <= 1
                && (e.h - el.h).abs() <= 1
        };
        let current = now.into_iter().find(same).ok_or("stale_target")?;
        let action = match line {
            Line::PressElement { .. } => AxAction::Press,
            Line::FocusElement { .. } => AxAction::Focus,
            Line::TypeElement { text, .. } => AxAction::Insert(text.clone()),
            _ => unreachable!(),
        };
        if current.enabled == Some(false) && action != AxAction::Focus {
            return Err("element_disabled".into());
        }
        // Background mode must not steal foreground focus (#747): a Focus
        // action (or Press on a text field, which focuses) is refused
        // recoverably so the planner can use coordinates or ask for Drive.
        // Dry-run above already planned it without posting anything.
        if self.cfg.mode == Mode::Background
            && (matches!(action, AxAction::Focus)
                || (matches!(action, AxAction::Press)
                    && matches!(current.role.as_str(), "field" | "combobox" | "document")))
        {
            return Err(
                "background_focus: focusing would steal the foreground in Background mode; use coordinates or Drive mode"
                    .into(),
            );
        }
        let read_back = json!({ "role": current.role, "title": current.title, "label": current.label });
        if self.cfg.mode == Mode::DryRun {
            let verb = match action {
                AxAction::Press => "press",
                AxAction::Focus => "focus",
                AxAction::Insert(_) => "insert",
            };
            return Ok(json!({ "via": "dry-run", "planned": [format!("ax {verb} #{n}")], "element": read_back }));
        }
        let via = self.b.ax.act(target, &current, &action)?;
        Ok(json!({ "via": via, "element": read_back }))
    }

    /// Feed one user input event from the OS monitor. Esc twice stops the
    /// session for good; other user input NACKs what is in flight.
    ///
    /// Takeover follows the macOS client: it applies while commands are in
    /// flight or the agent holds a key or button, and not in background or
    /// guide mode (the user keeps working elsewhere there). Esc twice applies
    /// in every mode. Both let go of whatever the agent holds.
    pub fn on_user_event(&mut self, e: UserEvent) -> Result<Decision, String> {
        let interrupts = !matches!(self.cfg.mode, Mode::Background | Mode::Guide);
        let busy = interrupts && (!self.queue.is_empty() || !self.b.input.held().is_empty());
        let d = self.arbiter.observe(e, busy);
        let scope = match d {
            Decision::Ignore => return Ok(d),
            Decision::Interrupt => NackScope::UserInput,
            Decision::KillAll => {
                self.stopped = true;
                self.emit(ClientEvent::Stopped("Esc pressed twice".into()));
                self.emit(ClientEvent::StateChanged(ClientStateKind::Paused));
                NackScope::Escape
            }
        };
        let released = self.release_input();
        self.wake = None;
        let cmd_ids: Vec<String> = self.queue.drain(..).map(|c| c.cmd_id).collect();
        let at = self.now();
        self.finished.extend(cmd_ids.iter().map(|id| CommandResult {
            cmd_id: id.clone(),
            ok: false,
            at,
            error: Some("bad_command: interrupted by the user".into()),
            observed: None,
        }));
        let nack = InputNack {
            scope,
            cmd_ids,
            released,
        };
        self.send(ev::INPUT_NACK, &nack)?;
        self.send_results()?;
        Ok(d)
    }

    /// `client.state` with the pointer and held keys. `frontmost` is the
    /// frontmost app instance; only the target's name is ever sent.
    pub fn send_state(
        &mut self,
        held: Vec<String>,
        pointer: Point,
        frontmost: Option<TargetBinding>,
    ) -> Result<(), String> {
        let state = ClientState {
            held,
            frontmost_app: privacy::frontmost_for_wire(frontmost, &self.cfg.scope),
            pointer,
            drive_consent: (self.cfg.mode == Mode::Drive).then_some(self.cfg.drive_consent),
        };
        self.send(ev::CLIENT_STATE, &state)
    }

    /// The CLI prints these once at exit, after releasing input.
    pub fn refusal_hints(&self) -> impl Iterator<Item = String> + '_ {
        self.refusals.iter().map(|r| format!("{}: {}", r.cmd_id, r.hint))
    }
}

/// Exit, an error or a panic: never leave a key or button down.
impl<T: Transport> Drop for Client<T> {
    fn drop(&mut self) {
        let _ = self.release_input();
    }
}

fn next_owner_nonce() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0u128, |d| d.as_nanos());
    let pid = std::process::id();
    let mut seed = [0u8; 28];
    seed[..8].copy_from_slice(&seq.to_le_bytes());
    seed[8..24].copy_from_slice(&nanos.to_le_bytes());
    seed[24..28].copy_from_slice(&pid.to_le_bytes());
    hex_lower(&sha256(&seed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_hint_needs_one_unambiguous_input_family() {
        use crate::lines::parse;
        use crate::plan::plan;
        let m = Mapping {
            region: [0.0, 0.0, 10.0, 10.0],
            frame: [10, 10],
        };
        let planned = |l: &str| plan(&parse(l).unwrap(), &m).unwrap();
        assert_eq!(refusal_hint(&planned("click 1 1")), Some(POINTER_REFUSAL_HINT));
        assert_eq!(refusal_hint(&planned(r#"type "x""#)), Some(KEYBOARD_REFUSAL_HINT));
        assert_eq!(refusal_hint(&planned("press a")), Some(KEYBOARD_REFUSAL_HINT));
        assert_eq!(refusal_hint(&planned("wait 10")), None, "sleeps only");
        assert_eq!(refusal_hint(&[]), None, "nothing to post");
        let mixed = [planned("click 1 1"), planned("press a")].concat();
        assert_eq!(refusal_hint(&mixed), None, "both families: no guess");
    }
}
