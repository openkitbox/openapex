//! Muse-family turn discipline.
//!
//! This module owns exactly five things about the Muse Ember / Spark / Wonder
//! families: which model ids belong to the family ([`is_muse_family`]), the
//! system guidance that tells those models to execute work instead of only
//! announcing it ([`tool_enforcement`]), which requests that guidance may reach
//! ([`enforces_tool_use`]), which endpoints accept a steering `tool_choice`
//! ([`accepts_tool_choice_override`]), and whether a step's natural stop is a
//! stall worth continuing ([`stall_verdict`]).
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
/// Exposed because the drain checks it as a cheap fact before paying for the
/// two transcript reads the verdict needs: an exhausted budget is a Stop
/// whatever those reads say.
pub(crate) const MAX_CONTINUATIONS: u32 = 2;

/// Character length under which a final text is too short to be a real answer.
/// The first flagging event is a one-line promise ("接续任务 A"), and a
/// paragraph that answers anything is well past this; the number is fixed
/// rather than tuned per model so the rule stays predictable.
///
/// Measured in characters, not bytes: 80 bytes is only ~26 CJK characters, so
/// a byte count measures the encoded width of a sentence rather than how much
/// it says. Characters make the number mean one thing in every script.
///
/// What length cannot do is separate a short *punctuated* CJK answer (13
/// characters) from a short unpunctuated fragment (~19-26 characters): the
/// answer is the shorter of the two. [`closes_like_answer`] is the
/// discriminator that works — a finished sentence ends with a full stop — and
/// the length rule only catches the rest.
const DEGENERATE_FINAL_CHARS: usize = 80;

/// Characters that close a finished response. A short text ending in one of
/// these reads as a complete sentence, so it is not a fragment.
///
/// A colon is deliberately absent: "Next steps:" / "接下来：" is exactly the
/// stall shape this guard exists to catch — a promise with nothing after it.
const TERMINAL_MARKERS: [char; 6] = ['.', '!', '?', '。', '！', '？'];

/// Whether `text` is a stalled fragment rather than a real answer: trimmed
/// shorter than [`DEGENERATE_FINAL_CHARS`] and not closed like a finished
/// response (a terminal marker, a closing code fence, or a closing brace).
///
/// Empty visible text is degenerate too, and deliberately so: this rule runs
/// on a step that settled a natural stop, and prose output was expected. A
/// Muse-family step can emit reasoning alone — `note_output` marks the stream
/// as producing output for reasoning content, so `AttemptFailure::EmptyStream`
/// never fires — and a turn whose only output was hidden reasoning is exactly
/// the stall this guard exists to catch.
///
/// The rule is deliberately structural — a length threshold plus a closing
/// check — and never looks for "next I will ..." phrasing. A semantic matcher
/// mis-fires on every language and on legitimate plans, which is exactly the
/// false-positive class Hermes #103483 documents for its version of this
/// guard; a fragment is a shape the harness can measure, a promise is not.
#[must_use]
pub(crate) fn degenerate_final(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.chars().count() < DEGENERATE_FINAL_CHARS && !closes_like_answer(trimmed)
}

/// Whether a non-empty trimmed text ends the way a finished response does.
fn closes_like_answer(text: &str) -> bool {
    if text.ends_with("```") || text.ends_with('}') {
        return true;
    }
    text.chars()
        .next_back()
        .is_some_and(|last| TERMINAL_MARKERS.contains(&last))
}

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
/// ([`stall_verdict`]) instead.
#[must_use]
pub(crate) fn accepts_tool_choice_override(model_id: &str) -> bool {
    !is_muse_family(model_id)
}

/// The facts one settled step offers the stall rule. All `Copy` scalars taken
/// from data the turn already has, so no persisted state can drift.
#[derive(Debug, Clone, Copy)]
pub(crate) struct StallFacts {
    /// This step's model is a Muse-family model.
    pub(crate) muse: bool,
    /// The registry offers at least one tool.
    pub(crate) tools_available: bool,
    /// An earlier step of this turn already executed at least one tool call.
    /// Turn history, not a property of the step being judged: a step can settle
    /// a call and still report `stop` (the provider decides), and the rule must
    /// see that work when it decides whether a short final is a collapse or an
    /// answer.
    pub(crate) turn_did_work: bool,
    /// The step's finish reason as the provider reported it.
    pub(crate) finish: FinishReason,
    /// A todo list still has `pending` / `in_progress` items.
    pub(crate) open_todo: bool,
    /// The step's visible text is a short fragment rather than an answer.
    pub(crate) degenerate_final: bool,
    /// Continuations already spent on this turn.
    pub(crate) continuations: u32,
}

