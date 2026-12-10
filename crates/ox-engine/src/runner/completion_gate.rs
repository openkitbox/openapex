//! Pure decision for when a natural stop needs independent review.
//!
//! No database, events, tools, or I/O: the caller owns every observation and
//! this module alone decides whether a critic round is due, the stop ends, or
//! the review budget was spent without a verdict.

use ox_schema::support::FinishReason;

/// Maximum independent reviews of one stop in a single turn.
pub(crate) const MAX_CRITIC_ROUNDS: u32 = 2;

/// Observations the completion gate needs, all gathered by the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Facts {
    pub(crate) finish: FinishReason,
    pub(crate) reviewer_agent: bool,
    pub(crate) final_step: bool,
    pub(crate) cancelled: bool,
    pub(crate) next_step_is_final: bool,
    pub(crate) rounds: u32,
}

/// What the drain must do with one natural stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopDecision {
    /// Dispatch a critic round and steer its findings back if needed.
    Review,
    /// No review applies; the stop ends the turn as before.
    End,
    /// The stop was reviewable but the round budget is spent without approval.
    Unverified,
}

/// Only a plain stop that still has a usable next step and budget is reviewed;
/// other finish reasons and terminal conditions end without a critic. An
/// otherwise reviewable stop past the round cap fails closed.
#[must_use]
pub(crate) fn stop_decision(facts: Facts) -> StopDecision {
    if facts.finish != FinishReason::Stop
        || facts.reviewer_agent
        || facts.final_step
        || facts.cancelled
        || facts.next_step_is_final
    {
        return StopDecision::End;
    }
    if facts.rounds >= MAX_CRITIC_ROUNDS {
        StopDecision::Unverified
    } else {
        StopDecision::Review
    }
}

#[cfg(test)]
mod tests {
    use ox_schema::support::FinishReason;

    use super::*;

    fn plain_stop() -> Facts {
        Facts {
            finish: FinishReason::Stop,
            reviewer_agent: false,
            final_step: false,
            cancelled: false,
            next_step_is_final: false,
            rounds: 0,
        }
    }

    #[test]
    fn plain_stop_is_reviewed() {
        assert_eq!(
            stop_decision(plain_stop()),
            StopDecision::Review,
            "a normal stop is the path completion review gates"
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
                reviewer_agent: true,
                ..plain_stop()
            }),
            StopDecision::End,
            "a reviewer stopping must not spawn another reviewer"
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
            "findings on a final next step could not be executed"
        );
    }

    #[test]
    fn rounds_are_capped() {
        assert_eq!(
            stop_decision(Facts {
                rounds: MAX_CRITIC_ROUNDS - 1,
                ..plain_stop()
            }),
            StopDecision::Review,
            "the last permitted round may still be dispatched"
        );
        assert_eq!(
            stop_decision(Facts {
                rounds: MAX_CRITIC_ROUNDS,
                ..plain_stop()
            }),
            StopDecision::Unverified,
            "a reviewable stop past the cap fails closed"
        );
        assert_eq!(
            stop_decision(Facts {
                rounds: MAX_CRITIC_ROUNDS,
                reviewer_agent: true,
                ..plain_stop()
            }),
            StopDecision::End,
            "a suppressed stop ends even when the cap is spent"
        );
    }
}
