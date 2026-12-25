//! Duration-string parsing and timeout validation.
//!
//! This module is the single authority for automation duration strings:
//! `every` intervals, HTTP durations, timeout planning and both code/shell
//! executors parse through it. It accepts upstream's `"10 minutes"` form and
//! ox's existing compact forms such as `"10m"` or `"500ms"`, with a positive
//! decimal number and a millisecond/second/minute/hour/day/week unit.

use std::time::Duration;

use anyhow::{Result, bail};

use crate::types::{Action, TimeoutChange};

/// Parse a positive duration string into milliseconds. The error message is
/// the wire-visible timeout validation message.
pub fn parse_timeout_ms(timeout: &str) -> Result<i64> {
    let Some(milliseconds) = parse_duration_ms(timeout) else {
        bail!(
            "Invalid timeout: {timeout}. Use a positive duration like \"10 minutes\", or omit for no limit."
        );
    };
    Ok(milliseconds)
}

/// Parse a positive timeout duration for executor deadlines.
pub fn parse_timeout(timeout: &str) -> Result<Duration> {
    let milliseconds = parse_timeout_ms(timeout)?;
    let milliseconds = u64::try_from(milliseconds)?;
    Ok(Duration::from_millis(milliseconds))
}

/// Resolve the timeout an action should persist.
///
/// `None` keeps `previous` (update omitted the field), [`TimeoutChange::Clear`]
/// removes it, and [`TimeoutChange::Set`] replaces it. Timeouts are only valid
/// for code and shell actions; switching to a prompt while retaining an old
/// timeout needs the explicit `timeout: false` instruction so the caller sees
/// why the value disappeared.
pub fn resolve_timeout(
    action: &Action,
    change: Option<&TimeoutChange>,
    previous: Option<&str>,
) -> Result<Option<String>> {
    let candidate = match change {
        None => previous,
        Some(TimeoutChange::Clear) => None,
        Some(TimeoutChange::Set(timeout)) => Some(timeout.as_str()),
    };
    let Some(timeout) = candidate else {
        return Ok(None);
    };
    if !matches!(action, Action::Code { .. } | Action::Shell { .. }) {
        if change.is_none() && previous.is_some() {
            bail!(
                "timeout is only allowed for code and shell actions; pass timeout: false when switching to prompt"
            );
        }
        bail!("timeout is only allowed for code and shell actions");
    }
    parse_timeout_ms(timeout)?;
    Ok(Some(timeout.trim().to_owned()))
}

/// Parse a positive decimal duration with an explicit unit into milliseconds.
///
/// Bare numbers without a unit return `None`; callers that accept legacy bare
/// milliseconds handle that fallback explicitly.
#[must_use]
pub fn parse_duration_ms(input: &str) -> Option<i64> {
    let text = input.trim();
    if text.is_empty() {
        return None;
    }
    let split = text.find(|character: char| !matches!(character, '0'..='9' | '.'))?;
    let (number, unit) = text.split_at(split);
    if number.is_empty() || number.starts_with('.') || number.ends_with('.') {
        return None;
    }
    let mut parts = number.split('.');
    let whole = parts.next()?;
    if !whole.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if let Some(fraction) = parts.next()
        && (fraction.is_empty() || !fraction.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return None;
    }
    if parts.next().is_some() {
        return None;
    }
    let amount: f64 = number.parse().ok()?;
    if !amount.is_finite() || amount <= 0.0 {
        return None;
    }
    let factor: i64 = match unit.trim().to_ascii_lowercase().as_str() {
        "ms" | "milli" | "millis" | "millisecond" | "milliseconds" => 1,
        "s" | "sec" | "secs" | "second" | "seconds" => 1_000,
        "m" | "min" | "mins" | "minute" | "minutes" => 60_000,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3_600_000,
        "d" | "day" | "days" => 86_400_000,
        "w" | "week" | "weeks" => 604_800_000,
        _ => return None,
    };
    let rounded = (amount * factor as f64).round();
    if !rounded.is_finite() || rounded < 1.0 || rounded > i64::MAX as f64 {
        return None;
    }
    Some(rounded as i64)
}