/// What the drain loop should do with a step that reported a natural stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StallVerdict {
    /// Re-enter the turn once with the stall prompt.
    Continue,
    /// Accept the stop and let the turn end.
    Stop,
}

/// Continue only for a Muse-family step that claimed a stop while a structural
/// sign of unfinished work remains, and while continuations remain.
///
/// The two signs are deliberately not interchangeable:
///
/// - `open_todo` is the model's own declaration of unfinished work, so it
///   counts whenever it exists — including a first step that only announced
///   what it would do and stopped, when the turn has no tool work yet.
/// - `degenerate_final` needs `turn_did_work`. A fragment in place of an answer
///   is the shape reported upstream *after* real tool work; without that
///   history a short text is indistinguishable from a short answer, and
///   continuing it would re-run a finished turn (length cannot separate the
///   two — see [`degenerate_final`]).
///
/// Muse cannot be forced to call a tool (its endpoint rejects every
/// `tool_choice` but `auto`), so a continuation is a re-prompt, not a
/// guarantee; [`MAX_CONTINUATIONS`] bounds the cost when it changes nothing.
#[must_use]
pub(crate) fn stall_verdict(facts: StallFacts) -> StallVerdict {
    let unfinished = facts.open_todo || (facts.turn_did_work && facts.degenerate_final);
    let stalled = facts.muse
        && facts.tools_available
        && facts.finish == FinishReason::Stop
        && unfinished
        && facts.continuations < MAX_CONTINUATIONS;
    if stalled {
        StallVerdict::Continue
    } else {
        StallVerdict::Stop
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The one fact set that continues: a Muse-family step with tools, a stop,
    /// an open todo, and no continuation spent yet.
    fn stalled() -> StallFacts {
        StallFacts {
            muse: true,
            tools_available: true,
            turn_did_work: false,
            finish: FinishReason::Stop,
            open_todo: true,
            degenerate_final: false,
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
            stall_verdict(stalled()),
            StallVerdict::Continue,
            "a Muse step that announced work instead of doing it must be continued"
        );
    }

    #[test]
    fn degenerate_final_alone_continues() {
        let facts = StallFacts {
            open_todo: false,
            degenerate_final: true,
            turn_did_work: true,
            ..stalled()
        };
        assert_eq!(
            stall_verdict(facts),
            StallVerdict::Continue,
            "a fragment after real tool work is an unfinished-work signal"
        );
    }

    #[test]
    fn first_and_second_continuation_continue_third_stops() {
        for spent in 0..MAX_CONTINUATIONS {
            let facts = StallFacts {
                continuations: spent,
                ..stalled()
            };
            assert_eq!(
                stall_verdict(facts),
                StallVerdict::Continue,
                "continuation {spent} is still inside the budget"
            );
        }
        let facts = StallFacts {
            continuations: MAX_CONTINUATIONS,
            ..stalled()
        };
        assert_eq!(
            stall_verdict(facts),
            StallVerdict::Stop,
            "the budget of {MAX_CONTINUATIONS} continuations is exhausted"
        );
    }

    #[test]
    fn non_muse_models_stop() {
        let facts = StallFacts {
            muse: false,
            ..stalled()
        };
        assert_eq!(
            stall_verdict(facts),
            StallVerdict::Stop,
            "other models keep their own stop behaviour"
        );
    }

    #[test]
    fn missing_tools_stop() {
        let facts = StallFacts {
            tools_available: false,
            ..stalled()
        };
        assert_eq!(
            stall_verdict(facts),
            StallVerdict::Stop,
            "without tools there is nothing to force the model to call"
        );
    }

    #[test]
    fn fragment_without_tool_work_stops() {
        let facts = StallFacts {
            open_todo: false,
            degenerate_final: true,
            turn_did_work: false,
            ..stalled()
        };
        assert_eq!(
            stall_verdict(facts),
            StallVerdict::Stop,
            "a short text from a turn that did no tool work is a short answer, not a collapsed fragment"
        );
    }

    #[test]
    fn fragment_after_tool_work_continues() {
        let facts = StallFacts {
            open_todo: false,
            degenerate_final: true,
            turn_did_work: true,
            ..stalled()
        };
        assert_eq!(
            stall_verdict(facts),
            StallVerdict::Continue,
            "a fragment that arrives after real tool work is the reported collapse"
        );
    }

    #[test]
    fn open_todo_continues_even_before_any_tool_work() {
        let facts = StallFacts {
            open_todo: true,
            degenerate_final: false,
            turn_did_work: false,
            ..stalled()
        };
        assert_eq!(
            stall_verdict(facts),
            StallVerdict::Continue,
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
            let facts = StallFacts {
                finish,
                ..stalled()
            };
            assert_eq!(
                stall_verdict(facts),
                StallVerdict::Stop,
                "finish {finish:?} is handled by its own path, not the stall rule"
            );
        }
    }

    #[test]
    fn no_unfinished_signal_stops() {
        let facts = StallFacts {
            open_todo: false,
            degenerate_final: false,
            ..stalled()
        };
        assert_eq!(
            stall_verdict(facts),
            StallVerdict::Stop,
            "without a structural signal the stop is a legitimate answer"
        );
    }

    #[test]
    fn no_visible_text_is_a_stall() {
        assert!(
            degenerate_final(""),
            "a Muse step can emit reasoning alone, which marks the stream non-empty, so an empty final is a stall rather than an answer"
        );
        assert!(
            degenerate_final("  \n\t"),
            "whitespace-only text is still no visible prose"
        );
    }

    #[test]
    fn long_unclosed_text_is_a_real_answer() {
        let long = "a".repeat(DEGENERATE_FINAL_CHARS * 2);
        assert!(
            !degenerate_final(&long),
            "length alone makes {} characters an answer, even with no closing marker",
            long.chars().count()
        );
    }

    #[test]
    fn threshold_boundary_is_characters() {
        let at_threshold = "b".repeat(DEGENERATE_FINAL_CHARS);
        let just_under = "b".repeat(DEGENERATE_FINAL_CHARS - 1);
        assert!(
            !degenerate_final(&at_threshold),
            "exactly {DEGENERATE_FINAL_CHARS} characters reaches the answer side of the threshold"
        );
        assert!(
            degenerate_final(&just_under),
            "{} characters is still under the {DEGENERATE_FINAL_CHARS}-character threshold",
            just_under.chars().count()
        );
    }

    #[test]
    fn short_fragment_is_degenerate() {
        assert!(
            degenerate_final("接续任务 A"),
            "a bare fragment under {DEGENERATE_FINAL_CHARS} characters is a note to self, not an answer"
        );
    }

    #[test]
    fn short_chinese_answer_is_not_degenerate() {
        // A finished CJK sentence closes with its full stop, and that marker is
        // what accepts it — see the sibling assertion for why length cannot.
        let answer = "已修复并验证通过，改动很小。";
        assert!(
            answer.chars().count() < DEGENERATE_FINAL_CHARS,
            "premise: {} characters stay under the threshold, {} bytes over it",
            answer.chars().count(),
            answer.len()
        );
        assert!(
            !degenerate_final(answer),
            "a complete CJK sentence is an answer, whatever its length"
        );
        // The same sentence unpunctuated IS flagged, and no threshold can
        // separate it from the reported Muse fragments (~19-26 CJK characters
        // against these 13): length alone puts short real answers below short
        // promises in both scripts. Pinned so the trade-off is visible.
        assert!(
            degenerate_final("已修复并验证通过，改动很小"),
            "an unpunctuated line under the threshold is indistinguishable from a fragment"
        );
    }

    #[test]
    fn short_colon_terminated_promise_is_degenerate() {
        for promise in ["Next steps:", "接下来：", "Remaining:"] {
            assert!(
                degenerate_final(promise),
                "{promise:?} promises work instead of reporting it"
            );
        }
    }

    #[test]
    fn coherent_paragraph_is_not_degenerate() {
        let paragraph = "The drain loop is wired: the guard reads the todo list and the final \
                         text, and the pure rule decides whether this stop is a stall.";
        assert!(
            paragraph.chars().count() >= DEGENERATE_FINAL_CHARS,
            "premise: the paragraph clears the threshold, got {} characters",
            paragraph.chars().count()
        );
        assert!(
            !degenerate_final(paragraph),
            "a real answer is never continued, however it ends"
        );
    }

    #[test]
    fn short_text_closed_like_an_answer_is_not_degenerate() {
        for text in [
            "Done.",
            "Done!",
            "Ready?",
            "work complete。",
            "これで完了！",
            "还有吗？",
            "```\ncargo check\n```",
            "{\"ok\":true}",
        ] {
            assert!(
                !degenerate_final(text),
                "{text:?} closes like a finished response"
            );
        }
    }
}
