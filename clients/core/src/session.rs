//! One client session with the brain: send frames and element tables, run the
//! brain's commands through the mode gate, answer confirmations and queries.
//!
//! Defaults: drive (foreground) mode, full-screen capture unless the user picks
//! Private mode, confirmations denied by a client without UI, Esc twice stops everything.

mod annotations;
#[cfg(test)]
mod feature_tests;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};

use crate::ax_guard::{self, LocalRiskDecision};
use crate::backend::{AxAction, Backends, BoundText, ElementSource, FrameCaptureTime, SampleResult};
use crate::final_gate::{ActionReviewContext, FinalReviewGate, FinalReviewVetoGate};
use crate::lines::{self, Line};
use crate::media::{self, MediaKind};
use crate::owner;
use crate::plan::{self, Mapping};
use crate::privacy::{self, CaptureScope, FrameGuard, TargetBinding};
use crate::protocol::*;
use crate::safety::{self, ConfirmPolicy, Decision, InputArbiter, UserEvent};
use crate::transport::{Incoming, Transport};

#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// `client` in session.create, e.g. "stardive-windows/0.2".
    pub client_name: String,
    pub mode: Mode,
    pub scope: CaptureScope,
    pub confirm: ConfirmPolicy,
    /// Aligned with macOS `SessionConfig.confirmations`: enables Gate 4 local
    /// 50 ms UIA high-risk review and destructive key-chord interception.
    pub confirm_risky: bool,
    /// Optional `confirmations` flag sent in `session.create` (only honored by
    /// the brain when `owner_token` proves ownership).
    pub confirmations: Option<bool>,
    /// Advertise `"live"` and `"voice.out"` capabilities in `session.create`.
    pub advertise_live: bool,
    /// Advertise `"ui.surface.v1"` (ephemeral island micro-surfaces) in `session.create`.
    pub advertise_ui_surface: bool,
    /// Advertise `"ui.pinned.v1"` (top-right pinned desktop widgets) in `session.create`.
    pub advertise_ui_pinned: bool,
    /// Render native overlay pointer/glass-cursor/ripple feedback for pointer actions.
    pub pointer_visual: bool,
    /// Advertise `"draw.visible"` in full-screen scope when drawings are visible to the model.
    pub draw_visible: bool,
    /// `platform` in session.create (macos, windows, linux): the brain plans
    /// ctrl shortcuts on Windows and Linux. From the client name by default.
    pub platform: Option<String>,
    /// Quiescent cooldown (seconds) after physical user takeover during which
    /// mutating commands are vetoed as `stale_context`. 0 disables the window.
    /// 1:1 with macOS `SessionConfig.takeoverCooldownSeconds` (PR #699).
    pub takeover_cooldown_secs: f64,
    /// Optional linked multi-display IDs (`#702`: foreground first + read-only reference displays).
    /// When `len >= 2` in an owner-authenticated full-screen session, advertises
    /// `"live.shared-displays"` + `"screen.segments.v1"` and streams `DisplaySegment` frames.
    pub linked_displays: Vec<u32>,
    /// The token the launcher started the brain with. Set: `start` sends
    /// the owner proof and fails unless the brain proves the same token, so
    /// nothing is captured for a program that only holds the port.
    pub owner_token: Option<String>,
}

impl ClientConfig {
    pub fn new(client_name: &str) -> Self {
        ClientConfig {
            client_name: client_name.to_string(),
            mode: Mode::Drive,
            scope: CaptureScope::FullScreen { display: 1 },
            confirm: ConfirmPolicy::Deny,
            confirm_risky: true,
            confirmations: None,
            advertise_live: false,
            advertise_ui_surface: false,
            advertise_ui_pinned: false,
            pointer_visual: false,
            draw_visible: false,
            platform: platform_of(client_name).map(str::to_string),
            takeover_cooldown_secs: 0.0,
            linked_displays: Vec::new(),
            owner_token: None,
        }
    }
}

/// Streaming downlink audio sink for `MediaKind::VoiceOut` (kind 3, 24 kHz mono PCM16LE).
pub trait VoiceOutput: Send {
    fn push_pcm16(&mut self, ts: f64, seq: u32, pcm: &[u8]);
    fn flush(&mut self);
}

/// Maximum Unicode scalar count accepted by `memory.set` in the wire schema.
const MAX_MEMORY_CHARS: usize = 2000;

/// `start` with an owner token, when the brain did not prove it holds it.
pub const NOT_OURS: &str = "brain not verified: the program at the brain's address did not prove it is the brain \
     this launch started, so nothing was sent. Another program may hold the port; close StarDive and start it again";

/// The brain's close reason when it serves only the app that started it
/// (in the brain's server/__init__.py).
const OWNER_ONLY_REASON: &str = "serves only the app that started it";

/// Said instead of a bare close when another StarDive's brain holds the port.
pub const ANOTHER_FREEFALL: &str = "another StarDive is running, and its brain serves only the StarDive that started it, \
     so this run sent nothing. Close that StarDive first (on Windows, the \"StarDive brain\" window on the taskbar), \
     then start StarDive again";

fn closed(reason: Option<String>) -> String {
    match reason {
        Some(r) => format!("brain closed the session: {r}"),
        None => "brain closed the session".into(),
    }
}

/// A session refused because another StarDive started the brain gets the
/// plain words; any other error stays as it is.
fn another_freefall(error: String) -> String {
    if error.contains(OWNER_ONLY_REASON) {
        ANOTHER_FREEFALL.into()
    } else {
        error
    }
}

/// Drains the user's input since the last call (the OS monitor).
pub type UserMonitor = Box<dyn FnMut() -> Vec<UserEvent>>;

// Retain enough lightweight (seq, Mapping) entries (~48 B each) to cover slow
// HTTP planner turns (10-30 s) and multi-click batches without evicting the
// source frame's coordinate mapping mid-turn.
const KEEP_FRAMES: usize = 128;
const KEEP_TABLES: usize = 8;
/// Upper bound on retained client diagnostic/session histories (`log`, `said`,
/// `labels`, `results`, `refusals`) so long-lived sessions never grow unbounded.
pub const MAX_HISTORY: usize = 512;

fn push_bounded<V>(vec: &mut Vec<V>, item: V) {
    if vec.len() >= MAX_HISTORY {
        let excess = vec.len() + 1 - MAX_HISTORY;
        vec.drain(..excess);
    }
    vec.push(item);
}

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

fn parse_private_click_seq(value: &Value) -> Option<u32> {
    value.as_u64().and_then(|v| u32::try_from(v).ok()).filter(|&s| s >= 1)
}

fn is_canonical_left_click(raw: &str, line: &Line) -> bool {
    matches!(
        line,
        Line::Click {
            x,
            y,
            button: lines::Button::Left,
            count: 1,
        } if *x >= 0 && *y >= 0 && raw == format!("click {x} {y}")
    )
}

fn valid_text_caret(caret: [u32; 4], frame: [u32; 2]) -> bool {
    let [x, y, w, h] = caret;
    let [fw, fh] = frame;
    (1..=4).contains(&w)
        && (1..=128).contains(&h)
        && x.checked_add(w).is_some_and(|r| r <= fw)
        && y.checked_add(h).is_some_and(|b| b <= fh)
}

struct BoundField {
    cmd_id: String,
    click_seq: u32,
    target: TargetBinding,
    display: u32,
    mapping: Mapping,
    keep: [f64; 4],
    post_chain_started: bool,
    text: Box<dyn BoundText>,
}

enum BoundTextSlot {
    Active(BoundField),
    Lost,
}

fn single_window_captured_at(
    started: Instant,
    grab_started: Instant,
    post_grab: Instant,
    reported: FrameCaptureTime,
) -> f64 {
    let pre_grab = grab_started.saturating_duration_since(started).as_secs_f64();
    match reported {
        FrameCaptureTime::Unsupported => pre_grab,
        FrameCaptureTime::Unavailable => 0.0,
        FrameCaptureTime::Known(at) if at > post_grab => 0.0,
        FrameCaptureTime::Known(at) => at.min(grab_started).saturating_duration_since(started).as_secs_f64(),
    }
}

fn command_ack_at(
    started: Instant,
    pre_run: Instant,
    post_run: Instant,
    input_posted: Option<Instant>,
    ax_posted: Option<Instant>,
) -> f64 {
    let at = match (input_posted, ax_posted) {
        (Some(t), None) | (None, Some(t)) if t >= pre_run && t <= post_run => t,
        _ => post_run,
    };
    at.saturating_duration_since(started).as_secs_f64()
}

#[derive(Clone, Copy)]
struct PrivateChain {
    first_seq: u32,
    last_seq: u32,
    target: TargetBinding,
    display: u32,
    mapping: Mapping,
    keep: [f64; 4],
    table_serial: u32,
}

type StateWireKey = (
    Vec<String>,
    Option<String>,
    Option<String>,
    Option<(i64, i64)>,
    Option<String>,
    Option<(String, String, Option<String>, Option<String>)>,
);

struct SentTable {
    name: String,
    rows: Vec<AxElement>,
    size: [u32; 2],
    truncated: bool,
    sources: Vec<ElementSource>,
}

// One outstanding legacy local confirmation per connection. No UIA text or draft leaves the device.
struct LocalReview {
    id: String,
    token: String,
    summary: String,
    line: String,
    mode: Mode,
    epoch: Option<u64>,
    held: Vec<String>,
    mapping: Mapping,
    point: Option<(i32, i32)>,
    stamp: Vec<u8>,
    last_interrupt: f64,
    deadline: Instant,
    checked: Instant,
    shown: bool,
    approved: bool,
}

/// One outstanding Qwen Live Dialogue Consent challenge (1:1 with macOS
/// `ClientSession.PendingConfirmApproval`). Validated on retry by single-use
/// token, 300 s TTL, physical command match (<= 2.5 px for pointer actions),
/// target process identity `(pid, start_time)`, and local AX snapshot without
/// hashing blinking-caret pixels across the spoken wait.
struct PendingDialogueConfirm {
    token: String,
    summary: String,
    verb: &'static str,
    line: String,
    mode: Mode,
    display: u32,
    point: Option<(f64, f64)>,
    drop_point: Option<(f64, f64)>,
    is_click: bool,
    is_focus_key: bool,
    is_return_submit: bool,
    is_send_chord: bool,
    recipient: Option<TargetBinding>,
    recipient_supported: bool,
    snapshot: Option<ax_guard::AxTargetSnapshot>,
    min_epoch: Option<u64>,
    physical_takeover_ts: Option<f64>,
    deadline: Instant,
}

enum ApprovedReview {
    Legacy(LocalReview),
    Dialogue(PendingDialogueConfirm),
}

fn dialogue_verb_tag(line: &Line) -> &'static str {
    match line {
        Line::Click { .. } => "click",
        Line::Double { .. } => "double",
        Line::Drag { .. } => "drag",
        Line::Press { .. } => "press",
        Line::Hold { .. } => "hold",
        Line::Type { .. } => "type",
        _ => "other",
    }
}

/// True for non-acting commands (`wait`, `say`/`done`/`note`/`task`/`inspect`/`point`,
/// `release all`, and overlay draw/clear/copy annotations) that must NOT wipe an issued
/// Dialogue Consent token (`dialogue_confirm`), matching macOS `ClientSession.pump()`.
fn preserves_dialogue_confirm(line: &str) -> bool {
    if matches!(lines::parse(line), Ok(Line::Wait { .. } | Line::NoInput { .. }))
        || matches!(lines::parse(line), Ok(Line::Release { key }) if key == "all")
    {
        return true;
    }
    let trimmed = line.trim();
    if trimmed.eq_ignore_ascii_case("clear") {
        return true;
    }
    let verb = trimmed
        .split(|c: char| !(c.is_ascii_alphabetic() || c == '_'))
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    verb == "copy" || freefall_lines::draw::is_draw_verb(&freefall_lines::draw::alias(&verb))
}

fn normalize_focus_role(role: &str) -> String {
    match role.trim() {
        "Edit" => "field".into(),
        "Document" => "document".into(),
        "ComboBox" => "combobox".into(),
        "Button" => "button".into(),
        "Window" => "window".into(),
        other => other.to_ascii_lowercase(),
    }
}

fn points_within_px(a: Option<(f64, f64)>, b: Option<(f64, f64)>, max_px: f64) -> bool {
    match (a, b) {
        (Some((ax, ay)), Some((bx, by))) => (ax - bx).hypot(ay - by) <= max_px,
        (None, None) => true,
        _ => false,
    }
}

pub struct Client<T: Transport> {
    review: Option<LocalReview>,
    dialogue_confirm: Option<PendingDialogueConfirm>,
    dialogue_diagnostics: Vec<(&'static str, Option<&'static str>, Option<i64>)>,
    pub cfg: ClientConfig,
    t: T,
    /// Brain messages read for keepalive, in wire order, until consent is granted.
    pending: VecDeque<String>,
    b: Backends,
    /// Successful button holds when the backend does not identify the button.
    unreported_buttons: plan::Held,
    started: Instant,
    ids: u64,
    pub session: Option<String>,
    seq: u32,
    frames: VecDeque<(u32, Mapping)>,
    frame_times: VecDeque<(u32, f64)>,
    final_gate: Arc<FinalReviewGate>,
    private_chain: Option<PrivateChain>,
    bound_text: Option<BoundTextSlot>,
    guard: FrameGuard,
    tables: VecDeque<SentTable>,
    table_serial: u32,
    last_open_id: Option<String>,
    last_state_wire: Option<StateWireKey>,
    last_state_sent_at: Option<Instant>,
    arbiter: InputArbiter,
    /// Commands not finished yet, the running one first.
    queue: VecDeque<WireCommand>,
    /// When the `wait` at the front of the queue is over.
    wake: Option<Instant>,
    /// Results not sent yet.
    finished: Vec<CommandResult>,
    stopped: bool,
    interrupted: bool,
    seed_live: bool,
    hosted_qwen_text: bool,
    raixis_qwen_live: bool,
    private_click_owner: Option<String>,
    /// The OS user-input monitor (low-level hooks on Windows), polled between
    /// brain messages and before every command, so takeover and Esc twice
    /// fire while a batch runs.
    monitor: Option<UserMonitor>,
    /// Local-only notes (never sent to the brain or a model).
    pub log: Vec<String>,
    pub said: Vec<String>,
    pub labels: Vec<String>,
    pub results: Vec<CommandResult>,
    /// Monotonic count of command results recorded over the session lifetime
    /// (never shrinks when `results` evicts old entries past `MAX_HISTORY`).
    results_total: usize,
    /// Conservative timestamp of the last real mutating action dispatch, for
    /// post-action FramePacer VIP boundary bypass.
    last_action_posted_at: Option<Instant>,
    /// Conservative capture instant of the last sent frame.
    last_frame_captured_at: Option<Instant>,
    /// Last validated `(display, CapturePlan)` used for cheap 30 FPS local
    /// sampling; `capture_once()` always recomputes live layout & windows
    /// before encoding or sending any frame.
    last_capture_plan: Option<(u32, privacy::CapturePlan)>,
    /// Local Windows diagnostics, kept separate from the session log and wire results.
    refusals: Vec<InputRefusal>,
    /// Optional in-process streaming audio sink for kind 3 (`VoiceOut`) frames.
    voice_output: Option<Box<dyn VoiceOutput>>,
    /// Total kind 3 (`VoiceOut`) binary frames dispatched to `voice_output`.
    voice_frames_received: u64,
    /// Monotonic serial for native overlay pointer animations.
    pointer_serial: u64,
    /// Coalesced on-demand high-resolution inspect capture request (`frame.request`).
    pending_inspect_max_edge: Option<u32>,
    /// Optional normalized `[x, y, w, h]` sub-region paired with `pending_inspect_max_edge`.
    pending_inspect_region: Option<[u32; 4]>,
    /// Region popped by `take_pending_inspect` for the immediate `capture_inspect` call.
    active_inspect_region: Option<[u32; 4]>,
    /// True when the most recent `capture_inspect` call emitted a cropped native ROI frame
    /// (read-only evidence that must not clear full-surface pacer pending state).
    last_inspect_was_roi: bool,
    /// True after `session.created` confirms `display_segments == true` (`#702`).
    display_segments_active: bool,
    /// Monotonic per-display source frame counter for `screen.segments.v1`.
    display_source_seqs: HashMap<u32, u32>,
    /// Last capture instant of linked read-only reference displays (`<= 1 Hz`).
    last_reference_capture: Option<Instant>,
    /// Active frame-hold reason and session-clock start time (when password/secure-desktop hides frames).
    frames_held: Option<(String, f64)>,
    /// Set on single physical Esc keydown so the host can fail-close any active confirmation card.
    escape_pressed: bool,
    /// Session-clock timestamp of the most recent `halt()` boundary.
    last_halt_at: Option<f64>,
    /// True when `session.created` confirmed `discard_audio == true`.
    brain_discard_audio: bool,
    /// Bounded 512-entry per-session deduplication ring for `computer.commands`
    /// (`cmd_id`), matching macOS `SeenCommands.swift`.
    seen_cmd_ids: VecDeque<String>,
    /// Most recent finished command ID (updated only after a command finishes).
    last_finished_cmd_id: Option<String>,
    /// `last_finished_cmd_id` at the time `last_ax_focus` was refreshed.
    last_ax_focus_cmd_id: Option<String>,
    /// Most recent non-password keyboard focus metadata (5 s TTL, never password).
    last_ax_focus: Option<(crate::protocol::AxFocus, Instant)>,
    /// Most recent `(owner, timestamp)` a high-risk dialog was observed (5 s TTL)
    /// so Gate 4 AX timeouts fail closed on that process even on non-sensitive turns.
    last_high_risk_dialog: Option<(Option<TargetBinding>, Instant)>,
}

impl<T: Transport> Client<T> {
    pub fn new(cfg: ClientConfig, t: T, mut b: Backends) -> Self {
        let guard = FrameGuard::new(&cfg.scope);
        let started = Instant::now();
        let final_gate = Arc::new(FinalReviewGate::with_takeover_cooldown(cfg.takeover_cooldown_secs));
        if let Some(overlay) = b.overlay.as_mut() {
            overlay.attach_final_gate(Arc::clone(&final_gate), started, cfg.mode == Mode::Drive);
        }
        Client {
            cfg,
            t,
            pending: VecDeque::new(),
            b,
            unreported_buttons: plan::Held::default(),
            started,
            ids: 0,
            session: None,
            seq: 0,
            frames: VecDeque::new(),
            review: None,
            dialogue_confirm: None,
            dialogue_diagnostics: Vec::new(),
            frame_times: VecDeque::new(),
            final_gate,
            private_chain: None,
            bound_text: None,
            guard,
            tables: VecDeque::new(),
            table_serial: 0,
            last_open_id: None,
            last_state_wire: None,
            last_state_sent_at: None,
            arbiter: InputArbiter::new(),
            queue: VecDeque::new(),
            wake: None,
            finished: Vec::new(),
            stopped: false,
            interrupted: false,
            seed_live: false,
            hosted_qwen_text: false,
            raixis_qwen_live: false,
            private_click_owner: None,
            monitor: None,
            log: Vec::new(),
            said: Vec::new(),
            labels: Vec::new(),
            results: Vec::new(),
            results_total: 0,
            last_action_posted_at: None,
            last_frame_captured_at: None,
            last_capture_plan: None,
            refusals: Vec::new(),
            voice_output: None,
            voice_frames_received: 0,
            pointer_serial: 0,
            pending_inspect_max_edge: None,
            pending_inspect_region: None,
            active_inspect_region: None,
            last_inspect_was_roi: false,
            display_segments_active: false,
            display_source_seqs: HashMap::new(),
            last_reference_capture: None,
            frames_held: None,
            escape_pressed: false,
            last_halt_at: None,
            brain_discard_audio: false,
            seen_cmd_ids: VecDeque::with_capacity(512),
            last_finished_cmd_id: None,
            last_ax_focus_cmd_id: None,
            last_ax_focus: None,
            last_high_risk_dialog: None,
        }
    }

    fn linked_displays_requested(&self) -> bool {
        matches!(self.cfg.scope, CaptureScope::FullScreen { .. })
            && self.cfg.owner_token.is_some()
            && self.cfg.linked_displays.len() >= 2
    }

    pub fn now(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    pub fn started_at(&self) -> Instant {
        self.started
    }

    pub fn final_gate(&self) -> Arc<FinalReviewGate> {
        Arc::clone(&self.final_gate)
    }

    pub fn set_final_gate(&mut self, gate: Arc<FinalReviewGate>) {
        if let Some(overlay) = self.b.overlay.as_mut() {
            overlay.attach_final_gate(Arc::clone(&gate), self.started, self.cfg.mode == Mode::Drive);
        }
        self.final_gate = gate;
        self.sync_agent_busy(false);
    }

    fn sync_agent_busy(&self, executing: bool) {
        let busy = self.cfg.mode == Mode::Drive
            && (executing
                || !self.queue.is_empty()
                || !self.b.input.held().is_empty()
                || !self.unreported_buttons.is_empty());
        self.final_gate.set_agent_busy(busy);
    }

    fn captured_ts_for(&self, seq: Option<u32>) -> Option<f64> {
        let seq = seq?;
        self.frame_times
            .iter()
            .rev()
            .find(|(s, _)| *s == seq)
            .map(|(_, ts)| *ts)
    }

    pub fn stopped(&self) -> bool {
        self.stopped || self.final_gate.stopped()
    }

    pub fn interrupted(&self) -> bool {
        self.interrupted
    }

    pub fn brain_discard_audio(&self) -> bool {
        self.brain_discard_audio
    }

    pub fn take_escape_pressed(&mut self) -> bool {
        std::mem::take(&mut self.escape_pressed)
    }

    pub fn take_post_interrupt_boundary(&mut self) -> Option<f64> {
        self.last_halt_at.take()
    }

    pub(crate) fn capture_blocked(&self) -> bool {
        self.guard.tripped().is_some()
    }

    pub fn has_pending_frame(&mut self) -> bool {
        self.b.capture.has_pending_frame()
    }

    /// Publish `client.state` with live cursor position, held keys, and scoped
    /// frontmost app (matching macOS `ClientSession.publishState`/`sendState`).
    /// Full-screen mode keeps exact cursor coordinates fresh (1 s heartbeat when
    /// stationary, immediate on move) so the brain's 6 s human pointer trail
    /// (`pointer_trail.py`) works on Windows; Private mode deduplicates on
    /// frontmost/held changes and 50 pt pointer buckets.
    pub fn sync_state(&mut self) -> Result<(), String> {
        let held = self.b.input.held();
        let probe_ptr = self.b.probe.pointer();
        let held_reason = self.frames_held.as_ref().map(|(why, _)| why.clone());
        let prev_held = self.last_state_wire.as_ref().is_some_and(|k| k.4.is_some());
        let frontmost_opt = self.b.probe.frontmost();
        let frontmost = frontmost_opt.flatten();
        // Refresh live keyboard focus once after each finished command (never before
        // dispatch and never spamming UIA on mouse moves).
        if self.frames_held.is_none()
            && !self.stopped
            && self.last_finished_cmd_id.is_some()
            && self.last_finished_cmd_id != self.last_ax_focus_cmd_id
        {
            self.last_ax_focus_cmd_id = self.last_finished_cmd_id.clone();
            let focus_out = self.b.ax.review_focused(self.binding());
            if let Some(snap) = focus_out.snapshot() {
                if ax_guard::is_high_risk_dialog_text(&snap.dialog) {
                    self.last_high_risk_dialog = Some((self.binding().or(frontmost), Instant::now()));
                } else if snap.dialog.is_empty() || ax_guard::is_backs_out(snap) {
                    let owner = self.binding().or(frontmost);
                    if self.last_high_risk_dialog.as_ref().is_some_and(|(o, _)| *o == owner) {
                        self.last_high_risk_dialog = None;
                    }
                }
                let focus_title = if !snap.title.is_empty() {
                    snap.title.clone()
                } else {
                    snap.label.clone()
                };
                let role = normalize_focus_role(&snap.role);
                if !role.is_empty() && (!focus_title.is_empty() || !snap.dialog.is_empty() || role != "control") {
                    self.last_ax_focus = Some((
                        crate::protocol::AxFocus {
                            role,
                            title: focus_title,
                            context: (!snap.dialog.is_empty()).then(|| snap.dialog.clone()),
                            after_cmd: self.last_finished_cmd_id.clone(),
                        },
                        Instant::now(),
                    ));
                } else {
                    self.last_ax_focus = None;
                }
            } else {
                self.last_ax_focus = None;
            }
        }
        let ax_focus_key = if self.frames_held.is_none() {
            self.last_ax_focus
                .as_ref()
                .filter(|(_, at)| at.elapsed() < Duration::from_secs(5))
                .map(|(f, _)| (f.role.clone(), f.title.clone(), f.context.clone(), f.after_cmd.clone()))
        } else {
            None
        };
        let wire_bundle = self.resolve_frontmost_bundle(frontmost);
        if self.binding().is_some() {
            if frontmost_opt.is_none()
                && probe_ptr.is_none()
                && held_reason.is_none()
                && !prev_held
                && wire_bundle.is_none()
                && ax_focus_key.is_none()
            {
                return Ok(());
            }
            let wire_front = privacy::frontmost_for_wire(frontmost, &self.cfg.scope);
            let bucket = probe_ptr.map(|p| ((p.x / 50.0).round() as i64 * 50, (p.y / 50.0).round() as i64 * 50));
            let key = (held.clone(), wire_front, wire_bundle, bucket, held_reason, ax_focus_key);
            if self.last_state_wire.as_ref() == Some(&key) {
                return Ok(());
            }
            self.last_state_wire = Some(key);
            self.last_state_sent_at = Some(Instant::now());
            let ptr = probe_ptr.map_or(Point { x: 0.0, y: 0.0 }, |p| Point {
                x: p.x.round(),
                y: p.y.round(),
            });
            return self.send_state(held, ptr, frontmost);
        }

        let Some(ptr) = probe_ptr else {
            if held_reason.is_none() && !prev_held && wire_bundle.is_none() && ax_focus_key.is_none() {
                return Ok(());
            }
            let key = (held.clone(), None, wire_bundle, None, held_reason, ax_focus_key);
            if self.last_state_wire.as_ref() == Some(&key) {
                return Ok(());
            }
            self.last_state_wire = Some(key);
            self.last_state_sent_at = Some(Instant::now());
            return self.send_state(held, Point { x: 0.0, y: 0.0 }, frontmost);
        };
        let rounded = Point {
            x: ptr.x.round(),
            y: ptr.y.round(),
        };
        let key = (
            held.clone(),
            None,
            wire_bundle,
            Some((rounded.x as i64, rounded.y as i64)),
            held_reason,
            ax_focus_key,
        );
        let stale = self
            .last_state_sent_at
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(1));
        if !stale && self.last_state_wire.as_ref() == Some(&key) {
            return Ok(());
        }
        self.last_state_wire = Some(key);
        self.last_state_sent_at = Some(Instant::now());
        self.send_state(held, rounded, frontmost)
    }

