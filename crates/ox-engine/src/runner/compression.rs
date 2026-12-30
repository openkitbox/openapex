//! Pure policy for the unified compression paths.
//!
//! Callers supply the effective window and live input, and own all I/O.

use ox_context::budget::Budget;

use super::compaction::BudgetFold;

/// Only admitted requests reach this policy. The mctx cache's 85% rebuild
/// threshold is independent of this send guard.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Pressure {
    Send,
    Background(i64),
}

#[must_use]
pub(super) fn before_send(
    budget: &Budget,
    reported: Option<i64>,
    estimated: u64,
    foldable: bool,
) -> Pressure {
    let Some(input) = fold_pressure(budget, reported, estimated).filter(|_| foldable) else {
        return Pressure::Send;
    };
    Pressure::Background(input)
}

/// Shared by the high-water guard and overflow recovery. Only finishing a
/// step resets this allowance; a transparent retry or a continuation cannot.
#[derive(Default)]
pub(crate) enum FoldRecovery {
    #[default]
    Fresh,
    Waited,
    Spent(BudgetFold),
}

impl FoldRecovery {
    #[must_use]
    pub(super) fn spent(&self) -> Option<BudgetFold> {
        match self {
            Self::Spent(outcome) => Some(*outcome),
            _ => None,
        }
    }

    /// Always remeasure after waiting or claiming the slot, even if the fold
    /// failed. Only the first completed wait leaves room to claim it again.
    #[must_use]
    pub(super) fn rebuild(&mut self, outcome: BudgetFold) -> bool {
        *self = if matches!(self, Self::Fresh) && outcome == BudgetFold::Waited {
            Self::Waited
        } else {
            Self::Spent(outcome)
        };
        outcome != BudgetFold::Cancelled
    }
}

/// The last live provider reading can supplement, never dilute, the current
/// calibrated estimate. Both already include fixed layers. At turn end there
/// is no new request to measure, so the caller supplies zero for the estimate.
#[must_use]
pub(super) fn fold_pressure(budget: &Budget, reported: Option<i64>, estimated: u64) -> Option<i64> {
    let observed = reported.unwrap_or_default().max(0);
    let input = observed.max(i64::try_from(estimated).unwrap_or(i64::MAX));
    (input as u64 >= budget.fold_threshold?).then_some(input)
}

/// The user-facing description of a failed hidden compression.
///
/// `source` names the path that failed (`historian`, `fold`, …) and `error` is
/// the failure text the caller already owns. No IO: formatting only.
#[must_use]
pub(crate) fn failure_description(source: &str, error: &str) -> String {
    format!("background compression failed ({source}): {error}")
}
