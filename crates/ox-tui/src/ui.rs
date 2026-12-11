//! UI surfaces that live in the footer band: approval (fail-closed
//! readiness), inline catalog picker, question/wait cards. Decisions are
//! pure functions of recorded facts + geometry; this module never touches
//! the network — `app` executes the resulting action.

use crate::contracts::{ApprovalFacts, CatalogRow, Question, Viewport};

/// Whether the affirmative choices of an approval may be offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readiness {
    /// All credentials satisfied; offer yes/yes-always/no.
    Ready,
    /// Not yet visible/settled; yes choices rendered with `!` marker.
    NotReady {
        /// The first failing credential, for the status line.
        reason: NotReadyReason,
    },
}

/// Why the approval is not ready.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotReadyReason {
    /// Rows/cols differ from the recorded settled geometry.
    GeometryMismatch,
    /// The diff hunk is not fully visible.
    DiffHidden,
    /// Not all decision controls are rendered.
    ControlsHidden,
    /// A resize is in flight.
    Resizing,
}

/// Rows the approval screen leaves for the review document: the title row
/// plus the five bottom chrome rows (divider, prompt, three choices) are
/// reserved, so the document window is `rows - 6`, at least one row.
#[must_use]
pub fn approval_document_rows(viewport: &Viewport) -> usize {
    usize::from(viewport.rows).saturating_sub(6).max(1)
}

/// Largest document scroll offset at `viewport` geometry: the offset that
/// puts the last document line at the bottom of the window (0 when the
/// whole document fits).
#[must_use]
pub fn approval_max_scroll(facts: &ApprovalFacts, viewport: &Viewport) -> usize {
    facts
        .document
        .len()
        .saturating_sub(approval_document_rows(viewport))
}

/// Decide readiness from recorded facts and the current viewport. Any doubt
/// resolves to `NotReady` (fail closed — never auto-authorize).
#[must_use]
pub fn approval_readiness(facts: &ApprovalFacts, viewport: &Viewport) -> Readiness {
    // Geometry dissent is checked first: a stale layout cannot prove any of
    // the other credentials, regardless of what the facts claim.
    let expected_rows = facts.settled_generation;
    if expected_rows != 0 && u64::from(viewport.rows) != expected_rows {
        return Readiness::NotReady {
            reason: NotReadyReason::GeometryMismatch,
        };
    }
    if facts.scroll < approval_max_scroll(facts, viewport) as u64 {
        return Readiness::NotReady {
            reason: NotReadyReason::DiffHidden,
        };
    }
    if !facts.diff_visible {
        return Readiness::NotReady {
            reason: NotReadyReason::DiffHidden,
        };
    }
    if !facts.controls_visible {
        return Readiness::NotReady {
            reason: NotReadyReason::ControlsHidden,
        };
    }
    if viewport.composer_lines == 0 {
        return Readiness::NotReady {
            reason: NotReadyReason::Resizing,
        };
    }
    Readiness::Ready
}

/// Verdict for one affirmative choice: disabled entries are shown with a
/// `!` marker and a `resize to review` hint instead of being actionable.
#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalChoice {
    /// Row label shown to the user.
    pub label: String,
    /// Whether selecting this choice is allowed.
    pub enabled: bool,
    /// Optional suffix explaining a disabled choice.
    pub hint: Option<String>,
}

/// Renderer for the inline approval band (yes / yes-always / no rows).
pub struct ApprovalPresenter;

