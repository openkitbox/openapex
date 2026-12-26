//! Pure due/settle state machine shared by the scheduler and its tests.
//!
//! Given the same inputs these functions return the same decision: no clock,
//! timer, database or global state is consulted.

use anyhow::{Result, bail, ensure};

use crate::action::bounded_output;
use crate::cron::Cron;
use crate::duration::parse_duration_ms;
use crate::scheduler::RunResult;
use crate::store::Completion;
use crate::types::{Info, Outcome, Status, Trigger};

/// Grace before a due run is recorded as late, and the point past which a
/// missed run is skipped instead of being executed hours after its deadline.
pub const LATE_AFTER_MS: i64 = 60_000;
pub const MISSED_AFTER_MS: i64 = 5 * 60_000;
pub const RETRY_BASE_MS: i64 = 30_000;
pub const RETRY_MAX_MS: i64 = 10 * 60_000;
pub const MAX_ATTEMPTS: u32 = 3;

/// Which schedule family a row belongs to. Watches expire on their own
/// deadline; timers keep a due slot runnable until that slot is also late.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerKind {
    Timer,
    Watch,
}

impl TriggerKind {
    #[must_use]
    pub fn of(trigger: &Trigger) -> Self {
        match trigger {
            Trigger::Event { .. } => Self::Watch,
            Trigger::At { .. } | Trigger::Every { .. } | Trigger::Cron { .. } => Self::Timer,
        }
    }
}

/// Snapshot of the persisted fields that decide whether a tick acts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DueInput {
    pub now_ms: i64,
    pub kind: TriggerKind,
    pub status: Status,
    /// The `automations` config gate; a disabled feature never dispatches.
    pub enabled: bool,
    pub next_due_at: Option<i64>,
    pub expires_at: Option<i64>,
    pub retry_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Skip,
    Fire { late: bool },
    Missed,
    Expire,
}

#[must_use]
pub fn is_active(input: &DueInput) -> bool {
    input.enabled && matches!(input.status, Status::Active)
}

#[must_use]
pub fn retry_reached(input: &DueInput) -> bool {
    input.retry_at.is_none_or(|retry| retry <= input.now_ms)
}

#[must_use]
pub fn is_timer_due(input: &DueInput) -> bool {
    input.next_due_at.is_some_and(|due| due <= input.now_ms)
}

#[must_use]
pub fn eligible(input: &DueInput) -> bool {
    is_active(input) && retry_reached(input) && is_timer_due(input)
}

/// A watch expires at its deadline. A timer expires only after its expiry has
/// passed and the pending slot is also late, so a slot still inside the grace
/// window keeps running and ends the automation through its own result.
#[must_use]
pub fn expire_due(input: &DueInput) -> bool {
    let Some(expires) = input.expires_at else {
        return false;
    };
    match input.kind {
        TriggerKind::Watch => input.now_ms >= expires,
        TriggerKind::Timer => {
            input.now_ms > expires
                && input
                    .next_due_at
                    .is_some_and(|due| input.now_ms.saturating_sub(due) >= LATE_AFTER_MS)
        }
    }
}

#[must_use]
pub fn missed_due(input: &DueInput) -> bool {
    input
        .next_due_at
        .is_some_and(|due| input.now_ms.saturating_sub(due) > MISSED_AFTER_MS)
}

