//! Muse-family turn discipline.
//!
//! This module owns exactly five things about the Muse Ember / Spark / Wonder
//! families: which model ids belong to the family ([`is_muse_family`]), the
//! system guidance that tells those models to execute work instead of only
//! announcing it ([`tool_enforcement`]), which requests that guidance may reach
//! ([`enforces_tool_use`]), which endpoints accept a steering `tool_choice`
//! ([`accepts_tool_choice_override`]), and the structural verdict on whether
//! a step's natural stop is a stall worth continuing ([`stop_verdict`]).
//!
//! Every function here is pure: no I/O, no database, no event bus, no tool
//! registry. That keeps the rules testable on their own and stops model-family
//! knowledge from leaking into either the prompt module or the drain loop,
//! which own rendering and orchestration respectively.

use ox_schema::support::FinishReason;

/// Consecutive stall continuations one turn may spend on a Muse-family step.
/// Bounded at the same scale as the output-length strikes so a model that
/// never calls a tool cannot keep a turn alive. The drain resets the count on
/// a step that settles tool work and continues the turn, so stalls the model
/// did not earn with progress are what the budget bounds — not stalls spread
/// across a long turn that is making real progress in between.
///
/// The drain does not pre-check the budget: exhaustion alone decides
/// nothing, because the rule answers `Remind` (not `Stop`) once unfinished
/// work is confirmed. The drain reads the view first and lets the rule
/// arbitrate; a pre-read budget short-circuit would silently swallow the
/// reminder exit.
pub(crate) const MAX_CONTINUATIONS: u32 = 2;

/// Appended to the static system layer for Muse-family models. These models
/// treat "say what I will do next" as a finished turn, so the guidance has to
/// name that failure mode explicitly and forbid ending on a promise.
///
/// The text carries no leading or trailing newline: the caller owns the
/// separation between it and the layer above, so exactly one place decides the
/// layout.
pub(crate) fn tool_enforcement() -> &'static str {
    "Tool use is required in this turn. Do not stop after describing what you \
will do next: call the tools and do the work now. Never end a turn with a promise \
of future action — if a step remains, execute it in this turn. Keep working until \
the task is complete, or until a real blocker needs the user's input."
}

/// Which kind of request a static layer is being rendered for.
pub(crate) enum RequestScope {
    /// A live agent turn: the model may execute tools.
    LiveTurn,
    /// A hidden one-shot completion (compaction, side question, fold
    /// measurement). Nothing executes tool calls for these requests, and
    /// `crate::completion` rejects any that arrive, so the enforcement
    /// paragraph must never reach them.
    Hidden,
}

/// Whether the enforcement paragraph belongs in this request's static layer.
///
/// Ordered cheapest-first and conjunctive: a hidden completion is never told
/// to call tools however the model is spelled, an agent with no tools cannot
/// comply, and only then does model family decide.
#[must_use]
pub(crate) fn enforces_tool_use(
    scope: RequestScope,
    model_id: &str,
    tools_available: bool,
) -> bool {
    match scope {
        RequestScope::Hidden => false,
        RequestScope::LiveTurn => tools_available && is_muse_family(model_id),
    }
}

/// Whether `model_id` names a Muse-family model. ASCII case-insensitive so
/// aggregator spellings (`MUSE-EMBER-1.0`) are recognized.
///
/// The wire layer needs the same answer to keep `tool_choice` legal (see
/// [`ox_llm::model_family::is_muse_model_id`]), and one list of vendor names is
/// enough: this delegates rather than repeating them.
#[must_use]
pub(crate) fn is_muse_family(model_id: &str) -> bool {
    ox_llm::model_family::is_muse_model_id(model_id)
}

/// Whether the endpoint accepts a `tool_choice` other than `"auto"`.
///
/// The Muse endpoints reject `"none"`, `"required"` and named choices with
/// `invalid_request_error` (`only "auto" is supported for tool_choice`), so
/// every request they receive must carry `auto`. This is the single authority
/// for that rule; call sites gate on it rather than re-deriving the family.
///
/// Tools are unaffected: the array stays on the request, so the prompt-cache
/// prefix and the tool-result pairing still hold. What a Muse model loses is
/// only the harness's ability to *force* a call — enforcement there comes from
/// the prompt text ([`tool_enforcement`]) and the bounded continuation count
/// ([`stop_verdict`]) instead.
#[must_use]
pub(crate) fn accepts_tool_choice_override(model_id: &str) -> bool {
    !is_muse_family(model_id)
}

