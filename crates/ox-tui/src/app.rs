//! Runtime wiring for `ox-tui`: non-blocking input, real frame commit through
//! shadow VT, fail-closed terminal reset, SIGWINCH resize and signal-driven
//! status/resume emission. Decisions stay in the pure modules; this file only
//! sequences them.

use std::borrow::Cow;
use std::io::{self, Read, Write};

use anyhow::{Context, Result};
use serde_json::Value;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;

use crate::contracts::{ApprovalFacts, CatalogRow, PaintEvent, Question, Viewport};
use crate::frame::layout::{FrameLayout, ResizeDriver, ResizePhase};
use crate::input::decoder::ReplyKind;
use crate::input::gestures::Gesture;
use crate::input::{Action, Decoder, GestureState};
use crate::model::{EntryKind, TranscriptStore};
use crate::paint::MarkdownProcessor;
use crate::paint::markdown::sanitize_visible;
use crate::term::probe::{CursorProbe, ProbeFeed};
use crate::term::{AltScreen, ProgramStatus, ResumeReport};
use crate::transport::{Frame, RpcClient};
use crate::ui::{
    ApprovalPresenter, Picker, QuestionPresenter, Readiness, TurnClock, approval_max_scroll,
    approval_readiness, completed_turn_label, turn_label,
};
use crate::vt::{Grid, OwedBytes, diff_grids};

/// Runtime options parsed from the CLI.
#[derive(Debug, Clone)]
pub struct Options {
    /// Resume this session id (None = create a new one in the cwd).
    pub session: Option<String>,
    /// Working directory sent to the server (defaults to cwd).
    pub directory: Option<String>,
}

/// The running application state. Only this struct owns mutable session
/// state; other modules receive borrows and return decisions or bytes.
/// Which inline picker is open; selection is translated by `confirm_picker`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PickerKind {
    Model,
    Provider,
    Agent,
    Effort,
    Skill,
    Session,
    Mcp,
    PermissionSaved,
}

/// A deferred catalog fetch the picker needs; `dispatch` performs the RPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FetchKind {
    Skills,
    Mcp,
    Sessions,
    Usage,
    Settings,
    Permissions,
    Status,
    Providers,
    Stats,
    Undo,
}

/// Which full-screen page (if any) owns the screen instead of the transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageKind {
    Usage,
    Settings,
    Help,
    Status,
    Stats,
}

/// Full-screen page content (`/usage`, `/settings`); `scroll` is the first
/// visible line index. `choice` is the marked row on the settings page
/// (0 = agent, 1 = model); other pages ignore it.
struct Page {
    kind: PageKind,
    lines: Vec<String>,
    scroll: u64,
    choice: usize,
}

/// One pending `form.created`: every field must be answered in order before
/// a single `form.reply` settles the form server-side.
struct QuestionForm {
    id: String,
    session_id: String,
    fields: Vec<Question>,
    index: usize,
    choice: usize,
    toggled: Vec<String>,
    answers: serde_json::Map<String, Value>,
}

/// Open picker plus the parallel wire ids / flags its rows map back to.
struct PickerState {
    kind: PickerKind,
    inner: Picker,
    aux: Vec<String>,
    flags: Vec<bool>,
}

/// Terminal theme state: what startup detection learned about the
/// terminal's background, and whether the probe is still in flight.
/// Dark is the kept-to-itself guess when nothing answers (fx
/// `detectTheme`); an explicit `OX_THEME` pin wins over every probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Theme {
    /// Probe sent, answer pending (or the env pin, already settled).
    Probing,
    /// Terminal background is light.
    Light(Option<crate::term::Rgb>),
    /// Terminal background is dark (or unknown: the default guess).
    Dark(Option<crate::term::Rgb>),
}

impl Default for Theme {
    fn default() -> Self {
        Theme::Dark(None)
    }
}

pub struct App {
    store: TranscriptStore,
    last_seq: Option<i64>,
    pending_question: Option<QuestionForm>,
    approval: Option<ApprovalFacts>,
    viewport: Viewport,
    markdown: MarkdownProcessor,
    decoder: Decoder,
    gestures: GestureState,
    alt: AltScreen,
    composer: String,
    status: &'static str,
    pending_tool: Option<crate::model::EntryId>,
    pending_prompt: Option<String>,
    pending_interrupt: bool,
    pending_approval_decision: Option<(String, &'static str)>,
    session_id: Option<String>,
    now_ms: u64,
    catalog: Option<Value>,
    pending_calls: Vec<(String, Value)>,
    pending_fetches: Vec<FetchKind>,
    picker: Option<PickerState>,
    pending_model_ref: Option<Value>,
    pending_skill: Option<String>,
    pending_files: Vec<String>,
    pending_clipboard: Option<String>,
    pending_switch: Option<String>,
    probe: CursorProbe,
    theme: Theme,
    probe_result: Option<u16>,
    fullscreen_transcript: bool,
    approval_cursor: usize,
    transcript_scroll: u64,
    page: Option<Page>,
    turn_clock: TurnClock,
    turn_phase: &'static str,
    turn_input: u64,
    turn_output: u64,
    compacting: bool,
}

impl App {
    #[must_use]
    pub fn new(viewport: Viewport) -> Self {
        Self {
            store: TranscriptStore::new(),
            last_seq: None,
            pending_question: None,
            approval: None,
            viewport,
            markdown: MarkdownProcessor::new(),
            decoder: Decoder::new(),
            gestures: GestureState::new(),
            alt: AltScreen::new(),
            composer: String::new(),
            status: "idle",
            pending_tool: None,
            pending_prompt: None,
            pending_interrupt: false,
            pending_approval_decision: None,
            session_id: None,
            now_ms: 0,
            catalog: None,
            pending_calls: Vec::new(),
            pending_fetches: Vec::new(),
            picker: None,
            pending_model_ref: None,
            pending_skill: None,
            pending_files: Vec::new(),
            pending_clipboard: None,
            pending_switch: None,
            probe: CursorProbe::new(),
            theme: Theme::default(),
            probe_result: None,
            fullscreen_transcript: false,
            approval_cursor: 0,
            transcript_scroll: 0,
            page: None,
            turn_clock: TurnClock::default(),
            turn_phase: "Thinking",
            turn_input: 0,
            turn_output: 0,
            compacting: false,
        }
    }

    /// Start the turn clock at the current tick when no turn is timed.
    fn begin_turn_if_idle(&mut self) {
        if self.turn_clock.started_ms == 0 && self.now_ms > 0 {
            self.turn_clock.started_ms = self.now_ms as i64;
            self.turn_clock.waiting_since_ms = 0;
        }
    }

    /// Restart the turn clock and token progress for a fresh prompt.
    fn reset_turn_clock(&mut self) {
        self.turn_clock = TurnClock {
            started_ms: if self.now_ms > 0 {
                self.now_ms as i64
            } else {
                0
            },
            waiting_since_ms: 0,
        };
        self.turn_phase = "Thinking";
        self.turn_input = 0;
        self.turn_output = 0;
        self.compacting = false;
    }

    /// Freeze the turn clock while the turn waits on the user (approval
    /// or question) or on compaction; resume it afterwards (fx
    /// `syncWaitingClock`).
    fn sync_turn_waiting(&mut self) {
        let running =
            self.turn_clock.started_ms > 0 && matches!(self.status, "working" | "blocked");
        let waiting = self.compacting || self.approval.is_some() || self.pending_question.is_some();
        self.turn_clock.sync(running, waiting, self.now_ms as i64);
    }

    /// Add one step's `tokens` (`input`/`output`) to the turn progress.
    fn add_tokens_from(&mut self, data: &Value) {
        if let Some(tokens) = data.get("tokens") {
            if let Some(input) = tokens.get("input").and_then(Value::as_i64) {
                self.turn_input = self.turn_input.saturating_add(input.max(0) as u64);
            }
            if let Some(output) = tokens.get("output").and_then(Value::as_i64) {
                self.turn_output = self.turn_output.saturating_add(output.max(0) as u64);
            }
        }
    }

    /// Replace the turn progress from a cumulative usage report.
    fn set_tokens_from(&mut self, data: &Value) {
        if let Some(tokens) = data.get("tokens") {
            if let Some(input) = tokens.get("input").and_then(Value::as_i64) {
                self.turn_input = input.max(0) as u64;
            }
            if let Some(output) = tokens.get("output").and_then(Value::as_i64) {
                self.turn_output = output.max(0) as u64;
            }
        }
    }

    /// The activity label the footer shows: the live turn row while a
    /// turn runs (or waits), then the completed-turn token summary.
    #[must_use]
    pub fn activity_label(&self) -> Option<String> {
        let now = self.now_ms as i64;
        if self.compacting || matches!(self.status, "working" | "blocked") {
            let lit = self.turn_clock.blink_visible(now).unwrap_or(true);
            return Some(turn_label(
                self.turn_phase,
                self.turn_clock.seconds(now),
                self.turn_input,
                self.turn_output,
                lit,
            ));
        }
        if matches!(self.status, "done" | "error") && (self.turn_input > 0 || self.turn_output > 0)
        {
            return Some(completed_turn_label(self.turn_input, self.turn_output));
        }
        None
    }

    /// Advance the app clock to `now_ms` and sync the turn clock.
    /// Returns whether a turn is live, so the loop repaints the blinking
    /// activity row without waiting for the next event.
    pub fn tick(&mut self, now_ms: u64) -> bool {
        self.now_ms = now_ms;
        self.sync_turn_waiting();
        self.turn_clock.started_ms > 0 && matches!(self.status, "working" | "blocked")
    }

    /// Apply one server event frame to the model / interactions. Pure with
    /// respect to I/O: no network, no tty.
    pub fn on_event(&mut self, frame: &Frame) {
        if frame.kind == "server.connected" {
            return;
        }
        // Durable cursor only moves forward (exclusive `after` on replay).
        // Advance before the match so early-return branches still track it.
        if let Some(seq) = frame.seq
            && self.last_seq.is_none_or(|last| seq > last)
        {
            self.last_seq = Some(seq);
        }
        if frame.kind.starts_with("session.") && frame.kind.ends_with(".delta") {
            if frame.kind == "session.reasoning.delta" {
                self.turn_phase = "Thinking";
                self.begin_turn_if_idle();
                self.status = "working";
                self.sync_turn_waiting();
                return; // reasoning is not shown inline in the first version
            }
            if let Some(text) = frame.data.get("text").and_then(Value::as_str) {
                // Stream into the tail immediately (zero-alloc append); the
                // markdown processor still detects table/code completions.
                self.store.stream_append(text);
                for event in self.markdown.push(text) {
                    if !matches!(event, PaintEvent::Text(_)) {
                        self.store.apply(event);
                    }
                }
            }
            self.turn_phase = "Generating";
            self.begin_turn_if_idle();
            self.status = "working";
            self.sync_turn_waiting();
            return;
        }
        match frame.kind.as_str() {
            "session.step.started" => {
                self.turn_phase = "Thinking";
                self.begin_turn_if_idle();
                self.status = "working";
                self.sync_turn_waiting();
            }
            "session.step.streamed" => {
                self.turn_phase = "Generating";
                self.begin_turn_if_idle();
                self.status = "working";
                self.sync_turn_waiting();
            }
            "session.step.ended" | "session.step.failed" => {
                self.add_tokens_from(&frame.data);
                self.sync_turn_waiting();
            }
            "session.usage.updated" => {
                self.set_tokens_from(&frame.data);
            }
            "session.tool.called" | "session.tool.input.delta" | "session.tool.progress" => {
                let name = frame
                    .data
                    .get("tool")
                    .and_then(Value::as_str)
                    .unwrap_or("tool");
                let summary = frame
                    .data
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("running");
                let id = self.store.push_entry(
                    EntryKind::RawBytes,
                    &format!("• {name} {summary}"),
                    false,
                );
                self.pending_tool = Some(id);
                self.turn_phase = "Running";
                self.begin_turn_if_idle();
                self.status = "working";
                self.sync_turn_waiting();
            }
            "session.tool.success" | "session.tool.failed" => {
                if let Some(id) = self.pending_tool.take() {
                    self.store.finalize(id);
                }
            }
            "session.execution.succeeded" => {
                for event in self.markdown.flush() {
                    self.store.apply(event);
                }
                self.status = "done";
                self.sync_turn_waiting();
            }
            "session.execution.failed" | "session.execution.interrupted" => {
                for event in self.markdown.flush() {
                    self.store.apply(event);
                }
                self.status = "error";
                self.sync_turn_waiting();
            }
            "permission.asked" => {
                // `permission.asked` carries the full Asked shape
                // (id/sessionID/action/resources/save/source); the id alone
                // keys the reply call.
                if let Some(request_id) = frame.data.get("id").and_then(Value::as_str) {
                    let action = frame
                        .data
                        .get("action")
                        .and_then(Value::as_str)
                        .unwrap_or("tool");
                    let resources: Vec<String> = frame
                        .data
                        .get("resources")
                        .and_then(Value::as_array)
                        .map_or_else(Vec::new, |items| {
                            items
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        });
                    let description = frame
                        .data
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| {
                            if resources.is_empty() {
                                format!("approve {action}?")
                            } else {
                                format!("approve {action} {}?", resources.join(", "))
                            }
                        });
                    let file = resources.first().cloned();
                    self.store
                        .push_entry(EntryKind::SemanticNotice, &description, false);
                    self.approval = Some(ApprovalFacts {
                        request_id: request_id.to_owned(),
                        settled_generation: 0,
                        file,
                        diff_visible: false,
                        controls_visible: false,
                        document: approval_document(&frame.data, &description),
                        scroll: 0,
                    });
                    self.approval_cursor = 0;
                    self.composer.clear();
                    self.status = "blocked";
                    self.sync_turn_waiting();
                }
            }
            "permission.replied" => {
                self.approval = None;
                self.status = "working";
                self.sync_turn_waiting();
            }
            "form.created" => {
                let fallback_session = self.session_id.clone().unwrap_or_default();
                if let Some(form) = parse_question_form(&frame.data, &fallback_session) {
                    self.pending_question = Some(form);
                    self.composer.clear();
                    self.status = "blocked";
                    self.sync_turn_waiting();
                }
            }
            "form.replied" | "form.cancelled" => {
                self.pending_question = None;
                self.status = "working";
                self.sync_turn_waiting();
            }
            "session.renamed" => {
                if let Some(title) = frame.data.get("title").and_then(Value::as_str) {
                    self.store.push_entry(
                        EntryKind::SemanticNotice,
                        &format!("session: {title}"),
                        true,
                    );
                }
            }
            "session.compaction.started" => {
                self.compacting = true;
                self.turn_phase = "Compacting";
                self.begin_turn_if_idle();
                self.sync_turn_waiting();
            }
            "session.compaction.completed" => {
                self.compacting = false;
                self.store
                    .push_entry(EntryKind::SemanticNotice, "context compacted", true);
                self.sync_turn_waiting();
            }
            other
                if other.starts_with("shell.")
                    || other.contains("job")
                    || other.starts_with("mcp.") =>
            {
                self.store
                    .push_entry(EntryKind::SemanticNotice, other, true);
            }
            _ => {}
        }
    }

