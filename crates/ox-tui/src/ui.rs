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
                        NotReadyReason::DiffHidden => "diff not fully visible",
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

impl QuestionPresenter {
    /// Painted lines for the question / wait card.
    #[must_use]
    pub fn lines(question: &Question, generating: bool) -> Vec<String> {
        let mut out = Vec::with_capacity(question.options.len() + 3);
        out.push(question.prompt.clone());
        if generating {
            out.push("Waiting for the agent…".to_owned());
        }
        for (index, option) in question.options.iter().enumerate() {
            out.push(format!("{}. {option}", index + 1));
        }
        if question.freeform {
            out.push("Type a free-form answer".to_owned());
        }
        out
    }
}