/// The facts one settled step offers the stop rule. All `Copy` scalars taken
/// from data the turn already has, so no persisted state can drift. Every
/// field is structural — counts and presence flags, never the model's prose:
/// the rule judges the shape of the work, not what the model said about it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct OpenWork {
    /// Todo items still `pending` / `in_progress` in the newest list.
    pub(crate) open_todo: usize,
    /// Items marked completed without proving evidence (see
    /// `super::todo_verification`); still unfinished work until evidenced.
    pub(crate) verification_pending: usize,
    /// A subagent/shell completion is still owed to this session; the next
    /// step belongs to that result, not to more prompting.
    pub(crate) pending_wakeup: bool,
    /// The step produced at least one visible `Text` part. Presence only —
    /// length and wording are the model's business, not the stop rule's.
    pub(crate) has_visible_text: bool,
    /// An earlier step of this turn already executed at least one tool call.
    /// Turn history, not a property of the step being judged: a step can settle
    /// a call and still report `stop` (the provider decides), and the rule must
    /// see that work when it decides whether missing text is a collapse or
    /// simply a short answer.
    pub(crate) turn_did_work: bool,
    /// This step's model is a Muse-family model.
    pub(crate) muse: bool,
    /// The registry offers at least one tool.
    pub(crate) tools_available: bool,
    /// The step's finish reason as the provider reported it.
    pub(crate) finish: FinishReason,
    /// Continuations already spent on this turn.
    pub(crate) continuations: u32,
}

/// What the drain loop should do with a step that reported a natural stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Re-enter the turn once with the stall prompt.
    Continue,
    /// The continuation budget is spent but structural work remains: accept
    /// the stop and let the existing todo reminder speak for the turn.
    Remind,
    /// Accept the stop; nothing structural says work is unfinished.
    Stop,
}

