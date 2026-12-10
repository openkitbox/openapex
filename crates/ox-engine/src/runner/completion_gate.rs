//! Pure decision for when a natural stop needs a goal check.
//!
//! No database, events, tools, or I/O: the caller owns every observation and
//! this module alone decides whether a check is due, the stop ends, or the
//! turn's check budget was spent without a verdict.

use ox_schema::support::FinishReason;

/// Maximum goal checks of one turn. The turn's step budget also bounds the
/// work; this cap keeps a condition the agent cannot meet from looping.
pub(crate) const MAX_GOAL_ROUNDS: u32 = 8;

/// Observations the goal gate needs, all gathered by the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Facts {
    pub(crate) finish: FinishReason,
    pub(crate) subagent_session: bool,
    pub(crate) final_step: bool,
    pub(crate) cancelled: bool,
    pub(crate) next_step_is_final: bool,
    pub(crate) rounds: u32,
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
/// otherwise checkable stop past the cap hands the turn back instead of
/// failing it. A subagent's own stop is not gated: the parent's goal covers
/// the work it delegated.
#[must_use]
pub(crate) fn stop_decision(facts: Facts) -> StopDecision {
    if facts.finish != FinishReason::Stop
        || facts.subagent_session
        || facts.final_step
        || facts.cancelled
        || facts.next_step_is_final
    {
        return StopDecision::End;
    }
    if facts.rounds >= MAX_GOAL_ROUNDS {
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
            subagent_session: false,
            final_step: false,
            cancelled: false,
            next_step_is_final: false,
            rounds: 0,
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
                subagent_session: true,
                ..plain_stop()
            }),
            StopDecision::End,
            "a subagent reports back; the parent's goal judges the work"
        );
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
    fn rounds_are_capped() {
        assert_eq!(
            stop_decision(Facts {
                rounds: MAX_GOAL_ROUNDS - 1,
                ..plain_stop()
            }),
            StopDecision::Check,
            "the last permitted round may still be dispatched"
        );
        assert_eq!(
            stop_decision(Facts {
                rounds: MAX_GOAL_ROUNDS,
                ..plain_stop()
            }),
            StopDecision::Exhausted,
            "a checkable stop past the cap hands back"
        );
        assert_eq!(
            stop_decision(Facts {
                rounds: MAX_GOAL_ROUNDS,
                subagent_session: true,
                ..plain_stop()
            }),
            StopDecision::End,
            "a suppressed stop ends even when the cap is spent"
        );
    }
}
