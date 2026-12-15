//! Pure policy for the unified compression paths.
//!
//! One decision lives here: when a context is due for folding, and how a
//! background compression failure reads to the user. Neither function reads
//! config, the database, the event bus or the cache; callers pass the
//! authoritative values in and own every side effect.

use ox_context::budget::Budget;

/// Whether a reported context usage has reached the fold band.
///
/// `budget.soft_pct` is the one threshold shared by the step boundary and the
/// tail fold. An unknown usage (`None`) is not due: fail closed rather than
/// guessing a percentage from a missing window.
#[must_use]
pub(crate) fn fold_due(budget: &Budget, usage_pct: Option<f64>) -> bool {
    usage_pct.is_some_and(|pct| pct >= budget.soft_pct)
}

/// Whether the locally estimated request input has reached the absolute fold
/// threshold (`Budget::fold_threshold`).
///
/// This is ox's own request-budget judgement: it fires when the provider has
/// not reported usage (or reports a stale reading) and the local estimate of
/// the wire request reached the threshold, so a fold starts without waiting
/// for provider usage. The threshold compares the raw window share of
/// `local_input_tokens` (system, tools and history included), not the
/// baseline-adjusted usage percentage; the window behind it is already capped
/// by `context_caps`, matching the window admission uses.
///
/// `FoldTrigger::Budget` covers both requests rejected by admission overflow
/// and requests whose local estimate reached this absolute threshold: both are
/// ox's own request-budget decision. A provider usage reading over the soft
/// band still takes the `Pressure` path, so normal folding cadence is
/// unchanged.
#[must_use]
pub(crate) fn local_fold_due(budget: &Budget, local_input_tokens: u64) -> bool {
    budget
        .fold_threshold
        .is_some_and(|threshold| local_input_tokens >= threshold)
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
    use ox_context::budget::BudgetConfig;

    use super::*;

    fn budget() -> Budget {
        Budget::derive(
            BudgetConfig {
                execute_threshold_percentage: 70.0,
                ..BudgetConfig::default()
            },
            Some(200_000),
            None,
        )
    }

    #[test]
    fn fold_due_uses_only_the_soft_band() {
        let budget = budget();
        assert_eq!(budget.soft_pct, 68.0, "70% config derives a 68% soft band");
        assert!(fold_due(&budget, Some(68.0)), "at the band, folding is due");
        assert!(
            !fold_due(&budget, Some(67.9)),
            "just below the band, folding is not due"
        );
        assert!(!fold_due(&budget, None), "unknown usage is not due");
    }

    #[test]
    fn local_fold_due_compares_input_against_threshold() {
        let budget = budget();
        let threshold = budget
            .fold_threshold
            .expect("a known 200k window derives a fold threshold");
        assert!(
            local_fold_due(&budget, threshold),
            "at the threshold, folding is due"
        );
        assert!(
            local_fold_due(&budget, threshold + 1),
            "over the threshold, folding is due"
        );
        assert!(
            !local_fold_due(&budget, threshold - 1),
            "just below the threshold, folding is not due"
        );
        let no_threshold = Budget::derive(BudgetConfig::default(), None, None);
        assert_eq!(
            no_threshold.fold_threshold, None,
            "an unknown window with no configured value has no threshold"
        );
        assert!(
            !local_fold_due(&no_threshold, u64::MAX),
            "no threshold never fires"
        );
    }

    #[test]
    fn failure_description_names_the_path_and_error() {
        assert_eq!(
            failure_description("historian", "upstream timeout"),
            "background compression failed (historian): upstream timeout"
        );
    }
}