/// Continue only for a Muse-family step that claimed a stop while a structural
/// sign of unfinished work remains, and while continuations remain.
///
/// The signs are deliberately not interchangeable:
///
/// - `open_todo` and `verification_pending` are the model's own declarations
///   of unfinished work, so they count whenever they are non-zero — including
///   a first step that only announced what it would do and stopped, when the
///   turn has no tool work yet.
/// - Missing visible text needs `turn_did_work`. A reasoning-only step after
///   real tool work is the reported collapse shape; without that history an
///   absent text is indistinguishable from a terse answer, and continuing it
///   would re-run a finished turn. Presence of a `Text` part is all the rule
///   asks — it never measures the text.
///
/// Muse cannot be forced to call a tool (its endpoint rejects every
/// `tool_choice` but `auto`), so a continuation is a re-prompt, not a
/// guarantee; [`MAX_CONTINUATIONS`] bounds the cost when it changes nothing.
/// Once the budget is spent the verdict is [`Verdict::Remind`] rather than
/// `Stop`, so the drain falls through to the todo reminder instead of ending
/// the turn in silence.
#[must_use]
pub(crate) fn stop_verdict(work: OpenWork) -> Verdict {
    if !work.muse || !work.tools_available || work.finish != FinishReason::Stop {
        return Verdict::Stop;
    }
    if work.pending_wakeup {
        return Verdict::Stop;
    }
    let unfinished = work.open_todo > 0
        || work.verification_pending > 0
        || (work.turn_did_work && !work.has_visible_text);
    if !unfinished {
        return Verdict::Stop;
    }
    if work.continuations < MAX_CONTINUATIONS {
        Verdict::Continue
    } else {
        Verdict::Remind
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The one fact set that continues: a Muse-family step with tools, a stop,
    /// an open todo, and no continuation spent yet.
    fn stalled() -> OpenWork {
        OpenWork {
            open_todo: 1,
            verification_pending: 0,
            pending_wakeup: false,
            has_visible_text: true,
            turn_did_work: false,
            muse: true,
            tools_available: true,
            finish: FinishReason::Stop,
            continuations: 0,
        }
    }

    #[test]
    fn family_ids_match_in_any_case_with_any_prefix() {
        for id in [
            "muse-ember-1.1",
            "MUSE-EMBER-1.0",
            "meta/muse-spark-1.3",
            "Muse-Wonder-2",
        ] {
            assert!(is_muse_family(id), "{id} belongs to the Muse family");
        }
    }

    #[test]
    fn unrelated_models_do_not_match() {
        for id in [
            "gpt-5",
            "deepseek-chat",
            "claude-sonnet-5",
            "mimo-v2.5",
            "muse-1",
            "ember-1.1",
            "meta/muse",
        ] {
            assert!(!is_muse_family(id), "{id} is not a Muse family id");
        }
    }

    #[test]
    fn live_muse_turn_with_tools_is_enforced() {
        assert!(
            enforces_tool_use(RequestScope::LiveTurn, "meta/muse-spark-1.3", true),
            "the live turn is the only request whose tool calls can execute"
        );
    }

    #[test]
    fn live_muse_turn_without_tools_is_not_enforced() {
        assert!(
            !enforces_tool_use(RequestScope::LiveTurn, "muse-ember-1.1", false),
            "an agent with no tools cannot comply, so the paragraph would contradict it"
        );
    }

    #[test]
    fn hidden_completion_is_never_enforced() {
        assert!(
            !enforces_tool_use(RequestScope::Hidden, "muse-ember-1.1", true),
            "completion.rs rejects a tool call from a hidden completion, so telling it to call one guarantees failure"
        );
    }

    #[test]
    fn live_turn_on_another_family_is_not_enforced() {
        assert!(
            !enforces_tool_use(RequestScope::LiveTurn, "deepseek-chat", true),
            "other families keep their own stop behaviour"
        );
    }

    #[test]
    fn muse_models_reject_a_tool_choice_override() {
        for id in ["muse-ember-1.1", "meta/muse-spark-1.3", "MUSE-WONDER-2"] {
            assert!(
                !accepts_tool_choice_override(id),
                "{id} rejects every tool_choice except auto with invalid_request_error"
            );
        }
    }

    #[test]
    fn other_models_accept_a_tool_choice_override() {
        for id in ["gpt-5", "deepseek-chat", "claude-sonnet-5"] {
            assert!(
                accepts_tool_choice_override(id),
                "{id} keeps the forced/none tool_choice spellings"
            );
        }
    }

    #[test]
    fn stalled_step_continues() {
        assert_eq!(
            stop_verdict(stalled()),
            Verdict::Continue,
            "a Muse step that announced work instead of doing it must be continued"
        );
    }

    #[test]
    fn first_and_second_continuation_continue_third_reminds() {
        for spent in 0..MAX_CONTINUATIONS {
            let work = OpenWork {
                continuations: spent,
                ..stalled()
            };
            assert_eq!(
                stop_verdict(work),
                Verdict::Continue,
                "continuation {spent} is still inside the budget"
            );
        }
        let work = OpenWork {
            continuations: MAX_CONTINUATIONS,
            ..stalled()
        };
        assert_eq!(
            stop_verdict(work),
            Verdict::Remind,
            "the budget of {MAX_CONTINUATIONS} continuations is exhausted, so the reminder takes over"
        );
    }

    #[test]
    fn non_muse_models_stop() {
        let work = OpenWork {
            muse: false,
            ..stalled()
        };
        assert_eq!(
            stop_verdict(work),
            Verdict::Stop,
            "other models keep their own stop behaviour"
        );
    }

    #[test]
    fn missing_tools_stop() {
        let work = OpenWork {
            tools_available: false,
            ..stalled()
        };
        assert_eq!(
            stop_verdict(work),
            Verdict::Stop,
            "without tools there is nothing to force the model to call"
        );
    }

    #[test]
    fn absent_text_without_tool_work_stops() {
        let work = OpenWork {
            open_todo: 0,
            has_visible_text: false,
            turn_did_work: false,
            ..stalled()
        };
        assert_eq!(
            stop_verdict(work),
            Verdict::Stop,
            "no visible text from a turn that did no tool work is a terse answer, not a collapsed step"
        );
    }

    #[test]
    fn open_todo_continues_even_before_any_tool_work() {
        let work = OpenWork {
            open_todo: 1,
            has_visible_text: true,
            turn_did_work: false,
            ..stalled()
        };
        assert_eq!(
            stop_verdict(work),
            Verdict::Continue,
            "the model declared unfinished work, so a first step that only announced it is a stall"
        );
    }

    #[test]
    fn finish_reason_other_than_stop_stops() {
        for finish in [
            FinishReason::Length,
            FinishReason::ToolCalls,
            FinishReason::ContentFilter,
            FinishReason::Error,
            FinishReason::Unknown,
        ] {
            let work = OpenWork {
                finish,
                ..stalled()
            };
            assert_eq!(
                stop_verdict(work),
                Verdict::Stop,
                "finish {finish:?} is handled by its own path, not the stall rule"
            );
        }
    }

    #[test]
    fn no_unfinished_signal_stops() {
        let work = OpenWork {
            open_todo: 0,
            has_visible_text: true,
            ..stalled()
        };
        assert_eq!(
            stop_verdict(work),
            Verdict::Stop,
            "without a structural signal the stop is a legitimate answer"
        );
    }

    #[test]
    fn reasoning_only_after_tool_work_continues() {
        let work = OpenWork {
            ..OpenWork {
                open_todo: 0,
                has_visible_text: false,
                turn_did_work: true,
                ..stalled()
            }
        };
        assert_eq!(
            stop_verdict(work),
            Verdict::Continue,
            "a turn that did tool work and then produced no visible text collapsed mid-work"
        );
    }

    #[test]
    fn pending_wakeup_stops_even_with_open_work() {
        let work = OpenWork {
            ..OpenWork {
                open_todo: 3,
                pending_wakeup: true,
                turn_did_work: true,
                ..stalled()
            }
        };
        assert_eq!(
            stop_verdict(work),
            Verdict::Stop,
            "an in-flight subagent/shell owns the next step; continuing now would spin"
        );
        let spent = OpenWork {
            continuations: MAX_CONTINUATIONS,
            ..work
        };
        assert_eq!(
            stop_verdict(spent),
            Verdict::Stop,
            "the wakeup short-circuit wins over the budget too: no reminder while external work is owed"
        );
    }

    #[test]
    fn verification_pending_continues_then_reminds() {
        let base = OpenWork {
            ..OpenWork {
                open_todo: 2,
                verification_pending: 1,
                ..stalled()
            }
        };
        assert_eq!(
            stop_verdict(base),
            Verdict::Continue,
            "open items plus completed-but-unverified work is still unfinished work"
        );
        let spent = OpenWork {
            continuations: MAX_CONTINUATIONS,
            ..base
        };
        assert_eq!(
            stop_verdict(spent),
            Verdict::Remind,
            "budget spent on unverified work falls through to the todo reminder"
        );
    }
}
