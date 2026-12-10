//! Pure decision for when a natural stop needs a goal check.
//!
//! No database, events, tools, or I/O: the caller owns every observation and
//! this module alone decides whether a check is due, the stop ends, or the
//! the consecutive-unproductive-stop streak was spent without a verdict.

use ox_schema::support::FinishReason;

/// Maximum *consecutive* unproductive goal rounds. The caller resets the
/// streak to zero on any step that calls a tool, so the cap bounds a run of
/// stops that produced no work, not the turn's total checks; the turn's step
/// budget still bounds the overall work.
pub(crate) const MAX_GOAL_ROUNDS: u32 = 8;

/// Observations the goal gate needs, all gathered by the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Facts {
    pub(crate) finish: FinishReason,
    pub(crate) final_step: bool,
    pub(crate) cancelled: bool,
    pub(crate) next_step_is_final: bool,
    /// Consecutive unproductive NOT_MET continuations since the last step
    /// that called a tool (the caller owns the counter and its reset).
    pub(crate) streak: u32,
}

/// What the drain must do with one natural stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopDecision {
    /// Ask the goal evaluator; steer its reason back if the goal is unmet.
    Check,
    /// No goal check applies; the stop ends the turn as before.
    End,
    /// The goal budget is spent; hand the turn back with a note.
    Exhausted,
}

/// Only a plain stop that still has a usable next step and budget is checked;
/// other finish reasons and terminal conditions end without a call. An
/// otherwise checkable stop past the streak cap hands the turn back instead
/// of failing it. Subagent sessions are gated the same way: a child's own
/// stop must be verified before its idle row can read as completion, or the
/// parent is told work finished that never ran.
#[must_use]
pub(crate) fn stop_decision(facts: Facts) -> StopDecision {
    if facts.finish != FinishReason::Stop
        || facts.final_step
        || facts.cancelled
        || facts.next_step_is_final
    {
        return StopDecision::End;
    }
    if facts.streak >= MAX_GOAL_ROUNDS {
        StopDecision::Exhausted
    } else {
        StopDecision::Check
    }
}

#[cfg(test)]
mod tests {
    use ox_schema::support::FinishReason;

    use super::*;

    fn plain_stop() -> Facts {
        Facts {
            finish: FinishReason::Stop,
            final_step: false,
            cancelled: false,
            next_step_is_final: false,
            streak: 0,
        }
    }

    #[test]
    fn plain_stop_is_checked() {
        assert_eq!(
            stop_decision(plain_stop()),
            StopDecision::Check,
            "a normal stop is the path default goal mode gates"
        );
    }

    #[test]
    fn non_stop_finish_reasons_end() {
        for finish in [
            FinishReason::Length,
            FinishReason::ToolCalls,
            FinishReason::ContentFilter,
            FinishReason::Error,
            FinishReason::Unknown,
        ] {
            assert_eq!(
                stop_decision(Facts {
                    finish,
                    ..plain_stop()
                }),
                StopDecision::End,
                "finish {finish:?} has its own path; it is not a natural stop"
            );
        }
    }

    #[test]
    fn suppression_conditions_end() {
        assert_eq!(
            stop_decision(Facts {
                final_step: true,
                ..plain_stop()
            }),
            StopDecision::End,
            "a final step must end the turn without another round"
        );
        assert_eq!(
            stop_decision(Facts {
                cancelled: true,
                ..plain_stop()
            }),
            StopDecision::End,
            "cancellation must not start new work"
        );
        assert_eq!(
            stop_decision(Facts {
                next_step_is_final: true,
                ..plain_stop()
            }),
            StopDecision::End,
            "a check whose continuation could not run is not dispatched"
        );
    }

    #[test]
    fn streak_is_capped() {
        assert_eq!(
            stop_decision(Facts {
                streak: MAX_GOAL_ROUNDS - 1,
                ..plain_stop()
            }),
            StopDecision::Check,
            "the last permitted round may still be dispatched"
        );
        assert_eq!(
            stop_decision(Facts {
                streak: MAX_GOAL_ROUNDS,
                ..plain_stop()
            }),
            StopDecision::Exhausted,
            "a checkable stop past the cap hands back"
        );
    }
}