impl ApprovalPresenter {
    /// Painted lines for the approval band given readiness.
    /// The third choice ("No") is always actionable — rejecting is safe.
    #[must_use]
    pub fn choices(readiness: Readiness) -> Vec<ApprovalChoice> {
        let (enabled, hint) = match readiness {
            Readiness::Ready => (true, None),
            Readiness::NotReady { reason } => (
                false,
                Some(
                    match reason {
                        NotReadyReason::GeometryMismatch | NotReadyReason::Resizing => {
                            "resize to review"
                        }
                        NotReadyReason::DiffHidden => "scroll to the end to review",
                        NotReadyReason::ControlsHidden => "controls not ready",
                    }
                    .to_owned(),
                ),
            ),
        };
        let marker = if enabled { "" } else { "! " };
        vec![
            ApprovalChoice {
                label: format!("{marker}Yes, allow once"),
                enabled,
                hint: hint.clone(),
            },
            ApprovalChoice {
                label: format!("{marker}Yes, always allow"),
                enabled,
                hint,
            },
            ApprovalChoice {
                label: "No, reject".to_owned(),
                enabled: true,
                hint: None,
            },
        ]
    }
}

/// Inline catalog picker state (model / provider / commands / skills…).
#[derive(Debug, Default)]
pub struct Picker {
    rows: Vec<CatalogRow>,
    index: usize,
    /// Height of the visible window in rows.
    pub window_height: usize,
}

impl Picker {
    #[must_use]
    pub fn new() -> Self {
        Self {
            window_height: 10,
            ..Self::default()
        }
    }

    pub fn set_rows(&mut self, rows: Vec<CatalogRow>) {
        self.index = self.index.min(rows.len().saturating_sub(1));
        self.rows = rows;
    }

    pub fn move_selection(&mut self, delta: i32) {
        if self.rows.is_empty() {
            return;
        }
        let len = self.rows.len();
        if delta < 0 {
            let step = delta.unsigned_abs() as usize;
            self.index = self.index.saturating_sub(step);
        } else {
            let step = delta as usize;
            self.index = self.index.saturating_add(step).min(len - 1);
        }
    }

    /// The selected row, if any.
    #[must_use]
    pub fn selected(&self) -> Option<&CatalogRow> {
        self.rows.get(self.index)
    }

    /// Index of the selected row.
    #[must_use]
    pub fn index(&self) -> usize {
        self.index
    }

    /// Number of rows in the picker.
    #[must_use]
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Window of rows around the selection for painting (start, rows).
    #[must_use]
    pub fn visible(&self) -> (usize, &[CatalogRow]) {
        let height = self.window_height.max(1);
        let start = self.index.saturating_sub(height / 2).min(self.rows.len());
        let end = (start + height).min(self.rows.len());
        (start, &self.rows[start..end])
    }
}

/// Question / wait card presenter (↑↓ choose, Enter exec, Esc cancel turn).
pub struct QuestionPresenter;

/// One turn's two clock marks (fx `turn_clock.Marks`): when the turn
/// started and when the current wait on the user began. Callers pass the
/// time in; nothing here reads a clock.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TurnClock {
    /// When the clock started, moved forward past every finished wait.
    /// 0 means there is no clock.
    pub started_ms: i64,
    /// When the current wait began. 0 means the clock is not waiting.
    pub waiting_since_ms: i64,
}

impl TurnClock {
    /// Sync the marks with whether the turn waits (approval, question, or
    /// compaction open). A wait starts only on a running turn; when it
    /// ends the start mark moves forward by the wait, so the clock goes
    /// on from where it stopped (fx `turn_clock.sync`).
    pub fn sync(&mut self, running: bool, waiting: bool, now_ms: i64) {
        if waiting {
            if running && self.waiting_since_ms == 0 {
                self.waiting_since_ms = now_ms;
            }
            return;
        }
        if self.waiting_since_ms == 0 {
            return;
        }
        let waited = now_ms - self.waiting_since_ms;
        if waited > 0 && self.started_ms > 0 {
            self.started_ms += waited;
        }
        self.waiting_since_ms = 0;
    }

    /// Whole seconds the clock shows at `now_ms`: frozen at the start of
    /// a wait, never below zero. `None` when there is no clock or
    /// `now_ms` is before its start (fx `turn_clock.seconds`).
    #[must_use]
    pub fn seconds(&self, now_ms: i64) -> Option<i64> {
        if self.started_ms <= 0 || now_ms < self.started_ms {
            return None;
        }
        let reading = if self.waiting_since_ms > 0 && self.waiting_since_ms < now_ms {
            self.waiting_since_ms
        } else {
            now_ms
        };
        Some((reading - self.started_ms).max(0) / 1000)
    }

