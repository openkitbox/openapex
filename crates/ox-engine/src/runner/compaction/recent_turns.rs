//! Pure prefix-boundary planner for keeping recent completed turns verbatim
//! across compaction.
//!
//! Both quiet template folds and visible compactions delegate here so they
//! share one authoritative turn-boundary and budget-shrinking policy.

use ox_context::budget::Budget;
use serde_json::Value;

/// Policy governing how many trailing completed turns to preserve verbatim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct KeepPolicy {
    pub max_turns: usize,
    pub max_tokens: usize,
}

/// Token ceiling for normal (non-overflow) recent-turn retention:
/// `min(target / 2, window / 4)` when both are known, falling back to
/// [`super::RECENT_KEEP_TOKENS`] when the model window is unknown.
#[must_use]
fn standard_keep_tokens(budget: &Budget) -> usize {
    match (budget.window(), budget.target) {
        (Some(window), Some(target)) => {
            let by_target = usize::try_from(target).unwrap_or(usize::MAX) / 2;
            let by_window = usize::try_from(window).unwrap_or(usize::MAX) / 4;
            by_target.min(by_window).max(1)
        }
        _ => super::RECENT_KEEP_TOKENS,
    }
}

/// Retention policy for quiet background folds.
///
/// Ordinary pressure/turn-end/recovery folds keep up to 2 completed turns
/// within the standard budget; overflow folds tighten to 1 turn and a third
/// of the fold target so recovery always reclaims space.
#[must_use]
pub(super) fn policy_for_quiet(budget: &Budget, is_overflow: bool) -> KeepPolicy {
    if is_overflow {
        let max_tokens = match budget.target {
            Some(target) => (usize::try_from(target).unwrap_or(usize::MAX) / 3).max(1),
            None => super::RECENT_KEEP_TOKENS / 2,
        };
        KeepPolicy {
            max_turns: 1,
            max_tokens,
        }
    } else {
        KeepPolicy {
            max_turns: 2,
            max_tokens: standard_keep_tokens(budget),
        }
    }
}

/// Retention policy for visible (manual/auto) compactions: up to 1 completed
/// turn within the standard budget.
#[must_use]
pub(super) fn policy_for_visible(budget: &Budget) -> KeepPolicy {
    KeepPolicy {
        max_turns: 1,
        max_tokens: standard_keep_tokens(budget),
    }
}

/// Whether `row` closes a completed turn (idle or final assistant reply).
fn is_turn_end(row: &Value) -> bool {
    match row["type"].as_str() {
        Some("idle") => true,
        Some("assistant") => match row["finish"].as_str() {
            Some("stop" | "content-filter" | "unknown") => true,
            Some("length" | "tool-calls" | "error") => {
                row["providerState"][super::super::step::FINAL_STEP_KEY] == true
            }
            _ => false,
        },
        _ => false,
    }
}

/// Index right after the last row belonging to a completed turn.
///
/// A busy period can chain queued turns before idle. Tool calls, length
/// continuations and failed attempts followed by recovery are not answers.
#[must_use]
pub(super) fn active_start(rows: &[(i64, Value)]) -> usize {
    rows.iter()
        .rposition(|(_, row)| is_turn_end(row))
        .map_or(0, |i| i + 1)
}

/// Plan the inclusive sequence number (`cut_seq`) of the last row to fold into
/// the checkpoint so the newest completed turns stay raw after `cut_seq`.
///
/// Returns `Some(cut_seq)` for the largest whole-turn keep count in
/// `1..=policy.max_turns` that satisfies:
/// 1. `cut_seq > min_exclusive_seq` (strictly advances past floor/predecessor);
/// 2. every non-compaction row in the folded prefix is `settled`;
/// 3. the preserved raw tail (kept completed turns plus any unfinished active
///    turn rows) costs at most `policy.max_tokens`.
///
/// Returns `None` when keeping even 1 turn violates any invariant, signalling
/// the caller to fall back to full compaction.
#[must_use]
pub(super) fn plan_prefix_boundary(
    rows: &[(i64, Value)],
    min_exclusive_seq: i64,
    policy: KeepPolicy,
    row_cost: &dyn Fn(&Value) -> usize,
) -> Option<i64> {
    if policy.max_turns == 0 || policy.max_tokens == 0 || rows.is_empty() {
        return None;
    }
    let start_idx = usize::from(
        rows.first()
            .is_some_and(|(_, row)| row["type"].as_str() == Some("compaction")),
    );
    let completed_end = active_start(rows);
    if completed_end <= start_idx {
        return None;
    }

    let mut turn_starts = Vec::new();
    let mut awaiting_turn_start = true;
    for (offset, (_, row)) in rows[start_idx..completed_end].iter().enumerate() {
        if is_turn_end(row) {
            awaiting_turn_start = true;
        } else if awaiting_turn_start && is_user_turn_start(row) {
            turn_starts.push(start_idx + offset);
            awaiting_turn_start = false;
        }
    }
    if turn_starts.is_empty() {
        return None;
    }

    let mut tail_tokens = slice_cost(&rows[completed_end..], row_cost);
    if tail_tokens > policy.max_tokens {
        return None;
    }

    let max_keep = policy.max_turns.min(turn_starts.len());
    let mut best: Option<i64> = None;
    let mut prev_end = completed_end;

    for keep in 1..=max_keep {
        let cut_idx = turn_starts[turn_starts.len() - keep];
        tail_tokens = tail_tokens.saturating_add(slice_cost(&rows[cut_idx..prev_end], row_cost));
        prev_end = cut_idx;
        if tail_tokens > policy.max_tokens {
            break;
        }
        let prefix = &rows[..cut_idx];
        let Some((cut_seq, _)) = prefix
            .iter()
            .rev()
            .find(|(_, row)| row["type"].as_str() != Some("compaction"))
        else {
            break;
        };
        if *cut_seq <= min_exclusive_seq {
            break;
        }
        let prefix_settled = prefix.iter().all(|(_, row)| {
            row["type"].as_str() == Some("compaction") || ox_core::checkpoint_window::settled(row)
        });
        if prefix_settled {
            best = Some(*cut_seq);
        }
    }

    best
}

fn is_user_turn_start(row: &Value) -> bool {
    if row["type"].as_str() != Some("user") {
        return false;
    }
    let has_text = row
        .get("text")
        .and_then(Value::as_str)
        .is_some_and(|text| !text.trim().is_empty());
    if has_text {
        return true;
    }
    ["files", "skills", "agents"].iter().any(|field| {
        row.get(*field)
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty())
    })
}

fn slice_cost(rows: &[(i64, Value)], row_cost: &dyn Fn(&Value) -> usize) -> usize {
    rows.iter()
        .fold(0usize, |acc, (_, row)| acc.saturating_add(row_cost(row)))
}

#[cfg(test)]
mod tests;
