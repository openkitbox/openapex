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