    fn resolve_frontmost_bundle(&self, frontmost: Option<TargetBinding>) -> Option<String> {
        let target_allowed = match self.binding() {
            Some(bound) => frontmost == Some(bound),
            None => self.cfg.mode == Mode::Drive,
        };
        if !target_allowed {
            return None;
        }
        frontmost
            .and_then(|b| self.b.probe.frontmost_bundle(b))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && s.len() <= 255)
    }

    fn send(&mut self, kind: &str, data: &impl Serialize) -> Result<(), String> {
        self.ids += 1;
        let text = encode(kind, self.session.as_deref(), self.now(), self.ids, data);
        self.t.send_text(text)
    }

    fn send_frame_meta(&mut self, data: &FrameMeta) -> Result<(), String> {
        self.ids += 1;
        let text = encode(ev::FRAME_META, self.session.as_deref(), self.now(), self.ids, data);
        self.t.send_frame_meta(text)
    }

    pub fn transport(&self) -> &T {
        &self.t
    }

    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.t
    }

    pub fn set_voice_output(&mut self, output: Box<dyn VoiceOutput>) {
        self.voice_output = Some(output);
    }

    pub fn flush_voice(&mut self) {
        if let Some(voice) = self.voice_output.as_mut() {
            voice.flush();
        }
    }

    pub fn voice_frames_received(&self) -> u64 {
        self.voice_frames_received
    }

    /// Monotonic total of command results recorded by this client, safe for
    /// incremental change detection even after `results` hits `MAX_HISTORY`.
    pub fn results_total(&self) -> usize {
        self.results_total
    }

    /// Drain closed-vocabulary zero-PII Dialogue Consent diagnostic events
    /// (`(event, op, code)`) recorded since the previous call.
    pub fn drain_dialogue_diagnostics(&mut self) -> Vec<(&'static str, Option<&'static str>, Option<i64>)> {
        std::mem::take(&mut self.dialogue_diagnostics)
    }

    fn push_dialogue_diag(&mut self, event: &'static str, op: Option<&'static str>, code: Option<i64>) {
        if self.dialogue_diagnostics.len() >= 32 {
            self.dialogue_diagnostics.remove(0);
        }
        self.dialogue_diagnostics.push((event, op, code));
    }

    /// Clear stopped/interrupted state before starting a fresh task or live call
    /// on a persistent WebSocket session.
    pub fn reset_stopped_for_new_run(&mut self) {
        self.stopped = false;
        self.interrupted = false;
        self.last_state_wire = None;
        self.last_state_sent_at = None;
        self.clear_observations();
        self.arbiter.reset();
        self.queue.clear();
        self.wake = None;
        self.finished.clear();
        self.clear_pending_inspect();
        self.sync_agent_busy(false);
    }

    fn clear_pending_inspect(&mut self) {
        self.pending_inspect_max_edge = None;
        self.pending_inspect_region = None;
        self.active_inspect_region = None;
    }

    /// True when the last `capture_inspect` call emitted a cropped ROI frame rather
    /// than a full-surface frame.
    pub fn last_inspect_was_roi(&self) -> bool {
        self.last_inspect_was_roi
    }

    /// Take any coalesced `frame.request(max_edge[, region])` waiting for immediate capture.
    pub fn take_pending_inspect(&mut self) -> Option<u32> {
        self.active_inspect_region = self.pending_inspect_region.take();
        self.pending_inspect_max_edge.take()
    }

    /// True when a `frame.request` is queued and should bypass pacing cooldown.
    pub fn has_pending_inspect(&self) -> bool {
        self.pending_inspect_max_edge.is_some()
    }

    pub fn set_pointer_tolerance(&mut self, value: safety::PointerTolerance) {
        self.arbiter.set_tolerance(value);
    }

    fn binding(&self) -> Option<TargetBinding> {
        self.cfg.scope.binding()
    }

    fn private_click_eligible(&self) -> bool {
        self.cfg.platform.as_deref() == Some("windows")
            && self
                .cfg
                .owner_token
                .as_deref()
                .is_some_and(|token| !token.trim().is_empty())
            && self.binding().is_some()
            && self.cfg.mode == Mode::Background
            && self.b.input.supports_private_click()
    }

    fn private_click_active(&self) -> bool {
        self.seed_live
            && self.raixis_qwen_live
            && self.private_click_eligible()
            && self.private_click_owner == self.cfg.owner_token
            && self.session.is_some()
    }

    fn bound_type_active(&self) -> bool {
        self.private_click_active() && self.b.ax.supports_bound_type()
    }

    fn reset_private_state(&mut self) {
        self.private_chain = None;
        self.bound_text = None;
        self.b.input.reset_private_frames();
    }

    fn lose_bound_text(&mut self) {
        self.bound_text = match self.bound_text.take() {
            Some(BoundTextSlot::Active(_) | BoundTextSlot::Lost) if self.bound_type_active() => {
                Some(BoundTextSlot::Lost)
            }
            _ => None,
        };
    }

    fn fail_bound_text(&mut self) {
        self.bound_text = self.bound_type_active().then_some(BoundTextSlot::Lost);
    }

    fn invalidate_private_frames(&mut self) {
        self.private_chain = None;
        self.lose_bound_text();
        self.b.input.reset_private_frames();
    }

    fn validate_bound_text(&mut self, extended_chain: bool) {
        let active = self.bound_type_active();
        let no_held = self.b.input.held().is_empty() && self.unreported_buttons.is_empty();
        let chain = self.private_chain;
        let seq = self.seq;
        let table_serial = self.table_serial;
        let Some(BoundTextSlot::Active(bound)) = &mut self.bound_text else {
            if !active {
                self.bound_text = None;
            }
            return;
        };
        let keep = active
            && no_held
            && chain.is_some_and(|chain| {
                (!bound.post_chain_started || extended_chain)
                    && chain.first_seq > bound.click_seq
                    && chain.last_seq == seq
                    && chain.target == bound.target
                    && chain.display == bound.display
                    && chain.mapping == bound.mapping
                    && chain.keep == bound.keep
                    && chain.table_serial == table_serial
            })
            && bound.text.valid();
        if keep {
            bound.post_chain_started = true;
        } else {
            self.lose_bound_text();
        }
    }

    fn capture_plan(&self, bounds: [f64; 4]) -> Result<privacy::CapturePlan, privacy::Refusal> {
        let windows = if self.bound_type_active() {
            self.b.capture.bound_capture_windows()
        } else {
            self.b.capture.windows()
        };
        privacy::plan_capture(&self.cfg.scope, bounds, &windows)
    }

    fn live_single_window(&mut self, display: u32, mapping: Mapping) -> Option<[f64; 4]> {
        self.b.capture.refresh();
        let live_plan = self
            .b
            .capture
            .verify_display()
            .ok()
            .and_then(|()| self.b.capture.display_bounds(display))
            .and_then(|bounds| self.capture_plan(bounds).ok())?;
        if live_plan.windows != Some(1) || live_plan.region != mapping.region {
            return None;
        }
        match live_plan.keep.as_deref() {
            Some([keep]) => Some(*keep),
            _ => None,
        }
    }

    /// Send `session.create` and wait for `session.created`.
    pub fn start(&mut self, timeout: Duration) -> Result<SessionCreated, String> {
        self.review = None;
        self.dialogue_confirm = None;
        self.frames_held = None;
        self.seen_cmd_ids.clear();
        self.last_finished_cmd_id = None;
        self.last_ax_focus_cmd_id = None;
        self.last_ax_focus = None;
        self.last_high_risk_dialog = None;
        self.private_click_owner = None;
        self.raixis_qwen_live = false;
        self.interrupted = false;
        self.display_segments_active = false;
        self.display_source_seqs.clear();
        self.last_reference_capture = None;
        self.reset_private_state();
        let modes = vec![self.cfg.mode];
        let target_app = match &self.cfg.scope {
            CaptureScope::Private { name, .. } => Some(name.clone()),
            CaptureScope::FullScreen { .. } => None,
        };
        let advertise_private_click = self.private_click_eligible();
        let linked_active = self.linked_displays_requested() && target_app.is_none() && !advertise_private_click;
        let mut capabilities = vec![CAPABILITIES[0].to_string()];
        if target_app.is_some() {
            capabilities.push(CAPABILITIES[1].to_string()); // element tables need a bound target
            if self.cfg.mode == Mode::Background && self.b.input.supports_guarded_keys() {
                capabilities.push("input.single_window".into());
            }
            if advertise_private_click {
                capabilities.push("input.private_click".into());
                if self.b.ax.supports_bound_type() {
                    capabilities.push("input.bound_type".into());
                }
            }
        }
        if self.b.capture.supports_tile_grid() && !linked_active {
            capabilities.push("vision.tile_grid".into());
        }
        // Windows Private Background `input.private_click` / `input.bound_type`
        // requires pixel-identical frame dimensions across the proof chain on
        // both client and brain (`windows_click.py`), so keep it mutually
        // exclusive with resolution-changing `frame.inspect`.
        if self.b.capture.supports_frame_inspect() && !advertise_private_click && !linked_active {
            capabilities.push("frame.inspect".into());
            if self.b.capture.supports_frame_inspect_region() {
                capabilities.push("frame.inspect.region".into());
            }
        }
        if linked_active {
            capabilities.push("live.shared-displays".into());
            capabilities.push("screen.segments.v1".into());
        }
        if self.cfg.platform.as_deref() == Some("windows")
            && self.cfg.mode == Mode::Drive
            && target_app.is_none()
            && self.cfg.owner_token.is_some()
            && self.b.input.supports_open_app()
        {
            capabilities.push("input.open_app".into());
        }
        if self.local_review_enabled() {
            capabilities.push("input.local_confirm".into());
        }
        if self.b.overlay.as_ref().is_some_and(|o| o.supports_norm1000()) {
            capabilities.push("ink.norm1000".into());
        }
        if self.cfg.platform.as_deref() == Some("windows") && self.b.overlay.as_ref().is_some_and(|o| o.supports_draw())
        {
            capabilities.push("draw".into());
        }
        if self.cfg.draw_visible && target_app.is_none() && self.b.overlay.as_ref().is_some_and(|o| o.supports_draw()) {
            capabilities.push("draw.visible".into());
        }
        if self.cfg.advertise_live {
            capabilities.push(CAPABILITIES[2].to_string()); // "live"
            capabilities.push(CAPABILITIES[3].to_string()); // "voice.out"
        }
        if self.cfg.advertise_ui_surface {
            capabilities.push("ui.surface.v1".into());
            if self.cfg.advertise_ui_pinned {
                capabilities.push("ui.pinned.v1".into());
            }
        }
        // The brain uses the first display until the frame metadata arrives.
        let mut displays = self.b.capture.displays();
        if linked_active {
            let mut ordered = Vec::with_capacity(self.cfg.linked_displays.len());
            for &id in &self.cfg.linked_displays {
                if let Some(info) = displays.iter().find(|d| d.id == id)
                    && !ordered.iter().any(|existing: &DisplayInfo| existing.id == id)
                {
                    ordered.push(info.clone());
                }
            }
            if ordered.len() < 2 || ordered[0].id != self.cfg.scope.display() {
                return Err("linked displays require at least 2 valid displays with foreground first".into());
            }
            displays = ordered;
        } else if self.cfg.platform.as_deref() == Some("windows")
            && let Some(index) = displays.iter().position(|d| d.id == self.cfg.scope.display())
        {
            displays[..=index].rotate_right(1);
        }
        let mut create = SessionCreate {
            client: self.cfg.client_name.clone(),
            displays,
            modes,
            mode: self.cfg.mode,
            input_backend: self.b.input.name().into(),
            target_app,
            // The brain requires an explicit shared scope to negotiate private clicks
            // or linked multi-display segments (`screen.segments.v1`).
            capture: if advertise_private_click {
                Some(brain::Capture::App)
            } else if linked_active {
                Some(brain::Capture::Screen)
            } else {
                None
            },
            capabilities,
            confirmations: self.cfg.confirmations,
            platform: self.cfg.platform.clone(),
            app_notes: None,
            owner_nonce: None,
            owner_proof: None,
        };
        let mut expected = None;
        if let Some(token) = &self.cfg.owner_token {
            let nonce = owner::random_hex()?;
            create.owner_proof = Some(owner::proof(token, owner::Role::App, &nonce));
            expected = Some(owner::proof(token, owner::Role::Brain, &nonce));
            create.owner_nonce = Some(nonce);
        }
        self.send(ev::SESSION_CREATE, &create)?;
        let deadline = Instant::now() + timeout;
        let Some(expected) = expected else {
            while Instant::now() < deadline {
                let event = self.pump(deadline - Instant::now()).map_err(another_freefall)?;
                if let Some(BrainEvent::SessionCreated(c)) = event {
                    return Ok(c);
                }
            }
            return Err("no session.created from the brain".into());
        };
        // Until the brain proves the token, nothing it sends is acted on:
        // only session.created is read and every other event is dropped (no
        // command runs, no element table or confirmation reply goes out), as
        // in the Mac app. A brain started with a token closes a session that
        // does not prove it; one that does not answer is no more ours.
        while Instant::now() < deadline {
            if self.final_gate.stopped() {
                return Err("input: stopped".into());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            let wait = if self.final_gate.run().is_some() {
                remaining.min(Duration::from_millis(25))
            } else {
                remaining
            };
            let text = match self.t.recv(wait) {
                Ok(None) | Ok(Some(Incoming::Binary(_))) => continue,
                Ok(Some(Incoming::Text(t))) => t,
                Ok(Some(Incoming::Closed)) => {
                    let why = closed(self.t.close_reason());
                    return Err(another_freefall(format!("{NOT_OURS} ({why})")));
                }
                Err(e) => return Err(format!("{NOT_OURS} ({e})")),
            };
            let Ok(BrainEvent::SessionCreated(c)) = BrainEvent::parse(&text) else {
                continue;
            };
            if !c.owner_proof.as_deref().is_some_and(|p| owner::matches(p, &expected)) {
                return Err(NOT_OURS.into());
            }
            if linked_active {
                if c.display_segments != Some(true) {
                    return Err("display_handshake: brain did not confirm display_segments".into());
                }
                self.display_segments_active = true;
            }
            self.handle(&BrainEvent::SessionCreated(c.clone()))?;
            if advertise_private_click {
                self.private_click_owner = self.cfg.owner_token.clone();
            }
            return Ok(c);
        }
        Err(format!("{NOT_OURS} (no session.created from the brain)"))
    }

    pub fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.send_text_with_live_provider(text, None)
    }

    pub fn send_text_with_live_provider(&mut self, text: &str, live_provider: Option<&str>) -> Result<(), String> {
        let mut payload = json!({ "text": text });
        let provider = live_provider.map(str::trim).filter(|p| !p.is_empty());
        if let Some(provider) = provider {
            payload["live_provider"] = json!(provider);
        }
        self.send(ev::INPUT_TEXT_APPEND, &payload)?;
        self.hosted_qwen_text = provider == Some("raixis-realtime:qwen3.8-omni-flash-realtime");
        Ok(())
    }

    /// Send one raw 24 kHz mono PCM16LE microphone frame (`MediaKind::AudioIn`, kind 2).
    pub fn send_audio_pcm16(&mut self, seq: u32, pcm: &[u8]) -> Result<(), String> {
        self.t
            .send_binary(media::encode(MediaKind::AudioIn, self.now(), seq, pcm))
    }

    /// Finish a recording without authorizing a task. The user can change scope during ASR.
    pub fn request_transcript(&mut self, model: String) -> Result<(), String> {
        let pointer = self.b.probe.pointer().map(|p| brain::Point {
            x: p.x.round(),
            y: p.y.round(),
        });
        self.send(
            ev::INPUT_AUDIO_END,
            &brain::InputAudioEnd {
                pointer,
                discard: None,
                transcribe_only: Some(model),
            },
        )
    }

    /// Send `memory.set` to synchronize or revoke user memory in the resident brain.
    ///
    /// Mirrors macOS `ClientSession.setMemory(_:enabled:clear:)`:
    /// - Sending `text = ""` with `enabled = None, clear = None` disables memory and
    ///   cascade-clears short-term history, `VoiceContext`, and the StarDive 4-table store.
    /// - Passing `clear = Some(true)` wipes session and managed fast-brain memory immediately
    ///   while honoring `enabled`.
    pub fn send_memory_set(&mut self, text: &str, enabled: Option<bool>, clear: Option<bool>) -> Result<(), String> {
        let capped: String = text.chars().take(MAX_MEMORY_CHARS).collect();
        let payload = brain::MemorySet {
            text: capped,
            enabled,
            clear,
        };
        self.send(ev::MEMORY_SET, &payload)
    }

    fn local_review_enabled(&self) -> bool {
        self.cfg.platform.as_deref() == Some("windows")
            && self.cfg.owner_token.is_some()
            && self.cfg.confirm == ConfirmPolicy::Defer
            && self.cfg.confirm_risky
            && self.cfg.mode == Mode::Drive
            && self.binding().is_none()
    }

    fn unchanged(&mut self, r: &LocalReview) -> bool {
        self.local_review_enabled()
            && !self.stopped
            && r.held == self.b.input.held()
            && self.final_gate.last_interrupt_ts() == r.last_interrupt
            && self.frames.back().is_some_and(|(_, m)| *m == r.mapping)
            && Instant::now() < r.deadline
            && self.b.capture.review_stamp(self.cfg.scope.display(), r.point).as_ref() == Some(&r.stamp)
            && self.final_gate.last_interrupt_ts() == r.last_interrupt
            && Instant::now() < r.deadline
    }

    pub fn review_active(&self, id: &str) -> bool {
        !self.stopped()
            && self
                .review
                .as_ref()
                .is_some_and(|r| r.id == id && r.shown && Instant::now() < r.deadline)
    }

    fn check_waiting_review(&mut self) {
        if let Some(mut r) = self.review.take() {
            if r.checked.elapsed() >= Duration::from_millis(80) {
                if !self.unchanged(&r) {
                    return;
                }
                r.checked = Instant::now();
            }
            self.review = Some(r);
        }
    }

    /// Answer a pending `confirm.request` (used when `ConfirmPolicy::Defer` is active).
    pub fn send_confirm_reply(&mut self, confirm_id: &str, approved: bool) -> Result<(), String> {
        if approved && self.stopped() {
            return Err("input: stopped".into());
        }
        let mut approved = approved;
        if confirm_id.starts_with("local-") {
            approved &= self.review_active(confirm_id);
            if self.review.as_ref().is_some_and(|r| r.id == confirm_id) {
                if approved {
                    if let Some(r) = &mut self.review {
                        r.approved = true;
                    }
                } else {
                    self.review = None;
                }
            }
        }
        self.send(
            ev::CONFIRM_REPLY,
            &ConfirmReply {
                confirm_id: confirm_id.to_string(),
                approved,
            },
        )
    }

    /// Forward a structured `ui.action` emitted from a declarative micro-surface.
    pub fn send_ui_action(&mut self, action: &UiAction) -> Result<(), String> {
        self.send(ev::UI_ACTION, action)
    }

    /// Ask the brain to insert `text` into the focused field through the safety gate (`answer.insert`).
    pub fn send_answer_insert(&mut self, text: &str) -> Result<(), String> {
        let trimmed: String = text.trim().chars().take(2000).collect();
        if trimmed.is_empty() {
            return Err("empty answer insert".into());
        }
        self.send(ev::ANSWER_INSERT, &brain::AnswerInsert { text: trimmed })
    }

    /// Start live voice mode over the persistent WebSocket connection.
    pub fn start_live(&mut self, provider: Option<&str>, speak: bool) -> Result<(), String> {
        self.start_live_inner(provider, speak, true)
    }

    /// Resume live voice listening during an active task without resetting
    /// the epoch floor or invalidating in-flight private bindings.
    pub fn resume_live(&mut self, provider: Option<&str>, speak: bool) -> Result<(), String> {
        self.start_live_inner(provider, speak, false)
    }

    fn start_live_inner(&mut self, provider: Option<&str>, speak: bool, reset_epoch: bool) -> Result<(), String> {
        let payload = brain::LiveStart {
            provider: provider.map(str::to_string),
            speak: Some(speak),
            record_replay: None,
        };
        if reset_epoch {
            self.reset_private_state();
            self.final_gate.reset_epoch_for_new_live_run();
        }
        let is_qwen = provider
            .is_some_and(|p| p == "raixis-realtime:qwen3.8-omni-flash-realtime" || p.starts_with("qwen-direct:"));
        self.hosted_qwen_text = false;
        self.raixis_qwen_live = false;
        if let Err(err) = self.send(ev::LIVE_START, &payload) {
            self.seed_live = false;
            return Err(err);
        }
        self.seed_live = true;
        self.raixis_qwen_live = is_qwen;
        Ok(())
    }

    /// Discard any partial audio buffered in the brain on mute/idle-silence
    /// when `session.created.discard_audio == true` (1:1 macOS `discardAudio`).
    pub fn discard_live_audio(&mut self) -> Result<(), String> {
        if !self.brain_discard_audio {
            return Ok(());
        }
        self.send(
            ev::INPUT_AUDIO_END,
            &brain::InputAudioEnd {
                pointer: None,
                discard: Some(true),
                transcribe_only: None,
            },
        )
    }

    /// Stop live voice listening. Pass `keep_task = true` to pause audio capture/upload
    /// while letting an in-flight task run to completion.
    pub fn stop_live(&mut self, keep_task: bool) -> Result<(), String> {
        self.flush_voice();
        if !keep_task {
            self.seed_live = false;
            self.hosted_qwen_text = false;
            self.raixis_qwen_live = false;
            self.clear_pending_inspect();
            self.reset_private_state();
        }
        let payload = brain::LiveStop {
            keep_task: keep_task.then_some(true),
        };
        self.send(ev::LIVE_STOP, &payload)
    }

    /// Reserve a unique envelope for the desktop's independent stop path.
    /// No command or release is claimed before its outcome is known.
    pub fn emergency_notice(&mut self) -> impl FnOnce() -> String + Send + use<T> {
        self.ids += 1;
        let (id, session, start) = (self.ids, self.session.clone(), self.started);
        move || {
            encode(
                ev::INPUT_NACK,
                session.as_deref(),
                start.elapsed().as_secs_f64(),
                id,
                &InputNack {
                    scope: NackScope::Escape,
                    cmd_ids: vec![],
                    released: vec![],
                },
            )
        }
    }

    /// Trigger an immediate user-initiated hard stop (same wire path as Esc twice):
    /// releases held input, flushes downlink audio, clears queued commands, and
    /// sends `computer.input.nack(escape)` + cancelled command results.
    pub fn send_user_stop(&mut self) -> Result<(), String> {
        if self.stopped {
            return Ok(());
        }
        self.stopped = true;
        self.hosted_qwen_text = false;
        self.clear_observations();
        self.pending.clear();
        self.halt(NackScope::Escape)
    }

    /// A deliberate task-only interruption keeps the microphone state intact.
    pub fn stop_live_task(&mut self) -> Result<(), String> {
        if self.stopped() {
            return Ok(());
        }
        self.interrupted = true;
        self.clear_observations();
        self.halt(NackScope::UserInput)
    }

    fn clear_observations(&mut self) {
        self.review = None;
        self.dialogue_confirm = None;
        self.last_ax_focus = None;
        self.last_ax_focus_cmd_id = None;
        self.last_high_risk_dialog = None;
        self.clear_pending_inspect();
        self.frames.clear();
        self.frame_times.clear();
        self.tables.clear();
        self.last_open_id = None;
        self.last_capture_plan = None;
        self.last_frame_captured_at = None;
        self.last_action_posted_at = None;
        self.last_state_wire = None;
        self.last_state_sent_at = None;
        self.reset_private_state();
    }

    fn halt(&mut self, scope: NackScope) -> Result<(), String> {
        self.flush_voice();
        let released = self.release_input();
        self.wake = None;
        let cmd_ids: Vec<String> = self.queue.drain(..).map(|c| c.cmd_id).collect();
        self.sync_agent_busy(false);
        let at = self.now();
        self.last_halt_at = Some(at);
        let is_physical = matches!(scope, NackScope::UserInput | NackScope::Escape);
        self.final_gate.record_interrupt_with_takeover(at, false, is_physical);
        if let Some(overlay) = self.b.overlay.as_mut() {
            overlay.clear();
        }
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
        if self.seed_live || self.final_gate.has_observed_epoch() {
            self.final_gate.advance_epoch_floor();
        }
        self.send_results()
    }

    pub fn start_seed_live(&mut self, route: &str) -> Result<(), String> {
        // Only explicit desktop-owned routes. Never fall back to direct service.
        let payload = match route {
            "Raixis-Qwen" => json!({"provider":"raixis-realtime:qwen3.8-omni-flash-realtime","speak":false}),
            "Raixis-Realtime" => json!({"provider":"raixis-realtime:1.3.0.0","speak":true}),
            "Raixis-Live" => json!({"provider":"raixis:doubao-seed-2-2-turbo","speak":false}),
            "Seed-Realtime" => json!({"provider":"seed-realtime:1.3.0.0","speak":true}),
            _ => return Err("invalid desktop voice route".into()),
        };
        self.reset_private_state();
        self.final_gate.reset_epoch_for_new_live_run();
        self.hosted_qwen_text = false;
        self.raixis_qwen_live = false;
        if let Err(err) = self.send(ev::LIVE_START, &payload) {
            self.seed_live = false;
            return Err(err);
        }
        self.seed_live = true;
        self.raixis_qwen_live = route == "Raixis-Qwen";
        Ok(())
    }

    pub(crate) fn stop_seed_live(&mut self) -> Result<(), String> {
        self.seed_live = false;
        self.hosted_qwen_text = false;
        self.raixis_qwen_live = false;
        self.reset_private_state();
        self.send(ev::LIVE_STOP, &json!({}))
    }

    // A stop can arrive while the socket, capture or accessibility backend is
    // busy. Process it through the usual release and NACK path before sharing.
    pub(crate) fn sharing_stopped(&mut self) -> Result<bool, String> {
        Ok(self.stopped() || self.poll_user()? == Decision::KillAll)
    }

    pub fn take_action_posted_at(&mut self) -> Option<Instant> {
        self.last_action_posted_at.take()
    }

    pub fn last_frame_captured_at(&self) -> Option<Instant> {
        self.last_frame_captured_at
    }

    /// Cheap zero-JPEG-encode local sample against the last committed frame
    /// baseline. Returns `SampleResult::Unsupported` on backends that do not
    /// implement local high-frequency sampling.
    pub fn sample_for_pacing(&mut self) -> Result<SampleResult, String> {
        if !self.b.capture.supports_local_sampling() {
            return Ok(SampleResult::Unsupported);
        }
        if self.guard.tripped().is_some() || self.sharing_stopped()? {
            return Ok(SampleResult::Idle { captured_at: None });
        }
        // Reuse the last validated plan so 30 FPS local sampling does not
        // re-enumerate every desktop window 30 times/sec; `capture_once()`
        // always refreshes layout, windows, and FrameGuard before sending.
        let Some((display, plan)) = self.last_capture_plan.as_ref() else {
            return Ok(SampleResult::Sampled {
                changed: true,
                changed_rect: None,
                captured_at: Some(Instant::now()),
            });
        };
        self.b.capture.sample_change(*display, plan)
    }

    /// Capture and send one frame if the scope allows it, then the target's
    /// element table (Private mode). Returns whether a frame was sent.
    pub fn capture_once(&mut self) -> Result<bool, String> {
        self.capture_once_with(None, None, false)
    }

    /// Capture and send one confirmed-unchanged post-action fallback frame
    /// after the idle confirmation window elapsed with zero new OS frames.
    pub fn capture_idle_confirm(&mut self) -> Result<bool, String> {
        self.capture_once_with(None, None, true)
    }

    /// Capture and send one on-demand high-resolution inspect frame capped at up
    /// to `max_edge` (`1280..=4096`) on its long edge (or native ROI sub-region
    /// queued by `take_pending_inspect`). Never posts input and never widens
    /// the sharing scope.
    pub fn capture_inspect(&mut self, max_edge: u32) -> Result<bool, String> {
        let region = self.active_inspect_region.take();
        self.capture_once_with(Some(max_edge.clamp(1280, 4096)), region, false)
    }

    /// Capture and send one on-demand native ROI sub-region inspect frame.
    pub fn capture_inspect_region(&mut self, max_edge: u32, region: [u32; 4]) -> Result<bool, String> {
        self.active_inspect_region = None;
        self.capture_once_with(Some(max_edge.clamp(1280, 4096)), Some(region), false)
    }

    fn capture_once_with(
        &mut self,
        inspect_max_edge: Option<u32>,
        inspect_region: Option<[u32; 4]>,
        idle_confirm: bool,
    ) -> Result<bool, String> {
        self.last_inspect_was_roi = false;
        if self.guard.tripped().is_some() || self.sharing_stopped()? {
            self.invalidate_private_frames();
            return Ok(false);
        }
        // Live layout first (#748): bounds, windows and input must agree
        // with the OS right now, not with startup coordinates.
        self.b.capture.refresh();
        if let Err(err) = self.b.capture.verify_display() {
            self.invalidate_private_frames();
            return Err(err);
        }
        let display = self.cfg.scope.display();
        let display_scale = self
            .b
            .capture
            .displays()
            .into_iter()
            .find(|d| d.id == display)
            .map(|d| d.scale)
            .filter(|s| s.is_finite() && *s > 0.0)
            .unwrap_or(1.0);
        let Some(bounds) = self.b.capture.display_bounds(display) else {
            self.invalidate_private_frames();
            return Err("unknown display".into());
        };
        let plan = match self.capture_plan(bounds) {
            Ok(p) => p,
            Err(why) => {
                self.invalidate_private_frames();
                push_bounded(&mut self.log, format!("no frame: {why:?}"));
                return Ok(false);
            }
        };
        // Commands run in this same loop, so every input acknowledged so far
        // was posted before this instant and none during the grab.
        let grab_started = Instant::now();
        if self.cfg.mode == Mode::Background
            && let Some(target) = self.binding()
        {
            self.b.input.observe_receiver(target, plan.region);
        }
        let next_seq = self.seq.checked_add(1).ok_or_else(|| {
            self.invalidate_private_frames();
            "frame sequence overflow".to_string()
        })?;
        let observed_private = if self.private_click_active()
            && inspect_region.is_none()
            && plan.windows == Some(1)
            && let Some(target) = self.binding()
            && let Some([keep]) = plan.keep.as_deref()
        {
            if self.private_chain.is_some_and(|c| {
                c.target != target
                    || c.display != display
                    || c.mapping.region != plan.region
                    || c.keep != *keep
                    || c.last_seq + 1 != next_seq
            }) {
                self.invalidate_private_frames();
            }
            self.b.input.observe_private_frame(target, plan.region, next_seq);
            Some((target, display, *keep, plan.region, next_seq))
        } else {
            if self.private_chain.is_some()
                || self.bound_text.is_some()
                || (self.private_click_active() && plan.windows != Some(1))
            {
                self.invalidate_private_frames();
            }
            None
        };
        let inspect_region = (!self.display_segments_active).then_some(inspect_region).flatten();
        let timed = self.private_click_active() && plan.windows == Some(1) && inspect_region.is_none();
        let result = self.b.capture.grab_with_options(
            display,
            &plan,
            crate::backend::GrabOptions {
                timed,
                inspect_max_edge,
                inspect_region,
                idle_confirm,
            },
        );
        let crop_region = self.b.capture.take_last_crop_region();
        let (frame, reported) = match result {
            Ok(frame) => {
                if self.frames_held.take().is_some() {
                    let _ = self.sync_state();
                }
                frame
            }
            Err(err) if err == crate::backend::CAPTURE_FRAME_HELD => {
                self.invalidate_private_frames();
                self.dialogue_confirm = None;
                self.review = None;
                self.last_ax_focus = None;
                self.clear_pending_inspect();
                if self.frames_held.is_none() {
                    self.frames_held = Some(("password".into(), self.now()));
                }
                let _ = self.sync_state();
                push_bounded(&mut self.log, "no frame: held".into());
                return Ok(false);
            }
            Err(err) => {
                self.invalidate_private_frames();
                return Err(err);
            }
        };
        let post_grab = Instant::now();
        let captured = single_window_captured_at(self.started, grab_started, post_grab, reported);
        if !self.guard.allow(frame.owner, self.b.probe.as_ref()) {
            self.invalidate_private_frames();
            push_bounded(
                &mut self.log,
                format!("capture stopped: {}", self.guard.tripped().unwrap_or("guard")),
            );
            return Ok(false);
        }
        if self.sharing_stopped()? {
            self.invalidate_private_frames();
            return Ok(false);
        }
        self.seq = next_seq;
        let seq = self.seq;
        let size = [frame.width, frame.height];
        let private = plan.keep.is_some();
        if crop_region.is_some() && !self.display_segments_active {
            if let Err(err) = self
                .t
                .send_binary(media::encode(MediaKind::ScreenFrame, self.now(), seq, &frame.jpeg))
            {
                self.invalidate_private_frames();
                return Err(err);
            }
            self.last_inspect_was_roi = true;
            // On-demand native ROI capture is read-only visual evidence: emit
            // authoritative `crop_region` without overwriting full-surface input
            // mappings, tile-diff baselines, or post-action causal timestamps.
            let meta = FrameMeta {
                seq,
                width: frame.width,
                height: frame.height,
                display,
                scale: display_scale,
                changed_rect: None,
                region: private.then_some(plan.region),
                windows: plan.windows,
                captured: Some(captured),
                mapping_floor: None,
                tile_grid: None,
                tile_diff_ratio: None,
                tile_rgb_diff_ratio: None,
                diff_tiles: None,
                diff_tile_overflow: None,
                crop_region,
            };
            if let Err(err) = self.send_frame_meta(&meta) {
                self.invalidate_private_frames();
                return Err(err);
            }
            return Ok(true);
        }
        if self.display_segments_active && !private {
            let ts = self.now();
            let src_seq = {
                let entry = self.display_source_seqs.entry(display).or_insert(0);
                *entry = entry.saturating_add(1);
                *entry
            };
            let packets = media::encode_display_segments(
                display,
                media::DISPLAY_PRIORITY_FOREGROUND,
                src_seq,
                seq,
                ts,
                frame.width,
                frame.height,
                display_scale,
                captured,
                &frame.jpeg,
            )?;
            for pkt in packets {
                if let Err(err) = self.t.send_binary(pkt) {
                    self.invalidate_private_frames();
                    return Err(err);
                }
            }
            self.b.capture.record_sent_frame(seq);
            self.b.capture.commit_sent_frame();
        } else {
            if let Err(err) = self
                .t
                .send_binary(media::encode(MediaKind::ScreenFrame, self.now(), seq, &frame.jpeg))
            {
                self.invalidate_private_frames();
                return Err(err);
            }
            self.b.capture.record_sent_frame(seq);
            let tile = self.b.capture.last_tile_diff();
            let meta = FrameMeta {
                seq,
                width: frame.width,
                height: frame.height,
                display,
                // Display backing scale (aligned with macOS `Capture.swift`): stays
                // constant across cruise and `frame.inspect` resolutions so the brain's
                // `same_surface_geometry` and `_inspect_at_limit` stay accurate.
                scale: display_scale,
                changed_rect: tile
                    .as_ref()
                    .map(|t| t.changed_rect.map_or_else(Vec::new, |r| r.to_vec())),
                region: private.then_some(plan.region),
                windows: plan.windows,
                captured: Some(captured),
                mapping_floor: ((self.seed_live || self.hosted_qwen_text) && !private)
                    .then(|| seq.saturating_sub(KEEP_FRAMES as u32 - 1)),
                tile_grid: tile.as_ref().map(|t| t.base64_rgb()),
                tile_diff_ratio: tile.as_ref().map(|t| t.luma_change_ratio),
                tile_rgb_diff_ratio: tile.as_ref().map(|t| t.rgb_change_ratio),
                diff_tiles: tile.as_ref().map(|t| t.diff_tiles.clone()),
                diff_tile_overflow: tile.as_ref().map(|t| t.diff_tile_overflow),
                crop_region: None,
            };
            if let Err(err) = self.send_frame_meta(&meta) {
                self.invalidate_private_frames();
                return Err(err);
            }
            self.b.capture.commit_sent_frame();
        }
        self.last_capture_plan = Some((display, plan.clone()));
        self.last_frame_captured_at = match reported {
            FrameCaptureTime::Known(at) if at <= post_grab => Some(at.min(grab_started)),
            FrameCaptureTime::Unsupported => Some(grab_started),
            FrameCaptureTime::Unavailable | FrameCaptureTime::Known(_) => None,
        };
        self.frames.push_back((
            seq,
            Mapping {
                region: plan.region,
                frame: size,
            },
        ));
        self.frame_times.push_back((seq, captured));
        while self.frames.len() > KEEP_FRAMES {
            self.frames.pop_front();
        }
        while self.frame_times.len() > KEEP_FRAMES {
            self.frame_times.pop_front();
        }
        // Stream linked read-only reference displays at bounded <= 1 Hz cadence (`#702`).
        if self.display_segments_active
            && !private
            && !self.sharing_stopped()?
            && self
                .last_reference_capture
                .is_none_or(|prev| prev.elapsed() >= Duration::from_secs(1))
        {
            self.capture_reference_displays()?;
        }
        // Once the JPEG has gone out, finish its metadata before checking
        // again. A stop here still prevents a private control read.
        if !self.sharing_stopped()?
            && let Some(target) = self.binding()
        {
            if let Err(err) = self.send_table(target, seq, plan.region, size) {
                self.invalidate_private_frames();
                return Err(err);
            }
            if let Err(err) = self.sync_state() {
                self.invalidate_private_frames();
                return Err(err);
            }
            if let Some((obs_target, obs_display, keep, region, obs_seq)) = observed_private {
                let mapping = Mapping { region, frame: size };
                if !self.stopped
                    && obs_target == target
                    && obs_seq == seq
                    && self.tables.back().is_some_and(|t| !t.truncated && t.size == size)
                {
                    let serial = self.table_serial;
                    let extended = self.private_chain.is_some_and(|c| {
                        c.last_seq + 1 == seq
                            && c.target == target
                            && c.display == obs_display
                            && c.mapping == mapping
                            && c.keep == keep
                            && c.table_serial == serial
                    });
                    self.private_chain = Some(match self.private_chain {
                        Some(c) if extended => PrivateChain { last_seq: seq, ..c },
                        _ => PrivateChain {
                            first_seq: seq,
                            last_seq: seq,
                            target,
                            display: obs_display,
                            mapping,
                            keep,
                            table_serial: serial,
                        },
                    });
                    self.validate_bound_text(extended);
                } else {
                    self.invalidate_private_frames();
                }
            }
        } else if observed_private.is_some() {
            self.invalidate_private_frames();
        } else if !self.sharing_stopped()? && self.binding().is_none() {
            self.sync_state()?;
        }
        Ok(true)
    }

    /// Capture and send read-only linked reference displays (`#702`) without
    /// mutating foreground `frames` / input mappings.
    fn capture_reference_displays(&mut self) -> Result<(), String> {
        let fg = self.cfg.scope.display();
        let ref_ids: Vec<u32> = self
            .cfg
            .linked_displays
            .iter()
            .copied()
            .filter(|&id| id != fg)
            .collect();
        if ref_ids.is_empty() {
            return Ok(());
        }
        let all_displays = self.b.capture.displays();
        self.last_reference_capture = Some(Instant::now());
        for ref_id in ref_ids {
            if self.sharing_stopped()? {
                return Ok(());
            }
            let Some(bounds) = self.b.capture.display_bounds(ref_id) else {
                return Err("capture: linked reference display disappeared".into());
            };
            let scale = all_displays
                .iter()
                .find(|d| d.id == ref_id)
                .map(|d| d.scale)
                .filter(|s| s.is_finite() && *s > 0.0)
                .unwrap_or(1.0);
            let ref_plan = privacy::CapturePlan {
                region: bounds,
                keep: None,
                windows: None,
            };
            let frame = match self.b.capture.grab_reference(ref_id, &ref_plan) {
                Ok(f) => f,
                Err(err) if err == crate::backend::CAPTURE_FRAME_HELD => continue,
                Err(err) => return Err(err),
            };
            let next_seq = self
                .seq
                .checked_add(1)
                .ok_or_else(|| "frame sequence overflow".to_string())?;
            self.seq = next_seq;
            let src_seq = {
                let entry = self.display_source_seqs.entry(ref_id).or_insert(0);
                *entry = entry.saturating_add(1);
                *entry
            };
            let ts = self.now();
            let packets = media::encode_display_segments(
                ref_id,
                media::DISPLAY_PRIORITY_REFERENCE,
                src_seq,
                next_seq,
                ts,
                frame.width,
                frame.height,
                scale,
                ts,
                &frame.jpeg,
            )?;
            for pkt in packets {
                self.t.send_binary(pkt)?;
            }
        }
        Ok(())
    }

    fn send_table(&mut self, target: TargetBinding, seq: u32, region: [f64; 4], size: [u32; 2]) -> Result<(), String> {
        let tree = self.b.ax.tree(target, region, size)?;
        if self.sharing_stopped()? {
            return Ok(());
        }
        if self.cfg.owner_token.is_some() && std::env::var("STARDIVE_DESKTOP_UI").as_deref() == Ok("1") {
            fn masks(nodes: &[privacy::AxNode], out: &mut Vec<[i64; 4]>) {
                for node in nodes {
                    if node.secure {
                        out.push(node.rect);
                    } else {
                        masks(&node.children, out);
                    }
                }
            }
            let mut secure = Vec::new();
            masks(&tree, &mut secure);
            eprintln!("SDMASK {}", json!({"seq":seq,"masks":secure,"pid":target.pid}));
        }
        let (elements, truncated) = privacy::element_table(&tree, target, size);
        let sources: Vec<_> = elements.iter().map(|e| self.b.ax.element_source(e)).collect();
        if self.sharing_stopped()? {
            return Ok(());
        }
        if let Some(last) = self.tables.back()
            && last.rows == elements
            && last.size == size
            && last.truncated == truncated
            && last.sources == sources
        {
            let table = last.name.clone();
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
        // Linux Background can act only on elements. A later frame may have them.
        if self.tables.is_empty()
            && elements.is_empty()
            && self.cfg.mode == Mode::Background
            && self.cfg.platform.as_deref() == Some("linux")
        {
            push_bounded(
                &mut self.log,
                "first frame has no usable accessibility elements for Linux Background mode".into(),
            );
        }
        self.table_serial += 1;
        let table = format!("t{}", self.table_serial);
        self.tables.push_back(SentTable {
            name: table.clone(),
            rows: elements.clone(),
            size,
            truncated,
            sources,
        });
        while self.tables.len() > KEEP_TABLES {
            self.tables.pop_front();
        }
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

    /// Reading the WebSocket answers pings. Borrow just the transport while
    /// the terminal blocks, never the OS backends or the command dispatcher.
    pub(crate) fn during_consent(&mut self, ask: impl FnOnce(&dyn Fn()) -> Result<(), String>) -> Result<(), String>
    where
        T: Send,
    {
        let (transport, pending) = (&mut self.t, &mut self.pending);
        std::thread::scope(|scope| {
            // Send once when the question opens. Dropping the sender ends
            // the wait even when no question was needed or it unwinds.
            let (prompt, waiting) = std::sync::mpsc::channel::<()>();
            let reader = std::thread::Builder::new()
                .spawn_scoped(scope, move || {
                    // Even without a prompt, check for an already buffered
                    // close before the first frame, without an idle poll.
                    let mut timeout = if waiting.recv().is_ok() {
                        Duration::from_millis(50)
                    } else {
                        Duration::ZERO
                    };
                    // Normally just the initial label. Bound both bytes and
                    // message count even if the question stays open indefinitely.
                    let mut remaining = 1024 * 1024;
                    let mut ignored = 0;
                    loop {
                        match transport.recv(timeout)? {
                            Some(Incoming::Closed) => return Err(closed(transport.close_reason())),
                            Some(Incoming::Text(text)) => {
                                if pending.len() >= 64 || text.len() > remaining {
                                    return Err("too much data while waiting for consent".into());
                                }
                                remaining -= text.len();
                                pending.push_back(text);
                            }
                            // Only buffered data remains after the decision. A label
                            // can precede a close. Bound unused audio during this drain.
                            Some(Incoming::Binary(_)) if timeout.is_zero() => {
                                ignored += 1;
                                if ignored > 64 {
                                    return Err("too much data while waiting for consent".into());
                                }
                            }
                            None if timeout.is_zero() => return Ok(()),
                            Some(Incoming::Binary(_)) | None => {}
                        }
                        if !timeout.is_zero()
                            && matches!(waiting.try_recv(), Err(std::sync::mpsc::TryRecvError::Disconnected))
                        {
                            timeout = Duration::ZERO;
                        }
                    }
                })
                .map_err(|e| format!("cannot start consent reader: {e}"))?;
            let decision = ask(&|| {
                let _ = prompt.send(());
            });
            drop(prompt);
            decision.and(reader.join().expect("consent reader panicked"))
        })
    }

    /// Idle persistent sessions have no authority to execute commands.
    pub fn discard_idle(&mut self) -> Result<(), String> {
        match self.t.recv(Duration::ZERO)? {
            None => Ok(()),
            Some(Incoming::Closed) => Err(closed(self.t.close_reason())),
            Some(_) => Ok(()),
        }
    }

    /// Receive and handle at most one message, and carry on after a `wait`
    /// that is over. Returns early when a `wait` ends before `timeout`.
    pub fn pump(&mut self, timeout: Duration) -> Result<Option<BrainEvent>, String> {
        let left = |t: Instant| t.saturating_duration_since(Instant::now());
        let timeout = self.wake.map_or(timeout, |t| timeout.min(left(t)));
        let incoming = match self.pending.pop_front() {
            Some(text) => Some(Incoming::Text(text)),
            None => self.t.recv(timeout)?,
        };
        if self.final_gate.stopped() {
            self.send_user_stop()?;
            return Ok(None);
        }
        let text = match incoming {
            // Only when nothing has arrived: a stop already sent comes first.
            None => return self.run_queue().map(|_| None),
            Some(Incoming::Binary(bytes)) => {
                if let Ok((MediaKind::VoiceOut, ts, seq, payload)) = media::decode(&bytes)
                    && !payload.is_empty()
                    && !self.stopped()
                {
                    self.voice_frames_received = self.voice_frames_received.saturating_add(1);
                    if let Some(voice) = self.voice_output.as_mut() {
                        voice.push_pcm16(ts, seq, payload);
                    }
                }
                return Ok(None);
            }
            Some(Incoming::Closed) => return Err(closed(self.t.close_reason())),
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
                self.brain_discard_audio = c.discard_audio == Some(true);
                self.seen_cmd_ids.clear();
            }
            BrainEvent::Label(l) => {
                if l.label == "Working" && self.review.as_ref().is_some_and(|r| r.shown && !r.approved) {
                    self.review = None;
                }
                if l.label == "Paused" {
                    self.flush_voice();
                }
                if matches!(l.label.as_str(), "Paused" | "Listening") {
                    // The task ended. As on macOS (`halt(nack: nil, preservePendingConfirm: l.label == "Listening")`),
                    // what is left never runs and nothing stays held, while returning to "Listening"
                    // keeps an issued Dialogue Consent token alive for the user's spoken confirmation.
                    self.queue.clear();
                    self.wake = None;
                    self.clear_pending_inspect();
                    self.release_input_inner(l.label == "Listening");
                    self.sync_agent_busy(false);
                    if let Some(overlay) = self.b.overlay.as_mut() {
                        overlay.clear();
                    }
                }
                push_bounded(&mut self.labels, l.label.clone());
            }
            BrainEvent::InkDraw(ink) => {
                if self.stopped() {
                    return Ok(());
                }
                if ink.shape == "clear" {
                    if let Some(overlay) = self.b.overlay.as_mut() {
                        overlay.clear();
                    }
                    return Ok(());
                }
                if self.frames_held.is_some() {
                    return Ok(());
                }
                let captured_ts = self.captured_ts_for(ink.frame_seq);
                let prior_epoch = self.final_gate.min_accepted_epoch();
                if !self
                    .final_gate
                    .evaluate_annotation(ink.frame_ts, captured_ts, ink.epoch)
                    .is_allowed()
                {
                    return Ok(());
                }
                if let Some(ep) = ink.epoch {
                    self.preempt_stale_queue_for_epoch(ep, prior_epoch);
                    self.send_results()?;
                }
                let mapped = ink
                    .frame_seq
                    .and_then(|s| self.frames.iter().rev().find(|(seq, _)| *seq == s).map(|(_, m)| *m))
                    .or_else(|| self.frames.back().map(|(_, m)| *m));
                let region = mapped
                    .map(|m| m.region)
                    .or_else(|| self.b.capture.display_bounds(self.cfg.scope.display()));
                if let (Some(overlay), Some(region)) = (self.b.overlay.as_mut(), region) {
                    overlay.draw(ink, region, mapped.map(|m| m.frame));
                }
            }
            BrainEvent::Say(s) => push_bounded(&mut self.said, s.text.clone()),
            BrainEvent::Error(e) => push_bounded(&mut self.log, format!("brain error {}: {}", e.code, e.message)),
            BrainEvent::Commands(c) => {
                let mut fresh: Vec<WireCommand> = Vec::with_capacity(c.cmds.len());
                for cmd in &c.cmds {
                    if !cmd.cmd_id.is_empty() {
                        if self.seen_cmd_ids.iter().any(|id| id == &cmd.cmd_id) {
                            continue;
                        }
                        if self.seen_cmd_ids.len() >= 512 {
                            self.seen_cmd_ids.pop_front();
                        }
                        self.seen_cmd_ids.push_back(cmd.cmd_id.clone());
                    }
                    fresh.push(cmd.clone());
                }
                if fresh.is_empty() {
                    return Ok(());
                }
                if let Some(incoming_epoch) = fresh.iter().filter_map(|cmd| cmd.epoch).max() {
                    let prior_epoch = self.final_gate.min_accepted_epoch();
                    self.preempt_stale_queue_for_epoch(incoming_epoch, prior_epoch);
                }
                self.queue.extend(fresh);
                self.sync_agent_busy(false);
                self.run_queue()?;
            }
            BrainEvent::ConfirmRequest(r) => {
                // Match macOS ClientSession.confirm(_:): a new explicit confirmation request
                // supersedes any previously issued Dialogue Consent token.
                self.dialogue_confirm = None;
                if let Some(local) = &mut self.review {
                    if !local.shown
                        && r.confirm_id == local.id
                        && r.summary == local.summary
                        && r.cmd_id.as_deref() == local.id.strip_prefix("local-")
                    {
                        local.shown = true;
                    } else {
                        self.review = None;
                    }
                }
                if self.cfg.confirm == ConfirmPolicy::Defer {
                    push_bounded(&mut self.log, format!("confirm deferred: {}", r.summary));
                } else {
                    let approved = self.cfg.confirm == ConfirmPolicy::Approve && !self.stopped;
                    push_bounded(&mut self.log, format!("confirm {:?}: {}", approved, r.summary));
                    self.send(
                        ev::CONFIRM_REPLY,
                        &ConfirmReply {
                            confirm_id: r.confirm_id.clone(),
                            approved,
                        },
                    )?;
                }
            }
            BrainEvent::AxQuery(_) if self.sharing_stopped()? => return Ok(()),
            BrainEvent::AxQuery(q) => {
                // A directory query cannot be satisfied by a general AX tree.
                let directory = q.directory_frame.is_some()
                    || q.directory_names.is_some()
                    || q.directory_side.is_some()
                    || q.directory_app.is_some()
                    || q.directory_token.is_some()
                    || q.directory_gesture.is_some();
                if let Some(id) = &q.open_cmd_id {
                    // Never fall through to a control-tree read on a missing or stale receipt.
                    let state = if self.last_open_id.as_ref() == Some(id)
                        && !directory
                        && !self.stopped
                        && self.cfg.platform.as_deref() == Some("windows")
                        && self.cfg.owner_token.is_some()
                        && self.cfg.mode == Mode::Drive
                        && matches!(self.cfg.scope, CaptureScope::FullScreen { .. })
                        && self.b.capture.verify_display().is_ok()
                    {
                        self.b.input.open_state()
                    } else {
                        "unknown"
                    };
                    return self.send(
                        ev::AX_RESULT,
                        &AxResult {
                            query_id: q.query_id.clone(),
                            open_state: Some(state.into()),
                            controls_table: None,
                            directory_options: None,
                            directory_status: None,
                            directory_token: None,
                            app: None,
                            elements: vec![],
                            windows: vec![],
                            frame: None,
                        },
                    );
                }
                let binding = self.binding();
                let mapping = if directory {
                    None
                } else {
                    self.frames.back().map(|(_, m)| *m)
                };
                let frame = mapping.map(|m| m.frame);
                let inspection = if let Some(m) = mapping
                    && (binding.is_some()
                        || (self.cfg.platform.as_deref() == Some("windows")
                            && self.cfg.owner_token.is_some()
                            && self.cfg.mode == Mode::Drive))
                {
                    self.b.capture.verify_display()?;
                    self.b.ax.inspect(binding, m.region, m.frame).unwrap_or_default()
                } else {
                    Default::default()
                };
                if inspection
                    .elements
                    .iter()
                    .any(|e| e.dialog.as_deref().is_some_and(ax_guard::is_high_risk_dialog_text))
                {
                    let owner = binding.or_else(|| self.b.probe.frontmost().flatten());
                    self.last_high_risk_dialog = Some((owner, Instant::now()));
                }
                let app = match &self.cfg.scope {
                    CaptureScope::Private { name, .. } => Some(name.clone()),
                    CaptureScope::FullScreen { .. } => None,
                };
                if self.sharing_stopped()? {
                    return Ok(());
                }
                self.send(
                    ev::AX_RESULT,
                    &AxResult {
                        controls_table: None,
                        directory_options: None,
                        directory_status: None,
                        directory_token: None,
                        open_state: None,
                        query_id: q.query_id.clone(),
                        app,
                        elements: inspection.elements,
                        windows: inspection.windows,
                        frame,
                    },
                )?;
            }
            BrainEvent::FrameRequest(req) => {
                if !self.stopped
                    && self.guard.tripped().is_none()
                    && !self.private_click_active()
                    && !self.display_segments_active
                    && self.frames_held.is_none()
                    && self.b.capture.supports_frame_inspect()
                    && (1280..=4096).contains(&req.max_edge)
                {
                    let valid_region = match req.region {
                        None => Some(None),
                        Some([rx, ry, rw, rh])
                            if self.b.capture.supports_frame_inspect_region()
                                && rx < 1000
                                && ry < 1000
                                && (1..=1000).contains(&rw)
                                && (1..=1000).contains(&rh) =>
                        {
                            Some(Some([rx, ry, rw, rh]))
                        }
                        Some(_) => None,
                    };
                    if let Some(region) = valid_region {
                        if region.is_some() {
                            self.pending_inspect_max_edge = Some(req.max_edge);
                            self.pending_inspect_region = region;
                        } else {
                            // Newer full-surface inspect request supersedes any queued ROI request.
                            let prev_full_edge = if self.pending_inspect_region.is_none() {
                                self.pending_inspect_max_edge
                            } else {
                                None
                            };
                            self.pending_inspect_region = None;
                            self.pending_inspect_max_edge =
                                Some(prev_full_edge.map_or(req.max_edge, |prev| prev.max(req.max_edge)));
                        }
                    }
                }
            }
            BrainEvent::LiveActivity(activity) => {
                if activity.interrupted == Some(true) {
                    self.flush_voice();
                }
                if activity.manual_input == Some(true) {
                    return Ok(());
                }
                // ADR 0001: playback-only interruption (interrupted=true, cancel_actions=false)
                // must only clear audio playback without fencing pending desktop actions.
                let cancels_actions = activity.cancel_actions == Some(true)
                    || (activity.interrupted == Some(true) && activity.cancel_actions != Some(false));
                if cancels_actions {
                    let at = self.now();
                    self.dialogue_confirm = None;
                    self.final_gate.record_interrupt(at, false);
                    if let Some(ep) = activity.epoch.filter(|&e| e < u64::MAX) {
                        let _ = self.final_gate.check_temporal_and_epoch(None, None, Some(ep), true);
                    }
                    let drained: Vec<String> = self.queue.drain(..).map(|c| c.cmd_id).collect();
                    self.wake = None;
                    self.clear_pending_inspect();
                    self.release_input();
                    self.sync_agent_busy(false);
                    if let Some(overlay) = self.b.overlay.as_mut() {
                        overlay.clear();
                    }
                    if !drained.is_empty() {
                        self.finished.extend(drained.into_iter().map(|id| CommandResult {
                            cmd_id: id,
                            ok: false,
                            at,
                            error: Some("bad_command: interrupted by the user".into()),
                            observed: Some(json!({ "via": "none", "posted": "0" })),
                        }));
                        self.send_results()?;
                    }
                }
            }
            BrainEvent::LiveState(st) => {
                if !st.on && st.task_active != Some(true) {
                    self.flush_voice();
                    self.seed_live = false;
                    self.raixis_qwen_live = false;
                    self.queue.clear();
                    self.wake = None;
                    self.clear_pending_inspect();
                    self.release_input();
                    self.sync_agent_busy(false);
                    self.reset_private_state();
                    if let Some(overlay) = self.b.overlay.as_mut() {
                        overlay.clear();
                    }
                }
            }
            BrainEvent::LiveTranscript(_)
            | BrainEvent::TaskUpdated(_)
            | BrainEvent::SafetyStarted(_)
            | BrainEvent::SafetyFinished(_)
            | BrainEvent::ClockReport(_)
            | BrainEvent::UiSurface(_)
            | BrainEvent::UiSurfaceClose(_)
            | BrainEvent::Other(_) => {}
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
            if c.single_window.is_none()
                && c.private_click_seq.is_none()
                && c.after_click.is_none()
                && let Ok(Line::Wait { ms }) = lines::parse(&c.line)
                && !self.stopped
            {
                let captured_ts = (c.frame_ts.is_some() || c.epoch.is_some() || self.seed_live)
                    .then(|| self.captured_ts_for(c.frame_seq.or(c.seq)))
                    .flatten();
                let gate1_ok = self
                    .final_gate
                    .check_temporal_and_epoch(c.frame_ts, captured_ts, c.epoch, false)
                    .is_allowed();
                if gate1_ok {
                    let effective_ms = FinalReviewGate::deduct_wait_credit(ms, c.elapsed_credit_ms);
                    if effective_ms > 0 {
                        let now = Instant::now();
                        if now < *self.wake.get_or_insert(now + Duration::from_millis(effective_ms)) {
                            break;
                        }
                    }
                }
                self.wake = None;
            }
            let is_close_cmd = lines::parse(&c.line)
                .ok()
                .and_then(|l| lines::close_chord(&l, &self.b.input.held(), self.cfg.platform.as_deref()))
                .is_some();
            let is_direct_review = (self.seed_live
                || c.epoch.is_some()
                || c.sensitive_intent == Some(true)
                || c.confirm_handoff == Some(true))
                && !self.private_click_active()
                && c.private_click_seq.is_none()
                && c.after_click.is_none();
            let result = self.execute(&c);
            if self.final_gate.stopped() {
                return self.send_user_stop();
            }
            if !c.cmd_id.is_empty() {
                self.last_finished_cmd_id = Some(c.cmd_id.clone());
            }
            let failed_flush =
                !result.ok && (is_direct_review || result.error.as_deref() == Some("effect_unknown") || is_close_cmd);
            if !self.queue.is_empty() {
                self.finished.push(result);
                self.queue.pop_front();
            }
            // A failed close or unresolved `effect_unknown` invalidates every
            // queued action that assumes the next window is now active (#632).
            if failed_flush && !self.queue.is_empty() {
                self.wake = None;
                self.lose_bound_text();
                let at = self.now();
                while let Some(skipped) = self.queue.pop_front() {
                    self.finished.push(CommandResult {
                        cmd_id: skipped.cmd_id,
                        ok: false,
                        at,
                        error: Some("stale_target".into()),
                        observed: Some(json!({ "via": "none" })),
                    });
                }
            }
            self.sync_agent_busy(false);
        }
        self.sync_agent_busy(false);
        let had_finished = !self.finished.is_empty();
        self.send_results()?;
        if had_finished && !self.sharing_stopped()? {
            self.sync_state()?;
        }
        Ok(())
    }

    /// When a newer turn/epoch arrives (either via `computer.commands` or `ink.draw`),
    /// preempt any queued commands belonging to older epochs, cancel any active `wait`
    /// belonging to an older epoch, and unconditionally release held keys/buttons so
    /// a vetoed `release` can never leave a stuck modifier (e.g. `Shift`).
    fn preempt_stale_queue_for_epoch(&mut self, incoming_epoch: u64, prior_min_epoch: u64) {
        if incoming_epoch == u64::MAX {
            return;
        }
        let has_stale_queued = self
            .queue
            .iter()
            .any(|cmd| cmd.epoch.is_some_and(|e| e < incoming_epoch));
        let epoch_advanced = incoming_epoch > prior_min_epoch && prior_min_epoch > 0;
        if !has_stale_queued && !epoch_advanced {
            return;
        }
        if has_stale_queued {
            self.wake = None;
        }
        if !self.b.input.held().is_empty() || !self.unreported_buttons.is_empty() {
            // Preserve Dialogue Consent across an epoch bump into the approved retry command;
            // any non-token command still consumes and clears `dialogue_confirm` in `execute()`.
            self.release_input_inner(true);
        }
        if !has_stale_queued {
            return;
        }
        let at = self.now();
        let mut kept = VecDeque::with_capacity(self.queue.len());
        while let Some(cmd) = self.queue.pop_front() {
            if cmd.epoch.is_some_and(|e| e < incoming_epoch) {
                self.final_gate.record_veto(FinalReviewVetoGate::Gate1TemporalEpoch);
                self.lose_bound_text();
                self.finished.push(CommandResult {
                    cmd_id: cmd.cmd_id,
                    ok: false,
                    at,
                    error: Some("stale_context".into()),
                    observed: Some(json!({ "via": "none", "posted": "0" })),
                });
            } else {
                kept.push_back(cmd);
            }
        }
        self.queue = kept;
        self.sync_agent_busy(false);
    }

    fn send_results(&mut self) -> Result<(), String> {
        if self.finished.is_empty() {
            return Ok(());
        }
        let results = std::mem::take(&mut self.finished);
        // Keep the single-use proof out of the resident client's result history.
        for mut result in results.iter().cloned() {
            if let Some(Value::Object(fields)) = &mut result.observed {
                fields.remove("confirm_token");
            }
            push_bounded(&mut self.results, result);
            self.results_total = self.results_total.saturating_add(1);
        }
        self.send(ev::COMMAND_RESULTS, &CommandResults { results })
    }

    fn execute(&mut self, c: &WireCommand) -> CommandResult {
        self.sync_agent_busy(true);
        let _ = self.b.input.take_posted_at();
        let _ = self.b.input.take_drive_type_verified();
        let _ = self.b.ax.take_posted_at();
        let track_posted = self.private_click_active();
        let mut pointer_anim: Option<(u64, &'static str)> = None;
        let pre_run = Instant::now();
        let pending = self.review.take();
        let dialogue_pending = if c.confirm_token.is_some() || !preserves_dialogue_confirm(&c.line) {
            self.dialogue_confirm.take()
        } else {
            None
        };
        // Take both challenges before validation so failed, mismatched, and tokenless retries
        // cannot reuse an earlier single-use token.
        let (outcome, bound_at) = if let Some(incoming_token) = c.confirm_token.as_ref() {
            if let Some(d) = dialogue_pending {
                if d.token != *incoming_token {
                    self.push_dialogue_diag("dialogue_retry_reject", Some("token_mismatch"), None);
                    self.final_gate.record_veto(FinalReviewVetoGate::Gate2ReadOnlyOrTarget);
                    (Err("stale_target".into()), None)
                } else {
                    let pre_reject: Option<&'static str> = if self.stopped || self.final_gate.stopped() {
                        Some("pre_stopped")
                    } else if Instant::now() > d.deadline {
                        Some("pre_deadline")
                    } else if c.confirm_handoff.is_some() {
                        Some("pre_handoff")
                    } else if c.readonly_mode == Some(true) {
                        Some("pre_readonly")
                    } else if c.after_click.is_some()
                        || c.private_click_seq.is_some()
                        || c.element.is_some()
                        || c.single_window.is_some()
                        || c.open_folder.is_some()
                    {
                        Some("pre_extra_field")
                    } else if c.mode.unwrap_or(self.cfg.mode) != d.mode {
                        Some("pre_mode")
                    } else if self.cfg.scope.display() != d.display {
                        Some("pre_display")
                    } else if !d.min_epoch.is_none_or(|min| c.epoch.is_some_and(|e| e >= min)) {
                        Some("pre_epoch")
                    } else if self.final_gate.last_physical_takeover_ts() != d.physical_takeover_ts {
                        Some("pre_takeover")
                    } else {
                        None
                    };
                    if let Some(reason) = pre_reject {
                        self.push_dialogue_diag("dialogue_retry_reject", Some(reason), None);
                        self.final_gate.record_veto(FinalReviewVetoGate::Gate2ReadOnlyOrTarget);
                        (Err("stale_target".into()), None)
                    } else {
                        (self.run(c, Some(ApprovedReview::Dialogue(d)), &mut pointer_anim), None)
                    }
                }
            } else if let Some(r) = pending.filter(|r| {
                r.approved
                    && r.token == *incoming_token
                    && r.id.strip_prefix("local-") == Some(&c.cmd_id)
                    && c.line == r.line
                    && c.epoch == r.epoch
                    && c.mode.unwrap_or(self.cfg.mode) == r.mode
                    && c.confirm_handoff.is_none()
                    && c.after_click.is_none()
                    && c.private_click_seq.is_none()
                    && c.element.is_none()
                    && c.single_window.is_none()
                    && c.open_folder.is_none()
            }) {
                (self.run(c, Some(ApprovedReview::Legacy(r)), &mut pointer_anim), None)
            } else {
                if incoming_token.starts_with("cfm_") {
                    self.push_dialogue_diag("dialogue_retry_reject", Some("no_pending"), None);
                }
                self.final_gate.record_veto(FinalReviewVetoGate::Gate2ReadOnlyOrTarget);
                (Err("stale_target".into()), None)
            }
        } else if pending.is_some() && c.line != "release all" {
            (Err("stale_target".into()), None)
        } else if c.after_click.is_some()
            && c.private_click_seq.is_none()
            && c.open_folder.is_none()
            && c.single_window.is_none()
        {
            self.run_bound_type(c)
        } else {
            (self.run(c, None, &mut pointer_anim), None)
        };
        let post_run = Instant::now();
        self.sync_agent_busy(false);
        if let Some((serial, verb)) = pointer_anim {
            if let Some(overlay) = self.b.overlay.as_mut() {
                overlay.finish_pointer(serial, outcome.is_ok(), verb);
            }
        }
        let input_posted = self.b.input.take_posted_at();
        let ax_posted = self.b.ax.take_posted_at();
        let at = if outcome.is_ok()
            && track_posted
            && self.private_click_active()
            && !(bound_at.is_some() && ax_posted.is_some())
        {
            command_ack_at(self.started, pre_run, post_run, input_posted, ax_posted.or(bound_at))
        } else {
            post_run.saturating_duration_since(self.started).as_secs_f64()
        };
        match outcome {
            Ok(observed) => {
                let real_action = observed
                    .get("via")
                    .and_then(|v| v.as_str())
                    .is_some_and(|via| !matches!(via, "noop" | "overlay" | "none"));
                if real_action {
                    let posted = match (input_posted, ax_posted) {
                        (Some(t), None) | (None, Some(t)) if t >= pre_run && t <= post_run => t,
                        _ => post_run,
                    };
                    self.last_action_posted_at = Some(posted);
                }
                CommandResult {
                    cmd_id: c.cmd_id.clone(),
                    ok: true,
                    at,
                    error: None,
                    observed: Some(observed),
                }
            }
            Err(error) => {
                // Even when a posted command fails (e.g. `effect_unknown` after
                // Alt+F4 left a Save dialog open), arm post-action verification
                // so the brain immediately sees the resulting screen state.
                if let Some(posted) = match (input_posted, ax_posted) {
                    (Some(t), None) | (None, Some(t)) if t >= pre_run && t <= post_run => Some(t),
                    (Some(_), _) | (_, Some(_)) => Some(post_run),
                    (None, None) => None,
                } {
                    self.last_action_posted_at = Some(posted);
                }
                // Report explicit zero-delivery receipt on pre-dispatch FinalReviewGate vetoes
                // (including Gate 3 `stale_target`) so the brain distinguishes guaranteed
                // non-delivery from unknown outcomes and can replan on a fresh frame.
                let zero_delivery = input_posted.is_none()
                    && ax_posted.is_none()
                    && matches!(
                        error.as_str(),
                        "stale_target"
                            | "readonly_mode"
                            | "stale_context"
                            | "local_ax_guard_confirm"
                            | "local_ax_guard_cancelled"
                            | "local_ax_guard_timeout"
                    );
                let observed = if zero_delivery {
                    Some(if error == "local_ax_guard_confirm" {
                        if let Some(d) = &self.dialogue_confirm {
                            json!({"via":"none","posted":"0","confirm_token":d.token,"confirm_summary":d.summary})
                        } else if let Some(r) = &self.review {
                            json!({"via":"none","posted":"0","confirm_token":r.token,"confirm_summary":r.summary})
                        } else {
                            json!({"via":"none","posted":"0"})
                        }
                    } else {
                        json!({"via":"none","posted":"0"})
                    })
                } else if error == "effect_unknown" {
                    Some(json!({ "via": "hid-events", "quit": "unverified" }))
                } else {
                    None
                };
                CommandResult {
                    cmd_id: c.cmd_id.clone(),
                    ok: false,
                    at,
                    error: Some(error),
                    observed,
                }
            }
        }
    }

    fn begin_pointer_overlay(&mut self, c: &WireCommand) -> Option<(u64, &'static str)> {
        if c.readonly_mode == Some(true)
            || self.final_gate.in_takeover_cooldown(self.now())
            || !self.cfg.pointer_visual
            || self.stopped
            || self.b.overlay.is_none()
        {
            return None;
        }
        let mode = c.mode.unwrap_or(self.cfg.mode);
        if !matches!(mode, Mode::Drive | Mode::Background) {
            return None;
        }
        let parsed = lines::parse(&c.line).ok()?;
        let (x, y, verb): (f64, f64, &'static str) = match parsed {
            Line::Click { x, y, count, .. } => (x as f64, y as f64, if count >= 2 { "double" } else { "click" }),
            Line::Double { x, y } => (x as f64, y as f64, "double"),
            Line::Move { x, y } => (x as f64, y as f64, "move"),
            Line::Drag { x2, y2, .. } => (x2 as f64, y2 as f64, "drag"),
            Line::Scroll { x, y, .. } => (x as f64, y as f64, "scroll"),
            _ => return None,
        };
        let mapping = c
            .frame_seq
            .and_then(|s| self.frames.iter().rev().find(|(seq, _)| *seq == s).map(|(_, m)| *m))
            .or_else(|| self.frames.back().map(|(_, m)| *m))?;
        self.pointer_serial = self.pointer_serial.saturating_add(1);
        let serial = self.pointer_serial;
        let live = mode == Mode::Drive;
        if let Some(overlay) = self.b.overlay.as_mut() {
            overlay.begin_pointer(serial, mapping.region, mapping.frame, x, y, verb, live);
        }
        Some((serial, verb))
    }

    fn live_ax_matches_last_table(&mut self, target: TargetBinding, mapping: Mapping) -> bool {
        let Ok(live_tree) = self.b.ax.tree(target, mapping.region, mapping.frame) else {
            return false;
        };
        let (rows, truncated) = privacy::element_table(&live_tree, target, mapping.frame);
        let sources: Vec<_> = rows.iter().map(|e| self.b.ax.element_source(e)).collect();
        !truncated
            && self.tables.back().is_some_and(|last| {
                !last.truncated && last.size == mapping.frame && last.rows == rows && last.sources == sources
            })
    }

    fn maybe_bind_text(
        &mut self,
        c: &WireCommand,
        receipt: Value,
        target: TargetBinding,
        mapping: Mapping,
        point: [f64; 2],
        no_held_before: bool,
    ) -> Result<Value, String> {
        if receipt.get("via").and_then(Value::as_str) != Some("pid-events")
            || !self.bound_type_active()
            || c.cmd_id.is_empty()
        {
            return Ok(receipt);
        }
        if self.stopped || self.poll_user()? != Decision::Ignore {
            return Err("bad_command: interrupted by the user".into());
        }
        let display = self.cfg.scope.display();
        if !no_held_before
            || !self.b.input.held().is_empty()
            || !self.unreported_buttons.is_empty()
            || self.guard.tripped().is_some()
            || self.b.probe.start_time(target.pid) != Some(target.start_time)
        {
            return Ok(receipt);
        }
        let Some(keep) = self.live_single_window(display, mapping) else {
            return Ok(receipt);
        };
        if point[0] < keep[0] || point[0] >= keep[0] + keep[2] || point[1] < keep[1] || point[1] >= keep[1] + keep[3] {
            return Ok(receipt);
        }
        let bound = match self.b.ax.bind_text(target, mapping, point) {
            Ok(Some(bound)) => bound,
            Ok(None) => {
                self.bound_text = None;
                return Ok(receipt);
            }
            Err(err) => {
                self.fail_bound_text();
                return Err(err);
            }
        };
        let caret = bound.caret();
        if !valid_text_caret(caret, mapping.frame) {
            self.fail_bound_text();
            return Err("focus_unverified".into());
        }
        match self.poll_user() {
            Ok(Decision::Ignore) if !self.stopped => {}
            Ok(_) => {
                self.fail_bound_text();
                return Err("bad_command: interrupted by the user".into());
            }
            Err(err) => {
                self.fail_bound_text();
                return Err(err);
            }
        }
        self.bound_text = Some(BoundTextSlot::Active(BoundField {
            cmd_id: c.cmd_id.clone(),
            click_seq: self.seq,
            target,
            display,
            mapping,
            keep,
            post_chain_started: false,
            text: bound,
        }));
        Ok(json!({
            "via": "pid-events",
            "text_target": "bound",
            "text_caret": caret,
        }))
    }

    fn run_bound_type(&mut self, c: &WireCommand) -> (Result<Value, String>, Option<Instant>) {
        let prior = self.bound_text.take();
        if prior.is_some() && self.bound_type_active() {
            self.bound_text = Some(BoundTextSlot::Lost);
        }
        if !self.bound_type_active()
            || c.mode != Some(Mode::Background)
            || c.single_window.is_some()
            || c.private_click_seq.is_some()
            || c.element.is_some()
            || c.target.is_some()
            || c.open_folder.is_some()
            || c.confirm_handoff.is_some()
            || c.confirm_token.is_some()
            || self.guard.tripped().is_some()
            || !self.b.input.held().is_empty()
            || !self.unreported_buttons.is_empty()
        {
            return (Err("focus_unverified".into()), None);
        }
        if self.final_gate.in_takeover_cooldown(self.now()) {
            self.final_gate.record_veto(FinalReviewVetoGate::Gate1TemporalEpoch);
            self.lose_bound_text();
            return (Err("stale_context".into()), None);
        }
        if c.readonly_mode == Some(true) {
            self.final_gate.record_veto(FinalReviewVetoGate::Gate2ReadOnlyOrTarget);
            self.lose_bound_text();
            return (Err("readonly_mode".into()), None);
        }
        if self.stopped {
            return (Err("bad_command: stopped by the user".into()), None);
        }
        let Some(BoundTextSlot::Active(bound)) = prior else {
            return (Err("focus_unverified".into()), None);
        };
        let Some(after_click) = c.after_click.as_deref() else {
            return (Err("focus_unverified".into()), None);
        };
        if after_click.is_empty() || after_click != bound.cmd_id {
            return (Err("focus_unverified".into()), None);
        }
        let Ok(Line::Type { text }) = lines::parse(&c.line) else {
            return (Err("focus_unverified".into()), None);
        };
        let (Some(seq), Some(frame_seq)) = (c.seq, c.frame_seq) else {
            return (Err("focus_unverified".into()), None);
        };
        if seq == 0 || seq != frame_seq || seq != self.seq || seq <= bound.click_seq {
            return (Err("focus_unverified".into()), None);
        }
        let Some(chain) = self.private_chain else {
            return (Err("focus_unverified".into()), None);
        };
        let Some(target) = self.binding().filter(|&t| t == bound.target) else {
            return (Err("focus_unverified".into()), None);
        };
        let display = self.cfg.scope.display();
        if chain.first_seq <= bound.click_seq
            || seq < chain.first_seq
            || chain.last_seq != self.seq
            || chain.target != target
            || chain.display != display
            || chain.display != bound.display
            || chain.mapping != bound.mapping
            || chain.keep != bound.keep
            || chain.table_serial != self.table_serial
            || !self
                .frames
                .back()
                .is_some_and(|(s, m)| *s == self.seq && *m == chain.mapping)
        {
            return (Err("focus_unverified".into()), None);
        }
        if self.b.probe.start_time(target.pid) != Some(target.start_time) {
            self.invalidate_private_frames();
            return (Err("focus_unverified".into()), None);
        }
        if safety::check_mode(self.cfg.mode, c.mode, true).is_err() {
            return (Err("focus_unverified".into()), None);
        }
        if self.live_single_window(display, chain.mapping) != Some(chain.keep)
            || !self.live_ax_matches_last_table(target, chain.mapping)
        {
            self.invalidate_private_frames();
            return (Err("focus_unverified".into()), None);
        }
        match self.poll_user() {
            Ok(Decision::Ignore) if !self.stopped => {}
            Ok(_) => {
                self.invalidate_private_frames();
                return (Err("bad_command: interrupted by the user".into()), None);
            }
            Err(err) => {
                self.invalidate_private_frames();
                return (Err(err), None);
            }
        }
        if !self.b.input.held().is_empty()
            || !self.unreported_buttons.is_empty()
            || self.b.probe.start_time(target.pid) != Some(target.start_time)
            || !bound.text.valid()
        {
            self.invalidate_private_frames();
            return (Err("focus_unverified".into()), None);
        }
        self.invalidate_private_frames();
        match bound.text.insert(&text) {
            Ok(written_at) => (
                Ok(json!({
                    "via": "ax-value",
                    "ax_result": "insertion_verified",
                })),
                Some(written_at),
            ),
            Err(err) => (Err(err), None),
        }
    }

    fn run_private_click(&mut self, c: &WireCommand, raw_latest: &Value) -> Result<Value, String> {
        let latest = parse_private_click_seq(raw_latest).ok_or("stale_target")?;
        if c.single_window.is_some()
            || c.element.is_some()
            || c.target.is_some()
            || c.open_folder.is_some()
            || c.after_click.is_some()
            || c.confirm_handoff.is_some()
            || c.confirm_token.is_some()
            || !self.private_click_active()
            || c.mode != Some(Mode::Background)
            || self.guard.tripped().is_some()
            || !self.b.input.held().is_empty()
            || !self.unreported_buttons.is_empty()
        {
            return Err("stale_target".into());
        }
        if self.final_gate.in_takeover_cooldown(self.now()) {
            self.final_gate.record_veto(FinalReviewVetoGate::Gate1TemporalEpoch);
            self.lose_bound_text();
            return Err("stale_context".into());
        }
        if c.readonly_mode == Some(true) {
            self.final_gate.record_veto(FinalReviewVetoGate::Gate2ReadOnlyOrTarget);
            self.lose_bound_text();
            return Err("readonly_mode".into());
        }
        if self.stopped {
            return Err("bad_command: stopped by the user".into());
        }
        let line = lines::parse(&c.line).map_err(|_| "stale_target")?;
        if !is_canonical_left_click(&c.line, &line) {
            return Err("stale_target".into());
        }
        let (Some(source), Some(frame_seq)) = (c.seq, c.frame_seq) else {
            return Err("stale_target".into());
        };
        if source == 0 || source != frame_seq || latest != self.seq || latest <= source {
            return Err("stale_target".into());
        }
        let target = self.binding().ok_or("stale_target")?;
        if self.b.probe.start_time(target.pid) != Some(target.start_time) {
            self.invalidate_private_frames();
            return Err("stale_target".into());
        }
        safety::check_mode(self.cfg.mode, c.mode, true)?;
        let display = self.cfg.scope.display();
        let Some(chain) = self.private_chain else {
            return Err("stale_target".into());
        };
        if source < chain.first_seq
            || latest != chain.last_seq
            || chain.target != target
            || chain.display != display
            || chain.table_serial != self.table_serial
            || !self.frames.iter().any(|(s, m)| *s == source && *m == chain.mapping)
            || !self
                .frames
                .back()
                .is_some_and(|(s, m)| *s == latest && *m == chain.mapping)
        {
            return Err("stale_target".into());
        }

        if self.live_single_window(display, chain.mapping) != Some(chain.keep) {
            self.invalidate_private_frames();
            return Err("stale_target".into());
        }

        let events = plan::plan(&line, &chain.mapping).map_err(|_| "stale_target")?;
        let [
            plan::PlannedEvent::MouseMove { x: gx, y: gy },
            plan::PlannedEvent::MouseDown {
                button: lines::Button::Left,
            },
            plan::PlannedEvent::MouseUp {
                button: lines::Button::Left,
            },
        ] = events.as_slice()
        else {
            return Err("stale_target".into());
        };
        if *gx < chain.keep[0]
            || *gx >= chain.keep[0] + chain.keep[2]
            || *gy < chain.keep[1]
            || *gy >= chain.keep[1] + chain.keep[3]
        {
            return Err("stale_target".into());
        }

        if !self.live_ax_matches_last_table(target, chain.mapping) {
            self.invalidate_private_frames();
            return Err("stale_target".into());
        }
        if self.stopped || self.poll_user()? != Decision::Ignore {
            self.invalidate_private_frames();
            return Err("bad_command: interrupted by the user".into());
        }
        if !self.b.input.held().is_empty()
            || !self.unreported_buttons.is_empty()
            || self.b.probe.start_time(target.pid) != Some(target.start_time)
        {
            self.invalidate_private_frames();
            return Err("stale_target".into());
        }

        self.show_pointer(*gx, *gy);
        let outcome = self.b.input.guarded_click(&events, target, source, latest);
        self.invalidate_private_frames();
        let receipt = self.finish_post(c, &events, outcome)?;
        self.maybe_bind_text(c, receipt, target, chain.mapping, [*gx, *gy], true)
    }

    fn finish_post(
        &mut self,
        c: &WireCommand,
        events: &[plan::PlannedEvent],
        outcome: Result<&'static str, String>,
    ) -> Result<Value, String> {
        match outcome {
            Ok(via) => Ok(json!({ "via": via })),
            Err(e) => {
                // Part of the events may have gone out: let go of anything
                // the agent still holds before reporting the failure.
                let released = self.release_input();
                if !released.is_empty() {
                    push_bounded(&mut self.log, format!("released after a failed post: {released:?}"));
                }
                if self.cfg.platform.as_deref() == Some("windows")
                    && self.cfg.mode == Mode::Background
                    && e == "off_target_window"
                    && let Some(hint) = refusal_hint(events)
                {
                    push_bounded(
                        &mut self.refusals,
                        InputRefusal {
                            cmd_id: c.cmd_id.clone(),
                            hint,
                        },
                    );
                }
                Err(e)
            }
        }
    }

    fn resolve_review_recipient(
        &self,
        point: Option<(f64, f64)>,
        target: Option<TargetBinding>,
    ) -> (bool, Option<TargetBinding>) {
        if let Some((x, y)) = point {
            match self.b.probe.process_at(x.round() as i32, y.round() as i32) {
                Some(binding) => (true, binding),
                None => (false, None),
            }
        } else if let Some(bound) = target {
            (true, Some(bound))
        } else {
            match self.b.probe.frontmost() {
                Some(binding) => (true, binding),
                None => (false, None),
            }
        }
    }

    fn inspect_pointer_outcome(
        &mut self,
        point: (f64, f64),
        drop_point: Option<(f64, f64)>,
        target: Option<TargetBinding>,
        budget_ms: u64,
    ) -> ax_guard::AxReadOutcome {
        let primary = self.b.ax.review_point_with_budget(point.0, point.1, target, budget_ms);
        if let Some((dx, dy)) = drop_point {
            let primary_risky = primary.is_failure()
                || primary
                    .snapshot()
                    .is_some_and(|s| ax_guard::match_risk_keyword(s, false).is_some());
            if !primary_risky {
                let drop_out = self.b.ax.review_point_with_budget(dx, dy, target, budget_ms);
                let drop_risky = drop_out.is_failure()
                    || drop_out
                        .snapshot()
                        .is_some_and(|s| ax_guard::match_risk_keyword(s, false).is_some());
                if drop_risky {
                    return drop_out;
                }
            }
        }
        primary
    }

    fn run(
        &mut self,
        c: &WireCommand,
        approved: Option<ApprovedReview>,
        pointer_anim: &mut Option<(u64, &'static str)>,
    ) -> Result<Value, String> {
        if let Some(raw_latest) = c.private_click_seq.as_ref() {
            if self.frames_held.is_some() {
                self.lose_bound_text();
                return Err("stale_target".into());
            }
            let res = self.run_private_click(c, raw_latest);
            if res.is_err() {
                self.lose_bound_text();
            }
            return res;
        }
        if (c.open_folder.is_some()
            && (self.cfg.platform.as_deref() != Some("windows")
                || self.binding().is_none()
                || c.element.is_some()
                || c.single_window.is_some()
                || c.after_click.is_some()
                || !self.b.input.held().is_empty()))
            || (c.single_window.is_some()
                && (!self.b.input.supports_guarded_keys()
                    || c.single_window != Some(Value::Bool(true))
                    || c.mode != Some(Mode::Background)
                    || self.cfg.mode != Mode::Background
                    || self.binding().is_none()
                    || c.frame_seq != Some(self.seq)
                    || c.seq.is_some_and(|s| s != self.seq)
                    || c.target.is_some()
                    || c.element.is_some()
                    || c.after_click.is_some()
                    || c.confirm_handoff.is_some()
                    || c.confirm_token.is_some()
                    || !self.b.input.held().is_empty()))
        {
            self.lose_bound_text();
            return Err("stale_target".into());
        }
        if c.after_click.is_some() {
            if self.frames_held.is_some() {
                self.lose_bound_text();
                return Err("stale_target".into());
            }
            return self.run_bound_type(c).0;
        }
        if self.stopped {
            return Err("bad_command: stopped by the user".into());
        }
        // Gate 1: temporal & epoch fence (<0.1 ms, blocks stale commands from interrupted/superseded turns).
        let captured_ts = (c.frame_ts.is_some() || c.epoch.is_some() || self.seed_live)
            .then(|| self.captured_ts_for(c.frame_seq.or(c.seq)))
            .flatten();
        let gate1 = self
            .final_gate
            .check_temporal_and_epoch(c.frame_ts, captured_ts, c.epoch, true);
        if let Some(err) = gate1.error_code() {
            self.final_gate.record_veto(FinalReviewVetoGate::Gate1TemporalEpoch);
            self.lose_bound_text();
            // Never leave a held modifier or mouse button stuck if a stale release
            // or superseded turn command is vetoed by Gate 1.
            if !self.b.input.held().is_empty() || !self.unreported_buttons.is_empty() {
                self.release_input();
            }
            return Err(err.into());
        }
        let line = match lines::parse(&c.line) {
            Ok(line) => line,
            Err(e) => {
                if matches!(approved, Some(ApprovedReview::Dialogue(_))) {
                    self.push_dialogue_diag("dialogue_retry_reject", Some("cmd_mismatch"), None);
                    self.final_gate.record_veto(FinalReviewVetoGate::Gate2ReadOnlyOrTarget);
                    return Err("stale_target".into());
                }
                return self.annotation(c, format!("bad_command: {e}"));
            }
        };
        // Validate Dialogue Consent command binding BEFORE any early return
        // (`wait`/`say`/`release all`/`open`) so a token minted for `click` can
        // never execute an unrelated `open "App"` or noop command (Mac parity).
        if let Some(ApprovedReview::Dialogue(ref d)) = approved {
            let matches_line = if d.is_click {
                ax_guard::needs_pointer_review(&line) && dialogue_verb_tag(&line) == d.verb
            } else {
                c.line == d.line
            };
            if !matches_line {
                self.push_dialogue_diag("dialogue_retry_reject", Some("cmd_mismatch"), None);
                self.final_gate.record_veto(FinalReviewVetoGate::Gate2ReadOnlyOrTarget);
                return Err("stale_target".into());
            }
        }
        if line.posts_input() && self.final_gate.in_takeover_cooldown(self.now()) {
            self.final_gate.record_veto(FinalReviewVetoGate::Gate1TemporalEpoch);
            self.lose_bound_text();
            if !self.b.input.held().is_empty() || !self.unreported_buttons.is_empty() {
                self.release_input();
            }
            return Err("stale_context".into());
        }
        if c.readonly_mode == Some(true)
            && (line.posts_input() || matches!(line, Line::Move { .. } | Line::Release { .. }))
        {
            self.final_gate.record_veto(FinalReviewVetoGate::Gate2ReadOnlyOrTarget);
            self.lose_bound_text();
            return Err("readonly_mode".into());
        }
        if matches!(line, Line::Type { .. }) && self.bound_text.is_some() {
            if self.bound_type_active() {
                self.bound_text = Some(BoundTextSlot::Lost);
                return Err("focus_unverified".into());
            }
            self.bound_text = None;
        }
        // A frame can arrive on this client before its metadata reaches the
        // brain. An unguarded click may only refer to the still-current image.
        if matches!(
            line,
            Line::Click {
                button: lines::Button::Left,
                count: 1,
                ..
            }
        ) && self.private_click_active()
            && (c.frame_seq != Some(self.seq) || c.seq != Some(self.seq))
        {
            self.lose_bound_text();
            return Err("stale_target".into());
        }
        if c.single_window.is_some()
            && !matches!(&line, Line::Press{keys} if keys.len()==1 && matches!(keys[0].as_str(),"left"|"right"|"up"|"down"))
        {
            self.lose_bound_text();
            return Err("stale_target".into());
        }
        if c.open_folder.is_some()
            && !matches!(
                &line,
                Line::Double { .. }
                    | Line::Click {
                        button: lines::Button::Left,
                        count: 2,
                        ..
                    }
            )
        {
            self.lose_bound_text();
            return Err("stale_target".into());
        }
        if !line.posts_input() {
            if let Line::Wait { ms } = line {
                let _ = self.final_gate.evaluate_action(&ActionReviewContext {
                    is_mutating: false,
                    wait_ms: Some(ms),
                    elapsed_credit_ms: c.elapsed_credit_ms,
                    ..Default::default()
                });
            }
            return Ok(json!({ "via": "noop" }));
        }
        // Only run_private_click and run_bound_type may consume the chain/binding.
        // Any other input can change focus, including earlier commands in this batch.
        if self.private_chain.is_some() || self.bound_text.is_some() {
            self.invalidate_private_frames();
        }
        let target = self.binding();
        self.b.capture.verify_display()?;
        let can_bind = target.is_some() || (self.cfg.owner_token.is_some() && self.b.input.screen_background());
        safety::check_mode(self.cfg.mode, c.mode, can_bind)?;
        if matches!(&line, Line::Release { key } if key == "all") {
            // The brain's own `release all` ends a drag where the pointer is.
            let released = self.release(false);
            return Ok(json!({ "via": "hid-events", "released": released }));
        }
        if self.frames_held.is_some() {
            self.lose_bound_text();
            return Err("stale_target".into());
        }
        if line.is_element() || c.open_folder.is_some() {
            return self.run_element(c, &line);
        }
        if let Line::Open { target } = &line {
            self.last_open_id = None;
            let receipt = self.open(target)?;
            if receipt.get("via").and_then(Value::as_str) == Some("windows-app") {
                self.last_open_id = Some(c.cmd_id.clone());
            }
            return Ok(receipt);
        }
        // Windows OS-critical chord refusals and held-modifier type guard.
        if self.cfg.platform.as_deref() == Some("windows") {
            let held_now = self.b.input.held();
            let norm_mod = |k: &str| match k.trim().to_ascii_lowercase().as_str() {
                "ctrl" | "control" | "leftctrl" | "rightctrl" | "leftcontrol" | "rightcontrol" => "control",
                "alt" | "option" | "leftalt" | "rightalt" | "leftoption" | "rightoption" => "option",
                "win" | "cmd" | "command" | "meta" | "super" | "windows" | "leftcmd" | "rightcmd" => "cmd",
                "shift" | "leftshift" | "rightshift" => "shift",
                "del" | "delete" | "forwarddelete" => "delete",
                "esc" | "escape" => "escape",
                _ => "",
            };
            if matches!(line, Line::Type { .. })
                && held_now
                    .iter()
                    .any(|h| matches!(norm_mod(h), "control" | "option" | "cmd"))
            {
                return Err("bad_command: cannot type while a shortcut modifier is held".into());
            }
            if matches!(line, Line::Press { .. } | Line::Hold { .. }) {
                let slice: Vec<&str> = match &line {
                    Line::Press { keys } => keys.iter().map(String::as_str).collect(),
                    Line::Hold { key } => vec![key.as_str()],
                    _ => Vec::new(),
                };
                let all: Vec<String> = slice
                    .iter()
                    .copied()
                    .chain(held_now.iter().map(String::as_str))
                    .map(|k| {
                        let m = norm_mod(k);
                        if m.is_empty() {
                            k.trim().to_ascii_lowercase()
                        } else {
                            m.to_string()
                        }
                    })
                    .collect();
                let has = |k: &str| all.iter().any(|x| x == k);
                if (has("control") && has("option") && has("delete"))
                    || (has("cmd") && has("l"))
                    || (has("control") && has("shift") && has("escape"))
                {
                    return Err("bad_command: system shortcut refused".into());
                }
                if self.binding().is_some() && ((has("option") && has("tab")) || has("cmd")) {
                    return Err("bad_command: system switcher shortcut refused in Private mode".into());
                }
            }
        }
        let seq = c.frame_seq.or(c.seq).ok_or("no_frame_mapping")?;
        let mapping = self
            .frames
            .iter()
            .find(|(s, _)| *s == seq)
            .map(|(_, m)| *m)
            .ok_or("no_frame_mapping")?;
        let events = plan::plan(&line, &mapping)?;
        let direct_review =
            self.seed_live || c.epoch.is_some() || c.sensitive_intent == Some(true) || c.confirm_handoff == Some(true);
        // Gate 3 (<0.5 ms): 64x64 local ROI mutation check before pointer actions
        // (ADR 0001: check both start and drop target for drags, plus scroll and move;
        // gated on `direct_review`, matching macOS).
        if direct_review {
            let (roi_first, roi_second) = match &line {
                Line::Click { x, y, .. } | Line::Double { x, y } | Line::Scroll { x, y, .. } | Line::Move { x, y } => {
                    (Some((*x, *y)), None)
                }
                Line::Drag { x1, y1, x2, y2 } => (Some((*x1, *y1)), Some((*x2, *y2))),
                _ => (None, None),
            };
            for (fx, fy) in [roi_first, roi_second].into_iter().flatten() {
                if self.b.capture.check_roi_mutated(
                    seq,
                    fx.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
                    fy.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
                    FinalReviewGate::DEFAULT_ROI_PATCH_RADIUS,
                ) {
                    if matches!(approved, Some(ApprovedReview::Dialogue(_))) {
                        self.push_dialogue_diag("dialogue_retry_reject", Some("gate3_roi"), None);
                    }
                    self.final_gate.record_veto(FinalReviewVetoGate::Gate3SurfaceMutation);
                    return Err("stale_target".into());
                }
            }
        }
        // Gate 4 (50 ms local single-point UIA/AX high-risk review, strictly aligned
        // with macOS `reviewAct = acting && config.confirmations`).
        if self.cfg.confirm_risky && direct_review || approved.is_some() {
            let held = self.b.input.held();
            let chord = match &line {
                Line::Press { keys } => ax_guard::match_risk_key_chord(keys, &held),
                Line::Hold { key } => ax_guard::match_risk_key_chord(std::slice::from_ref(key), &held),
                _ => None,
            };
            let send_chord = match &line {
                Line::Press { keys } => ax_guard::match_send_key_chord(keys, &held),
                Line::Hold { key } => ax_guard::match_send_key_chord(std::slice::from_ref(key), &held),
                _ => None,
            };
            let pointer_review = ax_guard::needs_pointer_review(&line);
            let point_f = if pointer_review {
                events
                    .iter()
                    .find_map(|e| match e {
                        plan::PlannedEvent::MouseMove { x, y } => Some((*x, *y)),
                        _ => None,
                    })
                    .or_else(|| self.b.probe.pointer().map(|p| (p.x, p.y)))
            } else {
                None
            };
            let drop_point_f = if matches!(&line, Line::Drag { .. }) {
                events.iter().rev().find_map(|e| match e {
                    plan::PlannedEvent::MouseMove { x, y } => Some((*x, *y)),
                    _ => None,
                })
            } else {
                None
            };
            let point = point_f.map(|(x, y)| (x.round() as i32, y.round() as i32));
            if let Some(approved_review) = approved {
                match approved_review {
                    ApprovedReview::Legacy(r) => {
                        if point != r.point || mapping != r.mapping || !self.unchanged(&r) {
                            return Err("stale_target".into());
                        }
                    }
                    ApprovedReview::Dialogue(d) => {
                        let cmd_matches = if d.is_click {
                            dialogue_verb_tag(&line) == d.verb
                                && points_within_px(point_f, d.point, 2.5)
                                && points_within_px(drop_point_f, d.drop_point, 2.5)
                        } else {
                            c.line == d.line
                        };
                        if !cmd_matches {
                            self.push_dialogue_diag("dialogue_retry_reject", Some("cmd_mismatch"), None);
                            self.final_gate.record_veto(FinalReviewVetoGate::Gate2ReadOnlyOrTarget);
                            return Err("stale_target".into());
                        }
                        let (rec_supported, current_recipient) = self.resolve_review_recipient(point_f, target);
                        if d.recipient_supported {
                            if d.recipient.is_none() || !rec_supported || current_recipient.is_none() {
                                self.push_dialogue_diag("dialogue_retry_reject", Some("recipient_none"), None);
                                self.final_gate.record_veto(FinalReviewVetoGate::Gate2ReadOnlyOrTarget);
                                return Err("stale_target".into());
                            }
                            if current_recipient != d.recipient {
                                self.push_dialogue_diag("dialogue_retry_reject", Some("recipient_changed"), None);
                                self.final_gate.record_veto(FinalReviewVetoGate::Gate2ReadOnlyOrTarget);
                                return Err("stale_target".into());
                            }
                        }
                        if d.is_click || d.is_focus_key {
                            let budget = ax_guard::APPROVED_QUERY_BUDGET_MS;
                            let current_ax = if let Some(pt) = point_f {
                                self.inspect_pointer_outcome(pt, drop_point_f, target, budget)
                            } else {
                                self.b.ax.review_focused_with_budget(target, budget)
                            };
                            let ax_reject: Option<&'static str> = if let Some(ref orig) = d.snapshot {
                                match &current_ax {
                                    ax_guard::AxReadOutcome::Resolved(snap) if snap == orig => None,
                                    ax_guard::AxReadOutcome::Resolved(_) => Some("ax_changed"),
                                    ax_guard::AxReadOutcome::TimedOut => Some("ax_timeout"),
                                    ax_guard::AxReadOutcome::Empty => Some("ax_empty"),
                                    ax_guard::AxReadOutcome::Unavailable(_) => Some("ax_unavail"),
                                }
                            } else if !d.is_send_chord
                                && current_ax
                                    .snapshot()
                                    .is_some_and(|s| ax_guard::match_risk_keyword(s, d.is_return_submit).is_some())
                            {
                                Some("ax_unseen_risk")
                            } else {
                                None
                            };
                            if let Some(reason) = ax_reject {
                                self.push_dialogue_diag("dialogue_retry_reject", Some(reason), None);
                                self.final_gate.record_veto(FinalReviewVetoGate::Gate2ReadOnlyOrTarget);
                                return Err("stale_target".into());
                            }
                        }
                        self.push_dialogue_diag(
                            "dialogue_retry_ok",
                            Some(if d.is_click { "click" } else { "key" }),
                            None,
                        );
                    }
                }
            } else {
                let sensitive = c.sensitive_intent == Some(true);
                let is_return_submit = ax_guard::is_return_submit(&line, &held);
                let is_focus_key =
                    chord.is_none() && (send_chord.is_some() || ax_guard::needs_focus_review(&line, &held));
                let ax_budget = if sensitive {
                    ax_guard::APPROVED_QUERY_BUDGET_MS
                } else {
                    ax_guard::QUERY_BUDGET_MS
                };
                let outcome = if let Some(pt) = point_f {
                    Some(self.inspect_pointer_outcome(pt, drop_point_f, target, ax_budget))
                } else if pointer_review {
                    // Pointer press without readable coordinates (e.g. `hold mouse` with no probe):
                    // fail closed on sensitive turns rather than skipping Gate 4.
                    Some(ax_guard::AxReadOutcome::Empty)
                } else if is_focus_key {
                    Some(self.b.ax.review_focused_with_budget(target, ax_budget))
                } else {
                    None
                };
                let (_, current_recipient) = self.resolve_review_recipient(point_f, target);
                if let Some(snap) = outcome.as_ref().and_then(|v| v.snapshot()) {
                    if ax_guard::is_high_risk_dialog_text(&snap.dialog) {
                        self.last_high_risk_dialog = Some((current_recipient, Instant::now()));
                    } else if (snap.dialog.is_empty() || ax_guard::is_backs_out(snap))
                        && self
                            .last_high_risk_dialog
                            .as_ref()
                            .is_some_and(|(owner, _)| *owner == current_recipient)
                    {
                        self.last_high_risk_dialog = None;
                    }
                }
                let has_high_risk_dialog = self.last_high_risk_dialog.as_ref().is_some_and(|(owner, t)| {
                    t.elapsed() < Duration::from_secs(5) && (*owner == current_recipient || owner.is_none())
                });
                let veto: Option<(&'static str, String)> = if let Some(label) = chord {
                    Some((
                        "local_ax_guard_cancelled",
                        format!("即将执行高风险快捷键「{label}」，确认仅执行本次操作？"),
                    ))
                } else if let Some(del_label) = sensitive
                    .then(|| ax_guard::match_sensitive_delete_key(&line, &held))
                    .flatten()
                {
                    Some((
                        "local_ax_guard_cancelled",
                        format!("即将执行删除按键（{del_label}），确认仅执行本次操作？"),
                    ))
                } else if let Some(label) = send_chord {
                    // Match macOS ClientSession (`sendChordRisk`): Ctrl/Cmd+Return
                    // unconditionally requires review regardless of focused sub-control.
                    Some((
                        "local_ax_guard_cancelled",
                        format!("快捷键「{label}」可能直接发送消息或提交表单，确认执行？"),
                    ))
                } else {
                    outcome.as_ref().and_then(|v| {
                        match ax_guard::evaluate_outcome(
                            v,
                            pointer_review,
                            is_return_submit,
                            sensitive || has_high_risk_dialog,
                        ) {
                            LocalRiskDecision::RequireReview {
                                refusal_error, summary, ..
                            } => Some((refusal_error, summary)),
                            LocalRiskDecision::Allow => None,
                        }
                    })
                };
                if let Some((error, summary)) = veto {
                    self.final_gate.record_veto(FinalReviewVetoGate::Gate4HighRiskSemantic);
                    let dialogue_handoff = c.confirm_handoff == Some(true)
                        && c.confirm_token.is_none()
                        && (self.seed_live || c.epoch.is_some())
                        && self.cfg.confirm == ConfirmPolicy::Defer
                        && self.cfg.owner_token.is_some();
                    if dialogue_handoff {
                        let (recipient_supported, recipient) = self.resolve_review_recipient(point_f, target);
                        let snapshot = outcome.as_ref().and_then(|v| v.snapshot()).cloned();
                        let diag_code = (i64::from(recipient.is_some()) * 10) + i64::from(snapshot.is_some());
                        self.push_dialogue_diag(
                            "dialogue_confirm_issued",
                            Some(if pointer_review { "click" } else { "key" }),
                            Some(diag_code),
                        );
                        let now = Instant::now();
                        self.dialogue_confirm = Some(PendingDialogueConfirm {
                            token: format!("cfm_{}", owner::random_hex()?),
                            summary,
                            verb: dialogue_verb_tag(&line),
                            line: c.line.clone(),
                            mode: c.mode.unwrap_or(self.cfg.mode),
                            display: self.cfg.scope.display(),
                            point: point_f,
                            drop_point: drop_point_f,
                            is_click: pointer_review,
                            is_focus_key,
                            is_return_submit,
                            is_send_chord: send_chord.is_some(),
                            recipient,
                            recipient_supported,
                            snapshot,
                            min_epoch: c.epoch,
                            physical_takeover_ts: self.final_gate.last_physical_takeover_ts(),
                            deadline: now + Duration::from_secs(300),
                        });
                        return Err("local_ax_guard_confirm".into());
                    }
                    if c.confirm_handoff != Some(true) || !self.local_review_enabled() || self.queue.len() > 1 {
                        return Err(error.into());
                    }
                    let last_interrupt = self.final_gate.last_interrupt_ts();
                    let stamp = self
                        .b
                        .capture
                        .review_stamp(self.cfg.scope.display(), point)
                        .ok_or("stale_target")?;
                    let now = Instant::now();
                    self.review = Some(LocalReview {
                        id: format!("local-{}", c.cmd_id),
                        token: owner::random_hex()?,
                        line: c.line.clone(),
                        mode: c.mode.unwrap_or(self.cfg.mode),
                        epoch: c.epoch,
                        held,
                        summary,
                        mapping,
                        point,
                        stamp,
                        last_interrupt,
                        deadline: now + Duration::from_secs(30),
                        checked: now,
                        shown: false,
                        approved: false,
                    });
                    return Err("local_ax_guard_confirm".into());
                }
            }
        }
        // Final sub-microsecond Gate 1 re-check right before OS dispatch in case
        // an interrupt fired during the <= 50 ms Gate 4 UIA read.
        if let Some(err) = self
            .final_gate
            .check_temporal_and_epoch(c.frame_ts, captured_ts, c.epoch, false)
            .error_code()
        {
            self.final_gate.record_veto(FinalReviewVetoGate::Gate1TemporalEpoch);
            return Err(err.into());
        }
        // Begin pointer animation ONLY after Gates 1-4 pass so vetoed commands never flash a click ripple.
        if c.readonly_mode != Some(true) {
            *pointer_anim = self.begin_pointer_overlay(c);
        }
        // Resolve standalone releases only. A complete click or drag owns its paired up event.
        let events = if let [plan::PlannedEvent::MouseUp { button }] = events.as_slice() {
            let bare = lines::bare_mouse_release(&c.line);
            match self.cfg.mode {
                Mode::Drive => {
                    let Some(button) = self.held_button((!bare).then_some(*button))? else {
                        return Ok(json!({ "via": "noop" }));
                    };
                    vec![plan::PlannedEvent::MouseUp { button }]
                }
                Mode::Background if bare => return Err("bad_command: release mouse needs a held button".into()),
                Mode::Background => events,
            }
        } else {
            events
        };
        if let Some((x, y)) = events.iter().rev().find_map(|event| match event {
            plan::PlannedEvent::MouseMove { x, y } => Some((*x, *y)),
            _ => None,
        }) {
            self.show_pointer(x, y);
        }
        if c.single_window.is_some() {
            let via = self.b.input.guarded_arrow(&events, target.ok_or("stale_target")?)?;
            return Ok(json!({"via":via}));
        }
        let no_held_before = self.b.input.held().is_empty() && self.unreported_buttons.is_empty();
        let outcome = if self.bound_type_active() {
            self.b
                .input
                .post_native_background(&events, target.ok_or("stale_target")?)
        } else {
            self.b.input.post(&events, self.cfg.mode, target)
        };
        let mut receipt = self
            .finish_post(c, &events, outcome)
            .inspect(|_| self.note_posted_buttons(&events))?;
        if matches!(&line, Line::Click { .. } | Line::Double { .. })
            && let Some((sx, sy)) = events.iter().find_map(|e| match e {
                // Windows targets the pixel containing the mapped point, including on displays left of zero.
                plan::PlannedEvent::MouseMove { x, y } if self.cfg.platform.as_deref() == Some("windows") => {
                    Some((x.floor() as i64, y.floor() as i64))
                }
                plan::PlannedEvent::MouseMove { x, y } => Some((x.round() as i64, y.round() as i64)),
                _ => None,
            })
            && let Some(obj) = receipt.as_object_mut()
        {
            obj.insert("screen_x".into(), Value::String(sx.to_string()));
            obj.insert("screen_y".into(), Value::String(sy.to_string()));
        }
        if self.cfg.mode == Mode::Drive
            && no_held_before
            && matches!(&line, Line::Type { text } if !text.is_empty())
            && self.b.input.take_drive_type_verified()
            && let Some(obj) = receipt.as_object_mut()
        {
            obj.insert("ax_result".into(), Value::String("insertion_verified".into()));
        }
        if let (
            Some(target),
            true,
            [
                plan::PlannedEvent::MouseMove { x: gx, y: gy },
                plan::PlannedEvent::MouseDown {
                    button: lines::Button::Left,
                },
                plan::PlannedEvent::MouseUp {
                    button: lines::Button::Left,
                },
            ],
        ) = (target, is_canonical_left_click(&c.line, &line), events.as_slice())
        {
            return self.maybe_bind_text(c, receipt, target, mapping, [*gx, *gy], no_held_before);
        }
        Ok(receipt)
    }

    /// Some backends report nothing or only "mouse". Only use local evidence
    /// for those. A specific report supersedes any earlier fallback.
    fn button_report(&mut self) -> Option<Vec<String>> {
        let names = self.b.input.held();
        if names.is_empty()
            || (names.iter().any(|key| key == "mouse") && !names.iter().any(|key| plan::mouse_button(key).is_some()))
        {
            return None;
        }
        self.unreported_buttons.clear();
        Some(names)
    }

    fn held_button(&mut self, requested: Option<lines::Button>) -> Result<Option<lines::Button>, String> {
        let held = self.button_report().unwrap_or_else(|| self.unreported_buttons.names());
        let mut buttons = held
            .iter()
            .filter_map(|key| plan::mouse_button(key))
            .filter(|b| requested.is_none_or(|r| *b == r));
        let first = buttons.next();
        if buttons.next().is_some() {
            return Err("bad_command: multiple mouse buttons held, specify which to release".into());
        }
        Ok(first)
    }

    fn note_posted_buttons(&mut self, events: &[plan::PlannedEvent]) {
        if self.cfg.mode != Mode::Drive {
            return;
        }
        if let [down @ plan::PlannedEvent::MouseDown { .. }] = events
            && self.button_report().is_none()
        {
            self.unreported_buttons.apply(down);
        }
        if !self.unreported_buttons.is_empty() {
            for event in events {
                if matches!(event, plan::PlannedEvent::MouseUp { .. }) {
                    self.unreported_buttons.apply(event);
                }
            }
        }
    }

    /// Let go of every key and button the agent holds (drive mode), as a stop
    /// does: a held mouse button goes back to where it went down first.
    /// Returns the names released; a failure is logged, never fatal.
    pub fn release_input(&mut self) -> Vec<String> {
        self.release_input_inner(false)
    }

    fn release_input_inner(&mut self, preserve_dialogue_confirm: bool) -> Vec<String> {
        self.review = None;
        if !preserve_dialogue_confirm {
            self.dialogue_confirm = None;
        }
        self.invalidate_private_frames();
        let released = self.release(true);
        self.sync_agent_busy(false);
        released
    }

    /// Release active OS screen-capture streams (so system indicators like the
    /// Windows WGC yellow border disappear when a run finishes or stops) while
    /// keeping the session connection reusable.
    pub fn stop_capture(&mut self) {
        self.review = None;
        self.dialogue_confirm = None;
        self.invalidate_private_frames();
        self.last_frame_captured_at = None;
        self.frames_held = None;
        self.b.capture.stop_capture();
    }

    fn release(&mut self, back: bool) -> Vec<String> {
        self.unreported_buttons.clear();
        let res = if back {
            self.b.input.let_go()
        } else {
            self.b.input.release_all()
        };
        match res {
            Ok(names) => names,
            Err(e) => {
                push_bounded(&mut self.log, format!("release failed: {e}"));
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
        if self.final_gate.stopped() {
            self.send_user_stop()?;
            return Ok(Decision::KillAll);
        }
        self.check_waiting_review();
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

    fn show_pointer(&self, x: f64, y: f64) {
        if self.cfg.owner_token.is_some() && std::env::var("STARDIVE_SHOW_POINTER").as_deref() == Ok("1") {
            eprintln!("SDPOINT {}", json!({"x": x, "y": y}));
        }
    }

    /// `open "name"`: no input events. A native activation must not escape a private binding.
    fn open(&mut self, name: &str) -> Result<Value, String> {
        let app = |s: &str| s.trim().to_lowercase().trim_end_matches(".exe").to_string();
        if let CaptureScope::Private { name: target, .. } = &self.cfg.scope
            && app(name) != app(target)
        {
            return Err("off_target_app".into());
        }
        if self.cfg.mode == Mode::Drive
            && self.cfg.platform.as_deref() == Some("windows")
            && self.cfg.owner_token.is_some()
            && matches!(self.cfg.scope, CaptureScope::FullScreen { .. })
            && self.b.input.held().is_empty()
        {
            self.b.input.open_app(name)?;
            return Ok(json!({"via":"windows-app","open":"app","opened_app":name}));
        }
        Err("bad_command: this client cannot open apps or folders yet".into())
    }

    fn run_element(&mut self, c: &WireCommand, line: &Line) -> Result<Value, String> {
        let target = self.binding().ok_or("no_target_app")?;
        let r = c
            .element
            .as_ref()
            .or(c.open_folder.as_ref())
            .ok_or("bad_command: element line without a table")?;
        let n = match line {
            Line::PressElement { n } | Line::TypeElement { n, .. } | Line::FocusElement { n } => *n,
            Line::Double { .. } | Line::Click { .. } if c.open_folder.is_some() => r.n,
            _ => unreachable!(),
        };
        if n != r.n {
            return Err("bad_command: element id differs from the table reference".into());
        }
        let sent = self.tables.iter().find(|t| t.name == r.table).ok_or("stale_target")?;
        let table = &sent.rows;
        let index = table.iter().position(|e| e.n == Some(n)).ok_or("stale_target")?;
        let el = &table[index];
        // Re-read: the element must still be there with the same role, name and frame.
        let m = self.frames.back().map(|(_, m)| *m).ok_or("no_frame_mapping")?;
        let tree = self.b.ax.tree(target, m.region, m.frame)?;
        let (now, truncated) = privacy::element_table(&tree, target, m.frame);
        if let Line::Double { x, y } | Line::Click { x, y, .. } = line
            && (truncated
                || c.target.as_ref().is_none_or(|p| {
                    p.x != *x as f64 || p.y != *y as f64 || p.display != Some(self.cfg.scope.display())
                })
                || el.role != "row"
                || *x < el.x
                || *x >= el.x + el.w
                || *y < el.y
                || *y >= el.y + el.h
                || now.iter().any(|e| e.dialog.is_some())
                || now.iter().filter(|e| e.role == "row" && e.title == el.title).count() != 1)
        {
            return Err("stale_target".into());
        }
        let same = |e: &AxElement| {
            e.role == el.role
                && e.window == el.window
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
        let mut live = now.into_iter().filter(same);
        let current = live.next().ok_or("stale_target")?;
        // A row has to name one control. Twins with the same role, names and
        // frame cannot be told apart, in the table the planner read or on
        // this re-read, so the line is refused before anything is acted on.
        if live.next().is_some() || table.iter().filter(|e| same(e)).count() > 1 {
            return Err("off_target_element: more than one element matches".into());
        }
        let source = &sent.sources[index];
        if *source == ElementSource::Ambiguous || *source != self.b.ax.element_source(&current) {
            return Err("stale_target".into());
        }
        let action = match line {
            // A recycled control can have the same name and bounds in a different row.
            _ if el.local_row.is_some() && el.local_row != current.local_row => return Err("stale_target".into()),
            Line::PressElement { .. } | Line::Double { .. } | Line::Click { .. } => AxAction::Press,
            Line::FocusElement { .. } => AxAction::Focus,
            Line::TypeElement { text, .. } => AxAction::Insert(text.clone()),
            _ => unreachable!(),
        };
        // An OK button can keep its name and bounds while the question changes.
        if current.dialog != el.dialog {
            return Err("stale_target".into());
        }
        if current.enabled == Some(false) && action != AxAction::Focus {
            return Err("element_disabled".into());
        }
        // An insert depends on the text the planner saw, even if the field stayed in place.
        if matches!(action, AxAction::Insert(_)) && el.value.is_some() && el.value != current.value {
            return Err("stale_target".into());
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
        if let Ok((x, y)) = m.to_global(current.x + current.w / 2, current.y + current.h / 2) {
            self.show_pointer(x, y);
        }
        let via = if c.open_folder.is_some() {
            self.b.ax.open_folder(target, &current)?
        } else {
            self.b.ax.act(target, &current, &action)?
        };
        Ok(json!({ "via": via, "element": read_back }))
    }

    /// Feed one user input event from the OS monitor. Esc twice stops the
    /// session for good; other user input NACKs what is in flight.
    ///
    /// Takeover follows the macOS client: it applies while commands are in
    /// flight or the agent holds a key or button, and not in background mode
    /// (the user keeps working elsewhere there). Esc twice applies in every
    /// mode. Both let go of whatever the agent holds.
    pub fn on_user_event(&mut self, e: UserEvent) -> Result<Decision, String> {
        if e.tag != safety::EVENT_TAG && matches!(e.kind, safety::UserEventKind::KeyDown { escape: true }) {
            self.escape_pressed = true;
            // A failed feedback write must not suppress the second-Esc kill switch.
            let _ = self.dismiss_ink();
        }
        if e.tag != safety::EVENT_TAG
            && matches!(
                e.kind,
                safety::UserEventKind::KeyDown { .. }
                    | safety::UserEventKind::MouseDown
                    | safety::UserEventKind::Scroll
            )
        {
            self.review = None;
            let now = self.now();
            if self.final_gate.in_takeover_cooldown(now) {
                self.final_gate.record_physical_activity(now);
            }
        }
        let interrupts = self.cfg.mode == Mode::Drive;
        let busy = interrupts
            && (!self.queue.is_empty() || !self.b.input.held().is_empty() || !self.unreported_buttons.is_empty());
        let d = self.arbiter.observe(e, busy);
        match d {
            Decision::Ignore => {}
            Decision::Interrupt => {
                // Physical takeover cancels this batch without ending live
                // capture. Legacy clients may still reference the same frame.
                self.interrupted = true;
                if self.final_gate.run().is_some() {
                    self.clear_observations();
                }
                self.halt(NackScope::UserInput)?;
            }
            Decision::KillAll => self.send_user_stop()?,
        }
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
        let (frames_held, frames_held_since) = match &self.frames_held {
            Some((why, since)) => (Some(why.clone()), Some(*since)),
            None => (None, None),
        };
        let frontmost_app = privacy::frontmost_for_wire(frontmost, &self.cfg.scope);
        let frontmost_bundle = self.resolve_frontmost_bundle(frontmost);
        let ax_focus = if self.frames_held.is_none() {
            self.last_ax_focus
                .as_ref()
                .filter(|(_, at)| at.elapsed() < Duration::from_secs(5))
                .map(|(f, _)| f.clone())
        } else {
            None
        };
        let state = ClientState {
            held,
            frontmost_app,
            frontmost_bundle,
            pointer,
            ax_focus,
            frames_held,
            frames_held_since,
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
        self.reset_private_state();
        let _ = self.release_input();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fakes::{self, FakeHandles};
    use crate::transport::{MemTransport, mem_pair};

    #[test]
    fn desktop_live_routes_send_exact_start_and_stop() {
        let (mut client, mut peer, _) = background();
        assert!(client.start_seed_live("qwen-direct").is_err());
        for (route, provider, speak) in [
            ("Raixis-Qwen", "raixis-realtime:qwen3.8-omni-flash-realtime", false),
            ("Raixis-Realtime", "raixis-realtime:1.3.0.0", true),
            ("Raixis-Live", "raixis:doubao-seed-2-2-turbo", false),
            ("Seed-Realtime", "seed-realtime:1.3.0.0", true),
        ] {
            client.start_seed_live(route).unwrap();
            client.stop_seed_live().unwrap();
            for (event, data) in [
                ("live.start", json!({"provider":provider,"speak":speak})),
                ("live.stop", json!({})),
            ] {
                let Some(Incoming::Text(line)) = peer.recv(Duration::ZERO).unwrap() else {
                    panic!("missing {event}");
                };
                let message: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(message["type"], event);
                assert_eq!(message["data"], data);
            }
        }
        assert!(peer.recv(Duration::ZERO).unwrap().is_none());
    }

    #[test]
    fn a_close_behind_a_queued_label_still_prevents_capture() {
        for ask in [true, false] {
            let (wire, mut peer) = crate::transport::mem_pair();
            let (backends, handles) = crate::fakes::backends(None);
            let mut client = Client::new(ClientConfig::new("fixture"), wire, backends);
            peer.send_text(encode(
                ev::LABEL_UPDATED,
                Some("s"),
                0.0,
                1,
                &json!({"label":"Listening"}),
            ))
            .unwrap();
            drop(peer);
            let outcome = client.during_consent(|prompt| {
                if ask {
                    prompt();
                }
                Ok(())
            });
            assert_eq!(outcome.unwrap_err(), "brain closed the session");
            assert!(client.labels.is_empty());
            assert_eq!(*handles.grabs.borrow(), 0);
        }
    }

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

    const APP: TargetBinding = TargetBinding { pid: 7, start_time: 1 };

    /// The Save button of one of the app's windows. All of them look alike.
    fn save(window: Option<i64>) -> privacy::AxNode {
        privacy::AxNode {
            role: "button".into(),
            title: Some("Save".into()),
            enabled: true,
            owner: Some(APP),
            rect: [600, 300, 80, 30],
            window,
            ..Default::default()
        }
    }

    fn press(table: &str) -> WireCommand {
        serde_json::from_value(json!({
            "cmd_id": "c1", "line": "press #1", "frame_seq": 1, "mode": "background",
            "element": {"table": table, "n": 1}
        }))
        .unwrap()
    }

    fn background() -> (Client<MemTransport>, MemTransport, FakeHandles) {
        let (end, brain) = mem_pair();
        let (backends, h) = fakes::backends(Some(APP));
        let mut cfg = ClientConfig::new("freefall-test/0.1");
        cfg.mode = Mode::Background;
        cfg.scope = CaptureScope::Private {
            display: 1,
            binding: APP,
            name: "FixtureApp".into(),
        };
        (Client::new(cfg, end, backends), brain, h)
    }

    #[test]
    fn a_numbered_press_stays_in_the_window_it_was_planned_for() {
        const A: Option<i64> = Some(0xA0);
        const B: Option<i64> = Some(0xB0);
        for (planned, now, pressed) in [
            (A, vec![A], true),
            // The window closed or was minimized; another one is behind it.
            (A, vec![B], false),
            (A, vec![], false),
            // Both are open, whichever is in front.
            (A, vec![A, B], true),
            (A, vec![B, A], true),
            // A backend that does not know the window works as before.
            (None, vec![None], true),
        ] {
            let (mut c, _brain, h) = background();
            h.tree.borrow_mut().push(save(planned));
            assert!(c.capture_once().unwrap());
            *h.tree.borrow_mut() = now.iter().copied().map(save).collect();
            let r = c.run(&press("t1"), None, &mut None).map(|v| v["via"].clone());
            let want = if pressed {
                Ok(json!("ax-press"))
            } else {
                Err("stale_target".to_string())
            };
            assert_eq!(r, want, "{planned:?} -> {now:?}");
            assert_eq!(h.acted.borrow().len(), usize::from(pressed));
        }
    }

    #[test]
    fn a_lookalike_window_gets_its_own_table_and_its_handle_stays_local() {
        let (mut c, mut brain, h) = background();
        let mut tables = Vec::new();
        for window in [0xA0, 0xA0, 0xB0] {
            *h.tree.borrow_mut() = vec![save(Some(window))];
            assert!(c.capture_once().unwrap());
            while let Some(message) = brain.recv(Duration::ZERO).unwrap() {
                let Incoming::Text(text) = message else { continue };
                let event: Value = serde_json::from_str(&text).unwrap();
                if event["type"] == ev::AX_ELEMENTS {
                    tables.push(event["data"].clone());
                }
            }
        }
        // Reusing the first table would refuse every press in the window now shown.
        assert_eq!([0, 1, 2].map(|i| tables[i]["table"].clone()), ["t1", "t1", "t2"]);
        assert_eq!(tables[1]["unchanged"], true);
        assert!(c.run(&press("t2"), None, &mut None).is_ok());
        assert_eq!(tables[0]["elements"], tables[2]["elements"]);
        assert_eq!(tables[0]["elements"][0].get("window"), None, "never sent");
    }

    struct PrivateState {
        order: Vec<String>,
        observed: Vec<(TargetBinding, [f64; 4], u32)>,
        resets: usize,
        guarded: Vec<(Vec<plan::PlannedEvent>, TargetBinding, u32, u32)>,
        guarded_result: Result<&'static str, String>,
        windows: Vec<privacy::WindowInfo>,
        detached_ime: Option<privacy::WindowInfo>,
        frame_size: [u32; 2],
        bounds: Option<[f64; 4]>,
        verify_ok: bool,
        grab_ok: bool,
        ax_ok: bool,
        last_single_window_captured_at: FrameCaptureTime,
        input_posted_at: std::cell::Cell<Option<Instant>>,
        ax_posted_at: std::cell::Cell<Option<Instant>>,
        last_dispatched_at: std::cell::Cell<Option<Instant>>,
        supports_private_click: bool,
        supports_bound_type: bool,
        post_via_override: Option<&'static str>,
        bind_calls: Vec<(TargetBinding, Mapping, [f64; 2])>,
        bind_results: VecDeque<Result<Option<FakeBoundHandle>, String>>,
    }

    #[derive(Clone)]
    struct FakeBoundHandle {
        caret: [u32; 4],
        valid: std::rc::Rc<std::cell::Cell<bool>>,
        valid_calls: std::rc::Rc<std::cell::Cell<usize>>,
        inserted: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
        insert_at: std::rc::Rc<std::cell::Cell<Option<Instant>>>,
        insert_error: Option<String>,
        dropped: std::rc::Rc<std::cell::Cell<bool>>,
    }

    impl FakeBoundHandle {
        fn new(caret: [u32; 4]) -> Self {
            Self {
                caret,
                valid: std::rc::Rc::new(std::cell::Cell::new(true)),
                valid_calls: std::rc::Rc::new(std::cell::Cell::new(0)),
                inserted: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
                insert_at: Default::default(),
                insert_error: None,
                dropped: std::rc::Rc::new(std::cell::Cell::new(false)),
            }
        }
    }

    struct FakeBoundText(FakeBoundHandle);

    impl crate::backend::BoundText for FakeBoundText {
        fn caret(&self) -> [u32; 4] {
            self.0.caret
        }
        fn valid(&self) -> bool {
            self.0.valid_calls.set(self.0.valid_calls.get() + 1);
            self.0.valid.get()
        }
        fn insert(self: Box<Self>, text: &str) -> Result<Instant, String> {
            self.0.inserted.borrow_mut().push(text.to_string());
            match &self.0.insert_error {
                Some(err) => Err(err.clone()),
                None => {
                    let at = Instant::now();
                    self.0.insert_at.set(Some(at));
                    Ok(at)
                }
            }
        }
    }

    impl Drop for FakeBoundText {
        fn drop(&mut self) {
            self.0.dropped.set(true);
        }
    }

    struct CaptureWrap(
        Box<dyn crate::backend::Capture>,
        std::rc::Rc<std::cell::RefCell<PrivateState>>,
    );

    impl crate::backend::Capture for CaptureWrap {
        fn verify_display(&self) -> Result<(), String> {
            self.1
                .borrow()
                .verify_ok
                .then_some(())
                .ok_or_else(|| "display_changed".into())
        }
        fn displays(&self) -> Vec<DisplayInfo> {
            self.0.displays()
        }
        fn display_bounds(&self, display: u32) -> Option<[f64; 4]> {
            (display == 1).then(|| self.1.borrow().bounds).flatten()
        }
        fn windows(&self) -> Vec<privacy::WindowInfo> {
            let s = self.1.borrow();
            s.windows.iter().chain(&s.detached_ime).cloned().collect()
        }
        fn bound_capture_windows(&self) -> Vec<privacy::WindowInfo> {
            self.1.borrow().windows.clone()
        }
        fn grab(&mut self, display: u32, plan: &privacy::CapturePlan) -> Result<crate::backend::Frame, String> {
            let (ok, [width, height]) = {
                let mut s = self.1.borrow_mut();
                let n = s.order.iter().filter(|e| e.starts_with("grab:")).count() + 1;
                s.order.push(format!("grab:{n}"));
                (s.grab_ok, s.frame_size)
            };
            if !ok {
                return Err("grab failed".into());
            }
            let mut frame = self.0.grab(display, plan)?;
            frame.width = width;
            frame.height = height;
            Ok(frame)
        }
        fn grab_with_time(
            &mut self,
            display: u32,
            plan: &privacy::CapturePlan,
        ) -> Result<(crate::backend::Frame, FrameCaptureTime), String> {
            let frame = self.grab(display, plan)?;
            Ok((frame, self.1.borrow().last_single_window_captured_at))
        }
    }

    struct AxWrap(
        Box<dyn crate::backend::Accessibility>,
        std::rc::Rc<std::cell::RefCell<PrivateState>>,
    );

    impl crate::backend::Accessibility for AxWrap {
        fn supports_bound_type(&self) -> bool {
            self.1.borrow().supports_bound_type
        }
        fn bind_text(
            &mut self,
            target: TargetBinding,
            mapping: Mapping,
            point: [f64; 2],
        ) -> Result<Option<Box<dyn crate::backend::BoundText>>, String> {
            let mut s = self.1.borrow_mut();
            s.bind_calls.push((target, mapping, point));
            match s.bind_results.pop_front() {
                Some(Ok(Some(handle))) => Ok(Some(Box::new(FakeBoundText(handle)))),
                Some(Ok(None)) | None => Ok(None),
                Some(Err(err)) => Err(err),
            }
        }
        fn tree(
            &mut self,
            target: TargetBinding,
            region: [f64; 4],
            frame: [u32; 2],
        ) -> Result<Vec<privacy::AxNode>, String> {
            if !self.1.borrow().ax_ok {
                return Err("ax failed".into());
            }
            self.0.tree(target, region, frame)
        }
        fn act(
            &mut self,
            target: TargetBinding,
            element: &AxElement,
            action: &AxAction,
        ) -> Result<&'static str, String> {
            let out = self.0.act(target, element, action);
            if out.is_ok() {
                let at = Instant::now();
                let s = self.1.borrow();
                s.ax_posted_at.set(Some(at));
                s.last_dispatched_at.set(Some(at));
            }
            out
        }
        fn take_posted_at(&mut self) -> Option<Instant> {
            self.1.borrow().ax_posted_at.take()
        }
    }

    struct InputWrap(
        Box<dyn crate::backend::Input>,
        std::rc::Rc<std::cell::RefCell<PrivateState>>,
    );

    impl crate::backend::Input for InputWrap {
        fn supports_private_click(&self) -> bool {
            self.1.borrow().supports_private_click
        }
        fn observe_private_frame(&mut self, target: TargetBinding, region: [f64; 4], seq: u32) {
            let mut s = self.1.borrow_mut();
            s.order.push(format!("observe:{seq}"));
            s.observed.push((target, region, seq));
        }
        fn reset_private_frames(&mut self) {
            self.1.borrow_mut().resets += 1;
        }
        fn post_native_background(
            &mut self,
            events: &[plan::PlannedEvent],
            target: TargetBinding,
        ) -> Result<&'static str, String> {
            self.1.borrow_mut().order.push("native-window".into());
            self.post(events, Mode::Background, Some(target))
        }
        fn guarded_click(
            &mut self,
            events: &[plan::PlannedEvent],
            target: TargetBinding,
            source: u32,
            latest: u32,
        ) -> Result<&'static str, String> {
            let mut s = self.1.borrow_mut();
            s.guarded.push((events.to_vec(), target, source, latest));
            let out = s.guarded_result.clone();
            if out.is_ok() {
                let at = Instant::now();
                s.input_posted_at.set(Some(at));
                s.last_dispatched_at.set(Some(at));
            }
            out
        }
        fn name(&self) -> &'static str {
            self.0.name()
        }
        fn post(
            &mut self,
            events: &[plan::PlannedEvent],
            mode: Mode,
            target: Option<TargetBinding>,
        ) -> Result<&'static str, String> {
            let via = self.0.post(events, mode, target)?;
            let at = Instant::now();
            let s = self.1.borrow();
            s.input_posted_at.set(Some(at));
            s.last_dispatched_at.set(Some(at));
            Ok(s.post_via_override.unwrap_or(via))
        }
        fn held(&self) -> Vec<String> {
            self.0.held()
        }
        fn release_all(&mut self) -> Result<Vec<String>, String> {
            self.0.release_all()
        }
        fn take_posted_at(&mut self) -> Option<Instant> {
            self.1.borrow().input_posted_at.take()
        }
    }

    fn private_click_client(
        handshake: bool,
    ) -> (
        Client<MemTransport>,
        MemTransport,
        FakeHandles,
        std::rc::Rc<std::cell::RefCell<PrivateState>>,
    ) {
        use std::cell::RefCell;
        use std::rc::Rc;

        let (mut backends, handles) = fakes::backends(Some(APP));
        handles.tree.borrow_mut().push(save(Some(0xA0)));
        let state = Rc::new(RefCell::new(PrivateState {
            order: Vec::new(),
            observed: Vec::new(),
            resets: 0,
            guarded: Vec::new(),
            guarded_result: Ok("pid-events"),
            windows: backends.capture.windows(),
            detached_ime: None,
            frame_size: fakes::FIXTURE_SIZE,
            bounds: backends.capture.display_bounds(1),
            verify_ok: true,
            grab_ok: true,
            ax_ok: true,
            last_single_window_captured_at: FrameCaptureTime::Unsupported,
            input_posted_at: std::cell::Cell::new(None),
            ax_posted_at: std::cell::Cell::new(None),
            last_dispatched_at: std::cell::Cell::new(None),
            supports_private_click: true,
            supports_bound_type: false,
            post_via_override: None,
            bind_calls: Vec::new(),
            bind_results: VecDeque::new(),
        }));
        backends.capture = Box::new(CaptureWrap(backends.capture, state.clone()));
        backends.ax = Box::new(AxWrap(backends.ax, state.clone()));
        backends.input = Box::new(InputWrap(backends.input, state.clone()));

        let mut cfg = ClientConfig::new("stardive-windows/0.1");
        cfg.mode = Mode::Background;
        cfg.owner_token = Some("owner-secret".into());
        cfg.scope = CaptureScope::Private {
            display: 1,
            binding: APP,
            name: "FixtureApp".into(),
        };
        let (end, mut peer) = mem_pair();
        let mut client = Client::new(cfg, end, backends);
        if handshake {
            let server = std::thread::spawn(move || {
                let Some(Incoming::Text(line)) = peer.recv(Duration::from_secs(1)).unwrap() else {
                    panic!("missing session.create");
                };
                let msg: Value = serde_json::from_str(&line).unwrap();
                let nonce = msg["data"]["owner_nonce"].as_str().unwrap();
                let proof = owner::proof("owner-secret", owner::Role::Brain, nonce);
                peer.send_text(encode(
                    ev::SESSION_CREATED,
                    Some("s1"),
                    0.0,
                    1,
                    &json!({"session": "s1", "brain": "test", "owner_proof": proof}),
                ))
                .unwrap();
                peer
            });
            client.start(Duration::from_secs(1)).unwrap();
            peer = server.join().unwrap();
        }
        (client, peer, handles, state)
    }

    fn drain(peer: &mut MemTransport) -> Vec<Value> {
        let mut out = Vec::new();
        while let Some(msg) = peer.recv(Duration::ZERO).unwrap() {
            if let Incoming::Text(text) = msg {
                out.push(serde_json::from_str(&text).unwrap());
            }
        }
        out
    }

    fn send_cmd(client: &mut Client<MemTransport>, peer: &mut MemTransport, cmds: Value) -> Vec<Value> {
        peer.send_text(encode(ev::COMMANDS, Some("s1"), 1.0, 99, &json!({"cmds": cmds})))
            .unwrap();
        client.pump(Duration::from_millis(200)).unwrap();
        drain(peer)
            .into_iter()
            .filter(|m| m["type"] == ev::COMMAND_RESULTS)
            .flat_map(|m| m["data"]["results"].as_array().cloned().unwrap_or_default())
            .collect()
    }

    fn pclick(id: &str, src: u32, latest: u32) -> Value {
        json!({"cmd_id":id,"line":"click 640 400","seq":src,"frame_seq":src,"private_click_seq":latest,"mode":"background"})
    }

    #[test]
    fn private_click_that_ages_in_transit_cannot_be_downgraded() {
        let (mut c, mut peer, h, s) = private_click_client(true);
        c.start_seed_live("Raixis-Qwen").unwrap();
        assert!(c.capture_once().unwrap() && c.capture_once().unwrap());
        drain(&mut peer);
        let plain = |seq| json!({"cmd_id":format!("c{seq}"),"line":"click 640 400","seq":seq,"frame_seq":seq,"mode":"background"});
        let results = send_cmd(&mut c, &mut peer, json!([plain(1), plain(2)]));
        assert_eq!(results[0]["error"], "stale_target");
        assert_eq!(results[1]["ok"], true);
        assert_eq!(h.posted.borrow().len(), 3);
        assert!(s.borrow().guarded.is_empty());
    }

    #[test]
    fn private_click_does_not_span_a_release_or_an_intervening_input() {
        for boundary in ["Listening", "release_input", "press tab", "release all"] {
            let (mut c, mut peer, _, s) = private_click_client(true);
            c.start_seed_live("Raixis-Qwen").unwrap();
            assert!(c.capture_once().unwrap() && c.capture_once().unwrap());
            drain(&mut peer);
            let resets = s.borrow().resets;
            let mut batch = vec![];
            match boundary {
                "Listening" => {
                    peer.send_text(encode(
                        ev::LABEL_UPDATED,
                        Some("s1"),
                        1.0,
                        2,
                        &json!({"label":boundary}),
                    ))
                    .unwrap();
                    c.pump(Duration::from_millis(100)).unwrap();
                }
                "release_input" => assert!(c.release_input().is_empty()),
                line => batch.push(json!({"cmd_id":"change","line":line,"seq":2,"frame_seq":2,"mode":"background"})),
            }
            batch.push(pclick("old", 1, 2));
            let results = send_cmd(&mut c, &mut peer, json!(batch));
            assert_eq!(results.len(), batch.len());
            if results.len() == 2 {
                assert_eq!(results[0]["ok"], true, "{boundary} {results:?}");
            }
            assert_eq!(results.last().unwrap()["error"], "stale_target", "{boundary}");
            assert!(s.borrow().resets > resets && s.borrow().guarded.is_empty());
            assert!(c.capture_once().unwrap());
            assert_eq!(
                send_cmd(&mut c, &mut peer, json!([pclick("mixed", 2, 3)]))[0]["error"],
                "stale_target"
            );
            assert!(c.capture_once().unwrap());
            assert_eq!(
                send_cmd(&mut c, &mut peer, json!([pclick("fresh", 3, 4)]))[0]["ok"],
                true
            );
            assert_eq!(s.borrow().guarded.len(), 1);
        }
    }

    #[test]
    fn private_click_positive_path_observes_before_grab_and_never_replays() {
        let (mut c, mut peer, h, s) = private_click_client(true);
        // Frame 1 before Raixis-Qwen live starts: must not observe private frame.
        assert!(c.capture_once().unwrap());
        assert!(s.borrow().observed.is_empty());

        let resets_before = s.borrow().resets;
        c.start_seed_live("Raixis-Qwen").unwrap();
        assert!(s.borrow().resets > resets_before);
        s.borrow_mut().order.clear();

        assert!(c.capture_once().unwrap()); // seq 2
        assert!(c.capture_once().unwrap()); // seq 3
        drain(&mut peer);

        assert_eq!(s.borrow().order, ["observe:2", "grab:1", "observe:3", "grab:2"]);
        assert_eq!(
            s.borrow().observed,
            [
                (APP, [92.0, 92.0, 816.0, 516.0], 2),
                (APP, [92.0, 92.0, 816.0, 516.0], 3),
            ]
        );

        // Frame 1 predates Raixis-Qwen live, so source=1..latest=3 must fail.
        assert_eq!(
            send_cmd(&mut c, &mut peer, json!([pclick("pre", 1, 3)]))[0]["error"],
            "stale_target"
        );
        assert!(s.borrow().guarded.is_empty() && h.posted.borrow().is_empty());

        // Valid guarded click on unbroken live frames 2 -> 3.
        let r = send_cmd(&mut c, &mut peer, json!([pclick("ok1", 2, 3)]));
        assert_eq!(r[0]["ok"], true, "{r:?}");
        assert_eq!(r[0]["observed"]["via"], "pid-events");
        assert!(h.posted.borrow().is_empty());
        assert_eq!(s.borrow().guarded.len(), 1);
        let (events, target, source, latest) = &s.borrow().guarded[0];
        assert_eq!((*target, *source, *latest), (APP, 2, 3));
        assert!(matches!(
            events.as_slice(),
            [
                plan::PlannedEvent::MouseMove { .. },
                plan::PlannedEvent::MouseDown {
                    button: lines::Button::Left
                },
                plan::PlannedEvent::MouseUp {
                    button: lines::Button::Left
                }
            ]
        ));

        // Once sent, the same sequence cannot replay.
        assert_eq!(
            send_cmd(&mut c, &mut peer, json!([pclick("replay", 2, 3)]))[0]["error"],
            "stale_target"
        );
        assert_eq!(s.borrow().guarded.len(), 1);
        assert!(h.posted.borrow().is_empty());
    }

    #[test]
    fn private_click_requires_verified_handshake_and_active_raixis_qwen() {
        // Without handshake, even Raixis-Qwen never observes or clicks.
        let (mut c, mut peer, h, s) = private_click_client(false);
        c.start_seed_live("Raixis-Qwen").unwrap();
        assert!(c.capture_once().unwrap() && c.capture_once().unwrap());
        assert!(s.borrow().observed.is_empty());
        assert_eq!(
            send_cmd(&mut c, &mut peer, json!([pclick("c1", 1, 2)]))[0]["error"],
            "stale_target"
        );
        assert!(s.borrow().guarded.is_empty() && h.posted.borrow().is_empty());

        // Non-Qwen routes never observe or allow private_click_seq.
        for route in ["Raixis-Realtime", "Raixis-Live", "Seed-Realtime"] {
            let (mut c, mut peer, h, s) = private_click_client(true);
            c.start_seed_live(route).unwrap();
            assert!(c.capture_once().unwrap() && c.capture_once().unwrap());
            assert!(s.borrow().observed.is_empty(), "{route}");
            assert_eq!(
                send_cmd(&mut c, &mut peer, json!([pclick("c1", 1, 2)]))[0]["error"],
                "stale_target"
            );
            assert!(s.borrow().guarded.is_empty() && h.posted.borrow().is_empty());
        }

        // Stopping Raixis-Qwen resets private frames and blocks further private clicks.
        let (mut c, mut peer, _, s) = private_click_client(true);
        c.start_seed_live("Raixis-Qwen").unwrap();
        assert!(c.capture_once().unwrap() && c.capture_once().unwrap());
        let resets = s.borrow().resets;
        c.stop_seed_live().unwrap();
        assert!(s.borrow().resets > resets);
        assert_eq!(
            send_cmd(&mut c, &mut peer, json!([pclick("c1", 1, 2)]))[0]["error"],
            "stale_target"
        );
        assert!(s.borrow().guarded.is_empty());

        // Mutating owner_token after handshake invalidates private_click.
        let (mut c, mut peer, _, s) = private_click_client(true);
        c.start_seed_live("Raixis-Qwen").unwrap();
        assert!(c.capture_once().unwrap() && c.capture_once().unwrap());
        c.cfg.owner_token = Some("other-token".into());
        assert_eq!(
            send_cmd(&mut c, &mut peer, json!([pclick("c1", 1, 2)]))[0]["error"],
            "stale_target"
        );
        assert!(s.borrow().guarded.is_empty());
    }

    #[test]
    fn private_click_resets_on_pause_restart_stop_failure_and_multi_window() {
        // 1. Paused label resets.
        let (mut c, mut peer, _, s) = private_click_client(true);
        c.start_seed_live("Raixis-Qwen").unwrap();
        assert!(c.capture_once().unwrap() && c.capture_once().unwrap());
        let before = s.borrow().resets;
        peer.send_text(encode(
            ev::LABEL_UPDATED,
            Some("s1"),
            1.0,
            2,
            &json!({"label": "Paused"}),
        ))
        .unwrap();
        c.pump(Duration::from_millis(100)).unwrap();
        assert!(s.borrow().resets > before);
        assert_eq!(
            send_cmd(&mut c, &mut peer, json!([pclick("p", 1, 2)]))[0]["error"],
            "stale_target"
        );

        // 2. Restarting Raixis-Qwen resets prior frames.
        let (mut c, mut peer, _, s) = private_click_client(true);
        c.start_seed_live("Raixis-Qwen").unwrap();
        assert!(c.capture_once().unwrap());
        let before = s.borrow().resets;
        c.start_seed_live("Raixis-Qwen").unwrap();
        assert!(s.borrow().resets > before);
        assert!(c.capture_once().unwrap());
        assert_eq!(
            send_cmd(&mut c, &mut peer, json!([pclick("r", 1, 2)]))[0]["error"],
            "stale_target"
        );

        // 3. Grab failure resets observed frame.
        let (mut c, mut peer, _, s) = private_click_client(true);
        c.start_seed_live("Raixis-Qwen").unwrap();
        assert!(c.capture_once().unwrap());
        s.borrow_mut().grab_ok = false;
        let before = s.borrow().resets;
        assert!(c.capture_once().is_err());
        assert!(s.borrow().resets > before);
        s.borrow_mut().grab_ok = true;
        assert!(c.capture_once().unwrap());
        assert_eq!(
            send_cmd(&mut c, &mut peer, json!([pclick("f", 1, 2)]))[0]["error"],
            "stale_target"
        );

        // 4. Multi-window (cross-window) resets and refuses to observe.
        let (mut c, mut peer, _, s) = private_click_client(true);
        c.start_seed_live("Raixis-Qwen").unwrap();
        assert!(c.capture_once().unwrap());
        s.borrow_mut().windows.push(privacy::WindowInfo {
            owner: APP,
            rect: [950.0, 100.0, 200.0, 200.0],
            on_screen: true,
        });
        let (before, obs_before) = (s.borrow().resets, s.borrow().observed.len());
        assert!(c.capture_once().unwrap());
        assert!(s.borrow().resets > before && s.borrow().observed.len() == obs_before);
        assert_eq!(
            send_cmd(&mut c, &mut peer, json!([pclick("m", 1, 2)]))[0]["error"],
            "stale_target"
        );

        // 5. Window move resets old region, then consecutive frames at new region succeed.
        let (mut c, mut peer, _, s) = private_click_client(true);
        c.start_seed_live("Raixis-Qwen").unwrap();
        assert!(c.capture_once().unwrap());
        s.borrow_mut().windows[0].rect = [120.0, 110.0, 800.0, 500.0];
        let before = s.borrow().resets;
        assert!(c.capture_once().unwrap());
        assert!(s.borrow().resets > before);
        assert!(c.capture_once().unwrap());
        let r = send_cmd(&mut c, &mut peer, json!([pclick("old", 1, 3), pclick("new", 2, 3)]));
        assert_eq!(
            (r[0]["error"].as_str(), r[1]["ok"].as_bool()),
            (Some("stale_target"), Some(true))
        );
        assert_eq!(s.borrow().guarded.len(), 1);
    }

    #[test]
    fn private_click_rejects_bad_lines_seq_mixed_fields_and_evicted_source() {
        let (mut c, mut peer, h, s) = private_click_client(true);
        c.start_seed_live("Raixis-Qwen").unwrap();
        for _ in 0..3 {
            assert!(c.capture_once().unwrap());
        }
        drain(&mut peer);

        let bad_cmds = vec![
            json!({"cmd_id":"v1","line":"click 640 400","seq":1,"frame_seq":1,"private_click_seq":null,"mode":"background"}),
            json!({"cmd_id":"v2","line":"click 640 400","seq":1,"frame_seq":1,"private_click_seq":false,"mode":"background"}),
            json!({"cmd_id":"v3","line":"click 640 400","seq":1,"frame_seq":1,"private_click_seq":true,"mode":"background"}),
            json!({"cmd_id":"v4","line":"click 640 400","seq":1,"frame_seq":1,"private_click_seq":0,"mode":"background"}),
            json!({"cmd_id":"v5","line":"click 640 400","seq":1,"frame_seq":1,"private_click_seq":-1,"mode":"background"}),
            json!({"cmd_id":"v6","line":"click 640 400","seq":1,"frame_seq":1,"private_click_seq":"3","mode":"background"}),
            json!({"cmd_id":"v7","line":"click 640 400","seq":1,"frame_seq":1,"private_click_seq":3.0,"mode":"background"}),
            json!({"cmd_id":"v8","line":"click 640 400","seq":1,"frame_seq":1,"private_click_seq":4294967296_u64,"mode":"background"}),
            json!({"cmd_id":"m1","line":"click 640 400","seq":1,"frame_seq":1,"private_click_seq":3,"mode":"background","single_window":true}),
            json!({"cmd_id":"m2","line":"click 640 400","seq":1,"frame_seq":1,"private_click_seq":3,"mode":"background","element":{"table":"t1","n":1}}),
            json!({"cmd_id":"m3","line":"click 640 400","seq":1,"frame_seq":1,"private_click_seq":3,"mode":"background","target":{"x":640,"y":400,"display":1}}),
            json!({"cmd_id":"m4","line":"click 640 400","seq":1,"frame_seq":1,"private_click_seq":3,"mode":"background","open_folder":{"table":"t1","n":1}}),
            json!({"cmd_id":"m5","line":"click 640 400","seq":1,"frame_seq":1,"private_click_seq":3,"mode":"background","after_click":"c0"}),
            json!({"cmd_id":"m6","line":"click 640 400","seq":1,"frame_seq":1,"private_click_seq":3,"mode":"background","confirm_handoff":true}),
            json!({"cmd_id":"m7","line":"click 640 400","seq":1,"frame_seq":1,"private_click_seq":3,"mode":"background","confirm_token":"cfm_test"}),
            json!({"cmd_id":"s1","line":"click 640 400","frame_seq":1,"private_click_seq":3,"mode":"background"}),
            json!({"cmd_id":"s2","line":"click 640 400","seq":1,"private_click_seq":3,"mode":"background"}),
            json!({"cmd_id":"s3","line":"click 640 400","seq":0,"frame_seq":0,"private_click_seq":3,"mode":"background"}),
            json!({"cmd_id":"s4","line":"click 640 400","seq":1,"frame_seq":2,"private_click_seq":3,"mode":"background"}),
            json!({"cmd_id":"s5","line":"click 640 400","seq":3,"frame_seq":3,"private_click_seq":3,"mode":"background"}),
            json!({"cmd_id":"s6","line":"click 640 400","seq":2,"frame_seq":2,"private_click_seq":1,"mode":"background"}),
            json!({"cmd_id":"s7","line":"click 640 400","seq":1,"frame_seq":1,"private_click_seq":2,"mode":"background"}),
            json!({"cmd_id":"s8","line":"click 640 400","seq":1,"frame_seq":1,"private_click_seq":4,"mode":"background"}),
            json!({"cmd_id":"l1","line":"click 640 400 left","seq":1,"frame_seq":1,"private_click_seq":3,"mode":"background"}),
            json!({"cmd_id":"l2","line":"click 640 400 x1","seq":1,"frame_seq":1,"private_click_seq":3,"mode":"background"}),
            json!({"cmd_id":"l3","line":"click 640 400 x2","seq":1,"frame_seq":1,"private_click_seq":3,"mode":"background"}),
            json!({"cmd_id":"l4","line":"click 640 400 right","seq":1,"frame_seq":1,"private_click_seq":3,"mode":"background"}),
            json!({"cmd_id":"l5","line":"click 640, 400","seq":1,"frame_seq":1,"private_click_seq":3,"mode":"background"}),
            json!({"cmd_id":"l6","line":"click 640  400","seq":1,"frame_seq":1,"private_click_seq":3,"mode":"background"}),
            json!({"cmd_id":"l7","line":"CLICK 640 400","seq":1,"frame_seq":1,"private_click_seq":3,"mode":"background"}),
            json!({"cmd_id":"l8","line":" click 640 400","seq":1,"frame_seq":1,"private_click_seq":3,"mode":"background"}),
            json!({"cmd_id":"l9","line":"click 640 400 ","seq":1,"frame_seq":1,"private_click_seq":3,"mode":"background"}),
            json!({"cmd_id":"l10","line":"click 640.0 400","seq":1,"frame_seq":1,"private_click_seq":3,"mode":"background"}),
            json!({"cmd_id":"l11","line":"click 0640 400","seq":1,"frame_seq":1,"private_click_seq":3,"mode":"background"}),
            json!({"cmd_id":"l12","line":"double 640 400","seq":1,"frame_seq":1,"private_click_seq":3,"mode":"background"}),
            json!({"cmd_id":"l13","line":"move 640 400","seq":1,"frame_seq":1,"private_click_seq":3,"mode":"background"}),
            json!({"cmd_id":"l14","line":"wait 10000","seq":1,"frame_seq":1,"private_click_seq":3,"mode":"background"}),
            json!({"cmd_id":"l15","line":"say \"hi\"","seq":1,"frame_seq":1,"private_click_seq":3,"mode":"background"}),
            json!({"cmd_id":"d1","line":"click 640 400","seq":1,"frame_seq":1,"private_click_seq":3}),
            json!({"cmd_id":"d2","line":"click 640 400","seq":1,"frame_seq":1,"private_click_seq":3,"mode":"drive"}),
            json!({"cmd_id":"b1","line":"click 2000 400","seq":1,"frame_seq":1,"private_click_seq":3,"mode":"background"}),
            json!({"cmd_id":"b2","line":"click 1 1","seq":1,"frame_seq":1,"private_click_seq":3,"mode":"background"}),
        ];
        let results = send_cmd(&mut c, &mut peer, json!(bad_cmds));
        assert_eq!(results.len(), bad_cmds.len());
        for res in &results {
            assert_eq!(
                (res["ok"].as_bool(), res["error"].as_str()),
                (Some(false), Some("stale_target")),
                "{res}"
            );
        }
        assert!(s.borrow().guarded.is_empty() && h.posted.borrow().is_empty());

        for _ in 0..KEEP_FRAMES {
            assert!(c.capture_once().unwrap());
        }
        drain(&mut peer);
        let latest = c.seq;
        assert_eq!(
            send_cmd(&mut c, &mut peer, json!([pclick("evicted", 1, latest)]))[0]["error"],
            "stale_target"
        );
        assert!(s.borrow().guarded.is_empty());
    }

    #[test]
    fn private_click_rechecks_layout_ax_truncation_held_stop_and_never_falls_back() {
        // Live layout moved or display-clamped edge shift changed keep rect.
        for (before, after) in [
            ([100.0, 100.0, 800.0, 500.0], [105.0, 100.0, 800.0, 500.0]),
            ([0.0, 0.0, 400.0, 300.0], [4.0, 4.0, 396.0, 296.0]),
        ] {
            let (mut c, mut peer, h, s) = private_click_client(true);
            s.borrow_mut().windows[0].rect = before;
            c.start_seed_live("Raixis-Qwen").unwrap();
            assert!(c.capture_once().unwrap() && c.capture_once().unwrap());
            s.borrow_mut().windows[0].rect = after;
            assert_eq!(
                send_cmd(&mut c, &mut peer, json!([pclick("mv", 1, 2)]))[0]["error"],
                "stale_target"
            );
            assert!(s.borrow().guarded.is_empty() && h.posted.borrow().is_empty());
        }

        // AX intermediate flicker (A -> B -> A) and live AX mutation before click.
        let (mut c, mut peer, h, s) = private_click_client(true);
        c.start_seed_live("Raixis-Qwen").unwrap();
        assert!(c.capture_once().unwrap());
        h.tree.borrow_mut()[0].rect[0] = 610;
        assert!(c.capture_once().unwrap());
        h.tree.borrow_mut()[0].rect[0] = 600;
        assert!(c.capture_once().unwrap());
        assert_eq!(
            send_cmd(&mut c, &mut peer, json!([pclick("flk", 1, 3)]))[0]["error"],
            "stale_target"
        );
        assert!(s.borrow().guarded.is_empty());

        let (mut c, mut peer, h, s) = private_click_client(true);
        c.start_seed_live("Raixis-Qwen").unwrap();
        assert!(c.capture_once().unwrap() && c.capture_once().unwrap());
        h.tree.borrow_mut()[0].title = Some("Delete".into());
        assert_eq!(
            send_cmd(&mut c, &mut peer, json!([pclick("ax", 1, 2)]))[0]["error"],
            "stale_target"
        );
        assert!(s.borrow().guarded.is_empty());

        // Truncated AX disqualifies private click both during capture and on live re-read,
        // and SentTable tracks truncation changes even when the 150 kept rows are identical.
        let many = |n: usize| -> Vec<privacy::AxNode> {
            (0..n)
                .map(|i| privacy::AxNode {
                    rect: [(i % 20) as i64 * 10, (i / 20) as i64 * 10, 8, 8],
                    ..save(Some(0xA0))
                })
                .collect()
        };
        let (mut c, mut peer, h, s) = private_click_client(true);
        *h.tree.borrow_mut() = many(privacy::MAX_ELEMENTS + 1);
        c.start_seed_live("Raixis-Qwen").unwrap();
        assert!(c.capture_once().unwrap() && c.capture_once().unwrap());
        assert_eq!(
            send_cmd(&mut c, &mut peer, json!([pclick("t1", 1, 2)]))[0]["error"],
            "stale_target"
        );
        *h.tree.borrow_mut() = many(privacy::MAX_ELEMENTS);
        assert!(c.capture_once().unwrap() && c.capture_once().unwrap()); // seq 3, 4 non-truncated
        assert_eq!(send_cmd(&mut c, &mut peer, json!([pclick("t2", 3, 4)]))[0]["ok"], true);
        assert_eq!(s.borrow().guarded.len(), 1);
        assert!(c.capture_once().unwrap() && c.capture_once().unwrap()); // seq 5, 6 non-truncated
        *h.tree.borrow_mut() = many(privacy::MAX_ELEMENTS + 1);
        assert_eq!(
            send_cmd(&mut c, &mut peer, json!([pclick("t3", 5, 6)]))[0]["error"],
            "stale_target"
        );
        assert_eq!(s.borrow().guarded.len(), 1);

        // Held key, PID reuse, frame size change, verify/bounds/ax failure all reject.
        let (mut c, mut peer, h, s) = private_click_client(true);
        c.start_seed_live("Raixis-Qwen").unwrap();
        assert!(c.capture_once().unwrap() && c.capture_once().unwrap());
        h.held
            .borrow_mut()
            .apply(&plan::PlannedEvent::KeyDown { key: "shift".into() });
        assert_eq!(
            send_cmd(&mut c, &mut peer, json!([pclick("held", 1, 2)]))[0]["error"],
            "stale_target"
        );
        h.held.borrow_mut().clear();
        h.alive.borrow_mut().insert(APP.pid, 999);
        assert_eq!(
            send_cmd(&mut c, &mut peer, json!([pclick("pid", 1, 2)]))[0]["error"],
            "stale_target"
        );
        assert!(s.borrow().guarded.is_empty() && h.posted.borrow().is_empty());

        for kind in ["size", "verify", "bounds", "ax"] {
            let (mut c, mut peer, h, s) = private_click_client(true);
            c.start_seed_live("Raixis-Qwen").unwrap();
            assert!(c.capture_once().unwrap());
            if kind == "size" {
                s.borrow_mut().frame_size = [640, 400];
            }
            assert!(c.capture_once().unwrap());
            match kind {
                "verify" => s.borrow_mut().verify_ok = false,
                "bounds" => s.borrow_mut().bounds = None,
                "ax" => s.borrow_mut().ax_ok = false,
                _ => {}
            }
            assert_eq!(
                send_cmd(&mut c, &mut peer, json!([pclick(kind, 1, 2)]))[0]["error"],
                "stale_target",
                "{kind}"
            );
            assert!(s.borrow().guarded.is_empty() && h.posted.borrow().is_empty());
        }

        // Esc twice during live AX re-read stops without posting or duplicating CommandResult.
        let (mut c, mut peer, h, s) = private_click_client(true);
        c.start_seed_live("Raixis-Qwen").unwrap();
        assert!(c.capture_once().unwrap() && c.capture_once().unwrap());
        drain(&mut peer);
        let reads = h.ax_reads.clone();
        let mut esc = vec![
            safety::UserEvent {
                kind: safety::UserEventKind::KeyDown { escape: true },
                tag: 0,
                t: 1.0,
            },
            safety::UserEvent {
                kind: safety::UserEventKind::KeyDown { escape: true },
                tag: 0,
                t: 1.1,
            },
        ];
        c.set_user_monitor(Box::new(move || {
            if reads.borrow().len() >= 3 {
                std::mem::take(&mut esc)
            } else {
                vec![]
            }
        }));
        let plain = json!({"cmd_id":"stop2","line":"click 640 400","seq":2,"frame_seq":2,"mode":"background"});
        peer.send_text(encode(
            ev::COMMANDS,
            Some("s1"),
            1.0,
            5,
            &json!({"cmds":[pclick("stop1", 1, 2), plain]}),
        ))
        .unwrap();
        c.pump(Duration::from_millis(200)).unwrap();
        let wire = drain(&mut peer);
        assert!(c.stopped() && s.borrow().guarded.is_empty() && h.posted.borrow().is_empty());
        assert!(
            wire.iter()
                .any(|m| m["type"] == ev::INPUT_NACK && m["data"]["scope"] == "escape")
        );
        let results: Vec<Value> = wire
            .iter()
            .filter(|m| m["type"] == ev::COMMAND_RESULTS)
            .flat_map(|m| m["data"]["results"].as_array().cloned().unwrap_or_default())
            .collect();
        assert_eq!(results.len(), 2, "{results:?}");

        // Backend error never falls back to post, and ordinary click keeps using Input::post.
        let (mut c, mut peer, h, s) = private_click_client(true);
        c.start_seed_live("Raixis-Qwen").unwrap();
        assert!(c.capture_once().unwrap() && c.capture_once().unwrap());
        s.borrow_mut().guarded_result = Err("off_target_window".into());
        let r = send_cmd(&mut c, &mut peer, json!([pclick("err1", 1, 2)]));
        assert_eq!(
            (r[0]["ok"].as_bool(), r[0]["error"].as_str()),
            (Some(false), Some("off_target_window"))
        );
        assert_eq!(
            (
                s.borrow().guarded.len(),
                h.posted.borrow().len(),
                c.refusal_hints().count()
            ),
            (1, 0, 1)
        );
        let plain = json!({"cmd_id":"plain","line":"click 640 400","seq":2,"frame_seq":2,"mode":"background"});
        assert_eq!(send_cmd(&mut c, &mut peer, json!([plain]))[0]["ok"], true);
        assert_eq!((s.borrow().guarded.len(), h.posted.borrow().len()), (1, 3));
    }

    fn last_frame_meta(peer: &mut MemTransport) -> Value {
        drain(peer)
            .into_iter()
            .rfind(|m| m["type"] == ev::FRAME_META)
            .expect("missing media.frame.meta")["data"]
            .clone()
    }

    #[test]
    fn single_window_captured_at_bounds_conservative_time_and_rejects_invalid() {
        let started = Instant::now();
        let grab_started = started + Duration::from_millis(200);
        let post_grab = started + Duration::from_millis(210);

        assert_eq!(
            single_window_captured_at(
                started,
                grab_started,
                post_grab,
                FrameCaptureTime::Known(started + Duration::from_millis(100)),
            ),
            0.1
        );
        assert_eq!(
            single_window_captured_at(
                started,
                grab_started,
                post_grab,
                FrameCaptureTime::Known(started + Duration::from_millis(205)),
            ),
            0.2
        );
        assert_eq!(
            single_window_captured_at(started, grab_started, post_grab, FrameCaptureTime::Unsupported),
            0.2
        );
        assert_eq!(
            single_window_captured_at(started, grab_started, post_grab, FrameCaptureTime::Unavailable),
            0.0
        );
        assert_eq!(
            single_window_captured_at(
                started,
                grab_started,
                post_grab,
                FrameCaptureTime::Known(post_grab + Duration::from_millis(1)),
            ),
            0.0
        );
        if let Some(before_session) = started.checked_sub(Duration::from_millis(50)) {
            assert_eq!(
                single_window_captured_at(
                    started,
                    grab_started,
                    post_grab,
                    FrameCaptureTime::Known(before_session)
                ),
                0.0
            );
        }
    }

    #[test]
    fn single_window_wgc_capture_time_bounds_meta_captured_and_preserves_other_modes() {
        let (mut c, mut peer, _, s) = private_click_client(true);
        let started = Instant::now() - Duration::from_secs(1);
        c.started = started;
        c.start_seed_live("Raixis-Qwen").unwrap();

        let stale = started + Duration::from_millis(100);
        s.borrow_mut().last_single_window_captured_at = FrameCaptureTime::Known(stale);
        assert!(c.capture_once().unwrap());
        assert_eq!(last_frame_meta(&mut peer)["captured"].as_f64().unwrap(), 0.1);

        let click = json!({"cmd_id":"c1","line":"click 640 400","seq":1,"frame_seq":1,"mode":"background"});
        let res = send_cmd(&mut c, &mut peer, json!([click]));
        assert_eq!(res[0]["ok"], true);
        let cmd_at = res[0]["at"].as_f64().unwrap();
        assert!(cmd_at >= 1.0, "{cmd_at}");

        // Stale frame and repeated empty-pool reuse keep the same pre-input timestamp.
        assert!(c.capture_once().unwrap());
        let stale_cap = last_frame_meta(&mut peer)["captured"].as_f64().unwrap();
        assert!(c.capture_once().unwrap());
        let reused_cap = last_frame_meta(&mut peer)["captured"].as_f64().unwrap();
        assert_eq!((stale_cap, reused_cap), (0.1, 0.1));
        assert!(reused_cap <= cmd_at);

        // Fresh post-input frame is not falsely rejected.
        let fresh = Instant::now();
        s.borrow_mut().last_single_window_captured_at = FrameCaptureTime::Known(fresh);
        assert!(c.capture_once().unwrap());
        let fresh_cap = last_frame_meta(&mut peer)["captured"].as_f64().unwrap();
        assert!(fresh_cap > cmd_at, "{fresh_cap} > {cmd_at}");

        // Unavailable or future timestamps never masquerade as fresh frames.
        for bad in [
            FrameCaptureTime::Unavailable,
            FrameCaptureTime::Known(Instant::now() + Duration::from_secs(60)),
        ] {
            s.borrow_mut().last_single_window_captured_at = bad;
            assert!(c.capture_once().unwrap());
            assert_eq!(last_frame_meta(&mut peer)["captured"].as_f64().unwrap(), 0.0);
            assert_eq!(c.last_frame_captured_at(), None);
        }

        // Unsupported backend and multi-window plans keep the pre-grab timestamp.
        s.borrow_mut().last_single_window_captured_at = FrameCaptureTime::Unsupported;
        assert!(c.capture_once().unwrap());
        assert!(last_frame_meta(&mut peer)["captured"].as_f64().unwrap() >= cmd_at);

        s.borrow_mut().last_single_window_captured_at = FrameCaptureTime::Unavailable;
        s.borrow_mut().windows.push(privacy::WindowInfo {
            owner: APP,
            rect: [950.0, 100.0, 200.0, 200.0],
            on_screen: true,
        });
        assert!(c.capture_once().unwrap());
        assert!(last_frame_meta(&mut peer)["captured"].as_f64().unwrap() >= cmd_at);

        // Non-negotiated, non-Qwen live, and ordinary sessions keep pre-grab timestamps.
        for (handshake, route) in [
            (false, Some("Raixis-Qwen")),
            (true, Some("Raixis-Realtime")),
            (true, None),
        ] {
            let (mut c2, mut peer2, _, s2) = private_click_client(handshake);
            c2.started = Instant::now() - Duration::from_secs(1);
            if let Some(r) = route {
                c2.start_seed_live(r).unwrap();
            }
            s2.borrow_mut().last_single_window_captured_at = FrameCaptureTime::Unavailable;
            assert!(c2.capture_once().unwrap());
            let cap2 = last_frame_meta(&mut peer2)["captured"].as_f64().unwrap();
            assert!(cap2 >= 1.0, "handshake={handshake} route={route:?} cap={cap2}");
        }
    }

    #[test]
    fn command_ack_at_uses_posted_instant_within_bounds_and_falls_back() {
        let started = Instant::now();
        let pre_run = started + Duration::from_millis(100);
        let validation_frame = started + Duration::from_millis(120);
        let posted = started + Duration::from_millis(130);
        let in_action_repaint = started + Duration::from_millis(145);
        let post_run = started + Duration::from_millis(160);

        // Validation-phase frame <= at < in-action repaint < post_run.
        for ack in [
            command_ack_at(started, pre_run, post_run, Some(posted), None),
            command_ack_at(started, pre_run, post_run, None, Some(posted)),
        ] {
            let val_cap =
                single_window_captured_at(started, post_run, post_run, FrameCaptureTime::Known(validation_frame));
            let repaint_cap =
                single_window_captured_at(started, post_run, post_run, FrameCaptureTime::Known(in_action_repaint));
            assert_eq!(ack, 0.13);
            assert!(val_cap <= ack && repaint_cap > ack);
        }
        assert_eq!(command_ack_at(started, pre_run, post_run, None, None), 0.16);
        assert_eq!(
            command_ack_at(
                started,
                pre_run,
                post_run,
                Some(started + Duration::from_millis(99)),
                None
            ),
            0.16
        );
        assert_eq!(
            command_ack_at(
                started,
                pre_run,
                post_run,
                None,
                Some(post_run + Duration::from_millis(1))
            ),
            0.16
        );
        assert_eq!(
            command_ack_at(started, pre_run, post_run, Some(posted), Some(posted)),
            0.16
        );
    }

    #[test]
    fn command_ack_at_tracks_dispatch_instant_for_active_private_qwen_only() {
        let (mut c, mut peer, _, s) = private_click_client(true);
        c.started = Instant::now() - Duration::from_secs(1);
        c.start_seed_live("Raixis-Qwen").unwrap();
        assert!(c.capture_once().unwrap() && c.capture_once().unwrap());
        drain(&mut peer);

        // Active Raixis-Qwen: UIA act, plain post, and guarded_click report the exact posted instant.
        for cmd in [
            json!({"cmd_id":"ax1","line":"press #1","frame_seq":2,"mode":"background","element":{"table":"t1","n":1}}),
            json!({"cmd_id":"post1","line":"click 640 400","seq":2,"frame_seq":2,"mode":"background"}),
            pclick("g1", 3, 4),
        ] {
            if cmd["cmd_id"] == "g1" {
                assert!(c.capture_once().unwrap() && c.capture_once().unwrap());
                drain(&mut peer);
            }
            s.borrow().last_dispatched_at.set(None);
            let res = send_cmd(&mut c, &mut peer, json!([cmd]));
            assert_eq!(res[0]["ok"], true, "{res:?}");
            let expected = s
                .borrow()
                .last_dispatched_at
                .get()
                .unwrap()
                .saturating_duration_since(c.started)
                .as_secs_f64();
            assert_eq!(res[0]["at"].as_f64().unwrap(), expected);
            assert!(s.borrow().input_posted_at.get().is_none() && s.borrow().ax_posted_at.get().is_none());
        }

        // Pre-existing posted_at never leaks into a noop or failed command.
        let stale = c.started + Duration::from_millis(50);
        s.borrow().input_posted_at.set(Some(stale));
        let noop = send_cmd(&mut c, &mut peer, json!([{"cmd_id":"n1","line":"say \"ok\""}]));
        assert_eq!(noop[0]["ok"], true);
        assert!(noop[0]["at"].as_f64().unwrap() >= 1.0);
        assert!(s.borrow().input_posted_at.get().is_none());

        s.borrow_mut().guarded_result = Err("off_target_window".into());
        assert!(c.capture_once().unwrap() && c.capture_once().unwrap());
        drain(&mut peer);
        s.borrow().input_posted_at.set(Some(stale));
        let fail_seq = c.seq;
        let failed = send_cmd(&mut c, &mut peer, json!([pclick("fail1", fail_seq - 1, fail_seq)]));
        assert_eq!(failed[0]["ok"], false);
        assert!(failed[0]["at"].as_f64().unwrap() >= 1.0);
        assert!(s.borrow().input_posted_at.get().is_none());

        // Non-target scopes (no handshake, non-Qwen live, ordinary session) ignore posted_at and drain it.
        for (handshake, route) in [
            (false, Some("Raixis-Qwen")),
            (true, Some("Raixis-Realtime")),
            (true, None),
        ] {
            let (mut c2, mut peer2, _, s2) = private_click_client(handshake);
            c2.started = Instant::now() - Duration::from_secs(1);
            if let Some(r) = route {
                c2.start_seed_live(r).unwrap();
            }
            assert!(c2.capture_once().unwrap());
            drain(&mut peer2);
            let res2 = send_cmd(
                &mut c2,
                &mut peer2,
                json!([{"cmd_id":"other1","line":"press #1","frame_seq":1,"mode":"background","element":{"table":"t1","n":1}}]),
            );
            assert_eq!(res2[0]["ok"], true);
            let dispatched = s2
                .borrow()
                .last_dispatched_at
                .get()
                .unwrap()
                .saturating_duration_since(c2.started)
                .as_secs_f64();
            assert!(res2[0]["at"].as_f64().unwrap() >= dispatched);
            assert!(s2.borrow().ax_posted_at.get().is_none());
        }
    }

    fn btype(id: &str, text: &str, seq: u32, after_click: &str) -> Value {
        json!({"cmd_id":id,"line":format!("type \"{text}\""),"mode":"background","seq":seq,"frame_seq":seq,"after_click":after_click})
    }

    fn bare_type(id: &str, text: &str, seq: u32) -> Value {
        json!({"cmd_id":id,"line":format!("type \"{text}\""),"mode":"background","seq":seq,"frame_seq":seq})
    }

    fn plain_click(id: &str, seq: u32) -> Value {
        json!({"cmd_id":id,"line":"click 640 400","seq":seq,"frame_seq":seq,"mode":"background"})
    }

    fn posted_unicode(h: &FakeHandles) -> usize {
        h.posted
            .borrow()
            .iter()
            .filter(|(_, e)| matches!(e, plan::PlannedEvent::Unicode { .. }))
            .count()
    }

    fn bound_type_client() -> (
        Client<MemTransport>,
        MemTransport,
        FakeHandles,
        std::rc::Rc<std::cell::RefCell<PrivateState>>,
    ) {
        let (mut c, mut peer, h, s) = private_click_client(true);
        s.borrow_mut().supports_bound_type = true;
        c.start_seed_live("Raixis-Qwen").unwrap();
        assert!(c.capture_once().unwrap());
        drain(&mut peer);
        (c, peer, h, s)
    }

    fn bind_at_seq1() -> (
        Client<MemTransport>,
        MemTransport,
        FakeHandles,
        std::rc::Rc<std::cell::RefCell<PrivateState>>,
        FakeBoundHandle,
    ) {
        let (mut c, mut peer, h, s) = bound_type_client();
        let handle = FakeBoundHandle::new([100, 100, 2, 20]);
        s.borrow_mut().bind_results.push_back(Ok(Some(handle.clone())));
        assert_eq!(
            send_cmd(&mut c, &mut peer, json!([plain_click("c1", 1)]))[0]["observed"]["text_target"],
            "bound"
        );
        drain(&mut peer);
        (c, peer, h, s, handle)
    }

    #[test]
    fn bound_capture_uses_the_same_window_filter_for_frames_and_click_rechecks() {
        let (mut c, mut peer, _, s) = bound_type_client();
        let bounds = s.borrow().bounds.unwrap();
        let before = c.capture_plan(bounds).unwrap();
        s.borrow_mut().detached_ime = Some(privacy::WindowInfo {
            owner: APP,
            rect: [950.0, 620.0, 160.0, 40.0],
            on_screen: true,
        });
        assert_eq!(c.capture_plan(bounds).unwrap(), before);
        assert!(c.capture_once().unwrap());
        assert_eq!(s.borrow().observed.len(), 2);
        let result = send_cmd(&mut c, &mut peer, json!([plain_click("live", 2)]));
        assert_eq!(result[0]["ok"], true);
        assert_eq!(s.borrow().bind_calls.len(), 1);
        c.stop_seed_live().unwrap();
        assert_eq!(c.capture_plan(bounds).unwrap().windows, Some(2));
        c.start_seed_live("Raixis-Realtime").unwrap();
        assert_eq!(c.capture_plan(bounds).unwrap().windows, Some(2));
    }

    #[test]
    fn bound_live_input_keeps_current_frame_clicks_on_the_native_window() {
        let (mut c, mut peer, h, s) = bound_type_client();
        s.borrow_mut().order.clear();
        let result = send_cmd(&mut c, &mut peer, json!([plain_click("live", 1)]));
        assert_eq!(result[0]["ok"], true);
        assert_eq!(s.borrow().order, ["native-window"]);
        assert_eq!(s.borrow().bind_calls.len(), 1);
        assert_eq!(h.posted.borrow().len(), 3);

        c.stop_seed_live().unwrap();
        drain(&mut peer);
        s.borrow_mut().order.clear();
        s.borrow_mut().post_via_override = Some("hid-events");
        let other = send_cmd(&mut c, &mut peer, json!([plain_click("ordinary", 1)]));
        assert_eq!(other[0]["observed"]["via"], "hid-events");
        assert!(s.borrow().order.is_empty());
        assert_eq!(s.borrow().bind_calls.len(), 1);
    }

    #[test]
    fn bound_type_negotiation_and_positive_wire_at_paths() {
        let check_cap = |mutator: &dyn Fn(&mut ClientConfig, &mut PrivateState), want: bool| {
            let (mut c, mut peer, _, s) = private_click_client(false);
            s.borrow_mut().supports_bound_type = true;
            mutator(&mut c.cfg, &mut s.borrow_mut());
            let tok = c.cfg.owner_token.clone();
            let server = std::thread::spawn(move || {
                let Some(Incoming::Text(line)) = peer.recv(Duration::from_secs(1)).unwrap() else {
                    panic!("missing session.create");
                };
                let msg: Value = serde_json::from_str(&line).unwrap();
                let mut created = json!({"session": "s1", "brain": "test"});
                if let (Some(t), Some(n)) = (tok.as_deref(), msg["data"]["owner_nonce"].as_str()) {
                    created["owner_proof"] = json!(owner::proof(t, owner::Role::Brain, n));
                }
                peer.send_text(encode(ev::SESSION_CREATED, Some("s1"), 0.0, 1, &created))
                    .unwrap();
                msg["data"].clone()
            });
            c.start(Duration::from_secs(1)).unwrap();
            let create = server.join().unwrap();
            let caps = create["capabilities"].as_array().unwrap();
            assert_eq!(caps.contains(&json!("input.bound_type")), want);
            if want {
                assert!(caps.contains(&json!("input.private_click")) && create.get("capture") == Some(&json!("app")));
            }
        };
        check_cap(&|_, _| {}, true);
        check_cap(&|_, s| s.supports_bound_type = false, false);
        check_cap(&|_, s| s.supports_private_click = false, false);
        check_cap(&|c, _| c.platform = Some("linux".into()), false);
        check_cap(&|c, _| c.owner_token = None, false);
        check_cap(&|c, _| c.owner_token = Some(" ".into()), false);
        check_cap(&|c, _| c.scope = CaptureScope::FullScreen { display: 1 }, false);
        check_cap(&|c, _| c.mode = Mode::Drive, false);

        // Unverified handshake or non-Qwen route never binds and refuses after_click.
        for (handshake, route) in [
            (false, Some("Raixis-Qwen")),
            (true, None),
            (true, Some("Raixis-Realtime")),
        ] {
            let (mut c, mut peer, h, s) = private_click_client(handshake);
            s.borrow_mut().supports_bound_type = true;
            if let Some(r) = route {
                c.start_seed_live(r).unwrap();
            }
            assert!(c.capture_once().unwrap());
            s.borrow_mut()
                .bind_results
                .push_back(Ok(Some(FakeBoundHandle::new([130, 62, 2, 24]))));
            assert_eq!(
                send_cmd(&mut c, &mut peer, json!([plain_click("c1", 1)]))[0]["observed"],
                json!({"via": "pid-events", "screen_x": "500", "screen_y": "350"})
            );
            assert!(s.borrow().bind_calls.is_empty());
            assert!(c.capture_once().unwrap());
            assert_eq!(
                send_cmd(&mut c, &mut peer, json!([btype("t1", "hi", 2, "c1")]))[0]["error"],
                "focus_unverified"
            );
            assert_eq!(h.posted.borrow().len(), 3);
        }

        // Positive plain click -> multi-frame chain -> latest-seq after_click + wire CommandResult.at proof.
        let (mut c, mut peer, h, s) = private_click_client(true);
        s.borrow_mut().supports_bound_type = true;
        let started = Instant::now() - Duration::from_secs(1);
        c.started = started;
        c.start_seed_live("Raixis-Qwen").unwrap();
        assert!(c.capture_once().unwrap() && c.capture_once().unwrap()); // seq 1, 2
        drain(&mut peer);

        let h1 = FakeBoundHandle::new([130, 62, 2, 24]);
        s.borrow_mut().bind_results.push_back(Ok(Some(h1.clone())));
        let r = send_cmd(&mut c, &mut peer, json!([plain_click("c_plain", 2)]));
        assert_eq!(
            r[0]["observed"],
            json!({"via": "pid-events", "text_target": "bound", "text_caret": [130, 62, 2, 24]})
        );
        assert!(c.capture_once().unwrap() && c.capture_once().unwrap()); // seq 3, 4
        assert_eq!(h1.valid_calls.get(), 2);
        drain(&mut peer);

        let posted_before = h.posted.borrow().len();
        peer.send_text(encode(
            ev::COMMANDS,
            Some("s1"),
            1.0,
            101,
            &json!({"cmds": [btype("t1", "hello", 4, "c_plain")]}),
        ))
        .unwrap();
        c.pump(Duration::from_millis(200)).unwrap();
        let pkt = drain(&mut peer)
            .into_iter()
            .find(|m| m["type"] == ev::COMMAND_RESULTS)
            .expect("missing computer.command.results");
        let res = &pkt["data"]["results"][0];
        assert_eq!(
            (res["ok"].as_bool(), res["at"].as_f64()),
            (
                Some(true),
                Some(h1.insert_at.get().unwrap().duration_since(started).as_secs_f64())
            ),
            "{pkt}"
        );
        assert_eq!(
            res["observed"],
            json!({"via": "ax-value", "ax_result": "insertion_verified"})
        );
        assert!(c.now() >= 1.0 && *h1.inserted.borrow() == ["hello"] && h1.dropped.get());
        assert_eq!(h.posted.borrow().len(), posted_before);
        // Replay and bare type after consumed after_click both fail without bare keys.
        let r = send_cmd(
            &mut c,
            &mut peer,
            json!([btype("dup", "x", 4, "c_plain"), bare_type("after_ok", "x", 4)]),
        );
        assert_eq!(
            (r[0]["error"].as_str(), r[1]["error"].as_str()),
            (Some("focus_unverified"), Some("focus_unverified"))
        );
        assert_eq!((h.posted.borrow().len(), posted_unicode(&h)), (posted_before, 0));

        // Guarded click binds without click's own invalidation killing it.
        assert!(c.capture_once().unwrap() && c.capture_once().unwrap()); // seq 5, 6
        let h2 = FakeBoundHandle::new([10, 20, 4, 128]);
        s.borrow_mut().bind_results.push_back(Ok(Some(h2.clone())));
        assert_eq!(
            send_cmd(&mut c, &mut peer, json!([pclick("c_guard", 5, 6)]))[0]["observed"],
            json!({"via": "pid-events", "text_target": "bound", "text_caret": [10, 20, 4, 128]})
        );
        assert!(!h2.dropped.get() && c.capture_once().unwrap()); // seq 7
        assert_eq!(
            send_cmd(&mut c, &mut peer, json!([btype("t2", "world", 7, "c_guard")]))[0]["observed"],
            json!({"via": "ax-value", "ax_result": "insertion_verified"})
        );
        assert!(*h2.inserted.borrow() == ["world"] && h.posted.borrow().len() == posted_before);

        // Trusted Ok(None) clears Lost back to bare type; Err / bad carets enter Lost from unbound;
        // non-canonical left clicks and non-left/double/hid/held/multi-window clicks skip bind_text
        // while keeping ordinary click semantics and never clearing Lost.
        assert!(c.capture_once().unwrap()); // seq 8
        let confirm_non_text = |c: &mut Client<MemTransport>, peer: &mut MemTransport, id: &str| {
            s.borrow_mut().bind_results.push_back(Ok(None));
            assert_eq!(
                send_cmd(c, peer, json!([plain_click(id, 8)]))[0]["observed"],
                json!({"via": "pid-events", "screen_x": "500", "screen_y": "350"})
            );
            let ok_id = format!("ok-{id}");
            assert_eq!(send_cmd(c, peer, json!([bare_type(&ok_id, "ok", 8)]))[0]["ok"], true);
        };
        confirm_non_text(&mut c, &mut peer, "c_none");
        let mut unicode = posted_unicode(&h);
        assert_eq!(unicode, 1);

        s.borrow_mut().bind_results.push_back(Err("secure_field".into()));
        let r = send_cmd(
            &mut c,
            &mut peer,
            json!([plain_click("c_err", 8), bare_type("bs", "x", 8)]),
        );
        assert_eq!(
            (r[0]["error"].as_str(), r[1]["error"].as_str()),
            (Some("secure_field"), Some("focus_unverified"))
        );
        confirm_non_text(&mut c, &mut peer, "c_none2");
        unicode += 1;
        assert_eq!(posted_unicode(&h), unicode);
        for (idx, bad) in [
            [10, 20, 0, 20],
            [10, 20, 5, 20],
            [10, 20, 2, 0],
            [10, 20, 2, 129],
            [1279, 20, 2, 20],
        ]
        .into_iter()
        .enumerate()
        {
            s.borrow_mut()
                .bind_results
                .push_back(Ok(Some(FakeBoundHandle::new(bad))));
            let cid = format!("bad_c_{idx}");
            let bid = format!("bc_{idx}");
            let r = send_cmd(
                &mut c,
                &mut peer,
                json!([plain_click(&cid, 8), bare_type(&bid, "x", 8)]),
            );
            assert_eq!(
                (r[0]["error"].as_str(), r[1]["error"].as_str()),
                (Some("focus_unverified"), Some("focus_unverified")),
                "{bad:?}"
            );
        }
        let calls = s.borrow().bind_calls.len();
        for (v_idx, variant) in [
            "click 640 400 left",
            "click 640 400 x1",
            "click 640  400",
            "CLICK 640 400",
            " click 640 400",
            "click 640 400 ",
            "click 640, 400",
            "click 640.0 400",
            "click 0640 400",
            "click 640 400 right",
            "double 640 400",
        ]
        .into_iter()
        .enumerate()
        {
            let posted = h.posted.borrow().len();
            s.borrow_mut()
                .bind_results
                .push_back(Ok(Some(FakeBoundHandle::new([100, 100, 2, 20]))));
            let res = send_cmd(
                &mut c,
                &mut peer,
                json!([{"cmd_id":format!("nc_{v_idx}"),"line":variant,"seq":8,"frame_seq":8,"mode":"background"}]),
            );
            assert_eq!(res[0]["observed"]["via"], json!("pid-events"), "{variant}");
            assert!(res[0]["observed"]["screen_x"].is_string(), "{variant}");
            assert!(res[0]["observed"]["screen_y"].is_string(), "{variant}");
            assert!(res[0]["observed"].get("text_target").is_none(), "{variant}");
            assert!(h.posted.borrow().len() > posted, "{variant}");
            s.borrow_mut().bind_results.clear();
        }
        s.borrow_mut().post_via_override = Some("hid-events");
        send_cmd(&mut c, &mut peer, json!([plain_click("hid", 8)]));
        s.borrow_mut().post_via_override = None;
        h.held
            .borrow_mut()
            .apply(&plan::PlannedEvent::KeyDown { key: "shift".into() });
        send_cmd(&mut c, &mut peer, json!([plain_click("held", 8)]));
        h.held.borrow_mut().clear();
        s.borrow_mut().windows.push(privacy::WindowInfo {
            owner: APP,
            rect: [950.0, 100.0, 200.0, 200.0],
            on_screen: true,
        });
        send_cmd(&mut c, &mut peer, json!([plain_click("mw", 8)]));
        assert_eq!(s.borrow().bind_calls.len(), calls);
        assert_eq!(
            send_cmd(&mut c, &mut peer, json!([bare_type("still_lost", "x", 8)]))[0]["error"],
            "focus_unverified"
        );
        assert_eq!(posted_unicode(&h), unicode);
    }

    #[test]
    fn bound_type_refuses_bad_after_click_null_omitted_stale_and_insert_errors() {
        let bound_at_2 = || {
            let (mut c, mut peer, h, s, handle) = bind_at_seq1();
            assert!(c.capture_once().unwrap()); // seq 2
            drain(&mut peer);
            (c, peer, h, s, handle)
        };

        let bad_cases = [
            json!({"cmd_id":"omit","line":"type \"bare\"","mode":"background","seq":2,"frame_seq":2}),
            json!({"cmd_id":"null","line":"type \"bare\"","mode":"background","seq":2,"frame_seq":2,"after_click":null}),
            json!({"cmd_id":"empty","line":"type \"x\"","mode":"background","seq":2,"frame_seq":2,"after_click":""}),
            json!({"cmd_id":"wrong","line":"type \"x\"","mode":"background","seq":2,"frame_seq":2,"after_click":"c2"}),
            json!({"cmd_id":"ax","line":"type \"x\"","mode":"background","seq":2,"frame_seq":2,"after_click":"c1","ax_only":true}),
            json!({"cmd_id":"img","line":"type \"x\"","mode":"background","seq":2,"frame_seq":2,"after_click":"c1","image":{"png":""}}),
            json!({"cmd_id":"tgt","line":"type \"x\"","mode":"background","seq":2,"frame_seq":2,"after_click":"c1","target":null}),
            json!({"cmd_id":"nofs","line":"type \"x\"","mode":"background","seq":2,"after_click":"c1"}),
            json!({"cmd_id":"noseq","line":"type \"x\"","mode":"background","frame_seq":2,"after_click":"c1"}),
            json!({"cmd_id":"drv","line":"type \"x\"","mode":"drive","seq":2,"frame_seq":2,"after_click":"c1"}),
            json!({"cmd_id":"s1","line":"type \"x\"","mode":"background","seq":1,"frame_seq":1,"after_click":"c1"}),
            json!({"cmd_id":"sdiff","line":"type \"x\"","mode":"background","seq":1,"frame_seq":2,"after_click":"c1"}),
            json!({"cmd_id":"sfut","line":"type \"x\"","mode":"background","seq":3,"frame_seq":3,"after_click":"c1"}),
            json!({"cmd_id":"clk","line":"click 640 400","mode":"background","seq":2,"frame_seq":2,"after_click":"c1"}),
            json!({"cmd_id":"prs","line":"press return","mode":"background","seq":2,"frame_seq":2,"after_click":"c1"}),
            json!({"cmd_id":"el","line":"type #1 \"x\"","mode":"background","seq":2,"frame_seq":2,"after_click":"c1"}),
            json!({"cmd_id":"wt","line":"wait 10000","mode":"background","seq":2,"frame_seq":2,"after_click":"c1"}),
            json!({"cmd_id":"say","line":"say \"hi\"","mode":"background","seq":2,"frame_seq":2,"after_click":"c1"}),
        ];
        for bad in bad_cases {
            let (mut c, mut peer, h, _, handle) = bound_at_2();
            let before = h.posted.borrow().len();
            peer.send_text(encode(
                ev::COMMANDS,
                Some("s1"),
                1.0,
                99,
                &json!({"frame_seq": 2, "cmds": [bad.clone()]}),
            ))
            .unwrap();
            c.pump(Duration::from_millis(200)).unwrap();
            let r: Vec<Value> = drain(&mut peer)
                .into_iter()
                .filter(|m| m["type"] == ev::COMMAND_RESULTS)
                .flat_map(|m| m["data"]["results"].as_array().cloned().unwrap_or_default())
                .collect();
            assert_eq!(r[0]["error"], "focus_unverified", "{bad}");
            assert!(handle.inserted.borrow().is_empty() && handle.dropped.get(), "{bad}");
            assert_eq!(h.posted.borrow().len(), before, "{bad}");
        }

        // Unbound explicit null cannot bypass, while unbound bare type keeps the original channel.
        let (mut c, mut peer, h, _) = bound_type_client();
        let r = send_cmd(
            &mut c,
            &mut peer,
            json!([
                {"cmd_id":"n","line":"type \"x\"","mode":"background","seq":1,"frame_seq":1,"after_click":null},
                bare_type("u1", "ok", 1),
            ]),
        );
        assert_eq!(
            (r[0]["error"].as_str(), r[1]["ok"].as_bool(), posted_unicode(&h)),
            (Some("focus_unverified"), Some(true), 1)
        );

        // Cross-frame contract: client at seq 7 on unbroken chain 2..=7 (same table) rejects old seq 2..7.
        for old_seq in 2..7 {
            let (mut c, mut peer, h, _, handle) = bind_at_seq1();
            for _ in 2..=7 {
                assert!(c.capture_once().unwrap());
            }
            drain(&mut peer);
            let r = send_cmd(
                &mut c,
                &mut peer,
                json!([btype("old", "x", old_seq, "c1"), bare_type("bare", "x", 7)]),
            );
            assert_eq!(
                (r[0]["error"].as_str(), r[1]["error"].as_str(), posted_unicode(&h)),
                (Some("focus_unverified"), Some("focus_unverified"), 0),
                "old_seq={old_seq}"
            );
            assert!(handle.inserted.borrow().is_empty() && handle.dropped.get());
        }

        // Evicted seq fails; insert() Err keeps Lost and never falls back to bare keys.
        let (mut c, mut peer, h, _, handle) = bound_at_2();
        for _ in 0..KEEP_FRAMES {
            assert!(c.capture_once().unwrap());
        }
        let before = h.posted.borrow().len();
        assert_eq!(
            send_cmd(&mut c, &mut peer, json!([btype("ev", "x", 2, "c1")]))[0]["error"],
            "focus_unverified"
        );
        assert!(handle.dropped.get() && h.posted.borrow().len() == before);

        let (mut c, mut peer, h, s) = bound_type_client();
        let mut handle = FakeBoundHandle::new([100, 100, 2, 20]);
        handle.insert_error = Some("insertion_unverified".into());
        s.borrow_mut().bind_results.push_back(Ok(Some(handle.clone())));
        send_cmd(&mut c, &mut peer, json!([plain_click("c1", 1)]));
        assert!(c.capture_once().unwrap());
        let before = h.posted.borrow().len();
        let r = send_cmd(
            &mut c,
            &mut peer,
            json!([btype("ie", "x", 2, "c1"), bare_type("after_ie", "x", 2)]),
        );
        assert_eq!(
            (r[0]["error"].as_str(), r[1]["error"].as_str()),
            (Some("insertion_unverified"), Some("focus_unverified"))
        );
        assert!(handle.dropped.get() && h.posted.borrow().len() == before && posted_unicode(&h) == 0);
    }

    #[test]
    fn bound_type_invalidates_on_valid_false_chain_break_inputs_interrupt_and_mode_change() {
        // valid() == false drops immediately and blocks both after_click and bare type.
        let (mut c, mut peer, h, _, handle) = bind_at_seq1();
        handle.valid.set(false);
        assert!(c.capture_once().unwrap() && handle.dropped.get() && handle.valid_calls.get() == 1);
        let before = h.posted.borrow().len();
        let r = send_cmd(
            &mut c,
            &mut peer,
            json!([btype("t1", "x", 2, "c1"), bare_type("t2", "bare", 2)]),
        );
        assert_eq!(
            (r[0]["error"].as_str(), r[1]["error"].as_str()),
            (Some("focus_unverified"), Some("focus_unverified"))
        );
        assert_eq!((h.posted.borrow().len(), posted_unicode(&h)), (before, 0));

        // Command-driven invalidations reuse one client by re-binding after each step.
        let (mut c, mut peer, h, s) = bound_type_client();
        for (cmd, want_err) in [
            (
                json!({"cmd_id":"p","line":"press tab","mode":"background","seq":2,"frame_seq":2}),
                None,
            ),
            (
                json!({"cmd_id":"r","line":"release all","mode":"background","seq":2,"frame_seq":2}),
                None,
            ),
            (
                json!({"cmd_id":"o","line":"open \"OtherApp\"","mode":"background","seq":2,"frame_seq":2}),
                Some("off_target_app"),
            ),
            (
                json!({"cmd_id":"p9","line":"press #999","mode":"background","frame_seq":2,"element":{"table":"t1","n":999}}),
                Some("stale_target"),
            ),
            (
                json!({"cmd_id":"mv","line":"move 640 400","mode":"background"}),
                Some("no_frame_mapping"),
            ),
            (pclick("pc_early", 1, 99), Some("stale_target")),
        ] {
            let click_seq = c.seq;
            let click_id = format!("c1_{click_seq}");
            let handle = FakeBoundHandle::new([100, 100, 2, 20]);
            s.borrow_mut().bind_results.push_back(Ok(Some(handle.clone())));
            assert_eq!(
                send_cmd(&mut c, &mut peer, json!([plain_click(&click_id, click_seq)]))[0]["observed"]["text_target"],
                "bound"
            );
            assert!(c.capture_once().unwrap());
            let seq = c.seq;
            let mut cmd = cmd;
            if cmd.get("seq").is_some() && cmd.get("private_click_seq").is_none() {
                cmd["seq"] = json!(seq);
            }
            if cmd.get("frame_seq").is_some() && cmd.get("private_click_seq").is_none() {
                cmd["frame_seq"] = json!(seq);
            }
            let tid = format!("t1_{seq}");
            let bid = format!("b1_{seq}");
            let r = send_cmd(
                &mut c,
                &mut peer,
                json!([cmd.clone(), btype(&tid, "x", seq, &click_id), bare_type(&bid, "x", seq)]),
            );
            assert_eq!(
                (
                    r[0]["error"].as_str(),
                    r[1]["error"].as_str(),
                    r[2]["error"].as_str(),
                    posted_unicode(&h)
                ),
                (want_err, Some("focus_unverified"), Some("focus_unverified"), 0),
                "{cmd}"
            );
            assert!(handle.inserted.borrow().is_empty() && handle.dropped.get(), "{cmd}");
        }

        // State/environment invalidations keep Lost (0 Unicode) while mode exits restore bare type.
        for kind in [
            "ax_break",
            "Paused",
            "Listening",
            "release_input",
            "private_click_late_fail",
            "private_click_post_fail",
            "stop_live",
            "restart_live",
            "switch_route",
            "held",
            "move_window",
            "multi_window",
            "pid_reuse",
        ] {
            let (mut c, mut peer, h, s, handle) = bind_at_seq1();
            assert!(c.capture_once().unwrap()); // seq 2
            match kind {
                "ax_break" => {
                    h.tree.borrow_mut()[0].rect[0] = 610;
                    assert!(c.capture_once().unwrap());
                }
                "Paused" | "Listening" => {
                    peer.send_text(encode(ev::LABEL_UPDATED, Some("s1"), 1.0, 2, &json!({"label": kind})))
                        .unwrap();
                    c.pump(Duration::from_millis(100)).unwrap();
                }
                "release_input" => assert!(c.release_input().is_empty()),
                "private_click_late_fail" => {
                    assert!(c.capture_once().unwrap()); // seq 3
                    s.borrow_mut().windows[0].rect = [120.0, 110.0, 800.0, 500.0];
                    assert_eq!(
                        send_cmd(&mut c, &mut peer, json!([pclick("pc2", 2, 3)]))[0]["error"],
                        "stale_target"
                    );
                }
                "private_click_post_fail" => {
                    assert!(c.capture_once().unwrap()); // seq 3
                    s.borrow_mut().guarded_result = Err("off_target_window".into());
                    assert_eq!(
                        send_cmd(&mut c, &mut peer, json!([pclick("pc3", 2, 3)]))[0]["error"],
                        "off_target_window"
                    );
                }
                "stop_live" => c.stop_seed_live().unwrap(),
                "restart_live" => c.start_seed_live("Raixis-Qwen").unwrap(),
                "switch_route" => c.start_seed_live("Raixis-Realtime").unwrap(),
                "held" => h
                    .held
                    .borrow_mut()
                    .apply(&plan::PlannedEvent::KeyDown { key: "shift".into() }),
                "move_window" => {
                    s.borrow_mut().windows[0].rect = [120.0, 110.0, 800.0, 500.0];
                    assert!(c.capture_once().unwrap());
                }
                "multi_window" => {
                    s.borrow_mut().windows.push(privacy::WindowInfo {
                        owner: APP,
                        rect: [950.0, 100.0, 200.0, 200.0],
                        on_screen: true,
                    });
                    assert!(c.capture_once().unwrap());
                }
                "pid_reuse" => {
                    h.alive.borrow_mut().insert(APP.pid, 999);
                }
                _ => unreachable!(),
            }
            let after_ev = h.posted.borrow().len();
            let seq = c.seq;
            let r = send_cmd(
                &mut c,
                &mut peer,
                json!([btype("t1", "x", seq, "c1"), bare_type("b1", "x", seq)]),
            );
            assert_eq!(r[0]["error"], "focus_unverified", "{kind}");
            assert!(handle.inserted.borrow().is_empty() && handle.dropped.get(), "{kind}");
            if matches!(kind, "stop_live" | "restart_live" | "switch_route") {
                assert_eq!((r[1]["ok"].as_bool(), posted_unicode(&h)), (Some(true), 1), "{kind}");
            } else {
                assert_eq!(
                    (r[1]["error"].as_str(), h.posted.borrow().len(), posted_unicode(&h)),
                    (Some("focus_unverified"), after_ev, 0),
                    "{kind}"
                );
            }
        }

        // Esc twice during live AX re-read stops without insert or bare keys.
        let (mut c, mut peer, h, _, handle) = bind_at_seq1();
        assert!(c.capture_once().unwrap());
        drain(&mut peer);
        let reads_before = h.ax_reads.borrow().len();
        let reads = h.ax_reads.clone();
        let mut esc = vec![
            safety::UserEvent {
                kind: safety::UserEventKind::KeyDown { escape: true },
                tag: 0,
                t: 1.0,
            },
            safety::UserEvent {
                kind: safety::UserEventKind::KeyDown { escape: true },
                tag: 0,
                t: 1.1,
            },
        ];
        c.set_user_monitor(Box::new(move || {
            if reads.borrow().len() > reads_before {
                std::mem::take(&mut esc)
            } else {
                vec![]
            }
        }));
        let before = h.posted.borrow().len();
        peer.send_text(encode(
            ev::COMMANDS,
            Some("s1"),
            1.0,
            7,
            &json!({"cmds": [btype("s", "x", 2, "c1")]}),
        ))
        .unwrap();
        c.pump(Duration::from_millis(200)).unwrap();
        let wire = drain(&mut peer);
        assert!(
            c.stopped()
                && handle.inserted.borrow().is_empty()
                && handle.dropped.get()
                && h.posted.borrow().len() == before
        );
        assert!(
            wire.iter()
                .any(|m| m["type"] == ev::INPUT_NACK && m["data"]["scope"] == "escape")
        );

        // Mode switch cancels binding while preserving Drive mode.
        let (mut c, mut peer, h, _, handle) = bind_at_seq1();
        assert!(c.capture_once().unwrap());
        c.cfg.mode = Mode::Drive;
        assert_eq!(
            send_cmd(&mut c, &mut peer, json!([btype("t1", "x", 2, "c1")]))[0]["error"],
            "focus_unverified"
        );
        assert!(handle.dropped.get());
        assert_eq!(
            send_cmd(
                &mut c,
                &mut peer,
                json!([{"cmd_id":"d","line":"type \"ok\"","mode":"drive","seq":2,"frame_seq":2}])
            )[0]["ok"],
            true
        );
        assert!(h.posted.borrow().iter().any(|(m, _)| *m == Mode::Drive));
    }

    #[test]
    fn send_text_with_live_provider_attaches_field_only_when_present() {
        let (mut c, mut peer, _, _) = private_click_client(true);
        drain(&mut peer);

        c.send_text("plain command").unwrap();
        c.send_text_with_live_provider("qwen command", Some("raixis-realtime:qwen3.8-omni-flash-realtime"))
            .unwrap();
        c.send_text_with_live_provider("blank spec", Some("   ")).unwrap();

        let frames = drain(&mut peer);
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0]["type"], ev::INPUT_TEXT_APPEND);
        assert_eq!(frames[0]["data"]["text"], "plain command");
        assert!(frames[0]["data"].get("live_provider").is_none());

        assert_eq!(frames[1]["type"], ev::INPUT_TEXT_APPEND);
        assert_eq!(frames[1]["data"]["text"], "qwen command");
        assert_eq!(
            frames[1]["data"]["live_provider"],
            "raixis-realtime:qwen3.8-omni-flash-realtime"
        );

        assert_eq!(frames[2]["type"], ev::INPUT_TEXT_APPEND);
        assert_eq!(frames[2]["data"]["text"], "blank spec");
        assert!(frames[2]["data"].get("live_provider").is_none());
    }

    #[test]
    fn single_window_rejects_confirm_handoff_and_confirm_token() {
        struct GuardedArrowInput(Box<dyn crate::backend::Input>, std::rc::Rc<std::cell::Cell<usize>>);
        impl crate::backend::Input for GuardedArrowInput {
            fn supports_guarded_keys(&self) -> bool {
                true
            }
            fn guarded_arrow(
                &mut self,
                _events: &[plan::PlannedEvent],
                _target: TargetBinding,
            ) -> Result<&'static str, String> {
                self.1.set(self.1.get() + 1);
                Ok("guarded-arrow")
            }
            fn name(&self) -> &'static str {
                self.0.name()
            }
            fn post(
                &mut self,
                events: &[plan::PlannedEvent],
                mode: Mode,
                target: Option<TargetBinding>,
            ) -> Result<&'static str, String> {
                self.0.post(events, mode, target)
            }
            fn held(&self) -> Vec<String> {
                self.0.held()
            }
            fn release_all(&mut self) -> Result<Vec<String>, String> {
                self.0.release_all()
            }
        }

        let (mut backends, handles) = fakes::backends(Some(APP));
        handles.tree.borrow_mut().push(save(Some(0xA0)));
        let arrows = std::rc::Rc::new(std::cell::Cell::new(0usize));
        backends.input = Box::new(GuardedArrowInput(backends.input, arrows.clone()));
        let mut cfg = ClientConfig::new("stardive-windows/0.1");
        cfg.mode = Mode::Background;
        cfg.scope = CaptureScope::Private {
            display: 1,
            binding: APP,
            name: "FixtureApp".into(),
        };
        let (end, mut peer) = mem_pair();
        let mut c = Client::new(cfg, end, backends);
        assert!(c.capture_once().unwrap());
        drain(&mut peer);

        // Positive control: plain single_window arrow succeeds
        let ok = send_cmd(
            &mut c,
            &mut peer,
            json!([{"cmd_id":"sw_ok","line":"press left","seq":1,"frame_seq":1,"mode":"background","single_window":true}]),
        );
        assert_eq!(ok[0]["ok"], true);
        assert_eq!(arrows.get(), 1);

        // With confirm_handoff or confirm_token, single_window must reject with stale_target and post 0 events
        let bad = send_cmd(
            &mut c,
            &mut peer,
            json!([
                {"cmd_id":"sw_h","line":"press left","seq":1,"frame_seq":1,"mode":"background","single_window":true,"confirm_handoff":true},
                {"cmd_id":"sw_t","line":"press left","seq":1,"frame_seq":1,"mode":"background","single_window":true,"confirm_token":"cfm_test"}
            ]),
        );
        assert_eq!(bad[0]["ok"], false);
        assert_eq!(bad[0]["error"], "stale_target");
        assert_eq!(bad[1]["ok"], false);
        assert_eq!(bad[1]["error"], "stale_target");
        assert_eq!(arrows.get(), 1);
    }

    type RecordedChunks = Arc<std::sync::Mutex<Vec<(u32, Vec<u8>)>>>;

    struct RecordingVoice {
        chunks: RecordedChunks,
        flushes: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl VoiceOutput for RecordingVoice {
        fn push_pcm16(&mut self, _ts: f64, seq: u32, pcm: &[u8]) {
            self.chunks.lock().unwrap().push((seq, pcm.to_vec()));
        }
        fn flush(&mut self) {
            self.flushes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    #[test]
    fn session_declares_live_and_voice_out_and_handles_binary_audio_and_memory_set() {
        let (backends, _) = fakes::backends(None);
        let (client_t, mut peer) = mem_pair();
        let mut cfg = ClientConfig::new("stardive-windows/0.2");
        assert!(
            !cfg.advertise_live,
            "CLI default must not advertise live unless opted in"
        );
        cfg.advertise_live = true;
        let mut c = Client::new(cfg, client_t, backends);
        let chunks = Arc::new(std::sync::Mutex::new(Vec::new()));
        let flushes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        c.set_voice_output(Box::new(RecordingVoice {
            chunks: Arc::clone(&chunks),
            flushes: Arc::clone(&flushes),
        }));

        // Drive session.create / session.created handshake.
        let created = json!({
            "session": "s_live_audio",
            "brain": "freefall/0.2",
            "provider": "raixis:doubao-seed-2-2-turbo",
        });
        peer.send_text(encode(ev::SESSION_CREATED, Some("s_live_audio"), 0.0, 1, &created))
            .unwrap();
        let got = c.start(Duration::from_secs(1)).unwrap();
        assert_eq!(got.session, "s_live_audio");

        let create_msg = match peer.recv(Duration::ZERO).unwrap().unwrap() {
            Incoming::Text(t) => serde_json::from_str::<Value>(&t).unwrap(),
            other => panic!("expected session.create, got {other:?}"),
        };
        let caps = create_msg["data"]["capabilities"].as_array().unwrap();
        assert!(caps.contains(&json!("live")));
        assert!(caps.contains(&json!("voice.out")));

        // Uplink 20 ms AudioIn (kind 2, 960 B) encodes 13-byte header + payload.
        let pcm_up = vec![0x2Au8; 960];
        c.send_audio_pcm16(11, &pcm_up).unwrap();
        let up_bin = match peer.recv(Duration::ZERO).unwrap().unwrap() {
            Incoming::Binary(b) => b,
            other => panic!("expected binary audio_in, got {other:?}"),
        };
        let (kind, _ts, seq, payload) = media::decode(&up_bin).unwrap();
        assert_eq!(kind, MediaKind::AudioIn);
        assert_eq!(seq, 11);
        assert_eq!(payload, pcm_up.as_slice());

        // Downlink VoiceOut (kind 3) streams into VoiceOutput instead of being dropped.
        let pcm_down = vec![0x55u8; 960];
        peer.send_binary(media::encode(MediaKind::VoiceOut, 0.5, 3, &pcm_down))
            .unwrap();
        assert_eq!(c.pump(Duration::ZERO).unwrap(), None);
        assert_eq!(c.voice_frames_received(), 1);
        assert_eq!(chunks.lock().unwrap().as_slice(), &[(3, pcm_down)]);

        // LiveActivity interrupted=true flushes downlink playback immediately.
        peer.send_text(encode(
            ev::LIVE_ACTIVITY,
            Some("s_live_audio"),
            0.6,
            2,
            &json!({"who": "user", "active": true, "interrupted": true}),
        ))
        .unwrap();
        let ev = c.pump(Duration::ZERO).unwrap();
        assert!(matches!(ev, Some(BrainEvent::LiveActivity(a)) if a.interrupted == Some(true)));
        assert_eq!(flushes.load(std::sync::atomic::Ordering::Relaxed), 1);

        // memory.set sync and cascade clear ("").
        c.send_memory_set("Stated preferences: 默认中文", Some(true), None)
            .unwrap();
        c.send_memory_set("", None, None).unwrap();
        c.send_memory_set("", Some(true), Some(true)).unwrap();
        let frames = drain(&mut peer);
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0]["type"], ev::MEMORY_SET);
        assert_eq!(
            frames[0]["data"],
            json!({"text": "Stated preferences: 默认中文", "enabled": true})
        );
        assert_eq!(frames[1]["type"], ev::MEMORY_SET);
        assert_eq!(frames[1]["data"], json!({"text": ""}));
        assert_eq!(frames[2]["type"], ev::MEMORY_SET);
        assert_eq!(frames[2]["data"], json!({"text": "", "enabled": true, "clear": true}));
    }

    #[test]
    fn hosted_qwen_live_text_enables_mapping_floor_without_flipping_seed_live() {
        let (wire, mut peer) = crate::transport::mem_pair();
        let (backends, _) = crate::fakes::backends(None);
        let mut cfg = ClientConfig::new("stardive-windows/test");
        cfg.mode = Mode::Drive;
        cfg.scope = CaptureScope::FullScreen { display: 1 };
        let mut c = Client::new(cfg, wire, backends);
        c.session = Some("s".into());

        // Plain text task does not advertise mapping_floor.
        c.send_text("plain").unwrap();
        assert!(c.capture_once().unwrap());
        assert!(last_frame_meta(&mut peer).get("mapping_floor").is_none());
        assert!(!c.seed_live);

        // Hosted Raixis Qwen live text task advertises mapping_floor so server click_history activates,
        // without misrepresenting voice live session state (`seed_live`).
        c.send_text_with_live_provider("open calc", Some("raixis-realtime:qwen3.8-omni-flash-realtime"))
            .unwrap();
        assert!(!c.seed_live);
        assert!(c.capture_once().unwrap());
        assert_eq!(last_frame_meta(&mut peer)["mapping_floor"], 0);

        // Switching back to a plain text task clears hosted_qwen_text cleanly.
        c.send_text("plain again").unwrap();
        assert!(c.capture_once().unwrap());
        assert!(last_frame_meta(&mut peer).get("mapping_floor").is_none());
    }

    #[test]
    fn slow_planner_turn_retains_frame_mapping_beyond_old_16_frame_window() {
        let (wire, mut peer) = crate::transport::mem_pair();
        let (backends, _) = crate::fakes::backends(None);
        let mut cfg = ClientConfig::new("stardive-windows/test");
        cfg.mode = Mode::Drive;
        cfg.scope = CaptureScope::FullScreen { display: 1 };
        let mut c = Client::new(cfg, wire, backends);
        c.session = Some("s".into());

        assert!(c.capture_once().unwrap()); // seq 1
        // Simulate a slow ~18 s HTTP planner turn at ~3.3 FPS (60 intervening frames).
        for _ in 0..60 {
            assert!(c.capture_once().unwrap());
        }
        drain(&mut peer);
        let results = send_cmd(
            &mut c,
            &mut peer,
            json!([{"cmd_id": "slow_click", "line": "click 640 360", "frame_seq": 1, "mode": "drive"}]),
        );
        assert_eq!(results[0]["ok"], true, "{results:?}");
    }

    #[test]
    fn live_activity_interrupt_clears_queue_releases_held_and_fences_gate() {
        let (end, mut peer) = mem_pair();
        let (backends, h) = fakes::backends(None);
        let mut cfg = ClientConfig::new("stardive-windows/0.1");
        cfg.mode = Mode::Drive;
        let mut c = Client::new(cfg, end, backends);
        assert!(c.capture_once().unwrap());
        drain(&mut peer);

        // Hold shift, then queue wait 5000 + click so queue is non-empty and shift is held.
        peer.send_text(encode(
            ev::COMMANDS,
            Some("s1"),
            1.0,
            10,
            &json!({"cmds": [
                {"cmd_id": "h1", "line": "hold shift", "mode": "drive", "seq": 1, "frame_seq": 1},
                {"cmd_id": "w1", "line": "wait 5000", "mode": "drive", "seq": 1, "frame_seq": 1},
                {"cmd_id": "c1", "line": "click 10 20", "mode": "drive", "seq": 1, "frame_seq": 1}
            ]}),
        ))
        .unwrap();
        c.pump(Duration::from_millis(200)).unwrap();
        assert_eq!(h.held.borrow().names(), vec!["shift"]);
        assert_eq!(c.queue.len(), 2);

        // Playback-only interruption (interrupted=true, cancel_actions=false) must NOT clear queue,
        // release held keys, or fence FinalReviewGate.
        peer.send_text(encode(
            ev::LIVE_ACTIVITY,
            Some("s1"),
            1.1,
            11,
            &json!({"who": "agent", "active": false, "interrupted": true, "cancel_actions": false}),
        ))
        .unwrap();
        c.pump(Duration::from_millis(100)).unwrap();
        assert_eq!(h.held.borrow().names(), vec!["shift"]);
        assert_eq!(c.queue.len(), 2);
        assert_eq!(c.final_gate().last_interrupt_ts(), 0.0);

        // manual_input acknowledgement must NOT fence or cancel queued actions either.
        peer.send_text(encode(
            ev::LIVE_ACTIVITY,
            Some("s1"),
            1.15,
            12,
            &json!({"who": "user", "active": false, "manual_input": true, "cancel_actions": true}),
        ))
        .unwrap();
        c.pump(Duration::from_millis(100)).unwrap();
        assert_eq!(h.held.borrow().names(), vec!["shift"]);
        assert_eq!(c.queue.len(), 2);
        assert_eq!(c.final_gate().last_interrupt_ts(), 0.0);

        // Full interrupt (interrupted=true, cancel_actions=true + epoch) clears queue, releases shift,
        // and advances FinalReviewGate interrupt watermark and epoch floor.
        peer.send_text(encode(
            ev::LIVE_ACTIVITY,
            Some("s1"),
            1.2,
            13,
            &json!({"who": "agent", "active": false, "interrupted": true, "cancel_actions": true, "epoch": 4}),
        ))
        .unwrap();
        c.pump(Duration::from_millis(100)).unwrap();
        assert!(
            h.held.borrow().is_empty(),
            "held modifier must be released on live.activity interrupt"
        );
        assert!(
            c.queue.is_empty(),
            "queued commands must be cleared on live.activity interrupt"
        );
        assert!(c.wake.is_none());
        let fence_ts = c.final_gate().last_interrupt_ts();
        assert!(fence_ts > 0.0);
        assert_eq!(c.final_gate().min_accepted_epoch(), 4);

        // A stale command referencing pre-interrupt frame_ts or older epoch is vetoed with zero delivery.
        drain(&mut peer);
        let posted_before = h.posted.borrow().len();
        let res_ts = send_cmd(
            &mut c,
            &mut peer,
            json!([
                {"cmd_id": "stale_ts", "line": "click 10 20", "mode": "drive", "seq": 1, "frame_seq": 1, "frame_ts": (fence_ts - 0.001).max(0.0), "epoch": 4}
            ]),
        );
        assert_eq!(res_ts[0]["ok"], false);
        assert_eq!(res_ts[0]["error"], "stale_context");
        assert_eq!(res_ts[0]["observed"]["posted"], "0");
        let res_ep = send_cmd(
            &mut c,
            &mut peer,
            json!([
                {"cmd_id": "stale_ep", "line": "click 10 20", "mode": "drive", "seq": 1, "frame_seq": 1, "frame_ts": fence_ts + 1.0, "epoch": 3}
            ]),
        );
        assert_eq!(res_ep[0]["ok"], false);
        assert_eq!(res_ep[0]["error"], "stale_context");
        assert_eq!(res_ep[0]["observed"]["posted"], "0");
        assert_eq!(h.posted.borrow().len(), posted_before);

        // Capture a fresh post-interrupt frame, then hold ctrl; default cancel_actions (omitted)
        // with interrupted=true also cancels actions & releases held keys.
        assert!(c.capture_once().unwrap());
        drain(&mut peer);
        let r_hold = send_cmd(
            &mut c,
            &mut peer,
            json!([{"cmd_id": "h2", "line": "hold ctrl", "mode": "drive", "seq": 2, "frame_seq": 2, "frame_ts": fence_ts + 1.0, "epoch": 4}]),
        );
        assert_eq!(r_hold[0]["ok"], true);
        assert_eq!(h.held.borrow().names(), vec!["ctrl"]);
        peer.send_text(encode(
            ev::LIVE_ACTIVITY,
            Some("s1"),
            1.3,
            14,
            &json!({"who": "agent", "active": false, "interrupted": true}),
        ))
        .unwrap();
        c.pump(Duration::from_millis(100)).unwrap();
        assert!(h.held.borrow().is_empty());
    }

    #[test]
    fn batch_readonly_blocks_regular_override_private_click_after_click_and_single_window() {
        // 1. Regular command attempting readonly_mode: false inside readonly_mode: true batch.
        let (end, mut peer) = mem_pair();
        let (backends, h) = fakes::backends(None);
        let mut cfg = ClientConfig::new("stardive-windows/0.1");
        cfg.mode = Mode::Drive;
        let mut c = Client::new(cfg, end, backends);
        assert!(c.capture_once().unwrap());
        drain(&mut peer);
        peer.send_text(encode(
            ev::COMMANDS,
            Some("s1"),
            1.0,
            1,
            &json!({
                "readonly_mode": true,
                "cmds": [
                    {"cmd_id": "override_try", "line": "click 10 20", "mode": "drive", "seq": 1, "frame_seq": 1, "readonly_mode": false}
                ]
            }),
        ))
        .unwrap();
        c.pump(Duration::from_millis(200)).unwrap();
        let results = drain(&mut peer);
        let r = &results[0]["data"]["results"][0];
        assert_eq!(r["ok"], false);
        assert_eq!(r["error"], "readonly_mode");
        assert_eq!(r["observed"]["posted"], "0");
        assert!(h.posted.borrow().is_empty());

        // 2. Guarded private_click_seq inside readonly_mode: true batch.
        let (mut c, mut peer, h, _) = private_click_client(true);
        c.start_seed_live("Raixis-Qwen").unwrap();
        assert!(c.capture_once().unwrap()); // seq 1
        assert!(c.capture_once().unwrap()); // seq 2
        drain(&mut peer);
        peer.send_text(encode(
            ev::COMMANDS,
            Some("s1"),
            1.0,
            2,
            &json!({
                "readonly_mode": true,
                "cmds": [
                    {"cmd_id": "pc1", "line": "click 10 20", "mode": "background", "seq": 1, "frame_seq": 1, "private_click_seq": 2}
                ]
            }),
        ))
        .unwrap();
        c.pump(Duration::from_millis(200)).unwrap();
        let results = drain(&mut peer);
        let r = &results[0]["data"]["results"][0];
        assert_eq!(r["ok"], false);
        assert_eq!(r["error"], "readonly_mode");
        assert_eq!(r["observed"]["posted"], "0");
        assert!(h.posted.borrow().is_empty());

        // 3. Bound after_click inside readonly_mode: true batch.
        let (mut c, mut peer, _h, _, handle) = bind_at_seq1();
        assert!(c.capture_once().unwrap()); // seq 2
        drain(&mut peer);
        peer.send_text(encode(
            ev::COMMANDS,
            Some("s1"),
            1.0,
            3,
            &json!({
                "readonly_mode": true,
                "cmds": [btype("bt1", "hello", 2, "c1")]
            }),
        ))
        .unwrap();
        c.pump(Duration::from_millis(200)).unwrap();
        let results = drain(&mut peer);
        let r = &results[0]["data"]["results"][0];
        assert_eq!(r["ok"], false);
        assert_eq!(r["error"], "readonly_mode");
        assert_eq!(r["observed"]["posted"], "0");
        assert!(handle.inserted.borrow().is_empty());

        // 4. single_window: true arrow inside readonly_mode: true batch.
        struct SwInput(Box<dyn crate::backend::Input>, std::rc::Rc<std::cell::Cell<usize>>);
        impl crate::backend::Input for SwInput {
            fn supports_guarded_keys(&self) -> bool {
                true
            }
            fn guarded_arrow(
                &mut self,
                _events: &[plan::PlannedEvent],
                _target: TargetBinding,
            ) -> Result<&'static str, String> {
                self.1.set(self.1.get() + 1);
                Ok("guarded-arrow")
            }
            fn name(&self) -> &'static str {
                self.0.name()
            }
            fn post(
                &mut self,
                events: &[plan::PlannedEvent],
                mode: Mode,
                target: Option<TargetBinding>,
            ) -> Result<&'static str, String> {
                self.0.post(events, mode, target)
            }
            fn held(&self) -> Vec<String> {
                self.0.held()
            }
            fn release_all(&mut self) -> Result<Vec<String>, String> {
                self.0.release_all()
            }
        }
        let (mut backends, handles) = fakes::backends(Some(APP));
        handles.tree.borrow_mut().push(save(Some(0xA0)));
        let arrows = std::rc::Rc::new(std::cell::Cell::new(0usize));
        backends.input = Box::new(SwInput(backends.input, arrows.clone()));
        let mut cfg = ClientConfig::new("stardive-windows/0.1");
        cfg.mode = Mode::Background;
        cfg.scope = CaptureScope::Private {
            display: 1,
            binding: APP,
            name: "FixtureApp".into(),
        };
        let (end, mut peer) = mem_pair();
        let mut c = Client::new(cfg, end, backends);
        assert!(c.capture_once().unwrap());
        drain(&mut peer);
        peer.send_text(encode(
            ev::COMMANDS,
            Some("s1"),
            1.0,
            4,
            &json!({
                "readonly_mode": true,
                "cmds": [
                    {"cmd_id": "sw_ro", "line": "press left", "seq": 1, "frame_seq": 1, "mode": "background", "single_window": true}
                ]
            }),
        ))
        .unwrap();
        c.pump(Duration::from_millis(200)).unwrap();
        let results = drain(&mut peer);
        let r = &results[0]["data"]["results"][0];
        assert_eq!(r["ok"], false);
        assert_eq!(r["error"], "readonly_mode");
        assert_eq!(r["observed"]["posted"], "0");
        assert_eq!(arrows.get(), 0);
    }

    #[test]
    fn readonly_mode_skips_pointer_overlay_animation() {
        struct CountingOverlay {
            begins: std::rc::Rc<std::cell::Cell<usize>>,
            finishes: std::rc::Rc<std::cell::Cell<usize>>,
        }
        impl crate::backend::Overlay for CountingOverlay {
            fn draw(&mut self, _ink: &InkDraw, _region: [f64; 4], _frame: Option<[u32; 2]>) {}
            fn begin_pointer(
                &mut self,
                _serial: u64,
                _region: [f64; 4],
                _frame: [u32; 2],
                _x: f64,
                _y: f64,
                _verb: &str,
                _live: bool,
            ) {
                self.begins.set(self.begins.get() + 1);
            }
            fn finish_pointer(&mut self, _serial: u64, _ok: bool, _verb: &str) {
                self.finishes.set(self.finishes.get() + 1);
            }
            fn clear(&mut self) {}
        }

        let begins = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let finishes = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let (end, mut peer) = mem_pair();
        let (mut backends, h) = fakes::backends(None);
        backends.overlay = Some(Box::new(CountingOverlay {
            begins: begins.clone(),
            finishes: finishes.clone(),
        }));
        let mut cfg = ClientConfig::new("stardive-windows/0.1");
        cfg.mode = Mode::Drive;
        cfg.pointer_visual = true;
        let mut c = Client::new(cfg, end, backends);
        assert!(c.capture_once().unwrap());
        drain(&mut peer);

        // Read-only command must be rejected and must NEVER trigger pointer overlay animations.
        peer.send_text(encode(
            ev::COMMANDS,
            Some("s1"),
            1.0,
            1,
            &json!({
                "readonly_mode": true,
                "cmds": [
                    {"cmd_id": "ro_click", "line": "click 10 20", "mode": "drive", "seq": 1, "frame_seq": 1}
                ]
            }),
        ))
        .unwrap();
        c.pump(Duration::from_millis(200)).unwrap();
        let results = drain(&mut peer);
        let r = &results[0]["data"]["results"][0];
        assert_eq!(r["ok"], false);
        assert_eq!(r["error"], "readonly_mode");
        assert!(h.posted.borrow().is_empty());
        assert_eq!(begins.get(), 0);
        assert_eq!(finishes.get(), 0);

        // Normal (non-readonly) command still starts & finishes the pointer overlay.
        peer.send_text(encode(
            ev::COMMANDS,
            Some("s1"),
            2.0,
            2,
            &json!({
                "cmds": [
                    {"cmd_id": "ok_click", "line": "click 10 20", "mode": "drive", "seq": 1, "frame_seq": 1}
                ]
            }),
        ))
        .unwrap();
        c.pump(Duration::from_millis(200)).unwrap();
        let results = drain(&mut peer);
        let r = &results[0]["data"]["results"][0];
        assert_eq!(r["ok"], true);
        assert_eq!(begins.get(), 1);
        assert_eq!(finishes.get(), 1);
    }

    #[test]
    fn stop_capture_releases_os_streams_and_allows_reusing_session() {
        let (backends, handles) = fakes::backends(None);
        let cfg = ClientConfig::new("stardive-windows/0.1");
        let (end, mut peer) = mem_pair();
        let mut c = Client::new(cfg, end, backends);
        assert!(c.capture_once().unwrap());
        assert_eq!(*handles.grabs.borrow(), 1);
        assert!(c.last_frame_captured_at().is_some());
        drain(&mut peer);

        c.stop_capture();
        assert_eq!(*handles.stops.borrow(), 1);
        assert!(c.last_frame_captured_at().is_none());

        assert!(c.capture_once().unwrap());
        assert_eq!(*handles.grabs.borrow(), 2);
        assert!(c.last_frame_captured_at().is_some());
    }

    #[test]
    fn client_history_vectors_are_fifo_bounded_and_results_total_stays_monotonic() {
        let (backends, _) = fakes::backends(None);
        let cfg = ClientConfig::new("stardive-windows/0.1");
        let (end, mut peer) = mem_pair();
        let mut c = Client::new(cfg, end, backends);
        let total = MAX_HISTORY + 25;

        for i in 0..total {
            peer.send_text(encode(
                ev::LABEL_UPDATED,
                Some("s1"),
                i as f64,
                i as u64 + 1,
                &json!({"label": format!("L{i}")}),
            ))
            .unwrap();
            c.pump(Duration::from_millis(50)).unwrap();
        }
        assert_eq!(c.labels.len(), MAX_HISTORY);
        assert_eq!(c.labels.first().map(String::as_str), Some("L25"));
        assert_eq!(
            c.labels.last().map(String::as_str),
            Some(format!("L{}", total - 1).as_str())
        );

        for i in 0..total {
            peer.send_text(encode(
                ev::SAY,
                Some("s1"),
                i as f64,
                i as u64 + 1,
                &json!({"text": format!("S{i}")}),
            ))
            .unwrap();
            c.pump(Duration::from_millis(50)).unwrap();
        }
        assert_eq!(c.said.len(), MAX_HISTORY);
        assert_eq!(c.said.first().map(String::as_str), Some("S25"));

        for i in 0..total {
            peer.send_text(encode(
                ev::ERROR,
                Some("s1"),
                i as f64,
                i as u64 + 1,
                &json!({"code": "e", "message": format!("E{i}")}),
            ))
            .unwrap();
            c.pump(Duration::from_millis(50)).unwrap();
        }
        assert_eq!(c.log.len(), MAX_HISTORY);
        assert!(c.log.first().unwrap().ends_with("E25"));

        for i in 0..total {
            peer.send_text(encode(
                ev::COMMANDS,
                Some("s1"),
                i as f64,
                i as u64 + 1,
                &json!({"cmds": [{"cmd_id": format!("c{i}"), "line": "say ok", "mode": "drive"}]}),
            ))
            .unwrap();
            c.pump(Duration::from_millis(50)).unwrap();
            drain(&mut peer);
        }
        assert_eq!(c.results.len(), MAX_HISTORY);
        assert_eq!(c.results_total(), total);
        assert_eq!(c.results.first().unwrap().cmd_id, "c25");
        assert_eq!(c.results.last().unwrap().cmd_id, format!("c{}", total - 1));
    }

    #[test]
    fn drive_type_attaches_insertion_verified_only_when_input_backend_confirms() {
        struct ReadbackInput {
            verified: std::rc::Rc<std::cell::Cell<bool>>,
            last_verified: bool,
        }
        impl crate::backend::Input for ReadbackInput {
            fn name(&self) -> &'static str {
                "fake-win32"
            }
            fn post(
                &mut self,
                _events: &[plan::PlannedEvent],
                _mode: Mode,
                _target: Option<TargetBinding>,
            ) -> Result<&'static str, String> {
                self.last_verified = self.verified.get();
                Ok("hid-events")
            }
            fn take_drive_type_verified(&mut self) -> bool {
                std::mem::take(&mut self.last_verified)
            }
        }

        let verified = std::rc::Rc::new(std::cell::Cell::new(true));
        let (mut backends, _) = fakes::backends(None);
        backends.input = Box::new(ReadbackInput {
            verified: verified.clone(),
            last_verified: false,
        });
        let cfg = ClientConfig::new("stardive-windows/0.1");
        let (end, mut peer) = mem_pair();
        let mut c = Client::new(cfg, end, backends);
        assert!(c.capture_once().unwrap());
        drain(&mut peer);

        // Verified drive type -> observed includes ax_result = insertion_verified.
        peer.send_text(encode(
            ev::COMMANDS,
            Some("s1"),
            1.0,
            1,
            &json!({"cmds": [{"cmd_id": "t1", "line": "type hello", "mode": "drive", "seq": 1, "frame_seq": 1}]}),
        ))
        .unwrap();
        c.pump(Duration::from_millis(100)).unwrap();
        let msgs = drain(&mut peer);
        let r1 = &msgs[0]["data"]["results"][0];
        assert_eq!(r1["ok"], true);
        assert_eq!(r1["observed"]["via"], "hid-events");
        assert_eq!(r1["observed"]["ax_result"], "insertion_verified");

        // Unverified drive type -> ax_result omitted cleanly.
        verified.set(false);
        peer.send_text(encode(
            ev::COMMANDS,
            Some("s1"),
            2.0,
            2,
            &json!({"cmds": [{"cmd_id": "t2", "line": "type world", "mode": "drive", "seq": 1, "frame_seq": 1}]}),
        ))
        .unwrap();
        c.pump(Duration::from_millis(100)).unwrap();
        let msgs = drain(&mut peer);
        let r2 = &msgs[0]["data"]["results"][0];
        assert_eq!(r2["ok"], true);
        assert_eq!(r2["observed"]["via"], "hid-events");
        assert!(r2["observed"].get("ax_result").is_none());
    }

    #[test]
    fn effect_unknown_and_failed_close_chord_flush_queue_and_arm_post_action_boundary() {
        struct CloseFailingInput {
            posted_at: Option<Instant>,
            err: &'static str,
        }
        impl crate::backend::Input for CloseFailingInput {
            fn name(&self) -> &'static str {
                "fake-win32"
            }
            fn post(
                &mut self,
                _events: &[plan::PlannedEvent],
                _mode: Mode,
                _target: Option<TargetBinding>,
            ) -> Result<&'static str, String> {
                self.posted_at = Some(Instant::now());
                Err(self.err.into())
            }
            fn take_posted_at(&mut self) -> Option<Instant> {
                self.posted_at.take()
            }
        }

        let (mut backends, _) = fakes::backends(None);
        backends.input = Box::new(CloseFailingInput {
            posted_at: None,
            err: "effect_unknown",
        });
        let mut cfg = ClientConfig::new("stardive-windows/0.1");
        cfg.platform = Some("windows".into());
        let (end, mut peer) = mem_pair();
        let mut c = Client::new(cfg, end, backends);
        assert!(c.capture_once().unwrap());
        drain(&mut peer);

        peer.send_text(encode(
            ev::COMMANDS,
            Some("s1"),
            1.0,
            1,
            &json!({
                "cmds": [
                    {"cmd_id": "close1", "line": "press alt+f4", "mode": "drive", "seq": 1, "frame_seq": 1},
                    {"cmd_id": "after1", "line": "click 10 20", "mode": "drive", "seq": 1, "frame_seq": 1},
                    {"cmd_id": "after2", "line": "type next", "mode": "drive", "seq": 1, "frame_seq": 1}
                ]
            }),
        ))
        .unwrap();
        c.pump(Duration::from_millis(100)).unwrap();
        let msgs = drain(&mut peer);
        let results = msgs[0]["data"]["results"].as_array().unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0]["cmd_id"], "close1");
        assert_eq!(results[0]["ok"], false);
        assert_eq!(results[0]["error"], "effect_unknown");
        assert_eq!(results[0]["observed"]["quit"], "unverified");
        assert_eq!(results[1]["cmd_id"], "after1");
        assert_eq!(results[1]["ok"], false);
        assert_eq!(results[1]["error"], "stale_target");
        assert_eq!(results[1]["observed"]["via"], "none");
        assert_eq!(results[2]["cmd_id"], "after2");
        assert_eq!(results[2]["ok"], false);
        assert_eq!(results[2]["error"], "stale_target");
        // Posted error must still arm post-action verification boundary.
        assert!(c.take_action_posted_at().is_some());
    }
}