#[must_use]
pub fn due_decision(input: &DueInput) -> Decision {
    if !is_active(input) {
        return Decision::Skip;
    }
    if expire_due(input) {
        return Decision::Expire;
    }
    if !retry_reached(input) {
        return Decision::Skip;
    }
    let Some(due) = input.next_due_at else {
        return Decision::Skip;
    };
    let age = input.now_ms.saturating_sub(due);
    if age < 0 {
        return Decision::Skip;
    }
    if missed_due(input) {
        return Decision::Missed;
    }
    Decision::Fire {
        late: age >= LATE_AFTER_MS,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome {
    Succeeded,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettleInput {
    pub now_ms: i64,
    pub outcome: RunOutcome,
    /// Number of failures already recorded on the row.
    pub failures: u32,
    pub next_due_at: Option<i64>,
    /// A one-shot `at` trigger, a run that returned `done`, or a repeating
    /// schedule whose next slot is already past its expiry deadline.
    pub one_shot: bool,
    /// Whether this scheduled run missed its grace window. Manual runs always
    /// pass `false` through [`manual_completion`].
    pub late: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settle {
    pub status: Status,
    pub next_due_at: Option<i64>,
    pub retry_at: Option<i64>,
    pub outcome: Outcome,
}

/// Exponential backoff before retrying a failed repeating run.
#[must_use]
pub fn retry_delay(failures: u32) -> i64 {
    RETRY_BASE_MS
        .saturating_mul(1i64 << failures.min(8))
        .min(RETRY_MAX_MS)
}

/// Settle a run from its result and explicit one-shot flag. Expiry is decided
/// by [`due_decision`] before dispatch; completion only finishes a repeating
/// schedule whose following slot is absent or past its expiry deadline.
#[must_use]
pub fn settle(input: &SettleInput) -> Settle {
    match input.outcome {
        RunOutcome::Succeeded => Settle {
            status: if input.one_shot {
                Status::Done
            } else {
                Status::Active
            },
            next_due_at: if input.one_shot {
                None
            } else {
                input.next_due_at
            },
            retry_at: None,
            outcome: if input.late {
                Outcome::Late
            } else {
                Outcome::Fired
            },
        },
        RunOutcome::Failed => {
            if input.one_shot || input.failures.saturating_add(1) >= MAX_ATTEMPTS {
                Settle {
                    status: Status::Done,
                    next_due_at: None,
                    retry_at: None,
                    outcome: Outcome::Failed,
                }
            } else {
                Settle {
                    status: Status::Active,
                    next_due_at: input.next_due_at,
                    retry_at: Some(input.now_ms.saturating_add(retry_delay(input.failures))),
                    outcome: Outcome::Failed,
                }
            }
        }
    }
}

/// Whether a successful repeating scheduled run has no following slot left:
/// either the schedule yielded none, or its next slot falls after expiry.
#[must_use]
pub fn schedule_finished(
    trigger: &Trigger,
    expires_at: Option<i64>,
    next_due_at: Option<i64>,
) -> bool {
    if !matches!(trigger, Trigger::Every { .. } | Trigger::Cron { .. }) {
        return false;
    }
    next_due_at.is_none_or(|next| expires_at.is_some_and(|expires| next > expires))
}

/// Compute the next due time from the trigger. `at` and `event` triggers have
/// no periodic due time; `every` accepts milliseconds or a unit suffix.
pub fn next_due(info: &Info, now_ms: i64) -> Result<Option<i64>> {
    match &info.trigger {
        Trigger::At { .. } | Trigger::Event { .. } => Ok(None),
        Trigger::Every { every, .. } => Ok(Some(now_ms.saturating_add(parse_every(every)?))),
        Trigger::Cron { cron, tz } => {
            let zone = tz.as_deref().unwrap_or(&info.tz);
            Ok(Cron::parse(cron)?.next_after(now_ms, zone)?)
        }
    }
}

/// Build the settlement for a manual (`run_now`) execution.
///
/// One-shot `at` triggers and terminal code results complete the row;
/// repeating schedules stay active with their existing `next_due_at`.
/// Manual runs never schedule retries or increment `failures`.
#[must_use]
pub fn manual_completion<'a>(
    info: &'a Info,
    result: RunResult,
    output_bytes: usize,
    finished_at: i64,
) -> Completion<'a> {
    let done = matches!(info.trigger, Trigger::At { .. }) || result.terminal;
    let output = result.output.map(|output| {
        if output.len() <= output_bytes {
            output
        } else {
            bounded_output(&output, output_bytes).into_owned()
        }
    });
    Completion {
        id: &info.id,
        run_count: info.run_count,
        status: if done { Status::Done } else { Status::Active },
        next_due_at: if done { None } else { info.next_due_at },
        retry_at: None,
        outcome: if result.success {
            Outcome::Fired
        } else {
            Outcome::Failed
        },
        output,
        state: result.state,
        now_ms: finished_at,
        count_failure: false,
        trigger: &info.trigger,
        state_snapshot: info.state.as_ref(),
        expires_snapshot: info.expires_at,
        fence: None,
    }
}

/// Parse the interval in milliseconds for both creation and rescheduling.
///
/// Accepts every unit-bearing duration understood by [`parse_duration_ms`]
/// (e.g. `"5 minutes"`, `"1800000ms"`, `"1w"`, `"1.5h"`, `"30m"`), plus
/// positive bare ASCII-digit milliseconds (e.g. `"1800000"`) for persisted and
/// tool compatibility.
pub fn parse_every(every: &str) -> Result<i64> {
    let raw = every.trim();
    ensure!(!raw.is_empty(), "trigger.every must not be empty");
    if let Some(ms) = parse_duration_ms(raw) {
        return Ok(ms);
    }
    if raw.bytes().all(|byte| byte.is_ascii_digit()) {
        let ms: i64 = raw.parse()?;
        ensure!(ms > 0, "trigger.every must be positive");
        return Ok(ms);
    }
    bail!("unsupported every duration: {every}")
}
