//! Runtime scope admission for workspace mutations.
//!
//! Sessions default to [`ScopeStatus::Open`] so ordinary work, planning, and
//! delegated implementation proceed without friction. Completed review
//! outcomes transition the gate: `IN_SCOPE_DEFECT` keeps writes open for
//! minimal fixes, whereas non-defect review endings (`APPROVED`, `DESIGN_GAP`,
//! non-actionable, or unstructured review output) block further writes until a
//! new user turn resets the gate.

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::sync::{Arc, RwLock, RwLockWriteGuard};

use crate::review::{ReviewClassification, ReviewReport, ReviewVerdict};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteBlockReason {
    ReviewApproved,
    DesignGap,
    ReviewNotActionable,
    UnstructuredReview,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScopeStatus {
    #[default]
    Open,
    Blocked(WriteBlockReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScopeError(pub WriteBlockReason);

impl fmt::Display for ScopeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            WriteBlockReason::ReviewApproved => formatter.write_str(
                "review approved the implementation; do not make post-approval edits without a new user request",
            ),
            WriteBlockReason::DesignGap => formatter.write_str(
                "review reported a DESIGN_GAP; stop editing and report the design gap to the user for a design decision",
            ),
            WriteBlockReason::ReviewNotActionable => formatter.write_str(
                "review did not authorize code edits (criteria unavailable or only OUT_OF_SCOPE/UNVERIFIED findings); do not modify files without an IN_SCOPE_DEFECT or user approval",
            ),
            WriteBlockReason::UnstructuredReview => formatter.write_str(
                "review output did not include a structured REVIEW_VERDICT; re-run review or ask the user before editing",
            ),
        }
    }
}

impl std::error::Error for ScopeError {}

#[derive(Default)]
struct GateState {
    status: ScopeStatus,
    write_generation: u64,
    defect_generation: u64,
    review_generations: HashMap<String, u64>,
    unresolved_defects: BTreeSet<String>,
}

#[derive(Clone, Default)]
pub struct ScopeGate {
    state: Arc<RwLock<GateState>>,
}

impl ScopeGate {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn status(&self) -> ScopeStatus {
        self.state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .status
    }

    pub fn authorize(&self) -> Result<(), ScopeError> {
        match self.status() {
            ScopeStatus::Open => Ok(()),
            ScopeStatus::Blocked(reason) => Err(ScopeError(reason)),
        }
    }

    /// Record the workspace write generation at which a review child started.
    pub fn record_review_started(&self, child_id: &str) {
        let mut state = self.write_state();
        let generation = state.write_generation;
        state
            .review_generations
            .insert(child_id.to_owned(), generation);
    }

    /// Advance the workspace write generation after a write succeeds.
    pub fn record_write(&self) {
        let mut state = self.write_state();
        state.write_generation = state.write_generation.saturating_add(1);
    }

    /// Apply a completed review outcome for `child_id`.
    pub fn apply_review(&self, child_id: &str, report: Option<&ReviewReport>) {
        let mut state = self.write_state();
        let spawn_gen = state.review_generations.remove(child_id).unwrap_or(0);
        match report {
            Some(report) if report.blocks_implementation() => {
                state.unresolved_defects.insert(child_id.to_owned());
                state.defect_generation = state.write_generation;
                if state.status != ScopeStatus::Blocked(WriteBlockReason::DesignGap) {
                    state.status = ScopeStatus::Open;
                }
            }
            Some(report)
                if report
                    .classifications
                    .contains(&ReviewClassification::DesignGap) =>
            {
                state.unresolved_defects.remove(child_id);
                state.status = ScopeStatus::Blocked(WriteBlockReason::DesignGap);
            }
            Some(report) if report.verdict == ReviewVerdict::Approved => {
                state.unresolved_defects.remove(child_id);
                if spawn_gen > state.defect_generation {
                    state.unresolved_defects.clear();
                }
                if state.unresolved_defects.is_empty()
                    && state.status != ScopeStatus::Blocked(WriteBlockReason::DesignGap)
                {
                    state.status = ScopeStatus::Blocked(WriteBlockReason::ReviewApproved);
                }
            }
            Some(_) => {
                state.unresolved_defects.remove(child_id);
                if state.unresolved_defects.is_empty()
                    && state.status != ScopeStatus::Blocked(WriteBlockReason::DesignGap)
                {
                    state.status = ScopeStatus::Blocked(WriteBlockReason::ReviewNotActionable);
                }
            }
            None => {
                state.unresolved_defects.remove(child_id);
                if state.unresolved_defects.is_empty()
                    && state.status != ScopeStatus::Blocked(WriteBlockReason::DesignGap)
                {
                    state.status = ScopeStatus::Blocked(WriteBlockReason::UnstructuredReview);
                }
            }
        }
    }

    /// Reopen writes for a new primary-session user turn while keeping write
    /// generations and in-flight review registrations intact.
    pub fn reset_for_user_turn(&self) {
        let mut state = self.write_state();
        state.status = ScopeStatus::Open;
        state.unresolved_defects.clear();
    }

    fn write_state(&self) -> RwLockWriteGuard<'_, GateState> {
        self.state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl fmt::Debug for ScopeGate {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ScopeGate")
            .field("status", &self.status())
            .finish()
    }
}

pub(crate) fn scope_error_message(error: ScopeError) -> String {
    format!("Write denied by ScopeGate: {error}")
}

#[cfg(test)]
mod tests;
