//! Default goal mode: after a natural stop, one cheap model call decides from
//! the conversation whether the turn's completion condition is met, and the
//! drain either ends the turn or sends it back to work.
//!
//! This is deliberately not a reviewer subagent. It reads no files, runs no
//! commands and owns no child session: the condition and the visible
//! conversation are the whole input. That keeps the gate at one request per
//! stop and makes an unavailable check a missing signal, never a failed turn.
//! A condition that needs the workspace inspected belongs to the project's own
//! checks (tests, clippy), which the condition itself names.

use anyhow::Result;
use ox_llm::chat_completions::wire::{ChatMessage, ChatRequest};
use ox_schema::message::{AssistantContent, Message, ToolState};
use ox_schema::support::{Content, ModelRef};
use tokio_util::sync::CancellationToken;

use crate::prompt::GOAL_EVALUATOR_SYSTEM;
use crate::runner::drain::DrainCtx;

/// The evaluator sees the condition as written by the user; pasted logs and
/// long prompts are capped so the check stays cheap.
const MAX_GOAL_CHARS: usize = 4_000;
/// The conversation tail the evaluator reads. Older turns matter less than
/// the work the stop is claiming.
const MAX_CONVERSATION_CHARS: usize = 12_000;
/// Newest user/assistant rows decoded per check.
const MAX_TURNS: usize = 12;
/// Per-tool output tail included as evidence; a full test log would dominate
/// the check.
const TOOL_OUTPUT_CHARS: usize = 600;

/// The evaluator's verdict on one natural stop.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum GoalOutcome {
    /// The condition holds; the stop ends the turn.
    Met,
    /// Work remains and the agent can continue without the user.
    NotMet(String),
    /// The agent cannot make progress without the user or the task is
    /// impossible; the goal clears and the turn ends with a note.
    Blocked(String),
    /// No user request exists to use as a condition; nothing to enforce.
    NoGoal,
    /// The check could not run or produced no usable verdict. Fail open: an
    /// unavailable check is not evidence that the work is incomplete.
    Unavailable(String),
}

/// Synthetic metadata key the drain stamps on the exhaustion note of a
/// subagent session, so the settle tail can carry the verdict to the watcher
/// that decides the completion envelope. A child whose streak ran out is not
/// a completed child; without a durable marker its idle row reads identical
/// to a verified stop.
pub(crate) const GOAL_EXHAUSTED_MARKER: &str = "goal_exhausted";

/// Check the turn's default goal: the newest user request, judged against the
/// recent conversation by a separate model.
pub(crate) async fn check(
    ctx: &DrainCtx,
    session_model: &ModelRef,
    cancel: &CancellationToken,
) -> Result<GoalOutcome> {
    let Some(condition) = condition(&ctx.db, &ctx.session_id).await? else {
        return Ok(GoalOutcome::NoGoal);
    };
    let conversation = conversation(&ctx.db, &ctx.session_id).await?;
    if conversation.trim().is_empty() {
        return Ok(GoalOutcome::Unavailable(
            "the conversation has no user or assistant text to judge".to_owned(),
        ));
    }

    let model =
        super::model_roles::goal_model(&ctx.config, &ctx.model_catalog, session_model.clone());
    let mut request = ChatRequest::new(
        model.id.clone(),
        vec![
            ChatMessage::system(GOAL_EVALUATOR_SYSTEM),
            ChatMessage::user(brief(&condition, &conversation)),
        ],
    );
    request.set_routing_session_id(&ctx.session_id);
    request.apply_reasoning_effort(model.variant.as_deref());

    let text = tokio::select! {
        result = crate::completion::collect_text(
            &ctx.chat,
            &request,
            Some(&model.provider_id),
            "goal",
        ) => result?,
        () = cancel.cancelled() => {
            return Ok(GoalOutcome::Unavailable("the turn was cancelled".to_owned()));
        }
    };
    Ok(parse_verdict(&text))
}

/// The default condition: the newest user message. A new request replaces the
/// previous condition; this mode stores no goal across turns.
async fn condition(db: &ox_db::Db, session_id: &str) -> Result<Option<String>> {
    let Some(text) = super::step::last_user_text(db, session_id).await? else {
        return Ok(None);
    };
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    Ok(Some(cap(text, MAX_GOAL_CHARS)))
}

/// The recent conversation as `User:` / `Assistant:` / `Tool` lines, newest
/// tail kept. Tool parts are included because they are the record of what ran.
async fn conversation(db: &ox_db::Db, session_id: &str) -> Result<String> {
    let messages = super::step::recent_turns(db, session_id, MAX_TURNS).await?;
    let mut lines = Vec::new();
    for message in messages.into_iter().rev() {
        match message {
            Message::User { prompt, .. } => {
                let text = prompt.text.trim();
                if !text.is_empty() {
                    lines.push(format!("User: {text}"));
                }
            }
            Message::Assistant(assistant) => lines.extend(assistant_lines(&assistant)),
            _ => {}
        }
    }
    let joined = lines.join("\n\n");
    Ok(tail(&joined, MAX_CONVERSATION_CHARS))
}

