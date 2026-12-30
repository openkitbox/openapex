//! Pure mapping for stable session updates whose source data is trustworthy.

use agent_client_protocol::v1::schema::{Cost, SessionUpdate, UsageUpdate};
use serde_json::Value;

/// Convert usage only when both current context usage and window size are
/// supplied by the event. Token counters alone are not a context-window size.
pub(crate) fn usage(data: &Value) -> Option<SessionUpdate> {
    let used = data.get("used").and_then(Value::as_u64)?;
    let size = data.get("size").and_then(Value::as_u64)?;
    build_usage_update(used, size, cost_usd(data))
}

/// Sum non-negative prompt context tokens (`input + cache.read + cache.write`)
/// from a `session.step.ended` payload, matching `ox-engine` context accounting.
pub(crate) fn step_context_used(data: &Value) -> Option<u64> {
    let tokens = data.get("tokens")?;
    let input = tokens.get("input").and_then(Value::as_u64)?;
    let cache = tokens.get("cache");
    let read = match cache.and_then(|cache| cache.get("read")) {
        Some(value) => value.as_u64()?,
        None => 0,
    };
    let write = match cache.and_then(|cache| cache.get("write")) {
        Some(value) => value.as_u64()?,
        None => 0,
    };
    let total = input.saturating_add(read).saturating_add(write);
    (total > 0).then_some(total)
}

/// Read a positive finite USD cost value from a usage or step event payload.
pub(crate) fn cost_usd(data: &Value) -> Option<f64> {
    data.get("cost")
        .and_then(Value::as_f64)
        .filter(|cost| cost.is_finite() && *cost > 0.0)
}

/// Build an ACP [`UsageUpdate`] when the context window size is non-zero,
/// attaching USD cost only when positive and finite.
pub(crate) fn build_usage_update(used: u64, size: u64, cost: Option<f64>) -> Option<SessionUpdate> {
    if size == 0 {
        return None;
    }
    let mut update = UsageUpdate::new(used, size);
    if let Some(amount) = cost.filter(|amount| amount.is_finite() && *amount > 0.0) {
        update = update.cost(Cost::new(amount, "USD"));
    }
    Some(SessionUpdate::UsageUpdate(update))
}
