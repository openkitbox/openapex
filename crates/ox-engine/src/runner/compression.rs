//! Pure policy for the unified compression paths.
//!
//! One decision lives here: when a context is due for folding, and how a
//! background compression failure reads to the user. Neither function reads
//! config, the database, the event bus or the cache; callers pass the
//! authoritative values in and own every side effect.

use ox_context::budget::Budget;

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