/// The evaluator lines for one assistant step. A step with visible text reads
/// as `Assistant: <text>`; a step with reasoning but no visible text reads as
/// work done without a claim, so the evaluator cannot mistake a reasoning-only
/// stop for a finished answer. Tool calls follow as their own lines.
fn assistant_lines(assistant: &ox_schema::message::AssistantMessage) -> Vec<String> {
    let mut lines = Vec::new();
    let text = assistant
        .content
        .iter()
        .filter_map(|part| match part {
            AssistantContent::Text { text, .. } => {
                let text = text.trim();
                (!text.is_empty()).then_some(text)
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    if !text.is_empty() {
        lines.push(format!("Assistant: {text}"));
    } else {
        let reasoning = assistant
            .content
            .iter()
            .filter_map(|part| match part {
                AssistantContent::Reasoning { text, .. } => {
                    let text = text.trim();
                    (!text.is_empty()).then_some(text)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        if !reasoning.is_empty() {
            lines.push(format!(
                "Assistant (reasoning only, no visible answer): {}",
                reasoning.join("\n")
            ));
        }
    }
    // Tool calls are the only record of what actually ran. Keep a compact
    // status and output tail so the evaluator can weigh a "tests pass" claim
    // against the command that produced it.
    for part in &assistant.content {
        if let AssistantContent::Tool { name, state, .. } = part {
            lines.push(tool_line(name, state));
        }
    }
    lines
}

/// The evaluator request: the condition is the question, the conversation is
/// the evidence, and the verdict contract is fixed by the system layer.
fn brief(condition: &str, conversation: &str) -> String {
    format!(
        "Condition:\n{condition}\n\nRecent conversation:\n{conversation}\n\n\
         Decide whether the condition is satisfied. Answer with one line: \
         one of MET, NOT_MET, or BLOCKED (spelled exactly, with the underscore), \
         then one space and a short reason."
    )
}

/// Interpret only the first non-empty line: an exact verdict token, then an
/// optional reason. The token ends at the first whitespace OR separator
/// punctuation, because a compliant answer often joins the two without a space
/// in CJK text (`BLOCKED；需要用户决定`) and the prompt itself lists the
/// tokens with commas (`MET, NOT_MET, or BLOCKED, followed by …`). Every other
/// look-alike stays unusable: `MET?` is a question, `METRICS` is another word.
#[must_use]
fn parse_verdict(text: &str) -> GoalOutcome {
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let Some(first) = lines.next() else {
        return GoalOutcome::Unavailable("the evaluator returned no verdict".to_owned());
    };
    let (verdict, rest) = match first.find(|c: char| c.is_whitespace() || is_separator(c)) {
        Some(at) => (&first[..at], &first[at..]),
        None => (first, ""),
    };
    let reason = rest.trim_start_matches(|c: char| c.is_whitespace() || is_separator(c));
    match verdict {
        "MET" => GoalOutcome::Met,
        "NOT_MET" => {
            let reason = cap(reason, 1_000);
            GoalOutcome::NotMet(non_empty(&reason, "the condition is not yet satisfied"))
        }
        "BLOCKED" => {
            let reason = cap(reason, 1_000);
            GoalOutcome::Blocked(non_empty(&reason, "the agent is blocked"))
        }
        _ => GoalOutcome::Unavailable(format!("unusable goal verdict: {}", cap(first, 500))),
    }
}

/// Punctuation a model puts between a verdict token and its reason, including
/// the full-width forms Chinese answers use. `?` and `!` are deliberately
/// absent: `MET?` asks rather than reports.
fn is_separator(c: char) -> bool {
    matches!(
        c,
        ',' | ':' | ';' | '.' | '\u{ff0c}' | '\u{ff1a}' | '\u{ff1b}' | '\u{3002}'
    )
}

fn non_empty(reason: &str, fallback: &str) -> String {
    if reason.is_empty() {
        fallback.to_owned()
    } else {
        reason.to_owned()
    }
}

/// One compact line for a tool call: name, status, and the output tail. Tool
/// results are the evaluator's only evidence that a claimed check actually ran.
fn tool_line(name: &str, state: &ToolState) -> String {
    match state {
        ToolState::Completed { content, .. } => {
            let output = content
                .iter()
                .filter_map(|part| match part {
                    Content::Text { text } => Some(text.trim()),
                    Content::File { .. } => None,
                })
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            if output.is_empty() {
                format!("Tool {name}: completed")
            } else {
                format!(
                    "Tool {name}: completed\n{}",
                    tail(&output, TOOL_OUTPUT_CHARS)
                )
            }
        }
        ToolState::Error { error, .. } => format!("Tool {name}: error: {}", error.message),
        ToolState::Running { .. } => format!("Tool {name}: running"),
        ToolState::Streaming { .. } => format!("Tool {name}: streaming"),
    }
}

/// Keep at most `max` chars, dropping from the front.
fn tail(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_owned();
    }
    let kept: String = text.chars().skip(count - max).collect();
    format!("…\n{kept}")
}

/// Keep at most `max` chars, dropping from the end.
fn cap(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    text.chars().take(max).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn met_is_met() {
        assert_eq!(
            parse_verdict("MET all requested changes are present"),
            GoalOutcome::Met
        );
    }

    #[test]
    fn not_met_carries_the_reason() {
        assert_eq!(
            parse_verdict("NOT_MET tests are still failing\nmore detail"),
            GoalOutcome::NotMet("tests are still failing".to_owned())
        );
    }

    #[test]
    fn blocked_clears_the_goal() {
        assert_eq!(
            parse_verdict("BLOCKED the user must choose a migration"),
            GoalOutcome::Blocked("the user must choose a migration".to_owned())
        );
    }

    #[test]
    fn malformed_or_look_alike_verdicts_are_unavailable() {
        for text in ["MET?", "Looks done to me", "METRICS ok", "", "   "] {
            assert!(
                matches!(parse_verdict(text), GoalOutcome::Unavailable(_)),
                "text {text:?} must not be accepted as a verdict"
            );
        }
    }

    /// The evaluator prompt lists the tokens with commas ("MET, NOT_MET, or
    /// BLOCKED, followed by …"), so a compliant model writes
    /// `NOT_MET, reason`. Treating the comma as part of the token made a
    /// correct, actionable verdict unusable — which failed open and accepted
    /// a stop while work remained.
    #[test]
    fn token_separators_do_not_break_the_verdict() {
        assert_eq!(
            parse_verdict("NOT_MET, Rust quality review has not concluded"),
            GoalOutcome::NotMet("Rust quality review has not concluded".to_owned()),
            "a comma between token and reason is ordinary punctuation"
        );
        assert_eq!(
            parse_verdict("NOT_MET: 双审与合并仅为代理声称，收尾工作仍待完成"),
            GoalOutcome::NotMet("双审与合并仅为代理声称，收尾工作仍待完成".to_owned()),
            "a colon (ASCII or full-width) is a separator too"
        );
        assert_eq!(
            parse_verdict("MET."),
            GoalOutcome::Met,
            "a sentence-ending period must not hide the verdict"
        );
        assert_eq!(
            parse_verdict("BLOCKED；需要用户决定迁移方案"),
            GoalOutcome::Blocked("需要用户决定迁移方案".to_owned()),
            "full-width separators appear in Chinese sessions"
        );
    }

    #[test]
    fn brief_carries_condition_and_conversation() {
        let prompt = brief(
            "add rate limiting",
            "User: add rate limiting\n\nAssistant: done",
        );
        assert!(prompt.contains("add rate limiting"), "{prompt}");
        assert!(prompt.contains("Assistant: done"), "{prompt}");
        assert!(prompt.contains("MET, NOT_MET, or BLOCKED"), "{prompt}");
    }

    #[test]
    fn caps_keep_the_relevant_end() {
        assert_eq!(cap("abcdef", 3), "abc");
        let tailed = tail("abcdef", 3);
        assert!(tailed.ends_with("def"), "{tailed}");
        assert!(tailed.starts_with('…'), "{tailed}");
    }

    #[test]
    fn reasoning_only_step_reads_as_work_without_a_claim() {
        let message = Message::Assistant(Box::new(ox_schema::message::AssistantMessage {
            id: "msg_reasoning_only".to_owned(),
            metadata: None,
            time: ox_schema::message::AssistantTime {
                created: 0,
                streamed: None,
                completed: None,
            },
            agent: "apex".to_owned(),
            model: ox_schema::support::ModelRef {
                id: "k3".to_owned(),
                provider_id: "test".to_owned(),
                variant: None,
            },
            content: vec![AssistantContent::Reasoning {
                text: "I should first look at the zombie fixtures.".to_owned(),
                state: None,
                time: None,
            }],
            snapshot: None,
            finish: Some(ox_schema::support::FinishReason::Stop),
            raw_finish: None,
            provider_state: None,
            cost: None,
            tokens: None,
            error: None,
            retry: None,
        }));
        let Message::Assistant(assistant) = &message else {
            panic!("test fixture must be an assistant message");
        };
        let text = assistant_lines(assistant).join("\n\n");
        assert!(
            text.contains("Assistant (reasoning only, no visible answer):"),
            "a reasoning-only step must be visible to the evaluator as work with no claim: {text}"
        );
    }

    /// The marker key is a wire contract between the drain (producer, this
    /// crate) and the subagent watcher (consumer, ox-tools, which cannot
    /// import the engine). Pin the literal here so a rename on either side
    /// fails loudly instead of silently reporting streak-out children as
    /// completed.
    #[test]
    fn exhausted_marker_key_is_the_wire_literal() {
        assert_eq!(
            GOAL_EXHAUSTED_MARKER, "goal_exhausted",
            "the subagent watcher reads this exact metadata key"
        );
    }
}