    /// Marker visibility locked to the elapsed counter: on for the first
    /// half of every elapsed second, steady on while waiting. `None`
    /// when no turn is being timed (fx `activityBlinkVisible`).
    #[must_use]
    pub fn blink_visible(&self, now_ms: i64) -> Option<bool> {
        if self.started_ms <= 0 || now_ms < self.started_ms {
            return None;
        }
        if self.waiting_since_ms > 0 {
            return Some(true);
        }
        Some(((now_ms - self.started_ms) / 500) % 2 == 0)
    }
}

/// Formats an elapsed duration as `1h2m3s`, dropping leading zero units
/// (fx `writeElapsed`).
#[must_use]
pub fn format_elapsed(seconds: i64) -> String {
    let secs = seconds % 60;
    let total_minutes = seconds / 60;
    let mins = total_minutes % 60;
    let hours = total_minutes / 60;
    if hours > 0 {
        format!("{hours}h{mins}m{secs}s")
    } else if mins > 0 {
        format!("{mins}m{secs}s")
    } else {
        format!("{secs}s")
    }
}

/// Compact token count: plain below 1000, else `1.5k` / `10k` (fx
/// `formatTokenCountCompact`).
#[must_use]
pub fn format_token_count(tokens: u64) -> String {
    if tokens < 1000 {
        return tokens.to_string();
    }
    let whole = tokens / 1000;
    let tenths = (tokens % 1000) / 100;
    if whole < 10 && tenths > 0 {
        format!("{whole}.{tenths}k")
    } else {
        format!("{whole}k")
    }
}

/// The running-turn label (fx `buildTurnLabel`): `• Thinking (5s)
/// (↑10 ↓20)`. The bullet is blanked in the dark half of the blink and
/// the token suffix appears only once a usage report landed.
#[must_use]
pub fn turn_label(phase: &str, seconds: Option<i64>, input: u64, output: u64, lit: bool) -> String {
    let marker = if lit { "\u{2022}" } else { " " };
    let mut label = format!("{marker} {phase}");
    if let Some(seconds) = seconds {
        label.push_str(&format!(" ({})", format_elapsed(seconds)));
    }
    if input > 0 || output > 0 {
        label.push_str(&format!(
            " (\u{2191}{} \u{2193}{})",
            format_token_count(input),
            format_token_count(output)
        ));
    }
    label
}

/// The completed-turn summary (fx `buildCompletedTurnLabel`): the marker
/// column held blank, then the token progress.
#[must_use]
pub fn completed_turn_label(input: u64, output: u64) -> String {
    format!(
        "  (\u{2191}{} \u{2193}{})",
        format_token_count(input),
        format_token_count(output)
    )
}

impl QuestionPresenter {
    /// Painted lines for the question / wait card.
    #[must_use]
    pub fn lines(question: &Question, generating: bool) -> Vec<String> {
        Self::lines_selected(question, 0, generating)
    }

    /// Lines with `choice` marked, for an in-progress question.
    #[must_use]
    pub fn lines_selected(question: &Question, choice: usize, generating: bool) -> Vec<String> {
        let mut out = Vec::with_capacity(question.options.len() + 3);
        out.push(question.prompt.clone());
        if generating {
            out.push("Waiting for the agent…".to_owned());
        }
        for (index, option) in question.options.iter().enumerate() {
            let marker = if index == choice { "› " } else { "  " };
            out.push(format!("{marker}{}. {option}", index + 1));
        }
        if question.freeform {
            out.push("Type a free-form answer".to_owned());
        }
        if question.multiple {
            out.push("Enter toggles the marked option".to_owned());
        }
        out
    }
}
