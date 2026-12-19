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
    Pause,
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
    if budget
        .window()
        .is_some_and(|window| input as u64 >= (u64::from(window) * 90).div_ceil(100))
    {
        Pressure::Pause
    } else {
        Pressure::Background(input)
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use ox_context::budget::BudgetConfig;

    #[test]
    fn only_one_wait_can_leave_an_owned_fold_for_the_recheck() {
        for outcome in [
            BudgetFold::Published,
            BudgetFold::Skipped,
            BudgetFold::Failed,
            BudgetFold::WaitTimedOut,
            BudgetFold::SummaryFailed("summary failed"),
        ] {
            let mut folds = FoldRecovery::default();
            assert!(folds.rebuild(outcome));
            assert_eq!(folds.spent(), Some(outcome));
        }
        for outcome in [
            BudgetFold::Waited,
            BudgetFold::Published,
            BudgetFold::Failed,
        ] {
            let mut folds = FoldRecovery::default();
            assert!(folds.rebuild(BudgetFold::Waited));
            assert_eq!(folds.spent(), None, "wait is not proof of a checkpoint");
            assert!(folds.rebuild(outcome));
            assert_eq!(folds.spent(), Some(outcome), "second wait cannot loop");
        }
        assert!(!FoldRecovery::default().rebuild(BudgetFold::Cancelled));
    }

    #[test]
    fn admitted_pressure_uses_the_larger_input_and_the_exact_effective_window() {
        let budget = Budget::derive(BudgetConfig::default(), Some(100), None);
        assert_eq!(before_send(&budget, Some(79), 79, true), Pressure::Send);
        assert_eq!(
            before_send(&budget, Some(79), 80, true),
            Pressure::Background(80)
        );
        assert_eq!(
            before_send(&budget, Some(89), 80, true),
            Pressure::Background(89)
        );
        assert_eq!(before_send(&budget, Some(90), 20, true), Pressure::Pause);
        assert_eq!(before_send(&budget, Some(79), 90, true), Pressure::Pause);
        assert_eq!(before_send(&budget, None, 90, false), Pressure::Send);
        let odd = Budget::derive(BudgetConfig::default(), Some(101), None);
        assert_eq!(before_send(&odd, None, 90, true), Pressure::Background(90));
        assert_eq!(before_send(&odd, None, 91, true), Pressure::Pause);
        let unknown = Budget::derive(BudgetConfig::default(), None, None);
        assert_eq!(
            before_send(&unknown, Some(100), u64::MAX, true),
            Pressure::Send
        );
    }
}