    /// Feed terminal input bytes into the decoder and apply actions. Returns
    /// `true` when the caller should quit.
    pub fn on_input(&mut self, bytes: &[u8], now_ms: u64, unread: bool) -> Result<bool> {
        self.now_ms = now_ms;
        self.decoder.feed(bytes);
        for action in self.decoder.flush_due(now_ms, unread) {
            if self.apply_action(action)? {
                return Ok(true);
            }
        }
        for action in self.decoder.drain() {
            if self.apply_action(action)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn apply_action(&mut self, action: Action) -> Result<bool> {
        // Ctrl+O owns the screen toggle before any mode below sees the key.
        if matches!(action, Action::Key("ctrl+o")) {
            if self.page.is_some() {
                self.page = None;
            } else if self.pending_question.is_none() {
                self.fullscreen_transcript = !self.fullscreen_transcript;
                if !self.fullscreen_transcript {
                    self.transcript_scroll = 0;
                }
            }
            return Ok(false);
        }
        // A full-screen page owns navigation keys; typing never reaches the
        // composer while it is open.
        if self.page.is_some() {
            // `/settings` is editable: ↑↓ choose agent/model, Enter opens
            // the matching picker and closes the page. Other pages scroll.
            if self
                .page
                .as_ref()
                .is_some_and(|p| p.kind == PageKind::Settings)
            {
                match action {
                    Action::Key("up") => {
                        if let Some(page) = &mut self.page {
                            page.choice = 0;
                        }
                    }
                    Action::Key("down") => {
                        if let Some(page) = &mut self.page {
                            page.choice = 1;
                        }
                    }
                    Action::Key("enter") => {
                        let choice = self.page.as_ref().map_or(0, |page| page.choice);
                        self.page = None;
                        if choice == 0 {
                            self.open_agent_picker();
                        } else {
                            self.open_model_picker();
                        }
                    }
                    Action::Key("escape") => self.page = None,
                    _ => {}
                }
                return Ok(false);
            }
            match &action {
                Action::Key("up") => {
                    if let Some(page) = &mut self.page {
                        page.scroll = page.scroll.saturating_sub(1);
                    }
                }
                Action::Key("down") => {
                    if let Some(page) = &mut self.page {
                        page.scroll = page.scroll.saturating_add(1);
                    }
                }
                Action::Key("escape") => self.page = None,
                _ => {}
            }
            return Ok(false);
        }
        // The full-screen transcript scrolls with the arrows and exits on
        // Esc or Ctrl+O; no key edits the hidden composer.
        if self.fullscreen_transcript {
            match &action {
                Action::Key("up") => {
                    self.transcript_scroll = self.transcript_scroll.saturating_add(1);
                }
                Action::Key("down") => {
                    self.transcript_scroll = self.transcript_scroll.saturating_sub(1);
                }
                Action::Key("pageup") => {
                    self.transcript_scroll = self.transcript_scroll.saturating_add(10);
                }
                Action::Key("pagedown") => {
                    self.transcript_scroll = self.transcript_scroll.saturating_sub(10);
                }
                Action::Key("escape") => {
                    self.fullscreen_transcript = false;
                    self.transcript_scroll = 0;
                }
                _ => {}
            }
            return Ok(false);
        }
        match action {
            Action::Text(text) | Action::Paste(text) => {
                let clean = sanitize_visible(&text);
                // While an approval is pending, y/a/n are decisions, not
                // text. Affirmative keys fail closed until every readiness
                // credential holds (diff visible at this geometry); reject
                // is always safe.
                if let Some(facts) = self.approval.as_ref() {
                    let decision = match clean.trim() {
                        "y" => Some("once"),
                        "a" => Some("always"),
                        "n" => Some("reject"),
                        _ => None,
                    };
                    if let Some(decision) = decision {
                        if decision == "reject"
                            || approval_readiness(facts, &self.viewport) == Readiness::Ready
                        {
                            self.pending_approval_decision =
                                Some((facts.request_id.clone(), decision));
                        } else {
                            self.notice("approval not ready — review the diff first");
                        }
                        return Ok(false);
                    }
                }
                // While a picker is open, typed text does not edit the composer.
                if self.picker.is_some() {
                    return Ok(false);
                }
                // A pending question takes digits as choices and any other
                // text as its free-form answer buffer.
                if self.pending_question.is_some() {
                    if let Ok(digit) = clean.trim().parse::<usize>()
                        && digit > 0
                    {
                        self.answer_question_digit(digit);
                        return Ok(false);
                    }
                    self.composer.push_str(&clean);
                    return Ok(false);
                }
                // Control bytes must never reach the target grid: they would
                // either inject terminal sequences or fail the shadow verify.
                self.composer.push_str(&clean);
            }
            Action::Key(name) => match name {
                "enter" => {
                    if self.approval.is_some() {
                        self.confirm_approval_cursor();
                    } else if self.pending_question.is_some() {
                        self.confirm_question();
                    } else if self.picker.is_some() {
                        self.confirm_picker();
                    } else {
                        let text = std::mem::take(&mut self.composer);
                        if text.trim().starts_with('/') {
                            if self.handle_command(&text) {
                                return Ok(true);
                            }
                        } else if !text.trim().is_empty() {
                            let clean = sanitize_visible(&text);
                            self.store.push_entry(EntryKind::UserTurn, &clean, false);
                            self.pending_prompt = Some(clean);
                            self.reset_turn_clock();
                            self.status = "working";
                        }
                    }
                }
                "pageup" => {
                    if let Some(facts) = &mut self.approval {
                        let max = approval_max_scroll(facts, &self.viewport);
                        facts.scroll = facts.scroll.saturating_add(10).min(max as u64);
                    }
                }
                "pagedown" => {
                    if let Some(facts) = &mut self.approval {
                        facts.scroll = facts.scroll.saturating_sub(10);
                    }
                }
                "up" => {
                    if self.approval.is_some() {
                        // ↑ advances the review document first (toward its
                        // end); at the end it moves the choice cursor.
                        let max = self
                            .approval
                            .as_ref()
                            .map_or(0, |facts| approval_max_scroll(facts, &self.viewport));
                        if let Some(facts) = &mut self.approval {
                            let next = facts.scroll.saturating_add(1).min(max as u64);
                            if next > facts.scroll {
                                facts.scroll = next;
                            } else {
                                self.move_approval_cursor(-1);
                            }
                        }
                    } else if self.pending_question.is_some() {
                        self.move_question_choice(-1);
                    } else if let Some(state) = &mut self.picker {
                        state.inner.move_selection(-1);
                    }
                }
                "down" => {
                    if self.approval.is_some() {
                        // ↓ pulls the review document back first; at scroll
                        // 0 it moves the choice cursor.
                        if let Some(facts) = &mut self.approval
                            && facts.scroll > 0
                        {
                            facts.scroll = facts.scroll.saturating_sub(1);
                        } else {
                            self.move_approval_cursor(1);
                        }
                    } else if self.pending_question.is_some() {
                        self.move_question_choice(1);
                    } else if let Some(state) = &mut self.picker {
                        state.inner.move_selection(1);
                    }
                }
                "escape" => {
                    if self.pending_question.is_some() {
                        // Fail closed: only a reply settles a form, so Esc
                        // never cancels it implicitly.
                        self.notice("answer the question to continue");
                    } else if self.picker.is_some() {
                        self.picker = None;
                        self.pending_model_ref = None;
                    } else if self.gestures.on_esc(self.now_ms) == Gesture::InterruptTurn {
                        self.pending_interrupt = true;
                    }
                }
                "backspace" => {
                    if self.picker.is_none() {
                        self.composer.pop();
                    }
                }
                "tab" => {
                    if self.approval.is_some() {
                        self.move_approval_cursor(1);
                    } else if self.pending_question.is_some() {
                        self.finish_question_field();
                    }
                }
                "ctrl+c" if self.gestures.on_ctrl_c(self.now_ms) == Gesture::Quit => {
                    return Ok(true);
                }
                _ => {}
            },
            // CPR replies feed the resize probe and never reach the composer.
            Action::Reply(ReplyKind::Cpr { row, col } | ReplyKind::PrivateCpr { row, col }) => {
                if let ProbeFeed::Complete(row) = self.probe.feed_reply(row, col) {
                    self.probe_result = Some(row);
                }
            }
            // OSC 11 answers feed the theme probe; the DA fence after the
            // query settles an unanswered probe as the dark guess.
            Action::Reply(ReplyKind::Color(body)) => {
                self.feed_theme_reply(&body);
            }
            Action::Reply(ReplyKind::Da) => {
                let colorfgbg = std::env::var("COLORFGBG").ok();
                self.settle_theme_from_colorfgbg(colorfgbg.as_deref());
            }
            Action::Reply(_) | Action::Move { .. } => {}
        }
        Ok(false)
    }

    /// The question field currently being answered, if any.
    #[must_use]
    pub fn pending_question(&self) -> Option<&Question> {
        self.pending_question
            .as_ref()
            .and_then(|form| form.fields.get(form.index))
    }

    /// Whether the Ctrl+O full-screen transcript owns the screen.
    #[must_use]
    pub fn fullscreen_transcript(&self) -> bool {
        self.fullscreen_transcript
    }

    /// Lines scrolled up from the transcript tail in full-screen mode.
    #[must_use]
    pub fn transcript_scroll(&self) -> u64 {
        self.transcript_scroll
    }

    /// Which full-screen page (`/usage`, `/settings`) is open, if any.
    #[must_use]
    pub fn page_kind(&self) -> Option<PageKind> {
        self.page.as_ref().map(|page| page.kind)
    }

    /// Lines of the open full-screen page, when one is open.
    #[must_use]
    pub fn page_lines(&self) -> Option<&[String]> {
        self.page.as_ref().map(|page| page.lines.as_slice())
    }

    fn move_question_choice(&mut self, delta: i32) {
        let Some(form) = self.pending_question.as_mut() else {
            return;
        };
        let Some(field) = form.fields.get(form.index) else {
            return;
        };
        let len = field.options.len();
        if len == 0 {
            form.choice = 0;
            return;
        }
        form.choice = if delta < 0 {
            form.choice.checked_sub(1).unwrap_or(len - 1)
        } else {
            (form.choice + 1) % len
        };
    }

    fn answer_question_digit(&mut self, digit: usize) {
        let should_confirm = {
            let Some(form) = self.pending_question.as_mut() else {
                return;
            };
            let Some(field) = form.fields.get(form.index) else {
                return;
            };
            if digit == 0 || digit > field.options.len() {
                return;
            }
            form.choice = digit - 1;
            !field.multiple
        };
        if should_confirm {
            self.confirm_question();
        }
    }

    fn confirm_question(&mut self) {
        let Some((multiple, freeform, option)) = self.question_pending_answer() else {
            return;
        };
        if multiple {
            self.toggle_question_choice();
            return;
        }
        if freeform {
            let text = self.composer.trim().to_owned();
            if !text.is_empty() {
                self.submit_question_value(Value::String(text));
                return;
            }
        }
        if let Some(option) = option {
            self.submit_question_value(Value::String(option));
        }
    }

    fn finish_question_field(&mut self) {
        let selected = {
            let Some(form) = self.pending_question.as_ref() else {
                return;
            };
            let Some(field) = form.fields.get(form.index) else {
                return;
            };
            if !field.multiple {
                None
            } else {
                Some(form.toggled.clone())
            }
        };
        let Some(selected) = selected else {
            self.confirm_question();
            return;
        };
        if selected.is_empty() {
            self.notice("select at least one option (Enter toggles, Tab finishes)");
            return;
        }
        let values: Vec<Value> = selected.into_iter().map(Value::String).collect();
        self.submit_question_value(Value::Array(values));
    }

    fn question_pending_answer(&self) -> Option<(bool, bool, Option<String>)> {
        let form = self.pending_question.as_ref()?;
        let field = form.fields.get(form.index)?;
        Some((
            field.multiple,
            field.freeform,
            field.options.get(form.choice).cloned(),
        ))
    }

    fn toggle_question_choice(&mut self) {
        let value = {
            let Some(form) = self.pending_question.as_mut() else {
                return;
            };
            let Some(field) = form.fields.get(form.index) else {
                return;
            };
            let Some(value) = field.options.get(form.choice).cloned() else {
                return;
            };
            value
        };
        if let Some(form) = self.pending_question.as_mut() {
            if form.toggled.contains(&value) {
                form.toggled.retain(|item| item != &value);
            } else {
                form.toggled.push(value);
            }
        }
    }

    fn submit_question_value(&mut self, value: Value) {
        let done = {
            let Some(form) = self.pending_question.as_mut() else {
                return;
            };
            let Some(field) = form.fields.get(form.index) else {
                return;
            };
            let key = field.field_key.clone();
            form.answers.insert(key, value);
            if form.index + 1 >= form.fields.len() {
                true
            } else {
                form.index += 1;
                form.choice = 0;
                form.toggled.clear();
                false
            }
        };
        self.composer.clear();
        if done {
            if let Some(form) = self.pending_question.take() {
                let answer = Value::Object(form.answers);
                self.queue_call(
                    "form.reply",
                    serde_json::json!({
                        "sessionID": form.session_id,
                        "formID": form.id,
                        "answer": answer,
                    }),
                );
            }
            self.status = "working";
        }
    }

    /// Open the `/usage` page from a `session.get` result.
    pub fn show_usage(&mut self, result: &Value) {
        let lines = usage_lines(unwrap_data(result));
        self.open_page(PageKind::Usage, lines);
    }

    /// Open the `/help` page listing commands and keys.
    pub fn show_help(&mut self) {
        self.open_page(PageKind::Help, help_lines());
    }

    /// Open the `/settings` page from the current session and catalog.
    pub fn show_settings(&mut self, session: Option<&Value>) {
        let lines = settings_lines(
            session.map(unwrap_data),
            self.catalog.as_ref(),
            self.viewport,
        );
        self.open_page(PageKind::Settings, lines);
    }

    /// Open the `/status` page: runtime configuration and the session ID
    /// (fx `/status`), from the local state plus an optional `session.get`.
    pub fn show_status(&mut self, session: Option<&Value>) {
        let info = session.map(unwrap_data);
        let mut lines = vec!["status".to_owned()];
        let session_text = info
            .and_then(|info| field_text(info, &["id", "sessionID"]))
            .map(value_text)
            .filter(|text| !text.is_empty())
            .or_else(|| self.session_id.clone())
            .unwrap_or_else(|| "none".to_owned());
        lines.push(format!("session: {session_text}"));
        if let Some(info) = info {
            for (label, keys) in [("title", &["title"][..]), ("agent", &["agent"][..])] {
                if let Some(value) = field_text(info, keys) {
                    let text = value_text(value);
                    if !text.is_empty() {
                        lines.push(format!("{label}: {text}"));
                    }
                }
            }
            if let Some(model) = info.get("model") {
                let id = field_text(model, &["id", "modelID"]).map_or_else(String::new, value_text);
                if !id.is_empty() {
                    lines.push(format!("model: {id}"));
                }
            }
        }
        lines.push(format!("status: {}", self.status));
        lines.push(format!("theme: {}", self.theme_label()));
        lines.push(format!(
            "viewport: {}x{}",
            self.viewport.cols, self.viewport.rows
        ));
        if let Some(catalog) = self.catalog.as_ref() {
            let data = unwrap_data(catalog);
            if let Some(models) = data.get("models").and_then(Value::as_array) {
                lines.push(format!("catalog models: {}", models.len()));
            }
            if let Some(agents) = data.get("agents").and_then(Value::as_array) {
                lines.push(format!("catalog agents: {}", agents.len()));
            }
        }
        match self.last_seq {
            Some(seq) => lines.push(format!("last seq: {seq}")),
            None => lines.push("last seq: -".to_owned()),
        }
        self.open_page(PageKind::Status, lines);
    }

    /// Open the `/stats` page from local counters only (fx `/stats` shows
    /// terminal rendering counters; ox has no render-counter sink yet, so
    /// these are the session/transcript counters the TUI actually keeps).
    pub fn show_stats(&mut self) {
        let mut lines = vec!["stats".to_owned()];
        lines.push(format!(
            "session: {}",
            self.session_id.as_deref().unwrap_or("none")
        ));
        lines.push(format!("status: {}", self.status));
        lines.push(format!(
            "transcript entries: {}",
            self.store.entries().len()
        ));
        match self.last_seq {
            Some(seq) => lines.push(format!("last seq: {seq}")),
            None => lines.push("last seq: -".to_owned()),
        }
        lines.push(format!("turn input tokens: {}", self.turn_input));
        lines.push(format!("turn output tokens: {}", self.turn_output));
        lines.push(format!("theme: {}", self.theme_label()));
        lines.push(format!(
            "viewport: {}x{}",
            self.viewport.cols, self.viewport.rows
        ));
        if let Some(catalog) = self.catalog.as_ref() {
            let data = unwrap_data(catalog);
            if let Some(models) = data.get("models").and_then(Value::as_array) {
                lines.push(format!("catalog models: {}", models.len()));
            }
            if let Some(agents) = data.get("agents").and_then(Value::as_array) {
                lines.push(format!("catalog agents: {}", agents.len()));
            }
        }
        self.open_page(PageKind::Stats, lines);
    }

    /// Open the `/stats` page from a `session.stats` result, keeping the
    /// local transcript counters below the server aggregates.
    pub fn show_server_stats(&mut self, result: &Value) {
        let info = unwrap_data(result);
        let mut lines = vec!["stats".to_owned()];
        if let Some(range) = info.get("range") {
            let from = range.get("from").map_or_else(String::new, value_text);
            let to = range.get("to").map_or_else(String::new, value_text);
            if !from.is_empty() || !to.is_empty() {
                lines.push(format!("range: {from}..{to}"));
            }
        }
        for (label, key) in [
            ("sessions", "sessions"),
            ("subagents", "subagents"),
            ("prompts", "prompts"),
            ("steps", "steps"),
            ("active days", "activeDays"),
            ("streak", "streak"),
        ] {
            if let Some(value) = info.get(key) {
                lines.push(format!("{label}: {}", value_text(value)));
            }
        }
        if let Some(tokens) = info.get("tokens") {
            for (label, key) in [
                ("input", "input"),
                ("output", "output"),
                ("reasoning", "reasoning"),
            ] {
                if let Some(value) = tokens.get(key) {
                    lines.push(format!("tokens {label}: {}", value_text(value)));
                }
            }
            if let Some(cache) = tokens.get("cache") {
                let read = cache.get("read").map_or_else(String::new, value_text);
                let write = cache.get("write").map_or_else(String::new, value_text);
                lines.push(format!("tokens cache read/write: {read}/{write}"));
            }
        }
        if let Some(cost) = info.get("cost") {
            lines.push(format!("cost: {}", value_text(cost)));
        }
        if let Some(totals) = info.get("tools").and_then(|tools| tools.get("totals")) {
            for (label, key) in [
                ("calls", "calls"),
                ("succeeded", "succeeded"),
                ("failed", "failed"),
                ("unfinished", "unfinished"),
            ] {
                if let Some(value) = totals.get(key) {
                    lines.push(format!("tools {label}: {}", value_text(value)));
                }
            }
        }
        if let Some(models) = info.get("models").and_then(Value::as_array) {
            for model in models {
                let id = model
                    .get("model")
                    .and_then(|m| m.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if id.is_empty() {
                    continue;
                }
                let steps = model.get("steps").map_or_else(String::new, value_text);
                let cost = model.get("cost").map_or_else(String::new, value_text);
                lines.push(format!("model {id}: steps {steps}, cost {cost}"));
            }
        }
        lines.push(format!(
            "session: {}",
            self.session_id.as_deref().unwrap_or("none")
        ));
        lines.push(format!(
            "transcript entries: {}",
            self.store.entries().len()
        ));
        self.open_page(PageKind::Stats, lines);
    }

    /// The newest user message id in a `session.message.list` result
    /// (newest-first pages put it first); `/undo` reverts to before it.
    #[must_use]
    pub fn latest_user_message_id(result: &Value) -> Option<String> {
        Self::data_rows(result)
            .iter()
            .find(|message| message.get("type").and_then(Value::as_str) == Some("user"))
            .and_then(|message| message.get("id").and_then(Value::as_str))
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
    }

    fn theme_label(&self) -> &'static str {
        match self.theme {
            Theme::Probing => "probing",
            Theme::Light(_) => "light",
            Theme::Dark(_) => "dark",
        }
    }

    fn open_page(&mut self, kind: PageKind, lines: Vec<String>) {
        self.fullscreen_transcript = false;
        self.transcript_scroll = 0;
        self.page = Some(Page {
            kind,
            lines,
            scroll: 0,
            choice: 0,
        });
    }

    /// The approval choice currently marked, when an approval is pending.
    #[must_use]
    pub fn approval_cursor(&self) -> usize {
        self.approval_cursor
    }

    fn move_approval_cursor(&mut self, delta: i32) {
        let Some(facts) = &self.approval else {
            return;
        };
        let choices = ApprovalPresenter::choices(approval_readiness(facts, &self.viewport));
        if choices.is_empty() {
            self.approval_cursor = 0;
            return;
        }
        self.approval_cursor = if delta < 0 {
            self.approval_cursor
                .checked_sub(1)
                .unwrap_or(choices.len() - 1)
        } else {
            (self.approval_cursor + 1) % choices.len()
        };
    }

    fn confirm_approval_cursor(&mut self) {
        let Some(facts) = self.approval.as_ref() else {
            return;
        };
        let choices = ApprovalPresenter::choices(approval_readiness(facts, &self.viewport));
        let Some(choice) = choices.get(self.approval_cursor) else {
            return;
        };
        if !choice.enabled {
            self.notice("approval choice not available yet");
            return;
        }
        let decision = match self.approval_cursor {
            1 => "always",
            2 => "reject",
            _ => "once",
        };
        self.pending_approval_decision = Some((facts.request_id.clone(), decision));
    }

    fn notice(&mut self, text: &str) {
        self.store.push_entry(EntryKind::SemanticNotice, text, true);
    }

    fn queue_call(&mut self, method: &str, params: Value) {
        self.pending_calls.push((method.to_owned(), params));
    }

    fn open_picker(
        &mut self,
        kind: PickerKind,
        rows: Vec<CatalogRow>,
        aux: Vec<String>,
        flags: Vec<bool>,
    ) {
        if rows.is_empty() {
            self.notice("nothing to pick");
            return;
        }
        let mut inner = Picker::new();
        inner.set_rows(rows);
        self.picker = Some(PickerState {
            kind,
            inner,
            aux,
            flags,
        });
    }

    #[must_use]
    pub fn picker_is_open(&self) -> bool {
        self.picker.is_some()
    }

    fn confirm_picker(&mut self) {
        let Some(state) = self.picker.take() else {
            return;
        };
        let index = state.inner.index();
        let Some(row) = state.inner.selected() else {
            return;
        };
        let title = row.title.clone();
        let aux = state
            .aux
            .get(index)
            .cloned()
            .unwrap_or_else(|| row.id.clone());
        let flagged = state.flags.get(index).copied().unwrap_or(false);
        let session = self.session_id.clone().unwrap_or_default();
        match state.kind {
            PickerKind::Model => {
                let mut parts = aux.splitn(2, '\u{1f}');
                let provider = parts.next().unwrap_or_default();
                let model_id = parts.next().unwrap_or_default();
                let model = serde_json::json!({"providerID": provider, "id": model_id});
                let variants = self.model_variants(provider, model_id);
                if variants.is_empty() {
                    self.queue_call(
                        "session.model",
                        serde_json::json!({"sessionID": session, "model": model}),
                    );
                    self.notice(&format!("model: {title}"));
                } else {
                    self.pending_model_ref = Some(model);
                    self.open_effort_picker(variants);
                }
            }
            PickerKind::Effort => {
                if let Some(mut model) = self.pending_model_ref.take() {
                    model["variant"] = Value::String(aux);
                    self.queue_call(
                        "session.model",
                        serde_json::json!({"sessionID": session, "model": model}),
                    );
                    self.notice(&format!("effort: {title}"));
                }
            }
            PickerKind::Agent => {
                self.queue_call(
                    "session.agent",
                    serde_json::json!({"sessionID": session, "agent": aux}),
                );
                self.notice(&format!("agent: {title}"));
            }
            PickerKind::Provider => {
                self.open_model_picker_for(Some(&aux));
            }
            PickerKind::Skill => {
                self.pending_skill = Some(aux);
                self.notice(&format!("skill attached to next prompt: {title}"));
            }
            PickerKind::Session => {
                self.pending_switch = Some(aux);
            }
            PickerKind::Mcp => {
                let method = if flagged {
                    "mcp.disconnect"
                } else {
                    "mcp.connect"
                };
                self.queue_call(method, serde_json::json!({"server": aux}));
                self.notice(&format!("mcp {method}: {title}"));
            }
            PickerKind::PermissionSaved => {
                self.queue_call("permission.saved.clear", serde_json::json!({"id": aux}));
                self.notice(&format!("cleared saved permission: {title}"));
            }
        }
    }

    fn handle_command(&mut self, text: &str) -> bool {
        let cmd = text.split_whitespace().next().unwrap_or_default();
        let session = self.session_id.clone().unwrap_or_default();
        match cmd {
            "/quit" | "/exit" | "/close" => return true,
            "/model" => self.open_model_picker(),
            "/image" | "/img" => {
                let arg = text
                    .trim()
                    .strip_prefix(cmd)
                    .map(str::trim)
                    .unwrap_or_default();
                if arg.is_empty() {
                    self.notice("usage: /image <path>");
                } else {
                    let uri = if arg.starts_with("file://") || arg.starts_with("data:") {
                        arg.to_owned()
                    } else {
                        format!("file://{arg}")
                    };
                    self.pending_files.push(uri);
                    self.notice(&format!("attached: {arg}"));
                }
            }
            "/images" => {
                let arg = text
                    .trim()
                    .strip_prefix("/images")
                    .map(str::trim)
                    .unwrap_or_default();
                if arg == "clear" {
                    self.pending_files.clear();
                    self.notice("pending attachments cleared");
                } else if self.pending_files.is_empty() {
                    self.notice("no pending attachments");
                } else {
                    let list = self.pending_files.join(", ");
                    self.notice(&format!("pending attachments: {list}"));
                }
            }
            "/shell" => {
                let arg = text
                    .trim()
                    .strip_prefix("/shell")
                    .map(str::trim)
                    .unwrap_or_default();
                if arg.is_empty() {
                    self.notice("usage: /shell <command>");
                } else {
                    self.queue_call(
                        "session.shell",
                        serde_json::json!({"sessionID": session, "command": arg}),
                    );
                    self.notice(&format!("shell command queued: {arg}"));
                }
            }
            "/agent" | "/agents" => self.open_agent_picker(),
            "/effort" => {
                if self.pending_model_ref.is_some() {
                    self.open_effort_picker(vec![
                        "low".to_owned(),
                        "medium".to_owned(),
                        "high".to_owned(),
                    ]);
                } else {
                    self.notice("pick a model first with /model (effort follows)");
                    self.open_model_picker();
                }
            }
            "/slim" => self.pick_slim(),
            "/skills" | "/skill" => self.pending_fetches.push(FetchKind::Skills),
            "/mcp" => self.pending_fetches.push(FetchKind::Mcp),
            "/resume" | "/sessions" => self.pending_fetches.push(FetchKind::Sessions),
            "/transcript" => {
                self.fullscreen_transcript = !self.fullscreen_transcript;
                if !self.fullscreen_transcript {
                    self.transcript_scroll = 0;
                }
            }
            "/usage" | "/credits" | "/balance" => self.pending_fetches.push(FetchKind::Usage),
            "/status" => self.pending_fetches.push(FetchKind::Status),
            "/provider" => self.pending_fetches.push(FetchKind::Providers),
            "/undo" => self.pending_fetches.push(FetchKind::Undo),
            "/stats" => {
                self.show_stats();
                self.pending_fetches.push(FetchKind::Stats);
            }
            "/allowlist" => self.pending_fetches.push(FetchKind::Permissions),
            "/settings" => self.pending_fetches.push(FetchKind::Settings),
            "/fork" => self.queue_call("session.fork", serde_json::json!({"sessionID": session})),
            "/compact" => {
                self.queue_call("session.compact", serde_json::json!({"sessionID": session}))
            }
            "/copy" => {
                let arg = text
                    .trim()
                    .strip_prefix("/copy")
                    .map(str::trim)
                    .unwrap_or_default();
                if arg.is_empty() {
                    match self.latest_assistant_text() {
                        Some(latest) => {
                            self.queue_clipboard(&latest);
                            self.notice("copied latest answer");
                        }
                        None => self.notice("nothing to copy yet"),
                    }
                } else {
                    self.queue_clipboard(arg);
                    self.notice("copied");
                }
            }
            "/new" => self.queue_call("session.create", serde_json::json!({"title": "ox-tui"})),
            "/reset" => {
                self.queue_call("session.create", serde_json::json!({"title": "ox-tui"}));
                self.notice("session reset (fresh session)");
            }
            "/interrupt" => {
                self.queue_call(
                    "session.interrupt",
                    serde_json::json!({"sessionID": session}),
                );
                self.notice("interrupt requested");
            }
            "/rename" => {
                let title = text
                    .trim()
                    .strip_prefix("/rename")
                    .map(str::trim)
                    .unwrap_or_default();
                if title.is_empty() {
                    self.notice("usage: /rename <title>");
                } else {
                    self.queue_call(
                        "session.update",
                        serde_json::json!({"sessionID": session, "title": title}),
                    );
                    self.notice(&format!("session renamed: {title}"));
                }
            }
            "/permissions" => self.pending_fetches.push(FetchKind::Permissions),
            "/theme" => {
                let arg = text
                    .trim()
                    .strip_prefix("/theme")
                    .map(str::trim)
                    .unwrap_or_default();
                match arg {
                    "light" => {
                        self.theme = Theme::Light(None);
                        self.notice("theme: light");
                    }
                    "dark" => {
                        self.theme = Theme::Dark(None);
                        self.notice("theme: dark");
                    }
                    "" => {
                        let current = match self.theme {
                            Theme::Probing => "probing",
                            Theme::Light(_) => "light",
                            Theme::Dark(_) => "dark",
                        };
                        self.notice(&format!("theme: {current} (try /theme light|dark)"));
                    }
                    other => self.notice(&format!("theme: unknown '{other}' (light|dark)")),
                }
            }
            "/version" => {
                self.notice(&format!("ox-tui {}", env!("CARGO_PKG_VERSION")));
            }
            "/clear" => {
                self.store.reset();
                self.turn_clock = TurnClock::default();
                self.notice("transcript cleared");
            }
            "/help" => self.show_help(),
            other => self.notice(&format!("unknown command: {other} (try /help)")),
        }
        false
    }

    fn model_variants(&self, provider: &str, model_id: &str) -> Vec<String> {
        let Some(models) = self
            .catalog
            .as_ref()
            .and_then(|c| c.get("models"))
            .and_then(Value::as_array)
        else {
            return Vec::new();
        };
        for model in models {
            let mp = model
                .get("providerID")
                .or_else(|| model.get("provider"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let mid = model
                .get("id")
                .or_else(|| model.get("modelID"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if mp == provider && mid == model_id {
                let Some(variants) = model.get("variants").and_then(Value::as_array) else {
                    return Vec::new();
                };
                return variants
                    .iter()
                    .filter_map(|v| {
                        v.as_str()
                            .map(str::to_owned)
                            .or_else(|| v.get("id").and_then(Value::as_str).map(str::to_owned))
                    })
                    .collect();
            }
        }
        Vec::new()
    }

    fn catalog_models(&self) -> Option<&Vec<Value>> {
        self.catalog
            .as_ref()
            .and_then(|c| c.get("models"))
            .and_then(Value::as_array)
    }

    fn open_model_picker(&mut self) {
        self.open_model_picker_for(None);
    }

    fn open_model_picker_for(&mut self, provider_filter: Option<&str>) {
        let Some(models) = self.catalog_models().cloned() else {
            self.notice("catalog not loaded yet");
            return;
        };
        let mut rows = Vec::with_capacity(models.len());
        let mut aux = Vec::with_capacity(models.len());
        for model in &models {
            let provider = model
                .get("providerID")
                .or_else(|| model.get("provider"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if provider_filter.is_some_and(|filter| filter != provider) {
                continue;
            }
            let id = model
                .get("id")
                .or_else(|| model.get("modelID"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            rows.push(CatalogRow {
                id: id.to_owned(),
                title: model
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(id)
                    .to_owned(),
                subtitle: Some(provider.to_owned()),
            });
            aux.push(format!("{provider}\u{1f}{id}"));
        }
        let flags = vec![false; rows.len()];
        self.open_picker(PickerKind::Model, rows, aux, flags);
    }

    fn open_agent_picker(&mut self) {
        let Some(agents) = self
            .catalog
            .as_ref()
            .and_then(|c| c.get("agents"))
            .and_then(Value::as_array)
            .cloned()
        else {
            self.notice("catalog not loaded yet");
            return;
        };
        let mut rows = Vec::with_capacity(agents.len());
        let mut aux = Vec::with_capacity(agents.len());
        for agent in &agents {
            let id = agent
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            rows.push(CatalogRow {
                title: agent
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(&id)
                    .to_owned(),
                subtitle: agent.get("mode").and_then(Value::as_str).map(str::to_owned),
                id: id.clone(),
            });
            aux.push(id);
        }
        let flags = vec![false; rows.len()];
        self.open_picker(PickerKind::Agent, rows, aux, flags);
    }

    fn open_effort_picker(&mut self, variants: Vec<String>) {
        let rows: Vec<CatalogRow> = variants
            .iter()
            .map(|v| CatalogRow {
                id: v.clone(),
                title: v.clone(),
                subtitle: None,
            })
            .collect();
        let flags = vec![false; rows.len()];
        self.open_picker(PickerKind::Effort, rows, variants, flags);
    }

    fn pick_slim(&mut self) {
        let session = self.session_id.clone().unwrap_or_default();
        let Some(models) = self.catalog_models().cloned() else {
            self.notice("catalog not loaded yet");
            return;
        };
        for model in &models {
            let id = model
                .get("id")
                .or_else(|| model.get("modelID"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if id == "slim" {
                let provider = model
                    .get("providerID")
                    .or_else(|| model.get("provider"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                self.queue_call("session.model", serde_json::json!({"sessionID": session, "model": {"providerID": provider, "id": "slim"}}));
                self.notice("model: slim (one turn)");
                return;
            }
        }
        self.notice("/slim is not in the catalog");
    }

    fn data_rows(result: &Value) -> &[Value] {
        if let Some(rows) = result.get("data").and_then(Value::as_array) {
            return rows;
        }
        if let Some(rows) = result.as_array() {
            return rows;
        }
        &[]
    }

    pub fn open_picker_from_skills(&mut self, result: &Value) {
        let mut rows = Vec::new();
        let mut aux = Vec::new();
        for skill in Self::data_rows(result) {
            let id = skill
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            rows.push(CatalogRow {
                title: skill
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(&id)
                    .to_owned(),
                subtitle: skill
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                id: id.clone(),
            });
            aux.push(id);
        }
        let flags = vec![false; rows.len()];
        self.open_picker(PickerKind::Skill, rows, aux, flags);
    }

    pub fn open_picker_from_mcp(&mut self, result: &Value) {
        let mut rows = Vec::new();
        let mut aux = Vec::new();
        let mut flags = Vec::new();
        for server in Self::data_rows(result) {
            let name = server
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let status = server.get("status");
            let status_text = status
                .and_then(Value::as_str)
                .or_else(|| status.and_then(|v| v.get("status")).and_then(Value::as_str))
                .unwrap_or("unknown")
                .to_owned();
            let connected = status_text == "connected";
            rows.push(CatalogRow {
                title: name.clone(),
                subtitle: Some(status_text),
                id: name.clone(),
            });
            aux.push(name);
            flags.push(connected);
        }
        self.open_picker(PickerKind::Mcp, rows, aux, flags);
    }

    pub fn open_picker_from_sessions(&mut self, result: &Value) {
        let mut rows = Vec::new();
        let mut aux = Vec::new();
        for session in Self::data_rows(result) {
            let id = session
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            rows.push(CatalogRow {
                title: session
                    .get("title")
                    .or_else(|| session.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or(&id)
                    .to_owned(),
                subtitle: None,
                id: id.clone(),
            });
            aux.push(id);
        }
        let flags = vec![false; rows.len()];
        self.open_picker(PickerKind::Session, rows, aux, flags);
    }

    pub fn open_picker_from_permissions(&mut self, result: &Value) {
        let mut rows = Vec::new();
        let mut aux = Vec::new();
        for saved in Self::data_rows(result) {
            let id = saved
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let action = saved
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let resource = saved
                .get("resource")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            rows.push(CatalogRow {
                title: if resource.is_empty() {
                    action.clone()
                } else {
                    format!("{action} {resource}")
                },
                subtitle: Some(id.clone()),
                id: id.clone(),
            });
            aux.push(id);
        }
        let flags = vec![false; rows.len()];
        self.open_picker(PickerKind::PermissionSaved, rows, aux, flags);
    }

    pub fn open_picker_from_providers(&mut self, result: &Value) {
        let mut rows = Vec::new();
        let mut aux = Vec::new();
        for provider in Self::data_rows(result) {
            let id = provider
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if id.is_empty() {
                continue;
            }
            rows.push(CatalogRow {
                title: provider
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(&id)
                    .to_owned(),
                subtitle: provider
                    .get("activation")
                    .and_then(Value::as_str)
                    .or_else(|| provider.get("package").and_then(Value::as_str))
                    .map(str::to_owned),
                id: id.clone(),
            });
            aux.push(id);
        }
        let flags = vec![false; rows.len()];
        self.open_picker(PickerKind::Provider, rows, aux, flags);
    }

    #[must_use]
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    pub fn set_session_id(&mut self, session_id: Option<String>) {
        self.session_id = session_id;
    }

    pub fn take_pending_calls(&mut self) -> Vec<(String, Value)> {
        std::mem::take(&mut self.pending_calls)
    }

    pub fn take_switch(&mut self) -> Option<String> {
        self.pending_switch.take()
    }

    pub fn take_pending_skill(&mut self) -> Option<String> {
        self.pending_skill.take()
    }

    pub fn take_pending_files(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_files)
    }

    pub fn reset_for_session(&mut self, session_id: String) {
        self.store.reset();
        self.markdown = MarkdownProcessor::new();
        self.last_seq = None;
        self.composer.clear();
        self.approval = None;
        self.approval_cursor = 0;
        self.pending_question = None;
        self.pending_tool = None;
        self.pending_prompt = None;
        self.pending_skill = None;
        self.pending_files.clear();
        self.pending_model_ref = None;
        self.picker = None;
        self.fullscreen_transcript = false;
        self.transcript_scroll = 0;
        self.page = None;
        self.status = "idle";
        self.turn_clock = TurnClock::default();
        self.turn_phase = "Thinking";
        self.turn_input = 0;
        self.turn_output = 0;
        self.compacting = false;
        self.session_id = Some(session_id);
    }

    #[must_use]
    pub fn probe_can_begin(&self) -> bool {
        self.probe.can_begin()
    }

    pub fn begin_probe(&mut self, now_ms: u64) -> bool {
        self.probe.begin(now_ms)
    }

    pub fn poll_probe(&mut self, now_ms: u64) -> bool {
        self.probe.poll(now_ms)
    }

    pub fn take_probe_result(&mut self) -> Option<u16> {
        self.probe_result.take()
    }

    /// Current theme knowledge after startup detection.
    #[must_use]
    pub fn theme(&self) -> Theme {
        self.theme
    }

    /// Whether the OSC 11 probe is still waiting for its reply/fence.
    #[must_use]
    pub fn theme_probing(&self) -> bool {
        self.theme == Theme::Probing
    }

    /// Settle the theme during startup: an explicit pin wins, otherwise
    /// the probe is marked pending until its reply (or the DA fence)
    /// arrives.
    pub fn begin_theme_probe(&mut self, pinned: Option<bool>) {
        self.theme = match pinned {
            Some(true) => Theme::Light(None),
            Some(false) => Theme::Dark(None),
            None => Theme::Probing,
        };
    }

    /// Feed one OSC 11 reply body into the theme probe; returns true when
    /// the body settled the theme.
    pub fn feed_theme_reply(&mut self, body: &str) -> bool {
        if self.theme != Theme::Probing {
            return false;
        }
        let Some(background) = crate::term::parse_osc11(body) else {
            return false;
        };
        self.theme = if background.light {
            Theme::Light(Some(background.rgb))
        } else {
            Theme::Dark(Some(background.rgb))
        };
        true
    }

    /// Settle an unanswered probe as the dark guess (DA fence seen, or
    /// deadline expired). Returns true when it changed anything.
    pub fn settle_theme_probe(&mut self) -> bool {
        if self.theme == Theme::Probing {
            self.theme = Theme::Dark(None);
            true
        } else {
            false
        }
    }

    /// Settle a still-probing theme from `COLORFGBG` (fx `detectTheme`'s
    /// second source); returns true when it changed anything. Falls back
    /// to the dark guess when the variable names no background.
    pub fn settle_theme_from_colorfgbg(&mut self, value: Option<&str>) -> bool {
        if self.theme != Theme::Probing {
            return false;
        }
        self.theme = match value.and_then(crate::term::colorfgbg_light) {
            Some(true) => Theme::Light(None),
            _ => Theme::Dark(None),
        };
        true
    }

    /// Queue text for the OSC 52 clipboard write the main loop emits.
    /// Empty text is kept out (the encoder refuses it too).
    pub fn queue_clipboard(&mut self, text: &str) {
        if !text.is_empty() {
            self.pending_clipboard = Some(text.to_owned());
        }
    }

    /// Take queued clipboard text for this frame's OSC 52 write.
    pub fn take_clipboard(&mut self) -> Option<String> {
        self.pending_clipboard.take()
    }

    /// The latest non-empty transcript text, for `/copy` with no argument.
    fn latest_assistant_text(&self) -> Option<String> {
        self.store
            .entries()
            .iter()
            .rev()
            .find(|entry| {
                matches!(
                    entry.kind,
                    EntryKind::AssistantText | EntryKind::AssistantCodeBlock
                ) && !entry.source.trim().is_empty()
            })
            .map(|entry| entry.source.trim().to_owned())
    }

    pub fn take_prompt(&mut self) -> Option<String> {
        self.pending_prompt.take()
    }

    /// Take an explicit approval decision (request id, decision word).
    pub fn take_approval_decision(&mut self) -> Option<(String, &'static str)> {
        self.pending_approval_decision.take()
    }

    pub fn take_interrupt(&mut self) -> bool {
        std::mem::take(&mut self.pending_interrupt)
    }

    /// Install the catalog fetched at startup via `catalog.list`.
    pub fn set_catalog(&mut self, catalog: Option<Value>) {
        self.catalog = catalog;
    }

    #[must_use]
    pub fn catalog(&self) -> Option<&Value> {
        self.catalog.as_ref()
    }

    #[must_use]
    pub fn viewport(&self) -> Viewport {
        self.viewport
    }

    /// Replace the viewport geometry (SIGWINCH). The next frame diffs
    /// against the previous shadow at the new size.
    pub fn set_viewport(&mut self, viewport: Viewport) {
        self.viewport = viewport;
    }

    #[must_use]
    pub fn store(&self) -> &TranscriptStore {
        &self.store
    }

    #[must_use]
    pub fn last_seq(&self) -> Option<i64> {
        self.last_seq
    }

    #[must_use]
    pub fn status(&self) -> &'static str {
        self.status
    }

    #[must_use]
    pub fn approval(&self) -> Option<&ApprovalFacts> {
        self.approval.as_ref()
    }

    #[must_use]
    pub fn composer(&self) -> &str {
        &self.composer
    }

    /// Record the geometry at which the approval diff was fully visible.
    /// The document must have been scrolled to its end first (fx
    /// `screenCommitSupportsAffirmative`): a frame committed mid-scroll
    /// proves the chrome, not that the tail was reviewed.
    pub fn settle_approval(&mut self) {
        if let Some(facts) = &mut self.approval {
            if facts.scroll < approval_max_scroll(facts, &self.viewport) as u64 {
                return;
            }
            facts.settled_generation = u64::from(self.viewport.rows);
            facts.diff_visible = true;
            facts.controls_visible = true;
        }
    }

    /// Markdown events still pending at turn end.
    pub fn flush_markdown(&mut self) -> Vec<PaintEvent<'static>> {
        self.markdown.flush()
    }

    #[must_use]
    pub fn status_report(&self) -> Option<Vec<u8>> {
        let state = match self.status {
            "working" => "working",
            "done" => "done",
            "error" => "error",
            "blocked" => "blocked",
            _ => "idle",
        };
        let kind = if self.approval.is_some() {
            Some("permission")
        } else if self.pending_question.is_some() {
            Some("question")
        } else {
            None
        };
        ProgramStatus {
            state,
            id: None,
            kind,
            progress: None,
            app: "ox",
            title: None,
            msg: None,
        }
        .to_bytes()
        .ok()
    }

    #[must_use]
    pub fn resume_report(
        &self,
        session_id: Option<&str>,
        token: &str,
        now_s: u64,
    ) -> Option<Vec<u8>> {
        let mut argv: Vec<String> = std::env::args().collect();
        if let Some(id) = session_id {
            argv.push("--session".to_owned());
            argv.push(id.to_owned());
        }
        ResumeReport {
            pid: std::process::id(),
            session_id: session_id.map(str::to_owned),
            argv,
            cwd: std::env::current_dir()
                .ok()
                .map(|path| path.to_string_lossy().into_owned()),
        }
        .to_bytes(token, now_s)
        .ok()
    }

    #[must_use]
    pub fn alt(&self) -> &AltScreen {
        &self.alt
    }

    pub fn alt_mut(&mut self) -> &mut AltScreen {
        &mut self.alt
    }

    fn render_page(&self, page: &Page, prev: &Grid) -> Grid {
        let mut target = Grid::new(self.viewport.cols, self.viewport.rows);
        let title = match page.kind {
            PageKind::Usage => "usage",
            PageKind::Settings => "settings",
            PageKind::Help => "help",
            PageKind::Status => "status",
            PageKind::Stats => "stats",
        };
        write_text_row(&mut target, 1, self.viewport.cols, title);
        let visible = usize::from(self.viewport.rows.saturating_sub(2)).max(1);
        let start = usize::try_from(page.scroll).unwrap_or(usize::MAX);
        let start = start.min(page.lines.len());
        for (offset, line) in page.lines.iter().skip(start).take(visible).enumerate() {
            let marked: Cow<'_, str> = if page.kind == PageKind::Settings
                && (line.starts_with("agent:") || line.starts_with("model:"))
            {
                let selected = (line.starts_with("agent:") && page.choice == 0)
                    || (line.starts_with("model:") && page.choice == 1);
                Cow::Owned(format!("{} {line}", if selected { "›" } else { " " }))
            } else {
                Cow::Borrowed(line.as_str())
            };
            write_text_row(
                &mut target,
                u16::try_from(offset + 2).unwrap_or(u16::MAX),
                self.viewport.cols,
                &marked,
            );
        }
        if self.viewport.rows >= 2 {
            let hint = if page.kind == PageKind::Settings {
                "↑↓ select · Enter apply · Esc closes"
            } else {
                "Esc closes · ↑↓ scroll"
            };
            write_text_row(&mut target, self.viewport.rows, self.viewport.cols, hint);
        }
        target.cursor_row = 1;
        target.cursor_col = 1;
        target.autowrap = prev.autowrap;
        target.pending_wrap = prev.pending_wrap;
        target
    }

    fn render_fullscreen_transcript(&self, prev: &Grid) -> Grid {
        let mut target = Grid::new(self.viewport.cols, self.viewport.rows);
        write_text_row(
            &mut target,
            1,
            self.viewport.cols,
            "transcript — Ctrl+O/Esc to exit",
        );
        let mut lines: Vec<&str> = Vec::new();
        for entry in self.store.entries() {
            if entry.hide_inline {
                continue;
            }
            lines.extend(entry.source.lines());
        }
        let visible = usize::from(self.viewport.rows.saturating_sub(1)).max(1);
        let scroll = usize::try_from(self.transcript_scroll).unwrap_or(usize::MAX);
        let max_start = lines.len().saturating_sub(visible);
        let start = max_start.saturating_sub(scroll);
        for (offset, line) in lines.iter().skip(start).take(visible).enumerate() {
            write_text_row(
                &mut target,
                u16::try_from(offset + 2).unwrap_or(u16::MAX),
                self.viewport.cols,
                line,
            );
        }
        target.cursor_row = 1;
        target.cursor_col = 1;
        target.autowrap = prev.autowrap;
        target.pending_wrap = prev.pending_wrap;
        target
    }

    /// Build the target grid from the transcript for a frame. Body rows come
    /// from entries (one painted row per line, clipped to the body window);
    /// the footer band sits at the owned band bottom. Source text is never
    /// copied per frame — each cell borrows the entry's `str`.
    #[must_use]
    fn render_approval(&self, facts: &ApprovalFacts, prev: &Grid) -> Grid {
        let mut target = Grid::new(self.viewport.cols, self.viewport.rows);
        let title = match &facts.file {
            Some(file) => format!("approve? {file}"),
            None => "approve".to_owned(),
        };
        write_text_row(&mut target, 1, self.viewport.cols, &title);
        let document_rows = crate::ui::approval_document_rows(&self.viewport);
        let start = usize::try_from(facts.scroll).unwrap_or(usize::MAX);
        let start = start.min(facts.document.len());
        for (offset, line) in facts
            .document
            .iter()
            .skip(start)
            .take(document_rows)
            .enumerate()
        {
            write_text_row(
                &mut target,
                u16::try_from(offset + 2).unwrap_or(u16::MAX),
                self.viewport.cols,
                line,
            );
        }
        let divider_row = self
            .viewport
            .rows
            .saturating_sub(5)
            .max(u16::try_from(document_rows + 2).unwrap_or(u16::MAX));
        if divider_row <= self.viewport.rows {
            for index in 0..usize::from(self.viewport.cols) {
                let mut cell = crate::vt::BLANK;
                cell.ch = '\u{2500}';
                let idx = (usize::from(divider_row - 1) * usize::from(self.viewport.cols)) + index;
                if let Some(slot) = target.cells.get_mut(idx) {
                    *slot = cell;
                }
            }
        }
        let readiness = approval_readiness(facts, &self.viewport);
        let choices = ApprovalPresenter::choices(readiness);
        let mut prow = divider_row.saturating_add(1);
        let prompt = match readiness {
            Readiness::Ready => "choose \u{00B7} \u{2191}\u{2193} options \u{00B7} enter confirm",
            Readiness::NotReady { .. } => "scroll to the end to review \u{00B7} y/a/n or enter",
        };
        write_text_row(&mut target, prow, self.viewport.cols, prompt);
        prow = prow.saturating_add(1);
        for (index, choice) in choices.iter().enumerate() {
            if prow > self.viewport.rows {
                break;
            }
            let marker = if index == self.approval_cursor {
                "\u{203a} "
            } else {
                "  "
            };
            let mut line = format!("{marker}{}", choice.label);
            if let Some(hint) = &choice.hint {
                line.push_str(" (");
                line.push_str(hint);
                line.push(')');
            }
            write_text_row(&mut target, prow, self.viewport.cols, &line);
            prow = prow.saturating_add(1);
        }
        target.cursor_row = 1;
        target.cursor_col = 1;
        target.autowrap = prev.autowrap;
        target.pending_wrap = prev.pending_wrap;
        target
    }

    #[must_use]
    pub fn render_target(&self, prev: &Grid) -> Grid {
        if let Some(facts) = &self.approval {
            return self.render_approval(facts, prev);
        }
        if let Some(page) = &self.page {
            return self.render_page(page, prev);
        }
        if self.fullscreen_transcript {
            return self.render_fullscreen_transcript(prev);
        }
        let picker_rows = self
            .picker
            .as_ref()
            .map_or(0, |state| state.inner.visible().1.len() as u16);
        let approval_rows = if self.approval.is_some() { 5 } else { 0 };
        let question_rows = self.pending_question.as_ref().map_or(0, |form| {
            form.fields.get(form.index).map_or(0, |field| {
                QuestionPresenter::lines_selected(field, form.choice, false).len() as u16
            })
        });
        let activity = self.activity_label();
        let activity_rows = if activity.is_some() { 1 } else { 0 };
        let (layout, solution) = FrameLayout::solve(
            &self.viewport,
            1,
            FrameLayout::footer_height(
                &self.viewport,
                picker_rows + question_rows + approval_rows + activity_rows,
            ),
            self.viewport.rows,
        );
        let mut target = Grid::new(self.viewport.cols, self.viewport.rows);
        let body_rows = usize::from(layout.footer_top.saturating_sub(1));
        let mut row = 1u16;
        for entry in self.store.entries() {
            if entry.hide_inline || row as usize > body_rows {
                continue;
            }
            for line in entry.source.lines() {
                if row as usize > body_rows {
                    break;
                }
                for (index, ch) in line.chars().enumerate() {
                    if index >= usize::from(self.viewport.cols) {
                        break;
                    }
                    let mut cell = crate::vt::BLANK;
                    cell.ch = ch;
                    let idx = (usize::from(row - 1) * usize::from(self.viewport.cols)) + index;
                    if let Some(slot) = target.cells.get_mut(idx) {
                        *slot = cell;
                    }
                }
                row += 1;
            }
        }
        // Footer chrome: divider rows and a hint row bracket the composer
        // so an empty first frame is self-explaining instead of blank.
        const DIVIDER: char = '\u{2500}';
        const HINT: &str = "type to reply \u{00B7} Ctrl-C twice to quit";
        // DIVIDER repeated across the row; built inline to avoid an alloc.
        if layout.footer_top >= 1 && layout.footer_top <= self.viewport.rows {
            let row = layout.footer_top;
            for index in 0..usize::from(self.viewport.cols) {
                let mut cell = crate::vt::BLANK;
                cell.ch = DIVIDER;
                let idx = (usize::from(row - 1) * usize::from(self.viewport.cols)) + index;
                if let Some(slot) = target.cells.get_mut(idx) {
                    *slot = cell;
                }
            }
        }
        if solution.footer_height >= 3 {
            let hint_row = layout.footer_top.saturating_add(solution.footer_height - 1);
            write_text_row(&mut target, hint_row, self.viewport.cols, HINT);
        }
        // Activity row (turn clock, blink, token progress) directly
        // below the divider; the bands below start one row lower.
        let band_start = layout
            .footer_top
            .saturating_add(1)
            .saturating_add(activity_rows);
        if let Some(label) = &activity {
            let activity_row = layout.footer_top.saturating_add(1);
            let composer_row = layout
                .footer_top
                .saturating_add(solution.footer_height.saturating_sub(2));
            if activity_row < composer_row && activity_row <= self.viewport.rows {
                write_text_row(&mut target, activity_row, self.viewport.cols, label);
            }
        }
        // Pending approval band between the divider and the composer line.
        // Affirmative rows stay marked disabled until readiness settles;
        // the cursor row names the pending decision explicitly.
        if let Some(facts) = &self.approval {
            let readiness = approval_readiness(facts, &self.viewport);
            let choices = ApprovalPresenter::choices(readiness);
            let limit = layout
                .footer_top
                .saturating_add(solution.footer_height.saturating_sub(2));
            let mut prow = band_start;
            let mut lines: Vec<String> = Vec::with_capacity(choices.len() + 2);
            if let Some(file) = &facts.file {
                lines.push(format!("approve? {file}"));
            } else {
                lines.push("approve?".to_owned());
            }
            if let Readiness::NotReady { .. } = readiness {
                lines.push("review the request, then y/a/n or ↑↓ + Enter".to_owned());
            }
            for (index, choice) in choices.iter().enumerate() {
                let marker = if index == self.approval_cursor {
                    "› "
                } else {
                    "  "
                };
                let mut line = format!("{marker}{}", choice.label);
                if let Some(hint) = &choice.hint {
                    line.push_str(" (");
                    line.push_str(hint);
                    line.push(')');
                }
                lines.push(line);
            }
            for line in &lines {
                if prow >= limit || prow > self.viewport.rows {
                    break;
                }
                write_text_row(&mut target, prow, self.viewport.cols, line);
                prow = prow.saturating_add(1);
            }
        }
        // Pending question card between the divider and the composer line.
        if let Some(form) = &self.pending_question
            && let Some(current) = form.fields.get(form.index)
        {
            let lines =
                QuestionPresenter::lines_selected(current, form.choice, self.status == "working");
            let limit = layout
                .footer_top
                .saturating_add(solution.footer_height.saturating_sub(2));
            let mut prow = band_start;
            for line in &lines {
                if prow >= limit || prow > self.viewport.rows {
                    break;
                }
                write_text_row(&mut target, prow, self.viewport.cols, line);
                prow = prow.saturating_add(1);
            }
        }
        // Inline picker rows between the divider and the composer line.
        if let Some(state) = &self.picker {
            let (start, visible) = state.inner.visible();
            let selected = state.inner.index();
            let limit = layout
                .footer_top
                .saturating_add(solution.footer_height.saturating_sub(2));
            let mut prow = band_start;
            for (offset, row) in visible.iter().enumerate() {
                if prow >= limit || prow > self.viewport.rows {
                    break;
                }
                let marker = if start + offset == selected {
                    "\u{203a} "
                } else {
                    "  "
                };
                let mut line = String::with_capacity(marker.len() + row.title.len() + 24);
                line.push_str(marker);
                line.push_str(&row.title);
                if let Some(subtitle) = &row.subtitle {
                    line.push_str("  ");
                    line.push_str(subtitle);
                }
                write_text_row(&mut target, prow, self.viewport.cols, &line);
                prow = prow.saturating_add(1);
            }
        }
        // Composer line in the footer band.
        let composer_row = layout
            .footer_top
            .saturating_add(solution.footer_height.saturating_sub(2));
        if composer_row <= self.viewport.rows {
            for (index, ch) in self.composer.chars().enumerate() {
                if index >= usize::from(self.viewport.cols) {
                    break;
                }
                let mut cell = crate::vt::BLANK;
                cell.ch = ch;
                let idx = (usize::from(composer_row - 1) * usize::from(self.viewport.cols)) + index;
                if let Some(slot) = target.cells.get_mut(idx) {
                    *slot = cell;
                }
            }
        }
        // Cursor sits at the end of the composer line.
        target.cursor_row = composer_row.min(self.viewport.rows);
        target.cursor_col = (self.composer.chars().count() as u16 + 1).min(self.viewport.cols);
        target.autowrap = prev.autowrap;
        target.pending_wrap = prev.pending_wrap;
        target
    }

    /// Commit one frame: diff against the shadow, self-check the emitted
    /// bytes by replaying them, and only then hand them to the writer.
    pub(crate) fn commit_frame(&self, shadow: &Grid, writer: &mut TerminalOutput) -> Result<Grid> {
        let target = self.render_target(shadow);
        let bytes = diff_grids(shadow, &target, 1, self.viewport.rows);
        shadow.verify(&bytes, &target)?; // fail closed: never emit an unchecked frame
        writer.write_all(&bytes)?;
        Ok(target)
    }

    /// Post the pending prompt/interrupt. Event consumption lives in the
    /// async loop's `select!`, so a key press can commit a frame without
    /// waiting for the next RPC event.
    pub async fn dispatch(&mut self, client: &RpcClient) -> Result<()> {
        // Deferred picker fetches first: their rows open the inline picker.
        for fetch in std::mem::take(&mut self.pending_fetches) {
            match fetch {
                FetchKind::Skills => match client.call("skill.list", serde_json::json!({})).await {
                    Ok(result) => self.open_picker_from_skills(&result),
                    Err(error) => self.notice(&format!("skill.list failed: {error}")),
                },
                FetchKind::Mcp => match client.call("mcp.list", serde_json::json!({})).await {
                    Ok(result) => self.open_picker_from_mcp(&result),
                    Err(error) => self.notice(&format!("mcp.list failed: {error}")),
                },
                FetchKind::Sessions => {
                    match client.call("session.list", serde_json::json!({})).await {
                        Ok(result) => self.open_picker_from_sessions(&result),
                        Err(error) => self.notice(&format!("session.list failed: {error}")),
                    }
                }
                FetchKind::Usage => {
                    let session = self.session_id.clone().unwrap_or_default();
                    match client
                        .call("session.get", serde_json::json!({ "sessionID": session }))
                        .await
                    {
                        Ok(result) => self.show_usage(&result),
                        Err(error) => self.notice(&format!("session.get failed: {error}")),
                    }
                }
                FetchKind::Settings => {
                    let session = self.session_id.clone().unwrap_or_default();
                    let result = client
                        .call("session.get", serde_json::json!({ "sessionID": session }))
                        .await
                        .ok();
                    self.show_settings(result.as_ref());
                }
                FetchKind::Status => {
                    let session = self.session_id.clone().unwrap_or_default();
                    let result = client
                        .call("session.get", serde_json::json!({ "sessionID": session }))
                        .await
                        .ok();
                    self.show_status(result.as_ref());
                }
                FetchKind::Permissions => {
                    match client
                        .call("permission.saved.list", serde_json::json!({}))
                        .await
                    {
                        Ok(result) => self.open_picker_from_permissions(&result),
                        Err(error) => {
                            self.notice(&format!("permission.saved.list failed: {error}"))
                        }
                    }
                }
                FetchKind::Providers => {
                    match client.call("provider.list", serde_json::json!({})).await {
                        Ok(result) => self.open_picker_from_providers(&result),
                        Err(error) => self.notice(&format!("provider.list failed: {error}")),
                    }
                }
                FetchKind::Stats => match client.call("session.stats", serde_json::json!({})).await
                {
                    Ok(result) => self.show_server_stats(&result),
                    Err(error) => self.notice(&format!(
                        "session.stats failed: {error} (local counters shown)"
                    )),
                },
                FetchKind::Undo => {
                    let session = self.session_id.clone().unwrap_or_default();
                    match client
                        .call(
                            "session.message.list",
                            serde_json::json!({"sessionID": session, "order": "desc", "limit": 50}),
                        )
                        .await
                    {
                        Ok(result) => match Self::latest_user_message_id(&result) {
                            Some(message_id) => {
                                match client
                                    .call(
                                        "session.revert.stage",
                                        serde_json::json!({"sessionID": session, "messageID": message_id}),
                                    )
                                    .await
                                {
                                    Ok(_) => match client
                                        .call("session.revert.commit", serde_json::json!({"sessionID": session}))
                                        .await
                                    {
                                        Ok(_) => self.notice("undone last prompt"),
                                        Err(error) => {
                                            self.notice(&format!("session.revert.commit failed: {error}"))
                                        }
                                    },
                                    Err(error) => {
                                        self.notice(&format!("session.revert.stage failed: {error}"))
                                    }
                                }
                            }
                            None => self.notice("nothing to undo"),
                        },
                        Err(error) => self.notice(&format!("session.message.list failed: {error}")),
                    }
                }
            }
        }
        // Queued picker/command calls; fork/new report the switched session.
        for (method, params) in std::mem::take(&mut self.pending_calls) {
            match client.call(&method, params).await {
                Ok(result) => {
                    if method == "session.fork" || method == "session.create" {
                        let new_id = result
                            .get("data")
                            .and_then(|data| data.get("id"))
                            .or_else(|| result.get("id"))
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        if let Some(new_id) = new_id {
                            self.pending_switch = Some(new_id);
                        }
                    }
                }
                Err(error) => self.notice(&format!("{method} failed: {error}")),
            }
        }
        if let Some(prompt) = self.take_prompt() {
            let session = self.session_id.clone().unwrap_or_else(|| "new".to_owned());
            let mut params = serde_json::json!({ "sessionID": session, "text": prompt });
            if let Some(skill) = self.pending_skill.take() {
                params["skills"] = serde_json::json!([{ "id": skill }]);
            }
            let files = self.take_pending_files();
            if !files.is_empty() {
                params["files"] = serde_json::Value::Array(
                    files
                        .into_iter()
                        .map(|uri| serde_json::json!({ "uri": uri }))
                        .collect(),
                );
            }
            client.call("session.submit", params).await?;
        }
        if self.take_interrupt() {
            let session = self.session_id.as_deref().unwrap_or("new");
            client
                .call(
                    "session.interrupt",
                    serde_json::json!({ "sessionID": session }),
                )
                .await
                .ok();
        }
        Ok(())
    }
}

/// The RPC socket lives under the configured ox home.
fn rpc_socket_path() -> std::path::PathBuf {
    ox_schema::paths::run_dir().join("ox-rpc.sock")
}

async fn probe_rpc_socket(path: &std::path::Path) -> bool {
    tokio::net::UnixStream::connect(path).await.is_ok()
}

async fn wait_for_rpc_socket(path: &std::path::Path) -> Result<()> {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            if probe_rpc_socket(path).await {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await
    .context("ox-tui: spawned server did not open the RPC socket in 30s")
}

/// Spawn `ox serve` when no RPC socket is live. The child is owned by the
/// process and killed on drop; an existing server is never restarted.
struct ServerChildGuard {
    child: std::process::Child,
}

impl Drop for ServerChildGuard {
    fn drop(&mut self) {
        // Best-effort: never leave a server we started running after exit.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_server() -> Result<ServerChildGuard> {
    use std::process::{Command, Stdio};
    let candidates =
        std::iter::once(std::env::var_os("OX_SERVER_BIN").map(std::path::PathBuf::from))
            .chain(std::iter::once(std::env::current_exe().ok().and_then(
                |exe| {
                    exe.parent()
                        .map(|parent| parent.join(if cfg!(windows) { "ox.exe" } else { "ox" }))
                },
            )))
            .chain(std::iter::once(std::path::PathBuf::from("ox").into()))
            .flatten();
    let mut last_error = None;
    for candidate in candidates {
        let mut command = Command::new(&candidate);
        command
            .arg("serve")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match command.spawn() {
            Ok(child) => return Ok(ServerChildGuard { child }),
            Err(error) => last_error = Some(error),
        }
    }
    Err(anyhow::anyhow!(
        "ox-tui: no RPC socket and no usable ox server binary ({}); set OX_SERVER_BIN",
        last_error
            .map(|e| e.to_string())
            .unwrap_or_else(|| "not found".to_owned())
    ))
}

/// Raw mode guard: canonical input/ECHO/signals are disabled while the TUI
/// owns the tty; `Drop` restores the original termios on every exit path.
struct RawMode {
    fd: i32,
    original: libc::termios,
}

impl RawMode {
    fn enter() -> Option<Self> {
        // SAFETY: zeroed termios is valid POD storage for tcgetattr to fill.
        let mut original: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: fd 0 is stdin and `original` is a valid writable termios.
        if unsafe { libc::tcgetattr(0, &mut original) } != 0 {
            // Not a tty (e.g. a smoke run): no raw mode, nothing to restore.
            return None;
        }
        {
            let mut raw = original;
            raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG);
            raw.c_iflag &= !(libc::IXON | libc::ICRNL);
            raw.c_cc[libc::VMIN] = 1;
            raw.c_cc[libc::VTIME] = 0;
            // SAFETY: same fd and a fully initialised copy of the original
            // termios, so restoring in Drop is always valid.
            unsafe {
                libc::tcsetattr(0, libc::TCSANOW, &raw);
            }
        }
        Some(Self { fd: 0, original })
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        // SAFETY: `original` was read from this fd in `enter`; restoring it
        // cannot fail in a way that affects memory safety.
        unsafe {
            libc::tcsetattr(self.fd, libc::TCSANOW, &self.original);
        }
    }
}

/// Entry point for the `ox-tui` binary. Connects, restores session history
/// if resuming, then runs the loop until quit/gesture.
pub async fn run(opts: Options) -> Result<()> {
    let directory = match opts.directory {
        Some(directory) => directory,
        None => std::env::current_dir()?.to_string_lossy().into_owned(),
    };
    // 1. Locate the local RPC socket; spawn a server only when none accepts
    //    connections. Never unlink or kill a socket/process we did not create.
    let socket = rpc_socket_path();
    let _server_guard = if probe_rpc_socket(&socket).await {
        None
    } else {
        let guard = spawn_server()?;
        wait_for_rpc_socket(&socket).await?;
        Some(guard)
    };
    // 2. Handshake binds `directory` to this connection; the echoed
    //    directory is the single source for catalog/session calls.
    let client = RpcClient::connect(&socket, &directory).await?;
    // 3. Resume the given session or create one in the current directory.
    let mut session = match opts.session {
        Some(id) => id,
        None => {
            let created = client
                .call("session.create", serde_json::json!({ "title": "ox-tui" }))
                .await?;
            created
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("session.create result has no id"))?
                .to_owned()
        }
    };
    let (cols, rows) = terminal_size();
    let viewport = Viewport {
        cols,
        rows,
        composer_lines: 1,
    };
    let mut app = App::new(viewport);
    app.session_id = Some(session.clone());
    let mut stream = client.subscribe(&session, -1).await?;
    // Catalog is fetched once at startup via the RPC-native synthetic method.
    let catalog = client
        .call("catalog.list", serde_json::json!({}))
        .await
        .ok();
    app.set_catalog(catalog);

    // Drop guard first: every return path restores the terminal modes.
    let _raw = RawMode::enter();
    let mut tty = TerminalOutput::new();
    tty.write_all(crate::term::startup_modes().as_slice())?;
    // Theme detection (fx `detectTheme`): an OX_THEME pin settles at once
    // and sends nothing; otherwise OSC 11 + DA fence goes out before the
    // first frame, and COLORFGBG is the fallback if neither answers.
    let pinned = std::env::var("OX_THEME")
        .ok()
        .and_then(|value| crate::term::theme_override(Some(&value)));
    app.begin_theme_probe(pinned);
    if app.theme_probing() {
        tty.write_all(&crate::term::theme_probe_query())?;
    }
    // OSC 7577 resume hint (read-only; rex needs a trust rule to act on it).
    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Some(report) = app.resume_report(Some(&session), "ox-tui", now_s) {
        tty.write_all(&report)?;
    }
    tty.flush()?;

    // Non-blocking stdin: a blocking reader on a dedicated thread feeds a
    // channel so the async loop can wait on input and RPC events simultaneously.
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(64);
    tokio::task::spawn_blocking(move || {
        let mut stdin = io::stdin();
        let mut buffer = [0u8; 256];
        loop {
            match stdin.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.blocking_send(buffer[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let theme_deadline_ms = unix_ms().saturating_add(200);
    let mut sigwinch = signal(SignalKind::window_change())?;
    let mut resize = ResizeDriver::new();
    let mut shadow = app.render_target(&Grid::new(viewport.cols, viewport.rows));
    let initial = app.commit_frame(&shadow, &mut tty)?;
    shadow = initial;

    loop {
        tokio::select! {
            incoming = rx.recv() => {
                let Some(bytes) = incoming else { break };
                let now_ms = unix_ms();
                if app.on_input(&bytes, now_ms, false)? {
                    break;
                }
            }
            frame = stream.next() => {
                match frame? {
                    Some(frame) if frame.kind == "event.subscription.ended" => {
                        // Backpressure or shutdown ends this subscription.
                        // Resume from the higher of the reported seq and the
                        // last applied event; never replay backwards.
                        let after = frame
                            .seq
                            .into_iter()
                            .chain(app.last_seq())
                            .max()
                            .unwrap_or(-1);
                        stream = client.subscribe(&session, after).await?;
                    }
                    Some(frame) => {
                        // Scoped replay can deliver durable rows already
                        // seen; never move the cursor backwards.
                        if frame.seq.is_some_and(|seq| {
                            app.last_seq().is_some_and(|last| seq <= last)
                        }) {
                            // skip duplicate replay frame
                        } else {
                            app.on_event(&frame);
                        }
                    }
                    None => {
                        // The end notification drops the only sender, so the
                        // channel closes right after it. Reconnect from the
                        // last applied seq instead of leaving the TUI.
                        let after = app.last_seq().unwrap_or(-1);
                        stream = client.subscribe(&session, after).await?;
                    }
                }
            }
            _ = sigwinch.recv() => {
                // Re-read winsize: adopt the real geometry immediately
                // (the light phase keeps the shadow untouched until the
                // probe settles the reflow).
                let (cols, rows) = terminal_size();
                let mut current = app.viewport();
                current.cols = cols;
                current.rows = rows;
                app.set_viewport(current);
                resize.on_winch(rows, cols, unix_ms(), 100);
                if resize.phase() == ResizePhase::Light {
                    continue;
                }
            }
            // Resize-probe tick: send the dual-column CPR query once the
            // debounce passes, settle on its pair or on idle timeout.
            _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {
                let now = unix_ms();
                let activity_live = app.tick(now);
                if app.theme_probing() && now >= theme_deadline_ms {
                    let colorfgbg = std::env::var("COLORFGBG").ok();
                    app.settle_theme_from_colorfgbg(colorfgbg.as_deref());
                }
                if app.poll_probe(now) {
                    resize.on_probe_timeout();
                    let _ = resize.on_probe_unavailable();
                } else if let Some(actual_row) = app.take_probe_result() {
                    let _ = resize.on_probe_settled(actual_row);
                } else if resize.due(now) && resize.probe_eligible() && app.probe_can_begin() {
                    let in_tmux = std::env::var_os("TMUX").is_some();
                    let protocol = crate::term::probe::protocol_for_env(in_tmux);
                    let query = crate::term::probe::query_bytes(protocol, false);
                    if app.begin_probe(now) {
                        resize.on_probe_sent();
                        if tty.write_all(&query).is_err() {
                            break;
                        }
                        if tty.flush().is_err() {
                            break;
                        }
                        continue;
                    }
                } else if !activity_live {
                    continue;
                }
            }
        }
        app.dispatch(&client).await?;
        if let Some(text) = app.take_clipboard()
            && let Some(bytes) = crate::term::clipboard_write(&text)
        {
            tty.write_all(&bytes)?;
        }
        if let Some(new_session) = app.take_switch()
            && new_session != session
        {
            let old_subscription = stream.subscription_id().to_owned();
            let _ = client.unsubscribe(&old_subscription).await;
            drop(stream);
            session = new_session.clone();
            app.reset_for_session(new_session);
            stream = client.subscribe(&session, -1).await?;
        }
        shadow = app.commit_frame(&shadow, &mut tty)?;
        // A successfully committed frame means the approval diff was fully
        // rendered at this geometry: only now may its credentials settle.
        if app.approval().is_some() {
            app.settle_approval();
        }
        if let Some((id, decision)) = app.take_approval_decision() {
            let allowed = decision == "reject"
                || app.approval().is_some_and(|facts| {
                    crate::ui::approval_readiness(facts, &app.viewport())
                        == crate::ui::Readiness::Ready
                });
            if allowed {
                client
                    .call(
                        "permission.reply",
                        serde_json::json!({
                            "sessionID": session,
                            "requestID": id,
                            "decision": decision,
                        }),
                    )
                    .await?;
            }
        }
        if let Some(status) = app.status_report() {
            tty.write_all(&status)?;
        }
        tty.flush()?;
    }
    // Explicit reset on the normal path; `RawMode::drop` handles the rest.
    tty.write_all(&crate::term::shutdown_reset())?;
    tty.flush()?;
    Ok(())
}

/// Read the terminal size from stdout via `TIOCGWINSZ`. Falls back to
/// `clamp_viewport` (80x24) when not a tty or the size is zero.
fn terminal_size() -> (u16, u16) {
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Winsize {
        ws_row: u16,
        ws_col: u16,
        ws_xpixel: u16,
        ws_ypixel: u16,
    }
    let mut size = Winsize::default();
    // SAFETY: stdout fd is valid for the process lifetime; size is a plain
    // value buffer fully inside the stack frame.
    let rc = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &raw mut size) };
    if rc != 0 {
        return crate::frame::clamp_viewport(0, 0);
    }
    crate::frame::clamp_viewport(size.ws_col, size.ws_row)
}

/// The `data` payload of an RPC/HTTP result, or the value itself when the
/// payload was already unwrapped.
fn unwrap_data(value: &Value) -> &Value {
    value.get("data").unwrap_or(value)
}

/// Short display text for a JSON scalar used by the usage/settings pages.
fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        other => other.to_string(),
    }
}

fn field_text<'a>(object: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|key| object.get(*key))
}

/// `/help` page lines: the command surface and the keys that drive it.
fn help_lines() -> Vec<String> {
    vec![
        "help".to_owned(),
        "commands:".to_owned(),
        "  /model      pick a model (then /effort for its variants)".to_owned(),
        "  /agent      pick an agent".to_owned(),
        "  /effort     pick the reasoning effort of the pending model".to_owned(),
        "  /slim       pick from catalog models tagged slim".to_owned(),
        "  /skills     attach a skill to the next prompt".to_owned(),
        "  /mcp        connect or disconnect an MCP server".to_owned(),
        "  /compact    compact the session context".to_owned(),
        "  /fork       fork the session".to_owned(),
        "  /new        start a new session".to_owned(),
        "  /resume     resume another session".to_owned(),
        "  /transcript toggle the full-screen transcript (Ctrl+O)".to_owned(),
        "  /usage      show session tokens and cost".to_owned(),
        "  /settings   show session and catalog settings".to_owned(),
        "  /status     show runtime configuration and session".to_owned(),
        "  /provider   pick a provider, then a model from it".to_owned(),
        "  /undo       undo the last prompt".to_owned(),
        "  /stats      show session counters (local, then server stats)".to_owned(),
        "  /reset      reset to a fresh session".to_owned(),
        "  /credits    show session tokens and cost (/balance alias)".to_owned(),
        "  /copy [txt] copy text (or the latest answer) to the clipboard".to_owned(),
        "  /interrupt  interrupt the running turn".to_owned(),
        "  /rename <t> rename this session".to_owned(),
        "  /permissions clear a saved permission".to_owned(),
        "  /allowlist  clear a saved permission (alias of /permissions)".to_owned(),
        "  /agents     pick an agent (alias of /agent)".to_owned(),
        "  /theme [light|dark] show or pin the terminal theme".to_owned(),
        "  /version    show the ox-tui version".to_owned(),
        "  /clear      clear the transcript view".to_owned(),
        "  /close      close this TUI instance (quits)".to_owned(),
        "  /image <p>  attach a file to the next prompt (/img alias)".to_owned(),
        "  /images [clear] list or clear pending attachments".to_owned(),
        "  /shell <cmd> run a shell command in this session".to_owned(),
        "  /quit       quit (Ctrl-C twice also quits)".to_owned(),
        "keys:".to_owned(),
        "  ↑↓          move in pickers, questions and approvals".to_owned(),
        "  Enter       confirm the marked choice".to_owned(),
        "  Esc         close the picker/page, or interrupt the turn".to_owned(),
        "  Ctrl+O      toggle the full-screen transcript".to_owned(),
        "  Tab         finish a multi-select question".to_owned(),
        "approval:".to_owned(),
        "  y / a / n   allow once / always allow / reject (once the diff is reviewable)".to_owned(),
    ]
}

/// `/usage` page lines from a `session.get` info object.
fn usage_lines(info: &Value) -> Vec<String> {
    let mut lines = vec!["usage".to_owned()];
    for (label, keys) in [
        ("session", &["id", "sessionID"][..]),
        ("title", &["title"][..]),
        ("agent", &["agent"][..]),
    ] {
        if let Some(value) = field_text(info, keys) {
            let text = value_text(value);
            if !text.is_empty() {
                lines.push(format!("{label}: {text}"));
            }
        }
    }
    if let Some(model) = info.get("model") {
        let provider =
            field_text(model, &["providerID", "provider"]).map_or_else(String::new, value_text);
        let id = field_text(model, &["id", "modelID"]).map_or_else(String::new, value_text);
        let variant = model.get("variant").map_or_else(String::new, value_text);
        let mut text = format!("{provider}/{id}");
        if !variant.is_empty() {
            text.push('@');
            text.push_str(&variant);
        }
        if text != "/" {
            lines.push(format!("model: {text}"));
        }
    }
    if let Some(tokens) = info.get("tokens") {
        for (label, keys) in [
            ("input", &["input"][..]),
            ("output", &["output"][..]),
            ("reasoning", &["reasoning"][..]),
        ] {
            if let Some(value) = field_text(tokens, keys) {
                lines.push(format!("tokens {label}: {}", value_text(value)));
            }
        }
        if let Some(cache) = tokens.get("cache") {
            for (label, keys) in [("read", &["read"][..]), ("write", &["write"][..])] {
                if let Some(value) = field_text(cache, keys) {
                    lines.push(format!("tokens cache {label}: {}", value_text(value)));
                }
            }
        }
    }
    if let Some(cost) = info.get("cost") {
        lines.push(format!("cost: {}", value_text(cost)));
    }
    lines
}

/// `/settings` page lines from the session info and the startup catalog.
fn settings_lines(
    session: Option<&Value>,
    catalog: Option<&Value>,
    viewport: Viewport,
) -> Vec<String> {
    let mut lines = vec!["settings".to_owned()];
    if let Some(info) = session {
        for (label, keys) in [
            ("session", &["id", "sessionID"][..]),
            ("agent", &["agent"][..]),
        ] {
            if let Some(value) = field_text(info, keys) {
                let text = value_text(value);
                if !text.is_empty() {
                    lines.push(format!("{label}: {text}"));
                }
            }
        }
        if let Some(model) = info.get("model") {
            let id = field_text(model, &["id", "modelID"]).map_or_else(String::new, value_text);
            if !id.is_empty() {
                lines.push(format!("model: {id}"));
            }
        }
    }
    if let Some(catalog) = catalog {
        let data = unwrap_data(catalog);
        if let Some(models) = data.get("models").and_then(Value::as_array) {
            lines.push(format!("catalog models: {}", models.len()));
        }
        if let Some(agents) = data.get("agents").and_then(Value::as_array) {
            lines.push(format!("catalog agents: {}", agents.len()));
        }
    }
    lines.push(format!("viewport: {}x{}", viewport.cols, viewport.rows));
    lines.push("keys: ↑↓ select · Enter apply · Ctrl+O transcript · /effort /slim".to_owned());
    lines
}

/// Build the approval review document from a `permission.asked` payload:
/// description first, then any patch/diff/command text the request carries,
/// then the resource list. `Asked` today carries no patch/command body
/// (metadata is parentID only), so for edit/shell the resource lines are
/// the review content; when a future payload adds `patch`/`diff`/`command`
/// it is shown verbatim below the description.
fn approval_document(data: &Value, description: &str) -> Vec<String> {
    let mut lines = vec![description.to_owned()];
    for key in ["patch", "diff", "command"] {
        if let Some(text) = data.get(key).and_then(Value::as_str) {
            lines.extend(text.lines().map(str::to_owned));
        }
    }
    if let Some(items) = data.get("resources").and_then(Value::as_array) {
        for item in items.iter().filter_map(Value::as_str) {
            lines.push(format!("resource: {item}"));
        }
    }
    lines
}

/// Parse a `form.created` payload (`{"form": Form.Info}`) into the answering
/// state machine. The legacy bare `{id, prompt}` shape still yields one
/// free-form field so older tests and producers keep working.
fn parse_question_form(data: &Value, fallback_session: &str) -> Option<QuestionForm> {
    let form = data.get("form").unwrap_or(data);
    let id = form.get("id").and_then(Value::as_str)?.to_owned();
    let session_id = form
        .get("sessionID")
        .and_then(Value::as_str)
        .unwrap_or(fallback_session)
        .to_owned();
    let title = form
        .get("title")
        .or_else(|| data.get("prompt"))
        .and_then(Value::as_str)
        .unwrap_or("answer?")
        .to_owned();
    let mut fields: Vec<Question> = Vec::new();
    if let Some(raw_fields) = form.get("fields").and_then(Value::as_array) {
        for (index, raw) in raw_fields.iter().enumerate() {
            let field_type = raw.get("type").and_then(Value::as_str).unwrap_or("string");
            let fallback_key = format!("q{index}");
            let key = raw
                .get("key")
                .and_then(Value::as_str)
                .unwrap_or(&fallback_key)
                .to_owned();
            let prompt = raw
                .get("title")
                .or_else(|| raw.get("description"))
                .and_then(Value::as_str)
                .unwrap_or(&key)
                .to_owned();
            let options: Vec<String> =
                raw.get("options")
                    .and_then(Value::as_array)
                    .map_or_else(Vec::new, |items| {
                        items
                            .iter()
                            .filter_map(|item| {
                                item.get("value")
                                    .or_else(|| item.get("label"))
                                    .and_then(Value::as_str)
                                    .map(str::to_owned)
                            })
                            .collect()
                    });
            let custom = raw.get("custom").and_then(Value::as_bool);
            let (options, freeform, multiple) = match field_type {
                "multiselect" => (options, custom.unwrap_or(false), true),
                "boolean" => (vec!["true".to_owned(), "false".to_owned()], false, false),
                _ => {
                    let freeform = custom.unwrap_or(options.is_empty());
                    (options, freeform, false)
                }
            };
            fields.push(Question {
                id: id.clone(),
                session_id: session_id.clone(),
                field_key: key,
                prompt,
                options,
                freeform,
                multiple,
            });
        }
    }
    if fields.is_empty() {
        fields.push(Question {
            id: id.clone(),
            session_id: session_id.clone(),
            field_key: "q0".to_owned(),
            prompt: title,
            options: Vec::new(),
            freeform: true,
            multiple: false,
        });
    }
    Some(QuestionForm {
        id,
        session_id,
        fields,
        index: 0,
        choice: 0,
        toggled: Vec::new(),
        answers: serde_json::Map::new(),
    })
}

fn write_text_row(target: &mut Grid, row: u16, cols: u16, text: &str) {
    if row == 0 || row > target.rows {
        return;
    }
    for (index, ch) in text.chars().enumerate() {
        if index >= usize::from(cols) {
            break;
        }
        let mut cell = crate::vt::BLANK;
        cell.ch = ch;
        let idx = (usize::from(row - 1) * usize::from(cols)) + index;
        if let Some(slot) = target.cells.get_mut(idx) {
            *slot = cell;
        }
    }
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The tty writer with an owed-bytes queue: every frame is buffered before
/// being offered to stdout so a partial write never loses control bytes.
pub(crate) struct TerminalOutput {
    owed: OwedBytes,
    out: io::Stdout,
}

impl TerminalOutput {
    fn new() -> Self {
        Self {
            owed: OwedBytes::new(),
            out: io::stdout(),
        }
    }

    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.owed.push(bytes.to_vec());
        let frame = self.owed.take_all();
        match self.out.write_all(&frame) {
            Ok(()) => Ok(()),
            // A failed write puts the whole frame back at the head of the
            // queue so the next attempt keeps byte order (control bytes
            // never disappear).
            Err(error) => {
                self.owed.push(frame);
                Err(error)
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}
