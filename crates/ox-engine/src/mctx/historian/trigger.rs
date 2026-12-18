use crate::mctx::budget::Budget;

/// `TAIL_SIZE_TRIGGER_MULTIPLIER`: the tail must be this many times its budget
/// before its size alone starts a run.
const TAIL_SIZE_MULTIPLIER: f64 = 3.0;

/// Archive urgency. The force band classifies an already-due run; it does
/// not change the threshold. Only an unknown window permits a tail-only run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    /// Below both the floor and the tail budget: do not start a run.
    No,
    /// In the proactive band: a run may start before pressure forces one.
    Speculative,
    /// In the force band: a run must start.
    Forced,
}

/// Decide whether a historian run should start.
///
/// The caller supplies the live input percentage when known. Without a
/// window only the historical three-tail-budget fallback applies.
#[must_use]
pub fn trigger(
    usage_pct: Option<f64>,
    tail_tokens: f64,
    tail_budget: u32,
    band: &Budget,
) -> Trigger {
    if !tail_tokens.is_finite() {
        return Trigger::No;
    }
    if band.window().is_some() {
        return match usage_pct {
            Some(usage) if usage >= band.hard_pct => Trigger::Forced,
            Some(usage) if usage >= band.soft_pct => Trigger::Speculative,
            _ => Trigger::No,
        };
    }
    if tail_budget > 0 && tail_tokens >= f64::from(tail_budget) * TAIL_SIZE_MULTIPLIER {
        Trigger::Speculative
    } else {
        Trigger::No
    }
}
