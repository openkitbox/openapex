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
    fn failure_description_names_the_path_and_error() {
        assert_eq!(
            failure_description("historian", "upstream timeout"),
            "background compression failed (historian): upstream timeout"
        );
    }
}
