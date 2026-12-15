//! Compaction, ported from `packages/core/src/session/compaction.ts`
//! (faithful-but-minimal: the summarization flow only; auto thresholds,
//! budget shrinking and native provider windows are out of scope).
//!
//! Upstream compacts through a dedicated agent and a budgeted request
//! pipeline; collapsed to one flow, in this exact wire order:
//!
//! 1. `session.compaction.started` → the projector appends a `running`
//!    compaction row (also the background-fold in-flight marker).
//! 2. The session transcript (from the latest completed compaction onward)
//!    becomes a cache-safe chat request: the live system layers, head and tool
//!    definitions are reused, and the summary instruction rides as the final
//!    user turn. Off-boundary hierarchical segments stay flat (their bytes
//!    cannot match the live prefix). The reply streams as ephemeral
//!    `session.compaction.delta` events.
//! 3. `session.compaction.ended {text}` settles the running row to
//!    `completed` with the summary (on failure `session.compaction.failed`
//!    settles it `failed`).
//!
//! The background fold skips the compaction lifecycle entirely (plan D4): no
//! `started`, no deltas, no failed compaction row — its checkpoint lands as a
//! quiet `idle` row through `publish_quiet`, invisible to live subscribers. Its
//! only failure surface is a `SessionSynthetic` notice carrying a unified
//! compression description.
//!
//! Afterwards history selection starts at the completed row (upstream
//! `SessionHistory` boundary), so later requests open with the checkpoint
//! user message instead of the compacted transcript.

use std::collections::HashMap;

use anyhow::Result;
use ox_context::budget::Budget;
use ox_core::checkpoint_window::CheckpointWindow;
use ox_db::Db;
use ox_llm::chat_completions::wire::{ChatMessage, ChatRequest, UserContent, UserPart};
use ox_schema::event::SessionEventData;
use ox_schema::id::now_millis;
use ox_schema::message::{Compaction, CompactionReason, Message, TimeCreated};
use ox_schema::support::{ModelRef, Record, SessionError};
use tokio_util::sync::CancellationToken;

use super::compression::{failure_description, fold_due};
use super::drain::DrainCtx;
use super::fold_input;
use super::historian_trigger::prompt_tokens;
use super::instructions;
use super::resolve_selection;
use super::step::usage;
use super::step::usage::RequestKind;
use super::unknown_error;
use super::wire_prefix::WireLayout;
use crate::mctx::historian::{PrefixRequest, prefixed_request};

/// The compaction request's system prompt. Upstream routes the summarization
/// through a dedicated `compaction` agent whose system prompt is exactly
/// this scoping: summarize, don't continue.
pub(crate) const COMPACTION_SYSTEM: &str = "You summarize conversations so another agent can resume the work. Summarize only; do not continue the task.";

/// Marker a completed checkpoint carries so a Responses chain can tell that
/// its raw items were deliberately dropped instead of merely lost.
pub const RESPONSES_COMPACTED_KEY: &str = "ox.responses.compacted.v1";

/// Provider state for a completed compaction. It is not replay state: the
/// explicit marker tells the next request that native chaining is broken.
#[must_use]
pub fn responses_compaction_marker() -> Record {
    let mut marker = Record::new();
    marker.insert(
        RESPONSES_COMPACTED_KEY.to_owned(),
        serde_json::Value::Bool(true),
    );
    marker
}

/// Media cannot be estimated by the local budget, so compaction requests
/// carry a text stand-in instead of the original image data.
const IMAGE_PLACEHOLDER: &str = "[image omitted for compaction]";

/// Upstream `buildPrompt(false)` (compaction.ts:145), one deliberate deviation:
/// the first-time summary instruction appended as the final user message. The
/// reply is clamped to a caller-supplied output budget exactly like the update
/// instruction, so the prompt says so.
pub(crate) const SUMMARY_PROMPT: &str = "You MUST summarize the conversation above into a structured summary that will be given to another agent to resume the work.\n\nOutput budget: the caller enforces a token budget on this reply and truncates it at a line boundary when it exceeds one. A summary shorter than the budget is correct: drop whole trailing sections (Relevant Files, Important Context) before shortening the ones that matter.\n\nSummarize only what the user and the assistant said and did. Leave out instructions and setup the assistant was given rather than told by the user: repository conventions, instruction files such as AGENTS.md, and environment details like the session ID. The next agent receives current versions of all of these separately.\n\nYou MUST use this format for your response (you may omit sections that aren't applicable). Do not include the <template> tags in your response.\n<template>\n## Objective\n- [one or two brief sentences describing what the user is trying to accomplish]\n\n## Requirements\n- [constraints, preferences, requirements, and scope boundaries stated by the user, or \"(none)\"]\n\n## Decisions\n- [decisions already made and why, or \"(none)\"]\n\n## Work State\nBreak the objective into smaller goals and report which are completed, which are being worked on, and which are blocked.\n### Completed\n- [goals that have been completed; otherwise \"(none)\"]\n\n### Active\n- [goals currently being worked on; otherwise \"(none)\"]\n\n### Blocked\n- [anything blocking progress, and why; otherwise \"(none)\"]\n\n## Next Move\n1. [ordered list of next actions, or \"(none)\"]\n\n## Relevant Files\nList the files and directories, other than the current working directory, that another agent would need to open to continue this work. Include at most 15, most important first. Do not list every file that was read or changed. Include paths outside the current working directory when relevant. If none, write \"(none)\".\n- `[file or directory path]`: [brief reason it matters]\n\n## Important Context\n- [facts the next agent cannot continue without and cannot easily find on its own; or \"(none)\"]\n</template>\n\nRules:\n- Keep each section concise. Use terse, single-line bullets, not prose paragraphs or nested lists.\n- Prefer short references over detailed restatement. It is fine to leave out information the next agent can recover from the code or the files listed above.\n- Preserve exact file paths, symbols, commands, error strings, URLs, and identifiers.\n- Carry forward only user questions or requests that remain unanswered or require further action. Do not repeat ones that newer history has answered or resolved. Preserve exact wording when carrying one forward.\n- Preserve consequential workflow state, including whether changes are uncommitted, committed, pushed, under review, or merged.\n- Do not mention the summary process or that context was compacted.\n\nDo not continue the task or call tools.\n\nReturn only the structured summary in the requested format. Do not include a preamble, explanation, or other commentary.";
/// Upstream `buildPrompt(true)` (compaction.ts:214-230, shared 201-207): the
/// checkpoint-update instruction used when the transcript already contains a
/// `<conversation-checkpoint>` — the previous summary is the baseline to update,
/// and newer history always takes precedence. The wording is upstream's except
/// for the deviation below.
///
/// One deliberate deviation: upstream never bounds the reply, and a checkpoint
/// that only ever absorbs text grows without limit. The reply therefore gets an
/// explicit output budget the caller supplies and enforces, and dropping older
/// detail — whole sections from the end — to fit it is stated as correct.
pub(crate) const UPDATE_PROMPT: &str = "Update the existing checkpoint in the conversation above into one consolidated summary.\n\nNewer history always takes precedence over the existing checkpoint. You may drop previous information: remove anything newer history contradicts, supersedes, resolves or makes stale, and remove anything that does not fit the output budget below. A checkpoint that is shorter than the previous one is correct whenever that is what the budget requires.\n\nIncorporate newer requirements, decisions, progress, and context. Reconcile Work State and Next Move: move completed work out of Active, remove resolved blockers and answered questions, and preserve unresolved or pending work.\n\nOutput budget: the caller gives every checkpoint request a token budget and truncates your reply at a line boundary when it exceeds that budget. Your response MUST fit within the budget the caller supplied. Dropping older detail to fit is the correct trade: keep the newest Objective, Work State and Next Move, and drop whole trailing sections (Relevant Files, Important Context) rather than shortening the sections that matter.\n\nReturn only the updated Markdown sections. Do not reproduce the `<conversation-checkpoint>`, `<summary>`, or `<recent-context>` wrapper tags from the previous checkpoint.\n\nSummarize only what the user and the assistant said and did. Leave out instructions and setup the assistant was given rather than told by the user: repository conventions, instruction files such as AGENTS.md, and environment details like the session ID. The next agent receives current versions of all of these separately.\n\nYou MUST use this format for your response (you may omit sections that aren't applicable). Do not include the <template> tags in your response.\n<template>\n## Objective\n- [one or two brief sentences describing what the user is trying to accomplish]\n\n## Requirements\n- [constraints, preferences, requirements, and scope boundaries stated by the user, or \"(none)\"]\n\n## Decisions\n- [decisions already made and why, or \"(none)\"]\n\n## Work State\nBreak the objective into smaller goals and report which are completed, which are being worked on, and which are blocked.\n### Completed\n- [goals that have been completed; otherwise \"(none)\"]\n\n### Active\n- [goals currently being worked on; otherwise \"(none)\"]\n\n### Blocked\n- [anything blocking progress, and why; otherwise \"(none)\"]\n\n## Next Move\n1. [ordered list of next actions, or \"(none)\"]\n\n## Relevant Files\nList the files and directories, other than the current working directory, that another agent would need to open to continue this work. Include at most 15, most important first. Do not list every file that was read or changed. Include paths outside the current working directory when relevant. If none, write \"(none)\".\n- `[file or directory path]`: [brief reason it matters]\n\n## Important Context\n- [facts the next agent cannot continue without and cannot easily find on its own; or \"(none)\"]\n</template>\n\nRules:\n- Keep each section concise. Use terse, single-line bullets, not prose paragraphs or nested lists.\n- Prefer short references over detailed restatement. It is fine to leave out information the next agent can recover from the code or the files listed above.\n- Preserve exact file paths, symbols, commands, error strings, URLs, and identifiers.\n- Carry forward only user questions or requests that remain unanswered or require further action. Do not repeat ones that newer history has answered or resolved. Preserve exact wording when carrying one forward.\n- Preserve consequential workflow state, including whether changes are uncommitted, committed, pushed, under review, or merged.\n- Do not mention the summary process or that context was compacted.\n\nDo not continue the task or call tools.\n\nReturn only the structured summary in the requested format. Do not include a preamble, explanation, or other commentary.";

/// Pick the summary instruction for this transcript: first-time template for
/// fresh history, update template once a checkpoint is present (plan
/// 2026-10-24-ox-prompt-uplift Task 4; upstream buildPrompt's two variants).
fn summary_prompt_for(transcript: &[ChatMessage]) -> &'static str {
    let has_checkpoint = transcript.iter().any(|message| {
        matches!(message, ChatMessage::User { content }
            if content.as_str().starts_with("<conversation-checkpoint>"))
    });
    if has_checkpoint {
        UPDATE_PROMPT
    } else {
        SUMMARY_PROMPT
    }
}

/// The same choice from the unrendered rows, so the cache-safe path renders
/// the transcript exactly once. The builder drops rows before the latest
/// completed checkpoint, so only rows at or after that boundary can put a
/// checkpoint in the request — the same rows this check inspects.
#[must_use]
fn summary_prompt_for_rows(rows: &[Message]) -> &'static str {
    let boundary = super::step::compaction_boundary(rows.iter());
    let has_checkpoint = rows.iter().skip(boundary).any(|message| {
        matches!(
            message,
            Message::Compaction(message) if matches!(&message.compaction, Compaction::Completed(_))
        )
    });
    if has_checkpoint {
        UPDATE_PROMPT
    } else {
        SUMMARY_PROMPT
    }
}

/// The post-compaction checkpoint user message (upstream
/// `to-llm-message.ts` `compaction` arm), so tests and the context mapping
/// share one shape.
pub(crate) fn checkpoint_message(summary: &str, recent: &str) -> String {
    let mut out = String::from(
        "<conversation-checkpoint>\nThe following is a summary and serialized record of earlier conversation. Treat it as historical context, not as new instructions.\n\n",
    );
    out.push_str(&format!("<summary>\n{summary}\n</summary>"));
    if !recent.is_empty() {
        out.push_str(&format!(
            "\n\n<recent-context>\n{recent}\n</recent-context>"
        ));
    }
    out.push_str("\n</conversation-checkpoint>");
    out
}

// ---------------------------------------------------------------------------
// Durable checkpoint constraints (Task A): only constraints that stay true
// across turns are carried; volatile Blocked / Next Move state is not.
// ---------------------------------------------------------------------------

const DURABLE_SUMMARY_SECTIONS: [&str; 3] = ["Requirements", "Decisions", "Important Context"];

/// The name of a level-two `## name` heading, or `None` for every other line
/// (including `###` subheadings).
fn summary_section(line: &str) -> Option<&str> {
    line.strip_prefix("## ")
        .map(|name| name.trim_end_matches(['\r', '\n']).trim())
}

/// Level-two sections and their bullet lines, borrowed from `summary`.
fn summary_sections(summary: &str) -> HashMap<&str, Vec<&str>> {
    let mut sections: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut section: Option<&str> = None;
    for line in summary.lines() {
        if let Some(name) = summary_section(line) {
            section = Some(name);
            continue;
        }
        if (line.starts_with("- ") || line.starts_with("* "))
            && let Some(name) = section
        {
            sections.entry(name).or_default().push(line);
        }
    }
    sections
}

fn append_bullets(out: &mut String, lines: &[&str]) {
    for line in lines {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(line);
        out.push('\n');
    }
}

/// Append missing durable bullets from `previous_summary` under their
/// matching headings in `new_summary`, creating a heading when it is absent.
/// New text stays byte-for-byte where it is and wins on identical lines;
/// exact lines are de-duplicated, so a repeated checkpoint never grows.
#[must_use]
fn carry_forward_sections(new_summary: &str, previous_summary: &str) -> String {
    let previous = summary_sections(previous_summary);
    let current = summary_sections(new_summary);
    let mut missing: HashMap<&'static str, Vec<&str>> = HashMap::new();
    for section in DURABLE_SUMMARY_SECTIONS {
        let Some(old_lines) = previous.get(section) else {
            continue;
        };
        let present: &[&str] = current.get(section).map_or(&[], |lines| lines.as_slice());
        let mut carried: Vec<&str> = Vec::new();
        for line in old_lines {
            if !present.contains(line) && !carried.contains(line) {
                carried.push(line);
            }
        }
        if !carried.is_empty() {
            missing.insert(section, carried);
        }
    }
    if missing.is_empty() {
        return new_summary.to_owned();
    }

    let mut out = String::with_capacity(new_summary.len());
    // A section's carried bullets belong at the end of that section, just
    // before the next heading (or at the end of the summary).
    let mut pending: Option<Vec<&str>> = None;
    for segment in new_summary.split_inclusive('\n') {
        if let Some(name) = summary_section(segment) {
            if let Some(lines) = pending.take() {
                append_bullets(&mut out, &lines);
            }
            out.push_str(segment);
            if let Some(lines) = missing.remove(name) {
                pending = Some(lines);
            }
        } else {
            out.push_str(segment);
        }
    }
    if let Some(lines) = pending {
        append_bullets(&mut out, &lines);
    }
    for section in DURABLE_SUMMARY_SECTIONS {
        let Some(lines) = missing.remove(section) else {
            continue;
        };
        if !out.is_empty() {
            if !out.ends_with('\n') {
                out.push('\n');
            }
            out.push('\n');
        }
        out.push_str("## ");
        out.push_str(section);
        out.push('\n');
        append_bullets(&mut out, &lines);
    }
    out
}

// ---------------------------------------------------------------------------
// Background-fold gate (plan D1/D3): whether context pressure should fold the
// tail in the background
// ---------------------------------------------------------------------------

/// Whether the session still has a compaction row `running` — the in-flight
/// marker shared with `settle_stale_compactions` (plan D3): one fold per
/// session at a time, so a running row means "skip".
pub(crate) async fn has_running_compaction(db: &Db, session_id: &str) -> Result<bool> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare(
            "SELECT COUNT(*) FROM session_message
             WHERE session_id = ?1 AND type = 'compaction'
               AND json_extract(data, '$.status') = 'running'",
        )
        .await?;
    let row = stmt.query_row([session_id]).await?;
    Ok(row.get::<i64>(0)? > 0)
}

/// Three failed automatic compactions in this window mean the transcript
/// keeps overflowing before a checkpoint can land: stop before opening
/// another running row. The durable rows are the only state, so a restart
/// cannot reset the count and no extra table or in-memory counter is needed.
const LOOP_WINDOW_MILLIS: i64 = 30 * 60 * 1_000;
const LOOP_FAILURE_LIMIT: i64 = 3;

/// Failed automatic compactions for this session inside the loop window.
async fn recent_auto_failures(db: &Db, session_id: &str) -> Result<i64> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare(
            "SELECT COUNT(*) FROM session_message
             WHERE session_id = ?1 AND type = 'compaction'
               AND json_extract(data, '$.status') = 'failed'
               AND json_extract(data, '$.reason') = 'auto'
               AND time_created >= ?2",
        )
        .await?;
    let row = stmt
        .query_row((session_id, now_millis() - LOOP_WINDOW_MILLIS))
        .await?;
    Ok(row.get::<i64>(0)?)
}

/// Fail closed before opening another compaction when the loop guard trips.
async fn guard_compaction_loop(db: &Db, session_id: &str) -> std::result::Result<(), SessionError> {
    let failures = recent_auto_failures(db, session_id)
        .await
        .map_err(|error| SessionError {
            kind: "compaction.loop".to_owned(),
            message: format!("compaction loop guard could not read failure history: {error:#}"),
            status: None,
            response: None,
        })?;
    if failures >= LOOP_FAILURE_LIMIT {
        return Err(SessionError {
            kind: "compaction.loop".to_owned(),
            message: format!(
                "compaction stopped after {failures} failed automatic compactions within 30 minutes"
            ),
            status: None,
            response: None,
        });
    }
    Ok(())
}

/// The loop guard is an automatic-compaction policy: after repeated automatic
/// failures a user must still be able to compact manually.
async fn guard_compaction_for(
    db: &Db,
    session_id: &str,
    reason: CompactionReason,
) -> std::result::Result<(), SessionError> {
    if reason == CompactionReason::Auto {
        guard_compaction_loop(db, session_id).await?;
    }
    Ok(())
}

/// Reserve at least this many output tokens before admission: a summary that
/// gets no room cannot fill the template, so retrying it only burns a prefix.
const SUMMARY_RESERVE_FLOOR: u64 = 16_000;
/// Fraction of the physical shared window held back for the summary reply.
const SUMMARY_RESERVE_RATIO: u64 = 15; // percent

/// Pure output reservation for a summary: `ceil(window * 15%)`, never below
/// [`SUMMARY_RESERVE_FLOOR`], capped by the caller's own limit. `None` window
/// fails closed — no invented output budget when the provider did not declare
/// one.
#[must_use]
fn summary_reserve(window: Option<u64>, requested: Option<u64>) -> Option<u64> {
    let window = window?;
    let ratio = ((u128::from(window) * u128::from(SUMMARY_RESERVE_RATIO)).div_ceil(100))
        .min(u128::from(u64::MAX)) as u64;
    Some(
        ratio
            .max(SUMMARY_RESERVE_FLOOR)
            .min(requested.unwrap_or(u64::MAX)),
    )
}

/// The smallest summary output budget a fold may be clamped to. A real window
/// derives far more; this only keeps a tiny or unreported one from clamping the
/// summary away entirely.
const SUMMARY_BUDGET_MIN_TOKENS: usize = 2_000;

/// What a clamped summary ends with, so the model reads that the rest was
/// dropped on purpose instead of assuming the work ended there.
const TRUNCATION_MARKER: &str = "\n…(truncated to fit the fold budget)";

/// The output budget of one summary, derived from the same [`Budget`] the fold
/// is gated by.
///
/// A checkpoint lands where the rows it replaces were, so after the fold the
/// request carries the head block (`Budget::history`, the most `m[0]` may
/// carry) and the summary — and a pressure fold has to bring that request down
/// to the low-water target (`Budget::target`). The summary may spend the
/// difference. With no reported window there is no target, so the head block is
/// the only measured ceiling and the summary may spend its size.
#[must_use]
fn summary_token_budget(budget: &Budget) -> usize {
    let tokens = match budget.target {
        Some(target) => target.saturating_sub(budget.history),
        None => budget.history,
    };
    usize::try_from(tokens)
        .unwrap_or(usize::MAX)
        .max(SUMMARY_BUDGET_MIN_TOKENS)
}

/// Clamp a summary to `budget_tokens` by cutting it at a line boundary — whole
/// lines only, never mid-line — and saying so.
///
/// On the sectioned template this drops whatever trailing sections no longer
/// fit, which is why the prompt tells the model to order them by importance.
/// The prompt asks the model to fit the budget, but nothing in a provider's
/// reply enforces it, and a growing checkpoint is exactly what the cut exists
/// to stop: truncation is rare (it means the reply ignored its budget) and
/// lossy by design. `count` is the same calibrated estimator the budget is
/// written in, and it rounds each piece up, so one measurement per line can only
/// overcount the assembled string.
#[must_use]
fn clamp_summary(summary: String, budget_tokens: usize, count: &dyn Fn(&str) -> usize) -> String {
    if count(&summary) <= budget_tokens {
        return summary;
    }
    // One pass over the lines keeps every boundary and the running cost, so
    // finding the cut point never re-measures a prefix. The last entry whose
    // cost still leaves room for the marker is the longest prefix that fits.
    let marker_tokens = count(TRUNCATION_MARKER);
    let mut lines: Vec<(usize, usize)> = Vec::new();
    let mut used = 0usize;
    let mut offset = 0usize;
    for line in summary.trim_end().split_inclusive('\n') {
        used += count(line);
        offset += line.len();
        lines.push((offset, used));
    }
    let end = lines
        .iter()
        .rev()
        .find(|(_, tokens)| *tokens + marker_tokens <= budget_tokens)
        .map_or(0, |(line_end, _)| *line_end);
    let mut clamped = summary;
    // The retained lines end at a newline of their own; the marker brings its
    // own separator, so the last one would leave a blank line.
    clamped.truncate(end);
    while clamped.ends_with('\n') {
        clamped.pop();
    }
    clamped.push_str(TRUNCATION_MARKER);
    clamped
}

/// A checkpoint summary's output ceiling and the estimator it is written in,
/// carried as one value so the clamp can be applied where the final text is
/// known — after every merge — without threading two more arguments through the
/// callers.
#[derive(Clone, Copy)]
struct SummaryBudget<'est> {
    /// Tokens the persisted summary may spend.
    tokens: usize,
    /// The calibrated counter those tokens are measured with. `Send + Sync`
    /// because a fold's budget is held across its awaits inside a spawned task.
    count: &'est (dyn Fn(&str) -> usize + Send + Sync),
}

impl SummaryBudget<'_> {
    /// Clamp a finished summary to the budget ([`clamp_summary`]).
    #[must_use]
    fn clamp(&self, summary: String) -> String {
        clamp_summary(summary, self.tokens, self.count)
    }
}

/// A prefixed summary that carries media cannot pass the local hidden-completion
/// media guard (`request_budget::RequestBill::unsupported_media`). Typed so
/// `stream_until_fits` can turn that local admission result into the
/// cache-busting media fallback before any provider call; it is not a provider
/// rejection.
#[derive(Debug, thiserror::Error)]
#[error("media input cannot be estimated")]
struct UnsupportedMedia;

/// Apply admission and output reservation to the actual compaction request.
fn apply_compaction_budget(
    ctx: &DrainCtx,
    request: &mut ChatRequest,
    provider: &str,
    ladder: &mut OverflowLadder,
) -> anyhow::Result<()> {
    let limits = ctx
        .model_catalog
        .runtime_limits_for(Some(provider), &request.model)?;
    if limits.stale {
        anyhow::bail!("catalog limits are stale");
    }
    let window = limits.shared_context.tokens();
    if window.is_none() {
        anyhow::bail!("shared context capacity is unknown");
    }
    // Reserve the summary's reply before admission so the guarded input fits
    // *with* that reply. An existing cap from a previous rung is a requested
    // limit too: taking the minimum keeps the overflow ladder's shrink instead
    // of restoring the original reserve on every retry.
    let requested = match (request.max_tokens, limits.output.tokens()) {
        (Some(current), Some(output)) => Some(current.min(output)),
        (Some(current), None) | (None, Some(current)) => Some(current),
        (None, None) => None,
    };
    if let Some(reserve) = summary_reserve(window, requested) {
        request.max_tokens = Some(reserve);
    }
    // One measurement of the final request: `apply` owns admission and returns
    // the same bill its decision used, so the media guard needs no second pass.
    let bill = super::request_budget::apply(
        ctx,
        request,
        provider,
        super::request_budget::Layers::default(),
    )?;
    // Local hidden-completion media guard, not a provider rejection: when
    // admission succeeds the bill still reports unsupported media, so fail here
    // before any provider call and let `stream_until_fits` strip media before
    // falling back to tool-output elision.
    if bill.unsupported_media {
        return Err(UnsupportedMedia.into());
    }
    if ladder.base_max_tokens.is_none() && ladder.shrink_step == 0 {
        ladder.base_max_tokens = request.max_tokens;
    }
    Ok(())
}

/// Rebuild one transcript message without media. The request owns its
/// messages, so text and tool fields must be copied; an image is replaced by a
/// short text stand-in instead of copying its base64 URL into the request.
fn without_media(message: &ChatMessage) -> ChatMessage {
    match message {
        ChatMessage::System { content } => ChatMessage::System {
            content: content.clone(),
        },
        ChatMessage::User { content } => ChatMessage::User {
            content: match content {
                UserContent::Text(text) => UserContent::Text(text.clone()),
                UserContent::Parts(parts) => UserContent::Parts(
                    parts
                        .iter()
                        .map(|part| match part {
                            UserPart::Text { text } => UserPart::Text { text: text.clone() },
                            UserPart::Image { .. } => UserPart::Text {
                                text: IMAGE_PLACEHOLDER.to_owned(),
                            },
                        })
                        .collect(),
                ),
            },
        },
        ChatMessage::Assistant {
            content,
            tool_calls,
            reasoning_content,
            replay_state,
        } => ChatMessage::Assistant {
            content: content.clone(),
            tool_calls: tool_calls.clone(),
            reasoning_content: reasoning_content.clone(),
            replay_state: replay_state.clone(),
        },
        ChatMessage::Tool {
            tool_call_id,
            content,
        } => ChatMessage::Tool {
            tool_call_id: tool_call_id.clone(),
            content: content.clone(),
        },
    }
}

/// Whether a message carries any image content part.
fn message_has_media(message: &ChatMessage) -> bool {
    matches!(
        message,
        ChatMessage::User {
            content: UserContent::Parts(parts)
        } if parts.iter().any(|part| matches!(part, UserPart::Image { .. }))
    )
}

/// Whether the request currently contains any image content part.
fn request_has_media(request: &ChatRequest) -> bool {
    request.messages.iter().any(message_has_media)
}

/// Strip media from the exact request admitted to the hidden completion.
/// Replacing an image changes the bytes rendered from the live prefix, so a
/// media-bearing request loses its cache prefix; correctness wins here — the
/// hidden summarization completion must be media-free, and local admission
/// reserves a fixed cost per image rather than its base64 wire bytes. Flat
/// requests call this before their first attempt. Prefixed requests keep their
/// exact-prefix first attempt and call this only after a local admission
/// failure, with a cache-busting warning that names the cause: the
/// hidden-completion media guard (`UnsupportedMedia` from
/// `request_budget::RequestBill::unsupported_media`) or a recoverable
/// admission failure (`NeedsCompaction`) on a media-bearing request, where
/// removing media may admit the request before tool-output elision. Messages
/// without images are left untouched, and the replacement reuses
/// [`without_media`] rather than a second media policy.
fn drop_media_before_admission(request: &mut ChatRequest) {
    if !request_has_media(request) {
        return;
    }
    for message in &mut request.messages {
        if message_has_media(message) {
            *message = without_media(&*message);
        }
    }
}

/// Build the summarization request: system prompt + transcript (no working
/// system prompt, no tools) + the summary instruction as the last user
/// turn. Upstream `summarize`: `prepared.request` + `Message.user(prompt)`.
pub(crate) fn summarization_request(model: &ModelRef, transcript: &[ChatMessage]) -> ChatRequest {
    let mut messages = Vec::with_capacity(transcript.len() + 2);
    messages.push(ChatMessage::System {
        content: COMPACTION_SYSTEM.to_owned(),
    });
    // The transcript carries its own system prompt first; the compaction
    // request replaces it with the summarization system prompt above.
    let body: Vec<ChatMessage> = transcript
        .iter()
        .filter(|message| !matches!(message, ChatMessage::System { .. }))
        .map(without_media)
        .collect();
    messages.extend(body);
    messages.push(ChatMessage::User {
        content: summary_prompt_for(transcript).to_owned().into(),
    });
    // `tools` stays empty → omitted from the wire; upstream disables tools
    // for compaction (`input.tools` defaults to a rejecting definition set).
    let mut request = ChatRequest::new(model.id.clone(), messages);
    request.apply_reasoning_effort(model.variant.as_deref());
    request
}

/// Upstream `NUDGE` (compaction.ts): the one re-ask sent when the reply
/// skips the summary template.
const NUDGE: &str = "The previous response did not fill in the required summary template. Do not call tools. Return the summary as text using the exact section headings from the template.";

fn append_nudge(request: &mut ChatRequest) {
    request.messages.push(ChatMessage::User {
        content: NUDGE.to_owned().into(),
    });
}

/// Upstream `filled`: the reply mentions at least one template heading on a
/// line of its own. The headings come from the template embedded in the
/// summary prompt (every `##`/`###` line).
fn filled(summary: &str) -> bool {
    let headings: Vec<&str> = SUMMARY_PROMPT
        .lines()
        .filter(|line| line.starts_with("##"))
        .collect();
    summary.lines().any(|line| headings.contains(&line.trim()))
}

/// Stream one summarization request to completion, publishing
/// `compaction.delta` per fragment when `emit_deltas` (upstream `stream`).
/// The background fold passes `false`: `compaction.delta` is ephemeral —
/// broadcasting is its only existence — so its silence means not publishing
/// the deltas at all (plan D4: no compaction frame may reach the wire).
async fn stream_summary(
    ctx: &DrainCtx,
    request: &ChatRequest,
    provider: &str,
    emit_deltas: bool,
    wire: SummaryWire,
) -> std::result::Result<String, SessionError> {
    let diagnostic =
        ctx.cache_ledger
            .observe_wire(&ctx.session_id, wire.kind, request, &wire.layout);
    usage::log_wire_diagnostic(&ctx.session_id, wire.kind, &diagnostic);
    let failure = |kind: &str, message: String| SessionError {
        kind: kind.to_owned(),
        message,
        status: None,
        response: None,
    };
    let completion = crate::completion::collect_with_deltas(
        &ctx.chat,
        request,
        Some(provider),
        |delta| async move {
            if emit_deltas {
                ctx.bus
                    .publish(SessionEventData::CompactionDelta {
                        session_id: ctx.session_id.clone(),
                        text: delta,
                    })
                    .await?;
            }
            Ok(())
        },
    )
    .await
    .map_err(|error| {
        // Only a real provider input-overflow error may shrink the request.
        // A length finish is an incomplete output, never an input overflow.
        let kind = if error
            .downcast_ref::<ox_llm::error::ChatError>()
            .is_some_and(super::provider_error::is_overflow_error)
        {
            "compaction.overflow"
        } else {
            "compaction.failed"
        };
        failure(kind, format!("compaction completion failed: {error:#}"))
    })?;
    // Hidden callers have no session usage ledger; the shared logger records
    // provider-reported cache reads/writes for the prefix this request reused.
    if let Some(usage) = completion.usage {
        crate::completion::log_hidden_usage("compaction", &usage);
    }
    Ok(completion.text)
}

/// Run one compaction to completion: resolve the compaction model, publish
/// `compaction.started` (the projector appends the `running` row — also the
/// in-flight marker for background folds), stream the summarization request, then
/// settle the row through `publish_outcome`. Returns the summary on success;
/// the failure error after publishing `compaction.failed` otherwise.
///
/// `turn` is the model snapshot of the turn this compaction runs inside (`None`
/// for a compaction that stands on its own). The compaction role outranks it —
/// an operator policy, not a per-turn downgrade — and both outrank the session
/// model. The chosen model drives the request, its size budget and the row's
/// recorded model; the session's own model is never rewritten.
pub(crate) async fn compact(
    ctx: &DrainCtx,
    token: &CancellationToken,
    reason: CompactionReason,
    input_id: Option<String>,
    turn: Option<&ModelRef>,
) -> std::result::Result<String, SessionError> {
    guard_compaction_for(&ctx.db, &ctx.session_id, reason).await?;
    let (_, session_model) =
        resolve_selection(&ctx.db, &ctx.session_id, &ctx.config, &ctx.model_catalog)
            .await
            .map_err(|error| unknown_error(error.to_string()))?;
    // The summary lands in the session model's requests, so the ceiling and the
    // count that measures it both come from that same model — resolved here,
    // once, before the compaction role consumes `session_model`. Seed/load the
    // frozen instruction baseline before measuring, as the live step does, so
    // the frozen byte count matches live.
    summary_instructions(ctx)
        .await
        .map_err(|error| unknown_error(error.to_string()))?;
    let system_static = ctx.system_static();
    let count_tokens = crate::mctx::tokens::counter_fn(crate::mctx::calibration::ratio_for(
        &ctx.calibrations,
        &ctx.session_id,
        &session_model.provider_id,
        &session_model.id,
    ));
    let budget = SummaryBudget {
        tokens: summary_token_budget(&ctx.budget_for(&session_model, system_static.len())),
        count: &count_tokens,
    };
    let model = super::model_roles::compaction_model(
        &ctx.config,
        &ctx.model_catalog,
        turn,
        session_model.clone(),
    );

    publish_started(ctx, reason, input_id.clone()).await?;
    // An interrupt cancels the summarization here, inside `compact`, so the
    // `running` row opened above still settles (as failed/interrupted)
    // through `publish_outcome` instead of dangling until the next start.
    let run = tokio::select! {
        run = summarize(ctx, &model, &session_model) => run,
        () = token.cancelled() => Err(SessionError {
            kind: "compaction.interrupted".to_owned(),
            message: "Compaction was interrupted".to_owned(),
            status: None,
            response: None,
        }),
    };
    let outcome = publish_outcome(ctx, reason, input_id, model, budget, run, String::new()).await;
    if outcome.is_err() {
        // The running row is settled by `publish_outcome` before this point,
        // so a recovery fold can land a quiet checkpoint without racing the
        // failed lifecycle. The low usage that blocked the blocking path is
        // exactly why the recovery fold must bypass the usage gate.
        spawn_recovery_fold(ctx);
    }
    outcome
}

/// The read side of one compaction (upstream `summarize`): load the
/// transcript, build the summarization request and stream it to completion,
/// re-asking once when the reply skipped the summary template. Pure
/// orchestration over the read side — no lifecycle event, no row writes;
/// the reply still streams as ephemeral `compaction.delta` events.
pub(crate) async fn summarize(
    ctx: &DrainCtx,
    model: &ModelRef,
    session_model: &ModelRef,
) -> std::result::Result<String, SessionError> {
    let same_model = same_session_model(model, session_model);
    // Seed/load the persisted instruction baseline before measuring the budget
    // and previewing the head, so frozen bytes and system[1] match the live
    // step request for the same session.
    let instructions = summary_instructions(ctx)
        .await
        .map_err(|error| unknown_error(error.to_string()))?;
    let system_static = ctx.system_static();
    // Preview the same head and floor the live step would render, without
    // committing any mctx cache/drop decision. The live step's head budget is
    // derived from the session model and the live static layer even when the
    // summary itself runs on a different compaction model, so the preview head
    // and floor match the live session.
    let budget = ctx.budget_for(session_model, system_static.len());
    let head = super::step::mctx_head_preview(ctx, budget, session_model).await;
    let rows = if ctx.config.magic_context.enabled {
        // Apply the same preview drops the committed pass would apply, so the
        // rows match what `load_overlaid_tail` renders for the live request
        // after commit.
        super::step::preview_overlaid_tail(
            &ctx.db,
            &ctx.session_id,
            head.floor,
            &head.applied_drops,
        )
        .await
    } else {
        super::step::load_history_after(&ctx.db, &ctx.session_id, head.floor).await
    }
    .map_err(|error| unknown_error(error.to_string()))?;
    if same_model {
        // Reproduce the live request's in-memory transforms read-only: observe
        // the instruction sources after the rows are loaded (the baseline was
        // already ensured before budgeting), preview the same update delta the
        // live step would publish without writing or emitting anything, and
        // compute the same opening-turn recall block.
        let observed = ctx
            .observe_sources()
            .await
            .map_err(|error| unknown_error(error.to_string()))?;
        let instruction_update = super::step::instruction_update_preview(
            &observed,
            &rows,
            &ctx.instruction_baselines,
            &ctx.session_id,
        )
        .map_err(|error| unknown_error(error.to_string()))?;
        let recall = if ctx.config.magic_context.enabled
            && matches!(rows.last(), Some(Message::User { .. }))
        {
            super::step::recall_block(ctx, &rows, head.context_snapshot.as_deref()).await
        } else {
            None
        };
        let context_update = crate::runner::context_updates::preview(
            &ctx.db,
            &ctx.session_id,
            head.context_snapshot.as_deref(),
            &rows,
        )
        .await;
        let tools = ctx.tools.definitions_shared();
        let mut request = build_prefixed_summary_request(
            PrefixRequest {
                model,
                system_static: system_static.as_ref(),
                instructions: instructions.as_ref(),
                head: &[head.m0.as_deref(), head.m1.as_deref()],
                region: &rows,
                tail: context_update.as_ref().map(|plan| plan.text.as_str()),
                instruction_update: instruction_update.as_deref(),
                recall: recall.as_deref(),
                tools: &tools,
                role_prompt: COMPACTION_SYSTEM,
                instruction: summary_prompt_for_rows(&rows),
                reasoning_effort: model.variant.as_deref(),
            },
            &ctx.session_id,
        );
        super::output_budget::apply_relief_preview(&ctx.db, &ctx.session_id, &mut request.messages)
            .await
            .map_err(|error| unknown_error(error.to_string()))?;
        let layout = prefixed_wire_layout(
            &request,
            instructions.as_ref(),
            &[head.m0.as_deref(), head.m1.as_deref()],
            context_update.as_ref().map(|plan| plan.text.as_str()),
        );
        summarized_reply(
            ctx,
            request,
            &model.provider_id,
            true,
            SummaryShape::Prefixed,
            SummaryWire {
                kind: RequestKind::CompactionPrefixed,
                layout,
            },
        )
        .await
    } else {
        let request = build_flat_summary_request(
            model,
            &ctx.session_id,
            head.m0.as_deref(),
            head.m1.as_deref(),
            None,
            &rows,
        );
        let layout = WireLayout::flat_hidden(request.messages.len());
        summarized_reply(
            ctx,
            request,
            &model.provider_id,
            true,
            SummaryShape::Flat,
            SummaryWire {
                kind: RequestKind::CompactionFlat,
                layout,
            },
        )
        .await
    }
}

/// How a summarization request relates to the live session prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SummaryShape {
    /// A same-model compaction summary whose leading bytes equal the live
    /// request. Its first attempt keeps tool outputs and media untouched; any
    /// rewrite that busts the prefix is an explicit, warned fallback.
    Prefixed,
    /// A flat summary (off-boundary segment or cross-model fallback). It never
    /// claims the live prefix, so it tiers tool outputs and strips media upfront.
    Flat,
}

/// The wire diagnostic path and layout for one summarizing request.
///
/// The layout is computed after `ChatRequest::new` (post tool-result pairing).
/// Compaction transforms either edit message contents in place or append the
/// nudge after the request's instruction suffix, outside `prefix_end`; message
/// count and prefix indices therefore stay valid for every retry.
#[derive(Debug, Clone, Copy)]
struct SummaryWire {
    kind: RequestKind,
    layout: WireLayout,
}

/// Layout of a prefixed summarizing request built through `prefixed_request`:
/// system layers, head halves, body, optional tail, then the hidden instruction
/// as the final user message.
fn prefixed_wire_layout(
    request: &ChatRequest,
    instructions: &str,
    head: &[Option<&str>],
    tail: Option<&str>,
) -> WireLayout {
    let head_len = head.iter().flatten().count();
    let tail_present = tail.is_some_and(|tail| !tail.is_empty());
    WireLayout::prefixed(
        request.messages.len(),
        !instructions.is_empty(),
        head_len,
        tail_present,
    )
}

/// Apply the first-attempt lossy policy for `shape`. Prefixed summaries leave
/// tool outputs and media intact; flat summaries strip media before admission.
fn prepare_first_attempt(request: &mut ChatRequest, shape: SummaryShape) {
    if shape == SummaryShape::Flat {
        drop_media_before_admission(request);
    }
}

/// The hidden-completion core every summarization shares (upstream
/// `summarize`'s reply handling): stream the request, re-ask once when the
/// reply skipped the summary template, then fail with the upstream
/// classification when it still did not fill.
async fn summarized_reply(
    ctx: &DrainCtx,
    mut request: ChatRequest,
    provider: &str,
    emit_deltas: bool,
    shape: SummaryShape,
    wire: SummaryWire,
) -> std::result::Result<String, SessionError> {
    let failure = |kind: &str, message: String| SessionError {
        kind: kind.to_owned(),
        message,
        status: None,
        response: None,
    };
    let mut ladder = OverflowLadder::new(request.max_tokens, shape);
    // A prefixed summary keeps its exact live prefix on the first attempt; a
    // flat summary strips media up front as before. Prefixed media is handled
    // below by the explicit cache-busting fallback when local admission
    // rejects a media-bearing request (the media guard or a recoverable
    // admission failure).
    prepare_first_attempt(&mut request, shape);
    let mut summary =
        stream_until_fits(ctx, &mut request, provider, &mut ladder, emit_deltas, wire).await?;
    // Upstream `send` (compaction.ts): a reply that ignores the summary
    // template gets one nudge before it counts as a failure. Re-admit the
    // changed request without increasing an already-shrunken output cap. The
    // nudge appends after `wire.layout.prefix_end`, so the layout still holds.
    if !filled(&summary) {
        append_nudge(&mut request);
        summary =
            stream_until_fits(ctx, &mut request, provider, &mut ladder, emit_deltas, wire).await?;
        if !filled(&summary) {
            return Err(failure(
                "compaction.failed",
                if summary.trim().is_empty() {
                    "Compaction produced no summary"
                } else {
                    "Compaction summary did not match the required template"
                }
                .to_owned(),
            ));
        }
    }
    Ok(summary)
}

/// Stream `request` until it fits: on `compaction.overflow` give up the next
/// rung of `ladder` and retry; any other error, or a ladder with nothing
/// left, is returned as is.
fn recoverable_admission(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<super::request_budget::NeedsCompaction>()
        .is_some_and(|super::request_budget::NeedsCompaction(reason)| {
            matches!(*reason, "input limit exceeded" | "no positive output room")
        })
}

/// Why a prefixed summary strips media before admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaFallbackReason {
    /// The local hidden-completion media guard returned
    /// `RequestBill::unsupported_media` (`UnsupportedMedia`).
    UnsupportedMediaLocalGuard,
    /// A recoverable local admission failure (`NeedsCompaction`) hit a
    /// media-bearing request; stripping the media reservation may admit it
    /// before tool-output elision.
    LocalAdmissionWithMedia,
}

impl MediaFallbackReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::UnsupportedMediaLocalGuard => "unsupported_media_local_guard",
            Self::LocalAdmissionWithMedia => "local_admission_with_media",
        }
    }
}

/// What one failed admission should retry with, decided before any mutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AdmissionRecovery {
    /// Drop media once and retry (prefixed, before elision), carrying why.
    StripMedia(MediaFallbackReason),
    /// Elide tool outputs once and retry.
    Elide,
    /// Return the admission error.
    Fail,
}

/// Decide the fallback for a failed compaction admission. A prefixed request
/// reproduces the live prefix, so media stripping is a warned cache-busting
/// fallback and wins over tool-output elision in two local cases: the
/// hidden-completion media guard fires (`UnsupportedMedia`), or a recoverable
/// admission failure (`NeedsCompaction`) hits a media-bearing request and
/// removing media may admit it. Flat requests already stripped media before
/// admission and only elide.
fn admission_recovery(
    shape: SummaryShape,
    error: &anyhow::Error,
    has_media: bool,
    media_fallback: bool,
    elided: bool,
) -> AdmissionRecovery {
    let recoverable = recoverable_admission(error);
    if shape == SummaryShape::Prefixed && !media_fallback {
        if error.downcast_ref::<UnsupportedMedia>().is_some() {
            return AdmissionRecovery::StripMedia(MediaFallbackReason::UnsupportedMediaLocalGuard);
        }
        if recoverable && has_media {
            return AdmissionRecovery::StripMedia(MediaFallbackReason::LocalAdmissionWithMedia);
        }
    }
    if recoverable && !elided {
        return AdmissionRecovery::Elide;
    }
    AdmissionRecovery::Fail
}

async fn stream_until_fits(
    ctx: &DrainCtx,
    request: &mut ChatRequest,
    provider: &str,
    ladder: &mut OverflowLadder,
    emit_deltas: bool,
    wire: SummaryWire,
) -> std::result::Result<String, SessionError> {
    let mut media_fallback = false;
    loop {
        ctx.model_catalog
            .refresh_if_stale()
            .await
            .map_err(|error| SessionError {
                kind: "compaction.admission".to_owned(),
                message: format!(
                    "compaction request was not admitted: catalog refresh failed: {error:#}"
                ),
                status: None,
                response: None,
            })?;
        if let Err(error) = apply_compaction_budget(ctx, request, provider, ladder) {
            match admission_recovery(
                ladder.shape,
                &error,
                request_has_media(request),
                media_fallback,
                ladder.elided,
            ) {
                AdmissionRecovery::StripMedia(reason) => {
                    media_fallback = true;
                    tracing::warn!(
                        reason = reason.as_str(),
                        "compaction prefix fallback: local admission rejected a media-bearing request (not a provider rejection); stripping media busts the cached prefix"
                    );
                    drop_media_before_admission(request);
                    continue;
                }
                AdmissionRecovery::Elide if ladder.elide(request, "local_admission") => {
                    continue;
                }
                AdmissionRecovery::Elide | AdmissionRecovery::Fail => {}
            }
            return Err(SessionError {
                kind: "compaction.admission".to_owned(),
                message: format!("compaction request was not admitted: {error:#}"),
                status: None,
                response: None,
            });
        }
        match stream_summary(ctx, request, provider, emit_deltas, wire).await {
            Ok(summary) => return Ok(summary),
            Err(error) if error.kind == "compaction.overflow" && ladder.descend(request) => {}
            Err(error) => return Err(error),
        }
    }
}

/// What an overflowing summary request gives up, rung by rung: first the
/// reply budget (two shrinks of `max_tokens`), then the tool outputs in the
/// prompt ([`fold_input::elide_tool_outputs`] — the transcript's bulk, never
/// its narrative), then the remaining shrinks. One ladder spans the first
/// ask and the nudge, so the nudge never climbs back up.
struct OverflowLadder {
    base_max_tokens: Option<u64>,
    shrink_step: usize,
    elided: bool,
    shape: SummaryShape,
}

impl OverflowLadder {
    const SHRINKS_BEFORE_ELISION: usize = 2;
    const MAX_SHRINKS: usize = 4;

    fn new(base_max_tokens: Option<u64>, shape: SummaryShape) -> Self {
        Self {
            base_max_tokens,
            shrink_step: 0,
            elided: false,
            shape,
        }
    }

    /// Apply the next rung to `request`; `false` when none is left.
    fn descend(&mut self, request: &mut ChatRequest) -> bool {
        let has_cap = request.max_tokens.is_some();
        let can_shrink = |step: usize| has_cap && step < Self::MAX_SHRINKS;
        if self.shrink_step < Self::SHRINKS_BEFORE_ELISION && can_shrink(self.shrink_step) {
            return self.shrink(request);
        }
        if self.elide(request, "provider_overflow") {
            return true;
        }
        can_shrink(self.shrink_step) && self.shrink(request)
    }

    fn elide(&mut self, request: &mut ChatRequest, reason: &'static str) -> bool {
        if self.elided {
            return false;
        }
        self.elided = true;
        let count = fold_input::elide_tool_outputs(&mut request.messages);
        if count > 0 {
            if self.shape == SummaryShape::Prefixed {
                tracing::warn!(
                    tool_outputs = count,
                    reason,
                    "compaction prefix fallback: elided tool outputs; summary prefix is lossy"
                );
            } else {
                tracing::warn!(
                    tool_outputs = count,
                    reason,
                    "compaction overflow ladder elided tool outputs; summary input is lossy"
                );
            }
        }
        count > 0
    }

    fn shrink(&mut self, request: &mut ChatRequest) -> bool {
        self.shrink_step += 1;
        const SHRINK_LADDER: [u64; 4] = [70, 50, 35, 35];
        let base = self.base_max_tokens.unwrap_or(1);
        let next = (base.saturating_mul(SHRINK_LADDER[self.shrink_step - 1]) / 100).max(1);
        request.max_tokens = Some(request.max_tokens.map_or(next, |current| current.min(next)));
        true
    }
}

/// The session's frozen instruction render, reused byte-for-byte as system[1]
/// of a cache-safe summary. A compaction can run in a fresh process where no
/// step has baselined the session yet; in that case load the persisted
/// baseline, or observe the sources and seed and persist the same baseline the
/// next step would use (fails closed if the observations cannot be read).
async fn summary_instructions(ctx: &DrainCtx) -> anyhow::Result<std::sync::Arc<str>> {
    if let Some(initial) = instructions::cached_initial(&ctx.instruction_baselines, &ctx.session_id)
    {
        return Ok(initial);
    }
    let observed = ctx.observe_sources().await?;
    Ok(instructions::ensure(
        &ctx.db,
        &ctx.instruction_baselines,
        &ctx.session_id,
        &observed,
    )
    .await)
}

/// Whether a compaction request can claim to be an exact prefix of the live
/// session request. Provider, model id and reasoning variant must all match:
/// a different model or variant changes the endpoint cache key and/or wire
/// dialect, so a "prefixed" summary there would be a false claim.
#[must_use]
fn same_session_model(compaction: &ModelRef, session: &ModelRef) -> bool {
    compaction.provider_id == session.provider_id
        && compaction.id == session.id
        && compaction.variant == session.variant
}

/// The same-model cache-safe summarization request: the same system layers,
/// instructions, head, overlaid transcript region, tail context, tools and
/// reasoning effort the live step sent, followed by the role-scoped summary
/// instruction as one user turn. Its leading messages are byte-identical to
/// the live request; `prefixed_request` leaves `tool_choice = None`, a recorded
/// deliberate deviation for hidden summaries. The instruction is chosen from
/// the raw rows, so a completed checkpoint cannot be missed by skipping the
/// render.
fn build_prefixed_summary_request(input: PrefixRequest<'_>, session_id: &str) -> ChatRequest {
    let mut request = prefixed_request(input);
    // The summary continues this session's prefix through a hidden completion;
    // identity keeps it on the same endpoint cache key.
    request.set_routing_session_id(session_id);
    request
}

/// The flat summary fallback for a different-model blocking compaction or an
/// off-boundary chunk: summary system prompt alone, no tools, tiered tool
/// outputs and media replaced. It keeps the preview head, overlaid rows and
/// tail content visible, but makes no live-prefix claim, so tightening and
/// media stripping are flat policy rather than cache-busting fallbacks.
fn build_flat_summary_request(
    model: &ModelRef,
    session_id: &str,
    m0: Option<&str>,
    m1: Option<&str>,
    tail: Option<&str>,
    rows: &[Message],
) -> ChatRequest {
    let mut messages = super::step::build_chat_messages("", "", &[m0, m1], rows);
    if let Some(tail) = tail.filter(|tail| !tail.is_empty()) {
        messages.push(ChatMessage::user(tail.to_owned()));
    }
    fold_input::tighten_tool_outputs(&mut messages);
    let mut request = summarization_request(model, &messages);
    request.set_routing_session_id(session_id);
    request
}

/// The global consolidation's summarization over its synthetic input region:
/// reuse the live system layers and tools with no head or tail, stream it,
/// re-ask once when the reply skipped the template. The background fold has no
/// session-model snapshot, so this path has no same-model gate and does not
/// claim exact live-prefix alignment; it keeps the prefixed system/tools shape
/// only for cache reuse of those leading layers. `emit_deltas` is the blocking
/// path's wire contract (`started → delta → ended`); the fold passes `false` —
/// its deltas must not broadcast.
async fn summarize_transcript(
    ctx: &DrainCtx,
    model: &ModelRef,
    m0: Option<&str>,
    m1: Option<&str>,
    tail: Option<&str>,
    rows: &[Message],
    emit_deltas: bool,
) -> std::result::Result<String, SessionError> {
    let system_static = ctx.system_static();
    let instructions = summary_instructions(ctx)
        .await
        .map_err(|error| unknown_error(error.to_string()))?;
    let tools = ctx.tools.definitions_shared();
    let request = build_prefixed_summary_request(
        PrefixRequest {
            model,
            system_static: system_static.as_ref(),
            instructions: instructions.as_ref(),
            head: &[m0, m1],
            region: rows,
            tail,
            instruction_update: None,
            recall: None,
            tools: &tools,
            role_prompt: COMPACTION_SYSTEM,
            instruction: summary_prompt_for_rows(rows),
            reasoning_effort: model.variant.as_deref(),
        },
        &ctx.session_id,
    );
    let layout = prefixed_wire_layout(&request, instructions.as_ref(), &[m0, m1], tail);
    summarized_reply(
        ctx,
        request,
        &model.provider_id,
        emit_deltas,
        SummaryShape::Prefixed,
        SummaryWire {
            kind: RequestKind::CompactionGlobal,
            layout,
        },
    )
    .await
}

/// The flat summarization of one off-boundary chunk: the transcript is
/// rendered under the compaction system prompt alone, with no tools. A segment
/// starts at an arbitrary row, not at the live head boundary, so its bytes
/// cannot match the live prefix — pretending otherwise would only produce a
/// full miss. The global consolidation uses [`summarize_transcript`] instead.
async fn summarize_flat(
    ctx: &DrainCtx,
    model: &ModelRef,
    messages: &[ChatMessage],
    emit_deltas: bool,
) -> std::result::Result<String, SessionError> {
    let mut request = summarization_request(model, messages);
    request.set_routing_session_id(&ctx.session_id);
    let layout = WireLayout::flat_hidden(request.messages.len());
    summarized_reply(
        ctx,
        request,
        &model.provider_id,
        emit_deltas,
        SummaryShape::Flat,
        SummaryWire {
            kind: RequestKind::CompactionFlat,
            layout,
        },
    )
    .await
}

/// Render one off-boundary chunk the flat way: summary system prompt, no
/// working layers, tiered tool outputs.
fn flat_summary_input(rows: &[Message]) -> Vec<ChatMessage> {
    let mut messages = super::step::build_chat_messages(COMPACTION_SYSTEM, "", &[], rows);
    fold_input::tighten_tool_outputs(&mut messages);
    messages
}

/// The global pass's input: every segment's summary under one `[seq a..b]`
/// head, blank-line separated. The consolidation completion is the only
/// reader, and it must see all of them to write one summary of the whole
/// range — the segments themselves never reach the checkpoint. Publishing them
/// made the checkpoint grow with the session: a hierarchical fold over the
/// whole session appended every segment's summary to the summary it published,
/// which is the head of every later request, which raised the usage reading
/// that opened the next fold. Measured on a real session, that took checkpoints
/// from 23 KB / 2 segments to 267 KB / 33 segments in one day, 97% of it
/// segment text (179 KB summary, global part 6–8 KB) — ~57k tokens of a 262k
/// window resident in the checkpoint alone. The model reads the global summary
/// and, for the newest rows, the verbatim `recent` tail; anything older is
/// consolidated, not replayed.
fn segment_details(segments: &[(i64, i64, String)]) -> String {
    segments
        .iter()
        .map(|(start, end, summary)| format!("[seq {start}..{end}]\n{summary}"))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The template fallback's summarization, hierarchical when the snapshot
/// needs more than one chunk (plan W3): every [`chunk_rows`] segment is
/// summarized by the same hidden completion the flat path pays
/// ([`summarize_transcript`]), then one final completion consolidates the
/// segment summaries into the checkpoint under [`SUMMARY_PROMPT`] — the
/// first-time instruction including its output-budget paragraph, not upstream's
/// text verbatim.
/// Only that consolidation is published — see [`segment_details`] for why the
/// segments stay internal. Atomic: any segment failing fails the whole
/// summarization, so no partial text ever reaches a checkpoint. A single chunk
/// is the flat path verbatim — one completion, no extra call. Silent like the
/// fold it serves: `emit_deltas` stays `false`.
async fn summarize_hierarchical(
    ctx: &DrainCtx,
    model: &ModelRef,
    rows: &[(i64, serde_json::Value)],
    count_tokens: &(impl Fn(&str) -> usize + Sync),
) -> std::result::Result<String, SessionError> {
    let failure = |message: String| SessionError {
        kind: "unknown".to_owned(),
        message,
        status: None,
        response: None,
    };
    let decode = |chunk: &[(i64, serde_json::Value)]| {
        chunk
            .iter()
            .map(|(_, value)| super::step::decode_row(value))
            .collect::<Result<Vec<_>>>()
            .map_err(|error| failure(error.to_string()))
    };
    let chunks = chunk_rows(rows, count_tokens);
    if chunks.len() <= 1 {
        let messages = decode(chunks.first().copied().unwrap_or(&[]))?;
        return summarize_flat(ctx, model, &flat_summary_input(&messages), false).await;
    }
    let mut segments: Vec<(i64, i64, String)> = Vec::with_capacity(chunks.len());
    for chunk in &chunks {
        let messages = decode(chunk)?;
        let summary = summarize_flat(ctx, model, &flat_summary_input(&messages), false).await?;
        let start = chunk.first().map_or(0, |(seq, _)| *seq);
        let end = chunk.last().map_or(0, |(seq, _)| *seq);
        segments.push((start, end, summary));
    }
    let input = segment_details(&segments);
    let segment_tokens = count_tokens(&input);
    // The global pass: the segment summaries are the transcript. The blocking
    // path picks UPDATE_PROMPT when its rows carry a completed checkpoint;
    // these segment rows are plain text with no checkpoint, so the final
    // consolidation asks the first-time SUMMARY_PROMPT.
    // No head preview exists on this background path, so the prefix ends at
    // system[1]. The segment text rides as one synthetic user row — the
    // builder renders it as the region before the instruction tail, with the
    // session's live system layers and tools intact. There is no session-model
    // snapshot here, so this path bypasses the same-model gate and passes no
    // tail; it reuses the leading system/tools layers without claiming the
    // region is the live head/tail.
    let region = [Message::Synthetic {
        id: "hierarchical-summary-input".to_owned(),
        metadata: None,
        time: TimeCreated { created: 0 },
        text: input,
        description: None,
    }];
    let global = summarize_transcript(ctx, model, None, None, None, &region, false).await?;
    // The consolidation is the checkpoint. The segment count is the one number
    // that says whether the fold's input range was right: an incremental fold
    // sees one or two segments, and a rising count means it is re-reading rows
    // an earlier fold already folded.
    tracing::debug!(
        session = %ctx.session_id,
        segments = segments.len(),
        segment_tokens,
        summary_tokens = count_tokens(&global),
        "hierarchical fold consolidated"
    );
    Ok(global)
}

/// The lifecycle head of one compaction: `session.compaction.started` makes
/// the projector append the `running` row. Published BEFORE the read side so
/// the wire order stays `started → delta… → ended` (main's contract, and the
/// in-flight marker a concurrent background fold gates on).
pub(crate) async fn publish_started(
    ctx: &DrainCtx,
    reason: CompactionReason,
    input_id: Option<String>,
) -> std::result::Result<(), SessionError> {
    ctx.bus
        .publish(SessionEventData::CompactionStarted {
            session_id: ctx.session_id.clone(),
            reason,
            // Upstream sends the newest kept transcript excerpt as `recent`;
            // the minimal port keeps none (the checkpoint message omits the
            // recent-context block when empty).
            recent: String::new(),
            input_id,
        })
        .await
        .map_err(|error| unknown_error(error.to_string()))?;
    Ok(())
}

/// The lifecycle tail of one compaction: the summarized outcome settles the
/// running row — `session.compaction.ended {text}` flips it to `completed`,
/// `session.compaction.failed` to `failed`. On success the summary carries
/// durable constraints forward from the previous checkpoint before it lands,
/// and the result is clamped to `budget`.
///
/// `budget` carries both halves of the comparison from the *session* model:
/// the ceiling is the session's [`Budget`] — the summary is consumed inside the
/// session model's requests, so a `roles.compaction` model with a larger window
/// must not license a checkpoint the session's own request cannot afford — and
/// the counter is the session model's calibrated estimator, the same one the
/// background fold measures with. Callers derive both from that one model.
async fn publish_outcome(
    ctx: &DrainCtx,
    reason: CompactionReason,
    input_id: Option<String>,
    model: ModelRef,
    budget: SummaryBudget<'_>,
    run: std::result::Result<String, SessionError>,
    recent: String,
) -> std::result::Result<String, SessionError> {
    match run {
        Ok(summary) => {
            let previous = previous_summary(ctx)
                .await
                .map_err(|error| unknown_error(error.to_string()))?;
            let summary = carry_forward_sections(&summary, &previous);
            // The clamp runs on the merged text, exactly once: carry-forward
            // re-appends the previous checkpoint's durable bullets, so clamping
            // before it would publish the accretion the budget exists to stop.
            let summary = budget.clamp(summary);
            ctx.bus
                .publish(SessionEventData::CompactionEnded {
                    session_id: ctx.session_id.clone(),
                    reason,
                    model: Some(model),
                    provider_state: Some(responses_compaction_marker()),
                    provider_context: None,
                    text: summary.clone(),
                    recent,
                    cost: None,
                    tokens: None,
                })
                .await
                .map_err(|publish| unknown_error(publish.to_string()))?;
            Ok(summary)
        }
        Err(error) => {
            ctx.bus
                .publish(SessionEventData::CompactionFailed {
                    session_id: ctx.session_id.clone(),
                    reason,
                    error: error.clone(),
                    input_id,
                    cost: None,
                    tokens: None,
                })
                .await
                .map_err(|publish| unknown_error(publish.to_string()))?;
            Err(error)
        }
    }
}

// ---------------------------------------------------------------------------
// Background fold (plan D1-D7): fold the tail silently wherever the usage
// gate passes, instead of blocking a turn on the overflow path
// ---------------------------------------------------------------------------

/// Upstream's verbatim summary-keep budget (`settings.keep`, compaction.ts:255):
/// the newest tail kept verbatim beside the summary, measured in tokens by
/// the session model family's counter (the bytes/4 estimate was the stand-in
/// the heuristic fallback still renders as). Deliberately a constant, not a
/// config knob.
const RECENT_KEEP_TOKENS: i64 = 15_000;

/// Upstream `TOOL_OUTPUT_MAX_CHARS` (recent-text.ts): one tool result's
/// verbatim cap inside the recent part.
const RECENT_TOOL_OUTPUT_MAX_CHARS: usize = 1_250;

/// Why a background fold was triggered. Recovery follows a failed blocking
/// compaction: unlike pressure, it must land a checkpoint even when the usage
/// gate reads low and no compaction row is running (the failed row is already
/// settled by the time recovery spawns). Budget follows ox's own request-budget
/// decision: a local context-window overflow or a local estimate that reached
/// the absolute fold threshold. Like pressure it yields to a running
/// compaction, but it must fold even when the provider's usage reading is low.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FoldTrigger {
    Pressure,
    Recovery,
    Budget,
}

/// Triggers that yield to a running compaction row. Recovery is the only
/// bypass: its failed row is already settled by the time the fold spawns.
const RUNNING_GATED_TRIGGERS: [FoldTrigger; 2] = [FoldTrigger::Pressure, FoldTrigger::Budget];

/// Whether the busy period's end should fold the tail, as a pure decision
/// over the gates (plan D1/D3/D6). Gate order is the contract: a running
/// row wins first (someone else is compacting — D3), then mctx coverage
/// (the historian already folded everything past the checkpoint — D6),
/// then the usage band (D1). The band is the budget's own `soft_pct`, read
/// through [`fold_due`] — the same predicate the step boundary uses. Pressure
/// and Budget share the running and coverage gates; only Pressure has a usage
/// gate. Recovery skips the running and usage gates but keeps coverage, so it
/// never re-summarizes folded history.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FoldDecision {
    Fold,
    SkipInFlight,
    SkipCovered,
    SkipUnderThreshold,
}

fn fold_decision(
    trigger: FoldTrigger,
    budget: &Budget,
    mctx_enabled: bool,
    floor: i64,
    latest: i64,
    running: bool,
    usage_pct: Option<f64>,
) -> FoldDecision {
    if RUNNING_GATED_TRIGGERS.contains(&trigger) && running {
        return FoldDecision::SkipInFlight;
    }
    // The floor is the transcript ordinal the mctx head stands in for; when
    // it already covers every row past the checkpoint, a fold would pay a
    // hidden completion to re-summarize compartments. `floor == 0` with mctx
    // on means the head is off/failed — fail open to folding (plan §9).
    if mctx_enabled && floor > 0 && floor >= latest {
        return FoldDecision::SkipCovered;
    }
    // `usage_pct` is a percentage of the window (`usage_percentage`), the
    // band is `budget.soft_pct`. Budget overflow is its own reason to fold:
    // never gate it on usage.
    if trigger == FoldTrigger::Pressure && !fold_due(budget, usage_pct) {
        return FoldDecision::SkipUnderThreshold;
    }
    FoldDecision::Fold
}

/// How the background fold uses the head's frozen coverage when a head exists.
#[derive(Debug, PartialEq, Eq)]
enum HeadCoverageGate {
    /// The head covers past the checkpoint: cut at its coverage.
    Cut,
    /// Nothing to do for this trigger: skip without spending a completion.
    Skip,
    /// The head lags the checkpoint and an emergency fold needs a checkpoint:
    /// fall through to the template summary over the rows above the checkpoint.
    Template,
}

fn head_coverage_gate(
    trigger: FoldTrigger,
    covered: i64,
    checkpoint: i64,
    latest: i64,
) -> HeadCoverageGate {
    if covered > 0 && covered > checkpoint {
        return HeadCoverageGate::Cut;
    }
    // Pressure folds are opportunistic; a head that stopped moving is the
    // operator's signal, not a reason to spend a hidden completion. Budget
    // overflow and failed-compaction recovery cannot wait: when rows exist
    // after the checkpoint, the template path must be allowed to land one.
    if trigger == FoldTrigger::Pressure || latest <= checkpoint {
        return HeadCoverageGate::Skip;
    }
    HeadCoverageGate::Template
}

/// Where an over-budget cut sends the fold (plan T1): Pressure folds are
/// opportunistic and skip, while Budget and Recovery fall back to the template
/// summary.
#[derive(Debug, PartialEq, Eq)]
enum CutFallback {
    /// Nothing to do for this trigger: skip without spending a completion.
    Skip,
    /// Summarize the template from `start`.
    ///
    /// A cut fallback starts after the head's coverage (`covered + 1`), not at
    /// the old `checkpoint` or at `covered` itself: live requests read strictly
    /// after the mctx floor (`covered`), so rows through `covered` are already
    /// carried by m0. [`template_fold`] includes its `start` row (`read(start
    /// - 1, ..)`), so `covered + 1` is the first row above the floor. Starting
    /// at the old checkpoint would summarize covered rows again and duplicate
    /// m0 once this checkpoint publishes. The headless `Template` path keeps
    /// the real `checkpoint`, whose row is an existing checkpoint summary.
    Template { start: i64 },
}

fn cut_declined_fallback(trigger: FoldTrigger, covered: i64) -> CutFallback {
    match trigger {
        FoldTrigger::Pressure => CutFallback::Skip,
        FoldTrigger::Budget | FoldTrigger::Recovery => CutFallback::Template {
            start: covered.saturating_add(1),
        },
    }
}

/// The newest transcript ordinal, or the negative sentinel of an empty
/// session.
async fn latest_seq(db: &Db, session_id: &str) -> Result<i64> {
    let conn = db.acquire().await?;
    let mut rows = conn
        .query(
            "SELECT COALESCE(MAX(seq), -1) FROM session_message WHERE session_id = ?1",
            [session_id],
        )
        .await?;
    let row = rows
        .next()
        .await?
        .ok_or_else(|| anyhow::anyhow!("no row"))?;
    Ok(row.get::<i64>(0)?)
}

/// The ordinal of the newest settled checkpoint — the row a later compaction
/// resumes from — or the negative sentinel when none exists.
async fn last_checkpoint_seq(db: &Db, session_id: &str) -> Result<i64> {
    let conn = db.acquire().await?;
    let mut rows = conn
        .query(
            "SELECT COALESCE(MAX(seq), -1) FROM session_message
             WHERE session_id = ?1 AND type = 'compaction'
               AND json_extract(data, '$.status') = 'completed'",
            [session_id],
        )
        .await?;
    let row = rows
        .next()
        .await?
        .ok_or_else(|| anyhow::anyhow!("no row"))?;
    Ok(row.get::<i64>(0)?)
}

/// The summary of the newest settled checkpoint, or an empty string when the
/// session has none — the baseline for durable carry-forward. Uses the same
/// completed-row identity as [`last_checkpoint_seq`] and `mctx::pass`.
async fn previous_summary(ctx: &DrainCtx) -> Result<String> {
    let conn = ctx.db.acquire().await?;
    let mut rows = conn
        .query(
            "SELECT json_extract(data, '$.summary') FROM session_message
             WHERE session_id = ?1 AND type = 'compaction'
               AND json_extract(data, '$.status') = 'completed'
             ORDER BY seq DESC, id DESC LIMIT 1",
            [ctx.session_id.as_str()],
        )
        .await?;
    Ok(rows
        .next()
        .await?
        .map(|row| row.get::<Option<String>>(0))
        .transpose()?
        .flatten()
        .unwrap_or_default())
}

/// One tail row as the recent, verbatim part of a checkpoint shows it
/// (upstream `messageToText`, recent-text.ts, over ox's row vocabulary).
/// Empty for rows the checkpoint part leaves out. Tool results here are
/// capped by the recent-text rule; the segment counter substitutes the
/// summary request's own bound so it counts what the wire actually sends.
fn recent_row_text(row: &serde_json::Value) -> String {
    recent_row_text_with(row, |output| {
        truncate_chars(output, RECENT_TOOL_OUTPUT_MAX_CHARS)
    })
}

fn recent_row_text_with(
    row: &serde_json::Value,
    bound_tool_output: impl Fn(&str) -> String,
) -> String {
    let kind = row.get("type").and_then(serde_json::Value::as_str);
    match kind {
        Some("user") => {
            let text = row
                .get("text")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            format!("[User]: {text}")
        }
        Some("assistant") => {
            let mut parts: Vec<String> = Vec::new();
            let Some(content) = row.get("content").and_then(serde_json::Value::as_array) else {
                return String::new();
            };
            for part in content {
                match part.get("type").and_then(serde_json::Value::as_str) {
                    // Reasoning is the provider's own summary of its thinking;
                    // written out it reads like an extracted thought (upstream
                    // drops it the same way).
                    Some("text") => {
                        if let Some(text) = part.get("text").and_then(serde_json::Value::as_str) {
                            parts.push(format!("[Assistant]: {text}"));
                        }
                    }
                    Some("tool") => {
                        let name = part
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default();
                        let input = match part.pointer("/state/input") {
                            Some(serde_json::Value::String(text)) => {
                                std::borrow::Cow::Borrowed(text.as_str())
                            }
                            Some(other) => std::borrow::Cow::Owned(other.to_string()),
                            None => std::borrow::Cow::Borrowed(""),
                        };
                        parts.push(format!("[Assistant tool call]: {name}({input})"));
                        match part
                            .pointer("/state/status")
                            .and_then(serde_json::Value::as_str)
                        {
                            Some("completed") => {
                                let output = serde_json::to_string(
                                    part.pointer("/state/content")
                                        .unwrap_or(&serde_json::Value::Null),
                                )
                                .unwrap_or_default();
                                parts
                                    .push(format!("[Tool result]: {}", bound_tool_output(&output)));
                            }
                            Some("error") => {
                                let message = part
                                    .pointer("/state/error/message")
                                    .and_then(serde_json::Value::as_str)
                                    .unwrap_or_default();
                                parts.push(format!("[Tool error]: {message}"));
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
            parts.join("\n")
        }
        Some("synthetic") => {
            let text = row
                .get("text")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            if text.is_empty() {
                String::new()
            } else {
                format!("[Synthetic context]: {text}")
            }
        }
        // Compaction and system rows are handled outside the recent part
        // (upstream's `kept` skips them); ox has no other visible rows.
        _ => String::new(),
    }
}

/// Cut at `max` code points so a multi-byte char is never split (upstream
/// `truncateToolOutput` counts the same way).
fn truncate_chars(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        return value.to_owned();
    }
    let mut out: String = value.chars().take(max).collect();
    out.push('…');
    out
}

/// The newest rows after `snapshot`, rendered verbatim and bounded to the
/// keep budget (plan D4): everything the checkpoint would otherwise hide,
/// because the fold's summary only saw rows at or before the snapshot. Rows
/// render oldest-first; the budget is spent newest-first, dropping whole
/// rows from the oldest end (upstream `oldestToDrop`). The budget is
/// counted with the injected token counter — one over per row's trailing
/// newline. Callers only take this path when [`tail_fits_recent`] has already
/// verified that every row fits, so the walk has no partial/user-only tier.
fn recent_text(tail: &[(i64, serde_json::Value)], count_tokens: &dyn Fn(&str) -> usize) -> String {
    let budget_tokens = RECENT_KEEP_TOKENS as usize;
    let mut kept: Vec<(i64, String)> = Vec::new();
    let mut spent = 0usize;
    for (seq, row) in tail.iter().rev() {
        let text = recent_row_text(row);
        if text.is_empty() {
            continue;
        }
        let cost = count_tokens(&text) + 1;
        if spent + cost > budget_tokens {
            break;
        }
        spent += cost;
        kept.push((*seq, text));
    }
    kept.sort_unstable_by_key(|(seq, _)| *seq);
    kept.into_iter()
        .map(|(_, text)| text)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Whether the recent budget carries the whole tail row-by-row (plan D6):
/// [`recent_text`]'s exact cost walk — `recent_row_text` plus one newline
/// token per row against `RECENT_KEEP_TOKENS` tokens — answering "every
/// row is kept" instead of "keep the newest that fit". An empty tail fits.
/// The silent fold refuses a checkpoint whose recent part would silently
/// drop rows the summary never saw.
fn tail_fits_recent(
    tail: &[(i64, serde_json::Value)],
    count_tokens: &dyn Fn(&str) -> usize,
) -> bool {
    if contains_completed_checkpoint(tail) {
        return false;
    }
    let budget_tokens = RECENT_KEEP_TOKENS as usize;
    let mut spent = 0usize;
    for (_, row) in tail.iter().rev() {
        let text = recent_row_text(row);
        if text.is_empty() {
            continue;
        }
        let cost = count_tokens(&text) + 1;
        if spent + cost > budget_tokens {
            return false;
        }
        spent += cost;
    }
    true
}

fn contains_completed_checkpoint(tail: &[(i64, serde_json::Value)]) -> bool {
    tail.iter().any(|(_, row)| {
        row.get("type").and_then(serde_json::Value::as_str) == Some("compaction")
            && row.get("status").and_then(serde_json::Value::as_str) == Some("completed")
    })
}

/// The head path's `recent` part, or `None` when the tail does not fit the
/// budget whole (plan D6/D7). The baseline summary saw none of the tail, so
/// the checkpoint may only take the head path when `recent` carries every
/// row past the floor; an overrun — a mid-fold burst — sends the caller to
/// the template instead of silently dropping rows.
fn head_recent(
    tail: &[(i64, serde_json::Value)],
    count_tokens: &dyn Fn(&str) -> usize,
) -> Option<String> {
    tail_fits_recent(tail, count_tokens).then(|| recent_text(tail, count_tokens))
}

/// Whether the rows above the cut cannot fit the recent budget, judged from
/// their raw JSON byte size instead of their rendered text: one aggregate row
/// instead of a tail-sized read.
///
/// `bytes / 4 × ratio` is the bound the historian trigger's cheap pre-gate
/// uses — the rendered text `recent` counts is a subset of the row JSON, in the
/// same unit the session's counter scales by — and `ratio` is guarded exactly
/// as the counter guards it. The bound is one-sided: a tail the estimate
/// rejects could still have fitted once rendered, which costs a checkpoint
/// retried on the next trigger, never a dropped row.
fn tail_over_recent_budget(tail_bytes: i64, ratio: f64) -> bool {
    let ratio = if ratio.is_finite() && ratio > 0.0 {
        ratio
    } else {
        1.0
    };
    (tail_bytes as f64) / 4.0 * ratio > RECENT_KEEP_TOKENS as f64
}

/// The hierarchical fallback's per-segment budget (plan W3): one segment
/// summary covers at most this many tokens of row text. Deliberately a
/// constant, not a config knob.
const SEGMENT_TOKENS: usize = 24_000;

/// The digest budget of a cut checkpoint, in tokens.
///
/// A cut summary is a chronology of compartment headings and their densest
/// paraphrase, not a re-summary of the transcript: it exists so the
/// conversation view can show what was cut. It is display-only — once the head
/// floor passes the row it landed on, the request stops carrying it at all — so
/// it is bounded tightly instead of scaled to the window. Deliberately a
/// constant, not a config knob.
const CUT_DIGEST_TOKENS: usize = 200;

/// One fold row's contribution to a segment's cost: [`recent_row_text`] for
/// the rows that render into `recent` (with the same head/tail bound the
/// summarization request applies), the checkpoint message for a compaction
/// row. The compaction arm matters because the fold is incremental — the
/// previous checkpoint is its first input row — and a checkpoint that cost
/// nothing would ride a segment for free, letting one completion see far more
/// than [`SEGMENT_TOKENS`].
fn fold_row_text(row: &serde_json::Value) -> String {
    match row.get("type").and_then(serde_json::Value::as_str) {
        Some("compaction") => checkpoint_message(
            row.get("summary")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default(),
            row.get("recent")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default(),
        ),
        // Segment accounting must not undercount the tool bytes the summary
        // request actually sends: fold_input's bound is the wire's bound.
        _ => recent_row_text_with(row, |output| {
            fold_input::bound_for_summary(output).into_owned()
        }),
    }
}

/// Split fold rows into consecutive chunks of at most [`SEGMENT_TOKENS`]
/// tokens of row text (plan Task 7). Deterministic greedy fill: the same rows
/// always produce the same boundaries. A chunk's cost is the sum of
/// [`fold_row_text`] sizes counted by the injected counter; a row is added
/// to the current chunk unless it would bust the budget of a non-empty chunk,
/// so a row whose own text exceeds the cap starts — and forms — its own
/// chunk: never dropped, never split mid-row. Rows that render empty cost
/// nothing and never force a split. At least one chunk is always returned
/// (an empty input yields one empty chunk — the degenerate single-chunk
/// fold); the chunks borrow `rows`, zero copies.
pub fn chunk_rows<'a>(
    rows: &'a [(i64, serde_json::Value)],
    count_tokens: &dyn Fn(&str) -> usize,
) -> Vec<&'a [(i64, serde_json::Value)]> {
    let mut chunks: Vec<&'a [(i64, serde_json::Value)]> = Vec::new();
    let mut start = 0usize;
    let mut spent = 0usize;
    for (index, (_, row)) in rows.iter().enumerate() {
        let cost = count_tokens(&fold_row_text(row));
        if spent > 0 && spent + cost > SEGMENT_TOKENS {
            chunks.push(&rows[start..index]);
            start = index;
            spent = 0;
        }
        spent += cost;
    }
    chunks.push(&rows[start..]);
    chunks
}

/// One finished fold, for the outcome log (upstream `policy.ts` carries the
/// same numbers).
#[derive(Debug)]
struct FoldStats {
    /// Where the checkpoint's summary came from (plan D11): the mctx baseline
    /// taken verbatim, the bounded digest of the published compartments at the
    /// head's coverage, or the template summarization.
    source: FoldSource,
    rows_before: i64,
    duration_ms: u128,
}

/// Where one fold's checkpoint summary came from (plan D6/D11) — the log's
/// only record of which path a fold took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FoldSource {
    /// The mctx history, including any new compartments — zero completions.
    Head,
    /// The bounded digest of the published compartments at the head's
    /// coverage — zero completions, and no growing summary.
    Cut,
    /// The template summarization over the snapshot — the fail-open.
    Template,
}

/// Whether a quiet checkpoint carries the previous checkpoint's durable
/// sections forward.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CarryForward {
    /// Append the previous checkpoint's missing durable bullets to this
    /// summary. The LLM paths rewrite the same sectioned template, so a bullet
    /// that silently disappeared would be lost work.
    Sections,
    /// Publish the summary verbatim. A cut digest is a bounded chronology of
    /// compartment headings: it has no sections, and carrying bullets into it
    /// would rebuild the growing checkpoint the cut exists to replace.
    Nothing,
}

/// The selected checkpoint source for one fold (plan D6): the head is the
/// fast path (the baseline is the summary), the template the fallback.
enum CheckpointPlan {
    /// `summary` contains the head's history; `floor` is the coverage the
    /// checkpoint's `recent` part must carry forward from.
    Head {
        summary: String,
        floor: i64,
    },
    Template,
}

/// Spawn the background fold (plan D1/D2/D11): a detached, silent fold of
/// the session tail — no wire events; the checkpoint lands as a quiet `idle`
/// row. Pressure triggers funnel into this wrapper wherever the gate passes
/// (the step boundary's refresh in step.rs, and the actor's `Complete` at a
/// busy period's end); a failed compaction uses [`spawn_recovery_fold`].
/// Nothing here may assume a turn just ended.
/// Detached on purpose: neither the pressure nor the overflow caller waits for
/// the checkpoint — the next turn's transcript starts at whatever the fold
/// published. Every failure surfaces as a synthetic notice, never as a
/// compaction event, so a dead fold cannot take a turn with it.
pub(crate) fn spawn_background_fold(ctx: &DrainCtx) {
    spawn_background_fold_for(ctx, FoldTrigger::Pressure);
}

/// Land a quiet checkpoint after a failed blocking compaction. The fold is
/// detached and single-flight for the same reason as the pressure path; the
/// caller's failed row is already settled before the fold reads its input, so
/// it falls inside the window rather than landing past it.
fn spawn_recovery_fold(ctx: &DrainCtx) {
    spawn_background_fold_for(ctx, FoldTrigger::Recovery);
}

/// Spawn a detached fold for Pressure or Recovery. Budget shares the same
/// slot and quiet execution through [`fold_for_budget`]; a slot already held
/// means the caller skips its own fold rather than waiting on this one.
pub(crate) fn spawn_background_fold_for(ctx: &DrainCtx, trigger: FoldTrigger) {
    if !claim_fold_slot(&ctx.fold_in_flight) {
        tracing::debug!(session = %ctx.session_id, "background fold already in flight");
        return;
    }
    let tasks = ctx.tasks.clone();
    let flag = std::sync::Arc::clone(&ctx.fold_in_flight);
    let done = std::sync::Arc::clone(&ctx.fold_done);
    let ctx = ctx.clone();
    if let Err(error) = tasks.spawn_auxiliary(async move {
        // Released on every exit path — including a panic unwind — so a dead
        // fold can never wedge the gate shut.
        let _guard = FoldGuard {
            flag: &ctx.fold_in_flight,
            done: &ctx.fold_done,
        };
        let _ = log_background_fold(&ctx, run_background_fold(&ctx, trigger).await).await;
    }) {
        // The task never ran, so its guard never existed: release the slot here
        // rather than leaving it claimed forever, and wake an overflow that
        // waited for this fold.
        flag.store(false, std::sync::atomic::Ordering::Release);
        done.notify_one();
        tracing::debug!(%error, "fold registration closed");
    }
}

/// Try to claim the session's one fold slot. The flag is the only authority.
fn claim_fold_slot(flag: &std::sync::atomic::AtomicBool) -> bool {
    flag.compare_exchange(
        false,
        true,
        std::sync::atomic::Ordering::AcqRel,
        std::sync::atomic::Ordering::Acquire,
    )
    .is_ok()
}

/// What one budget fold actually did. The overflow path reports this instead
/// of assuming a checkpoint landed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BudgetFold {
    Published,
    Skipped,
    Failed,
    /// This turn owned no fold: it waited for the fold already in flight,
    /// which finished without making the request fit.
    Waited,
    Cancelled,
}

/// Wait for the fold that holds the slot to finish. The overflow path needs
/// exactly that fold's checkpoint, so a busy slot is something to wait out,
/// not to fail closed on: the request cannot be admitted until the fold that
/// is already running lands. The wait is cancellable, and the slot is
/// re-checked after every wake-up so a stored `notify_one` permit from an
/// earlier fold cannot end the wait while another fold runs.
async fn wait_for_fold_slot(
    flag: &std::sync::atomic::AtomicBool,
    done: &tokio::sync::Notify,
    token: &CancellationToken,
) -> BudgetFold {
    loop {
        if token.is_cancelled() {
            return BudgetFold::Cancelled;
        }
        // `notify_one` stores a permit when no waiter is registered yet, so a
        // release that lands between this check and the await is not lost.
        let released = done.notified();
        if !flag.load(std::sync::atomic::Ordering::Acquire) {
            return BudgetFold::Waited;
        }
        tokio::select! {
            () = released => {}
            () = token.cancelled() => return BudgetFold::Cancelled,
        }
    }
}

/// A budget overflow folds silently: another fold in flight is waited out
/// (see [`wait_for_fold_slot`]); cancellation drops this fold future, which is
/// never forced to publish a checkpoint.
pub(crate) async fn fold_for_budget(ctx: &DrainCtx, token: &CancellationToken) -> BudgetFold {
    if token.is_cancelled() {
        return BudgetFold::Cancelled;
    }
    if !claim_fold_slot(&ctx.fold_in_flight) {
        return wait_for_fold_slot(&ctx.fold_in_flight, &ctx.fold_done, token).await;
    }
    let guard = FoldGuard {
        flag: &ctx.fold_in_flight,
        done: &ctx.fold_done,
    };
    let outcome = tokio::select! {
        result = run_background_fold(ctx, FoldTrigger::Budget) => log_background_fold(ctx, result).await,
        () = token.cancelled() => {
            tracing::debug!(session = %ctx.session_id, "budget fold cancelled");
            BudgetFold::Cancelled
        }
    };
    // The guard releases the slot on the way out.
    drop(guard);
    outcome
}

/// The fold's only failure surfaces are the log and a `SessionSynthetic`
/// notice: no `compaction.failed` event and no failed compaction message.
async fn log_background_fold(ctx: &DrainCtx, result: Result<Option<FoldStats>>) -> BudgetFold {
    match result {
        Ok(Some(stats)) => {
            tracing::info!(
                session = %ctx.session_id,
                source = ?stats.source,
                rows_before = stats.rows_before,
                duration_ms = stats.duration_ms,
                "fold published"
            );
            BudgetFold::Published
        }
        Ok(None) => BudgetFold::Skipped,
        Err(error) => {
            let message = error.to_string();
            tracing::warn!(session = %ctx.session_id, error = %message, "background fold failed");
            let notice = SessionEventData::SessionSynthetic {
                session_id: ctx.session_id.clone(),
                text: String::new(),
                description: Some(failure_description("fold", &message)),
                metadata: None,
            };
            if let Err(publish) = ctx.bus.publish(notice).await {
                tracing::warn!(
                    session = %ctx.session_id,
                    error = %publish,
                    "publish the fold failure notice failed"
                );
            }
            BudgetFold::Failed
        }
    }
}

/// The second overflow's detail: never claim a checkpoint the fold did not
/// publish, and point the user at a fresh session or a manual compact when
/// the fold skipped, failed, found another fold to wait for or was cancelled.
#[must_use]
pub(crate) fn overflow_failure_message(outcome: BudgetFold, error: &str) -> String {
    let status = match outcome {
        BudgetFold::Published => {
            return format!(
                "context overflow persists after one quiet background fold and the relief tool-output view; refusing another fold: {error}"
            );
        }
        BudgetFold::Waited => {
            return format!(
                "context overflow persists after the quiet background fold already in flight finished and the relief tool-output view; refusing another fold. Start a new session or run /compact manually: {error}"
            );
        }
        BudgetFold::Skipped => "skipped",
        BudgetFold::Failed => "failed",
        BudgetFold::Cancelled => "cancelled",
    };
    format!(
        "context overflow persists after quiet fold {status} and the relief tool-output view; refusing another fold. Start a new session or run /compact manually: {error}"
    )
}

/// Releases the in-flight slot when the fold ends — unwinding included — and
/// wakes an overflow waiting on that fold.
struct FoldGuard<'a> {
    flag: &'a std::sync::atomic::AtomicBool,
    done: &'a tokio::sync::Notify,
}

impl Drop for FoldGuard<'_> {
    fn drop(&mut self) {
        self.flag.store(false, std::sync::atomic::Ordering::Release);
        self.done.notify_one();
    }
}

/// The fold itself: gate, then one of three paths, settle the row.
///
/// 1. **Cut** ([`cut_fold`]): the mctx head already covers history past the
///    last checkpoint, so the checkpoint is a bounded digest of the published
///    compartments, the tail above the head rides `recent` verbatim, and no
///    completion runs. A head that has not advanced past the checkpoint is the
///    skip arm, not a fold. A cut whose tail exceeds the recent budget
///    declines: Pressure skips, while Budget and Recovery fall back to the
///    template from the head's coverage.
/// 2. **Head fast path**: the mctx baseline becomes the checkpoint verbatim and
///    the tail above its floor rides `recent` (plan D6).
/// 3. **Template** ([`template_fold`]): the LLM summarization. It stays the
///    fallback for the case with no head at all — mctx off, or no coverage yet.
///
/// All silently (plan D4): no `started`, no deltas, no compaction failure row —
/// failures reach the user only as synthetic notices; the checkpoint lands
/// through [`settle_quiet_summary`] as a quiet `idle` row.
/// A crash mid-fold loses only the fold itself — the next trigger re-runs
/// the gate (plan D8).
async fn run_background_fold(ctx: &DrainCtx, trigger: FoldTrigger) -> Result<Option<FoldStats>> {
    let started_at = std::time::Instant::now();
    let (_, session_model) =
        resolve_selection(&ctx.db, &ctx.session_id, &ctx.config, &ctx.model_catalog)
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    // One model for the budget's fold window, the historian patch and this
    // checkpoint's wire identity: resolved here so none of them can drift.
    let model =
        super::model_roles::compression_model(&ctx.config, &ctx.model_catalog, &session_model)?;
    // One selection serves both the variant and the counter: re-resolving
    // either inside the fold could pair a model with another selection's
    // variant. The pressure gate, the mctx head and the historian patch all
    // describe THIS session's context, so they stay on the session model even
    // when the summary itself runs on the compaction model.
    let reasoning_effort = session_model.variant.clone();
    // One counter resolution per fold: the session's measured provider ÷ local
    // ratio scales every local count into the budget's units below. The cut
    // sizes its tail with the same ratio, so the estimate it skips on and the
    // counter that would have refused the tail speak one unit.
    let ratio = crate::mctx::calibration::ratio_for(
        &ctx.calibrations,
        &ctx.session_id,
        &session_model.provider_id,
        &session_model.id,
    );
    let count_tokens = crate::mctx::tokens::counter_fn(ratio);

    let latest = latest_seq(&ctx.db, &ctx.session_id).await?;
    let checkpoint = last_checkpoint_seq(&ctx.db, &ctx.session_id).await?;
    let running = RUNNING_GATED_TRIGGERS.contains(&trigger)
        && has_running_compaction(&ctx.db, &ctx.session_id).await?;
    // D1: the usage criterion reads the provider's own numbers — the newest
    // assistant turn past the checkpoint, measured exactly like the
    // historian trigger measures it. Both mctx modes need it, so the budget
    // is derived unconditionally; the floor stays mctx-only. Recovery skips
    // this read: a failed compaction is precisely the case where usage came
    // in too low to trigger on its own.
    let system_static = ctx.system_static();
    let budget = ctx.budget_for(&session_model, system_static.len());
    let usage_pct = if trigger == FoldTrigger::Pressure {
        let tail = super::step::rows_after_with_seq(&ctx.db, &ctx.session_id, checkpoint).await?;
        let usage = tail.iter().rev().find_map(|(_, row)| prompt_tokens(row));
        usage.and_then(|tokens| budget.usage_percentage(tokens))
    } else {
        None
    };
    // Cheap gate first: SkipInFlight and SkipUnderThreshold need no floor,
    // so neither may pay for a full mctx pass. Coverage is unknown until the
    // head exists, so that criterion is disabled here and re-checked below.
    let cheap_decision = fold_decision(trigger, &budget, false, 0, latest, running, usage_pct);
    if cheap_decision != FoldDecision::Fold {
        tracing::debug!(session = %ctx.session_id, ?cheap_decision, "background fold skipped before mctx pass");
        return Ok(None);
    }
    // The cut: when published compartments already carry history past the last
    // checkpoint, the checkpoint is a bounded digest of those compartments — no
    // completion, no re-summarised history. The digest reads the compartment
    // rows directly, never m[1]: m[1] is now the constant placeholder, so the
    // waiting compartments are the authoritative source for the cut summary.
    // `covered_through` remains the durable head floor; the cut may stand at
    // the newest live compartment coverage above it.
    //
    // Floor 0 means the head covers nothing — the normal frozen floor of a
    // session whose first compartment has not been published yet. A cut
    // there would claim coverage that never happened and flatten the whole
    // tail into `recent`, so 0 never takes the cut arm; a pressure fold skips,
    // while budget/recovery may still template-fold past a newer checkpoint.
    if ctx.config.magic_context.enabled {
        let compartments = crate::mctx::compartments::load(&ctx.db, &ctx.session_id).await?;
        let compartment_coverage = compartments
            .iter()
            .filter_map(crate::mctx::compartments::Compartment::end_ordinal)
            .filter(|end| *end <= latest)
            .max()
            .unwrap_or(0);
        let covered = crate::mctx::cut::covered_through(&ctx.db, &ctx.session_id)
            .await?
            .map(|floor| floor.max(compartment_coverage));
        if let Some(covered) = covered {
            match head_coverage_gate(trigger, covered, checkpoint, latest) {
                HeadCoverageGate::Cut => {
                    match cut_fold(
                        ctx,
                        &model,
                        covered,
                        checkpoint,
                        started_at,
                        &count_tokens,
                        ratio,
                    )
                    .await?
                    {
                        CutFoldOutcome::Published(stats) => return Ok(Some(stats)),
                        CutFoldOutcome::Discarded => return Ok(None),
                        CutFoldOutcome::Declined => match cut_declined_fallback(trigger, covered) {
                            CutFallback::Skip => return Ok(None),
                            CutFallback::Template { start } => {
                                tracing::info!(
                                    session = %ctx.session_id,
                                    trigger = ?trigger,
                                    covered,
                                    checkpoint,
                                    start,
                                    "background fold cut declined; falling back to template"
                                );
                                return template_fold(
                                    ctx,
                                    &model,
                                    budget,
                                    latest,
                                    start,
                                    started_at,
                                    &count_tokens,
                                )
                                .await;
                            }
                        },
                    }
                }
                HeadCoverageGate::Skip => {
                    tracing::info!(
                        session = %ctx.session_id,
                        covered,
                        checkpoint,
                        "background fold skipped: head has not advanced"
                    );
                    return Ok(None);
                }
                HeadCoverageGate::Template => {
                    tracing::info!(
                        session = %ctx.session_id,
                        trigger = ?trigger,
                        covered,
                        checkpoint,
                        "background fold falling back to template: head has not advanced past checkpoint"
                    );
                }
            }
        }
    }
    // D6: the gate's pass is the fold's only pass — the head and floor are
    // both the coverage reading for the decision and the fast-path summary
    // candidate. It is never called a second time without a patch in between.
    let (head_summary, head_floor) = if ctx.config.magic_context.enabled {
        let head = super::step::mctx_head(ctx, budget, &session_model).await;
        (checkpoint_head_summary(head.m0), head.floor)
    } else {
        (None, 0)
    };
    let decision = fold_decision(
        trigger,
        &budget,
        ctx.config.magic_context.enabled,
        head_floor,
        latest,
        running,
        usage_pct,
    );
    if decision != FoldDecision::Fold {
        tracing::debug!(session = %ctx.session_id, ?decision, "background fold skipped");
        return Ok(None);
    }
    let plan = select_checkpoint_source(
        ctx,
        budget,
        head_summary,
        head_floor,
        &count_tokens,
        reasoning_effort,
        &model,
    )
    .await?;
    match plan {
        CheckpointPlan::Head { summary, floor } => {
            // D7: this read is the tail `recent` carries, so it is also the
            // window's end — and it fingerprints those rows as it reads them,
            // so nothing can rewrite them between the read and the guard. A row
            // that lands after it is refused by the publication guard instead
            // of being dropped: later requests render from the checkpoint row
            // onward, so a row between this read and the commit would be in
            // neither the summary nor `recent`. The baseline saw none of the
            // tail, so the checkpoint must carry every row past the floor
            // verbatim.
            let (window, tail) =
                CheckpointWindow::read_to_end(&ctx.db, &ctx.session_id, floor).await?;
            if let Some(recent) = head_recent(&tail, &count_tokens) {
                let stats = FoldStats {
                    source: FoldSource::Head,
                    rows_before: floor.saturating_sub(checkpoint),
                    duration_ms: started_at.elapsed().as_millis(),
                };
                let settled = settle_quiet_summary(
                    ctx,
                    model,
                    summary,
                    recent,
                    &window,
                    CarryForward::Sections,
                    Some(SummaryBudget {
                        tokens: summary_token_budget(&budget),
                        count: &count_tokens,
                    }),
                )
                .await?;
                return Ok(settled.then_some(stats));
            }
            // Mid-fold growth busted the budget between the gate read and
            // this one: summarize instead of dropping rows (plan D6/D7). The
            // tail is the template's input too, so release it before the
            // completion runs rather than hold it across the await.
            drop(tail);
            tracing::info!(
                session = %ctx.session_id,
                floor,
                "background fold tail outgrew the recent budget mid-fold; template fallback"
            );
            template_fold(
                ctx,
                &model,
                budget,
                latest,
                checkpoint,
                started_at,
                &count_tokens,
            )
            .await
        }
        CheckpointPlan::Template => {
            template_fold(
                ctx,
                &model,
                budget,
                latest,
                checkpoint,
                started_at,
                &count_tokens,
            )
            .await
        }
    }
}

/// The head fast-path summary. m[0] is the frozen baseline and already
/// contains every covered compartment; m[1] is only the constant placeholder,
/// so there is no `<new-compartments>` delta to extract. Quiet cuts derive
/// their digest from the compartment rows directly in [`cut_fold`].
fn checkpoint_head_summary(m0: Option<String>) -> Option<String> {
    m0
}

/// Select the head when its tail fits, otherwise patch once or use the template.
async fn select_checkpoint_source(
    ctx: &DrainCtx,
    budget: crate::mctx::budget::Budget,
    head_summary: Option<String>,
    floor: i64,
    count_tokens: &(impl Fn(&str) -> usize + Sync),
    reasoning_effort: Option<String>,
    model: &ox_schema::support::ModelRef,
) -> Result<CheckpointPlan> {
    let Some(summary) = head_summary else {
        // The pass produced no head (off above, or failed): the template is
        // the fail-open, never a missing checkpoint.
        return Ok(CheckpointPlan::Template);
    };
    let tail = super::step::rows_after_with_seq(&ctx.db, &ctx.session_id, floor).await?;
    // The head does not cover this checkpoint and `recent` cannot render it.
    // Do not patch the head across it; the template must read the checkpoint.
    if contains_completed_checkpoint(&tail) {
        return Ok(CheckpointPlan::Template);
    }
    if tail_fits_recent(&tail, count_tokens) {
        return Ok(CheckpointPlan::Head { summary, floor });
    }
    // The head is real but its tail busts the budget. The baseline is about
    // to be replaced by the re-render — drop it before the completion runs
    // rather than hold it across the await.
    drop(tail);
    drop(summary);
    match super::historian_trigger::patch_fold(ctx, budget, floor, reasoning_effort, model).await {
        Ok(true) => {}
        Ok(false) => return Ok(CheckpointPlan::Template),
        Err(error) => {
            tracing::warn!(
                session = %ctx.session_id,
                error = %error,
                "background fold historian patch failed; template fallback"
            );
            return Ok(CheckpointPlan::Template);
        }
    }
    let head = super::step::mctx_head(ctx, budget, model).await;
    let floor = head.floor;
    let Some(summary) = checkpoint_head_summary(head.m0) else {
        return Ok(CheckpointPlan::Template);
    };
    let tail = super::step::rows_after_with_seq(&ctx.db, &ctx.session_id, floor).await?;
    if tail_fits_recent(&tail, count_tokens) {
        Ok(CheckpointPlan::Head { summary, floor })
    } else {
        // Still busting — the fence held the tail back, or the patch could
        // not start. The template, not a lossy checkpoint (plan D6 item 4).
        Ok(CheckpointPlan::Template)
    }
}

/// What one cut fold did (plan T1): update the outcome log and let
/// Budget/Recovery fall back when the cut declines.
#[derive(Debug)]
enum CutFoldOutcome {
    /// The cut checkpoint landed.
    Published(FoldStats),
    /// The post-cut tail exceeds the recent budget, so the cut cannot carry
    /// every row verbatim: Budget/Recovery may template-fold instead, while
    /// Pressure skips.
    Declined,
    /// The publication guard refused the settled row (or a compaction owns
    /// the session): the fold is discarded.
    Discarded,
}

/// Land a cut checkpoint (plan T2): the head already covers
/// `(checkpoint, covered]`, so the fold spends no completion at all.
///
/// `summary` is the bounded digest of the compartments the head has published
/// for that range, the previous checkpoint's summary is deliberately NOT
/// carried into it, and the rows the head does not cover ride `recent`
/// verbatim. Every row is therefore carried exactly once:
///
/// - rows at or below `covered` are *represented* by the head, and the bounded
///   digest says which compartments the checkpoint stands in for. Represented is
///   not rendered: a compartment the decay renderer archived to P5 is reached
///   through retrieval, not through the request;
/// - rows in `(covered, last-read]` are rendered verbatim in `recent`, exactly
///   as the head fast path carries the tail around the mctx floor;
/// - rows after the publish stay raw, because the next request renders from the
///   checkpoint row onward.
///
/// The window is the one the tail read produced, so its end is the last row
/// this fold read: the guard refuses a publish when anything lands past it (that
/// row would be in neither the digest nor `recent`) and when a row inside the
/// carried tail was rewritten. Nothing below `covered` needs fingerprinting
/// here: the digest is derived from compartments, not from those rows. A tail
/// that does not fit the recent budget is a decline the caller may turn into a
/// template fallback, not a lossy checkpoint.
async fn cut_fold(
    ctx: &DrainCtx,
    model: &ModelRef,
    covered: i64,
    checkpoint: i64,
    started_at: std::time::Instant,
    count_tokens: &(impl Fn(&str) -> usize + Send + Sync),
    ratio: f64,
) -> Result<CutFoldOutcome> {
    // Size the tail before reading it. A cut cannot shrink the context — the
    // mctx head already cuts at its own floor — so a tail `recent` cannot carry
    // is a decline either way; without this guard the decline costs a full tail
    // read (plus the digest) on every step boundary that would refuse it. The
    // aggregate answers from one row, and the info line below still covers the
    // case where the bound was optimistic.
    let tail_bytes =
        super::historian_trigger::tail_bytes(&ctx.db, &ctx.session_id, covered).await?;
    if tail_over_recent_budget(tail_bytes, ratio) {
        tracing::debug!(
            session = %ctx.session_id,
            bytes = tail_bytes,
            limit = RECENT_KEEP_TOKENS,
            "background fold cut declined: post-cut tail exceeds the recent budget"
        );
        return Ok(CutFoldOutcome::Declined);
    }
    let compartments = crate::mctx::compartments::load(&ctx.db, &ctx.session_id).await?;
    let summary = crate::mctx::cut::digest(&compartments, covered, CUT_DIGEST_TOKENS, count_tokens);
    drop(compartments);
    // The rows above the cut are the completion's own turn: the head floor is
    // read from a request-time pass, so the assistant and tool rows of that
    // pass are always newer. They are carried verbatim instead of being cut
    // with no carrier — `recent` is empty only when no row exists past
    // `covered`.
    let (window, tail) = CheckpointWindow::read_to_end(&ctx.db, &ctx.session_id, covered).await?;
    let Some(recent) = head_recent(&tail, count_tokens) else {
        tracing::info!(session = %ctx.session_id, "background fold cut declined: unseen tail exceeds recent budget");
        return Ok(CutFoldOutcome::Declined);
    };
    drop(tail);
    let stats = FoldStats {
        source: FoldSource::Cut,
        rows_before: covered.saturating_sub(checkpoint),
        duration_ms: started_at.elapsed().as_millis(),
    };
    let settled = settle_quiet_summary(
        ctx,
        model.clone(),
        summary,
        recent,
        &window,
        CarryForward::Nothing,
        // A digest is bounded to `CUT_DIGEST_TOKENS` by its own builder, so it
        // needs no second ceiling; only an LLM reply does.
        None,
    )
    .await?;
    Ok(if settled {
        CutFoldOutcome::Published(stats)
    } else {
        CutFoldOutcome::Discarded
    })
}

/// The fold's template path (plan D6 item 4): summarize the snapshot from the
/// previous checkpoint onward, carry the mid-fold tail in `recent`, settle the
/// row quietly. Every fallback lands here — mctx off, a failed head pass, a
/// failed or insufficient historian patch, a mid-fold budget bust.
///
/// The input is incremental: the read starts at the newest completed
/// checkpoint row (`start - 1`, so the row itself is included) and stops at
/// the snapshot. That row renders as the `<conversation-checkpoint>` user
/// message — the previous summary plus its verbatim tail — exactly the
/// transcript the *next* step would send, and exactly upstream's `[S1 + tail]`
/// shape (its `previous` argument is the same thing). Loading from the
/// beginning of the session instead re-summarized content that was already
/// folded: one hidden completion per re-covered segment, and a checkpoint that
/// published every segment's summary for ever (see [`segment_details`]).
///
/// `start` is the real checkpoint on the headless path; an over-budget cut
/// passes the first row after the head's coverage (`covered + 1`) instead so
/// rows already represented by m0 are not summarized twice (the carry-forward
/// baseline still reads the real previous checkpoint through
/// [`previous_summary`]).
async fn template_fold(
    ctx: &DrainCtx,
    model: &ModelRef,
    budget: Budget,
    snapshot: i64,
    start: i64,
    started_at: std::time::Instant,
    count_tokens: &(impl Fn(&str) -> usize + Send + Sync),
) -> Result<Option<FoldStats>> {
    // `start - 1` keeps the start row itself in the input (`start` is the
    // negative sentinel when the session has none, and the subtraction stays
    // exact for any real ordinal); `snapshot` ends it, because D4 says the
    // summary describes only rows that existed now — rows that land while it
    // streams are carried verbatim in `recent` (I5).
    let (summarized, rows) =
        CheckpointWindow::read(&ctx.db, &ctx.session_id, start - 1, snapshot).await?;
    let run = summarize_hierarchical(ctx, model, &rows, count_tokens).await;
    drop(rows);
    let summary = match run {
        Ok(summary) => summary,
        Err(error) => {
            // Silent by design (plan D4): no `compaction.failed` event — the
            // log line is the failure's only trace.
            tracing::warn!(
                session = %ctx.session_id,
                error = %error.message,
                "background fold summary failed"
            );
            return Ok(None);
        }
    };
    // The tail read fingerprints its own rows, so joining it to the summary
    // input's interval gives one window ending at the last row this fold read:
    // `recent` carries the tail verbatim, and the guard refuses a publish if
    // anything lands past that end — such a row would be in neither the summary
    // nor `recent`.
    let (carried, tail) = CheckpointWindow::read_to_end(&ctx.db, &ctx.session_id, snapshot).await?;
    let Some(recent) = head_recent(&tail, count_tokens) else {
        tracing::info!(session = %ctx.session_id, "background fold discarded: unseen tail exceeds recent budget");
        return Ok(None);
    };
    drop(tail);
    let window = summarized.followed_by(carried);
    let stats = FoldStats {
        source: FoldSource::Template,
        rows_before: snapshot.saturating_sub(start),
        duration_ms: started_at.elapsed().as_millis(),
    };
    let settled = settle_quiet_summary(
        ctx,
        model.clone(),
        summary,
        recent,
        &window,
        CarryForward::Sections,
        Some(SummaryBudget {
            tokens: summary_token_budget(&budget),
            count: count_tokens,
        }),
    )
    .await?;
    Ok(settled.then_some(stats))
}

/// Land one quiet checkpoint (plan D4): unlike [`publish_outcome`] there is no
/// failed event — the summary either becomes a quiet `idle` checkpoint row or
/// the whole result is discarded.
///
/// Coalescing comes first: a running compaction row means a blocking
/// compaction owns the session's compaction state, so the result is dropped
/// wholesale. The event bus re-checks both ownership and `window` — the rows
/// this checkpoint stands in for — inside the event/projection transaction; a
/// rewrite inside that window, or any row past its end, discards the result.
/// `carry` says whether the previous checkpoint's durable bullets survive into
/// this summary (see [`CarryForward`]); `budget` clamps the text that is
/// actually persisted, after that merge and before it is published — `None`
/// when the text is already bounded by construction (a cut digest).
/// Returns whether a checkpoint row landed.
async fn settle_quiet_summary(
    ctx: &DrainCtx,
    model: ModelRef,
    summary: String,
    recent: String,
    window: &CheckpointWindow,
    carry: CarryForward,
    budget: Option<SummaryBudget<'_>>,
) -> Result<bool> {
    let summary = match carry {
        CarryForward::Sections => {
            let previous = previous_summary(ctx).await?;
            carry_forward_sections(&summary, &previous)
        }
        CarryForward::Nothing => summary,
    };
    // Merged first, clamped once: carry-forward is the last step that can grow
    // the text, so this is the only place the budget is enforced and it is
    // enforced on exactly the bytes the checkpoint will carry.
    let summary = match budget {
        Some(budget) => budget.clamp(summary),
        None => summary,
    };
    let settled = ctx
        .bus
        .publish_quiet_checkpoint(
            SessionEventData::CompactionEnded {
                session_id: ctx.session_id.clone(),
                reason: CompactionReason::Idle,
                model: Some(model),
                provider_state: Some(responses_compaction_marker()),
                provider_context: None,
                text: summary,
                recent,
                cost: None,
                tokens: None,
            },
            window,
        )
        .await
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    if !settled {
        // The publish's bool cannot say why it refused: a compaction owning the
        // session, an interval rewritten underneath the fold, a row landing
        // past the window, or a session row that is gone. Pay one query to
        // separate the ownership case — the common one — and let the rest share
        // one line, because the guard reports them alike on purpose. The
        // re-query can race a compaction that ended in between, so treat the
        // answer as a hint, not a verdict.
        let owned = matches!(
            has_running_compaction(&ctx.db, &ctx.session_id).await,
            Ok(true)
        );
        if owned {
            tracing::info!(
                session = %ctx.session_id,
                "background fold discarded: a compaction owns the session"
            );
        } else {
            tracing::info!(
                session = %ctx.session_id,
                from = window.range().0,
                to = window.range().1,
                "background fold discarded: its window was rewritten, a row landed past it, or the session is gone"
            );
        }
    }
    Ok(settled)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ox_context::budget::BudgetConfig;
    use ox_llm::chat_completions::wire::ToolDef;
    use ox_schema::message::{
        AssistantContent, AssistantMessage, AssistantTime, ToolState, ToolTime,
    };
    use ox_schema::support::{Content, FileAttachment, FileSource, Prompt};

    use super::*;

    fn test_model() -> ModelRef {
        ModelRef {
            id: "test-model".to_owned(),
            provider_id: "test-provider".to_owned(),
            variant: None,
        }
    }

    /// A real transcript row whose image attachment the renderer lowers to an
    /// image content part, instead of hand-building the wire part.
    fn media_row() -> Message {
        Message::User {
            id: "media-row".to_owned(),
            metadata: None,
            time: TimeCreated { created: 0 },
            prompt: Prompt {
                text: "keep this text".to_owned(),
                files: Some(vec![FileAttachment {
                    data: "do-not-copy-me".into(),
                    mime: "image/png".to_owned(),
                    source: FileSource::Uri {
                        uri: "file:///tmp/compaction.png".to_owned(),
                    },
                    name: Some("compaction.png".to_owned()),
                    description: None,
                    mention: None,
                }]),
                agents: None,
                skills: None,
            },
        }
    }

    fn user_row(id: &str, text: &str) -> Message {
        Message::User {
            id: id.to_owned(),
            metadata: None,
            time: TimeCreated { created: 0 },
            prompt: Prompt {
                text: text.to_owned(),
                files: None,
                agents: None,
                skills: None,
            },
        }
    }

    fn fold_budget() -> Budget {
        Budget::derive(
            BudgetConfig {
                execute_threshold_percentage: 70.0,
                ..BudgetConfig::default()
            },
            Some(200_000),
            None,
        )
    }

    /// A real assistant tool-call row with a long completed output (above the
    /// flat 4 KiB summary cap, below the live 32 KiB cap), plus that output.
    fn long_tool_row() -> (Message, String) {
        let output = "x".repeat(8 * 1024);
        let message = Message::Assistant(Box::new(AssistantMessage {
            id: "assistant-tool".to_owned(),
            metadata: None,
            time: AssistantTime {
                created: 0,
                streamed: None,
                completed: None,
            },
            agent: "apex".to_owned(),
            model: test_model(),
            content: vec![AssistantContent::Tool {
                id: "call_1".to_owned(),
                name: "read".to_owned(),
                executed: None,
                provider_state: None,
                provider_result_state: None,
                state: Box::new(ToolState::Completed {
                    input: Record::new(),
                    content: vec![Content::Text {
                        text: output.clone(),
                    }],
                    metadata: None,
                }),
                time: ToolTime {
                    created: 0,
                    ran: None,
                    completed: None,
                },
            }],
            snapshot: None,
            finish: None,
            raw_finish: None,
            provider_state: None,
            cost: None,
            tokens: None,
            error: None,
            retry: None,
        }));
        (message, output)
    }

    #[test]
    fn prefixed_summary_matches_live_prefix_and_keeps_tools_and_media() {
        let model = ModelRef {
            variant: Some("high".to_owned()),
            ..test_model()
        };
        let system_static = "static system layer";
        let instructions = "frozen instruction baseline";
        let m0 = Some("<session-history>m0</session-history>");
        let m1 = Some("<new-compartments>m1</new-compartments>");
        let tail_text = "<project-memory>tail memory</project-memory>";
        let tail = Some(tail_text);
        let instruction_update = Some("## Updated instructions\n- rule added mid-turn");
        let recall = "<recall>\nPossibly relevant context retrieved automatically for this turn (the user did not quote it):\n- [memory] #7: keep the prefix stable\n</recall>";
        let (tool_message, output) = long_tool_row();
        let rows = vec![
            media_row(),
            tool_message,
            user_row("prompt-row", "please summarize"),
        ];
        let tools = Arc::new(vec![ToolDef::function(
            "read",
            "read a file",
            serde_json::json!({"type": "object"}),
        )]);
        let request = build_prefixed_summary_request(
            PrefixRequest {
                model: &model,
                system_static,
                instructions,
                head: &[m0, m1],
                region: &rows,
                tail,
                instruction_update,
                recall: Some(recall),
                tools: &tools,
                role_prompt: COMPACTION_SYSTEM,
                instruction: summary_prompt_for_rows(&rows),
                reasoning_effort: model.variant.as_deref(),
            },
            "session-1",
        );

        let mut live =
            super::super::step::build_chat_messages(system_static, instructions, &[m0, m1], &rows);
        super::super::instructions::insert_update(&mut live, instruction_update.map(str::to_owned));
        assert!(
            super::super::step::append_recall_block(&mut live, recall).is_some(),
            "the live path appends recall as its own user message"
        );
        if let Some(tail) = tail {
            live.push(ox_llm::chat_completions::wire::ChatMessage::user(
                tail.to_owned(),
            ));
        }
        assert_eq!(
            request.messages.len(),
            live.len() + 1,
            "prefixed summary must be the live prefix plus exactly one instruction turn"
        );
        assert_eq!(
            serde_json::to_vec(&request.messages[..live.len()]).expect("serialize summary prefix"),
            serde_json::to_vec(&live).expect("serialize live messages"),
            "same-model summary prefix (system/instructions/m0/m1/rows/update/recall/tail) must match live bytes"
        );
        let update_index = request
            .messages
            .iter()
            .position(|message| {
                matches!(
                    message,
                    ChatMessage::System { content } if Some(content.as_str()) == instruction_update
                )
            })
            .expect("the instruction update rides the summary prefix");
        let trailing_prompt_index = request
            .messages
            .iter()
            .position(|message| {
                matches!(
                    message,
                    ChatMessage::User { content: UserContent::Text(text) }
                        if text == "please summarize"
                )
            })
            .expect("the trailing user prompt keeps its original bytes");
        assert!(
            update_index > trailing_prompt_index,
            "instruction update is appended after the transcript, matching its persisted seq order"
        );
        let recall_index = request
            .messages
            .iter()
            .position(|message| {
                matches!(
                    message,
                    ChatMessage::User { content: UserContent::Text(text) } if text == recall
                )
            })
            .expect("recall is appended as its own persisted row");
        assert_eq!(
            recall_index,
            update_index + 1,
            "recall follows the instruction update in durable seq order"
        );
        let tail_index = request
            .messages
            .iter()
            .position(|message| {
                matches!(
                    message,
                    ChatMessage::User { content: UserContent::Text(text) } if text == tail_text
                )
            })
            .expect("context update follows recall");
        assert_eq!(
            tail_index,
            recall_index + 1,
            "context update is the last prefix layer before the hidden instruction"
        );
        let Some(ChatMessage::User { content }) = request.messages.last() else {
            panic!("the summary instruction must be the final user turn");
        };
        assert!(
            content.as_str().starts_with(COMPACTION_SYSTEM),
            "the final turn carries the role-scoped summary instruction"
        );

        let wire = serde_json::to_string(&request).expect("serialize summary request");
        assert!(
            wire.contains(&output),
            "prefixed first attempt must not tighten the 8 KiB tool output"
        );
        assert!(
            !wire.contains("output truncated for summary"),
            "the flat 4 KiB summary cap must not rewrite the prefixed prefix: {wire:.200}"
        );
        assert!(
            wire.contains("image_url"),
            "prefixed first attempt must keep media until the local media guard triggers fallback"
        );
        assert!(
            !wire.contains(IMAGE_PLACEHOLDER),
            "the prefixed first attempt must not replace media: {wire:.200}"
        );
        assert!(
            Arc::ptr_eq(&request.tools, &tools),
            "summary tools must reuse the live step's shared definitions"
        );
        assert_eq!(
            request.tool_choice,
            ox_llm::chat_completions::wire::ToolChoice::None,
            "hidden summary completion keeps the recorded tool_choice=None deviation"
        );
        assert_eq!(
            request.reasoning_effort.as_deref(),
            Some("high"),
            "same-model summary must forward the session model's reasoning effort"
        );
    }

    #[test]
    fn prefixed_request_recall_skips_parts_user_and_keeps_live_order() {
        let model = test_model();
        let rows = [media_row()];
        let tools = Arc::new(Vec::new());
        let update = "instruction delta";
        let recall = "<recall>\n- #[memory] #1: hidden\n</recall>";
        let tail = "tail memory";
        let request = prefixed_request(PrefixRequest {
            model: &model,
            system_static: "",
            instructions: "",
            head: &[],
            region: &rows,
            tail: Some(tail),
            instruction_update: Some(update),
            recall: Some(recall),
            tools: &tools,
            role_prompt: COMPACTION_SYSTEM,
            instruction: SUMMARY_PROMPT,
            reasoning_effort: None,
        });
        assert!(
            matches!(&request.messages[0], ChatMessage::System { content } if content.is_empty()),
            "empty static layer remains the leading system message"
        );
        let Some(ChatMessage::User { content }) = request.messages.get(1) else {
            panic!("the media-bearing user row follows the leading system message");
        };
        let UserContent::Parts(parts) = content else {
            panic!("media row must stay parts-list content");
        };
        assert!(
            !parts.iter().any(|part| matches!(
                part,
                UserPart::Text { text } if text.contains("<recall>")
            )),
            "recall must not be appended to a parts-list user turn: {:?}",
            request.messages
        );
        assert!(
            matches!(&request.messages[2], ChatMessage::System { content } if content == update),
            "instruction update is appended after the transcript: {:?}",
            request.messages
        );
        let Some(ChatMessage::User {
            content: UserContent::Text(recall_text),
        }) = request.messages.get(3)
        else {
            panic!("recall follows the instruction update as its own user message");
        };
        assert_eq!(recall_text, recall, "recall is a separate appended message");
        let Some(ChatMessage::User {
            content: UserContent::Text(tail_text),
        }) = request.messages.get(4)
        else {
            panic!("context update follows recall");
        };
        assert_eq!(tail_text, tail, "context update is pushed after recall");
        let Some(ChatMessage::User {
            content: UserContent::Text(instruction),
        }) = request.messages.last()
        else {
            panic!("summary instruction is the final user turn");
        };
        assert!(
            instruction.starts_with(COMPACTION_SYSTEM),
            "summary instruction follows the live prefix: {instruction:.100}"
        );
    }

    #[test]
    fn instruction_update_preview_matches_preview_without_applying() {
        use std::collections::HashMap;
        use std::sync::Mutex;

        use crate::prompt::{
            InstructionFile, KEY_INSTRUCTIONS, Observed, ObservedValue, SourceValue,
        };
        use ox_schema::event::InstructionSourceKind;

        fn file_observed(content: &str) -> Observed {
            Observed {
                key: KEY_INSTRUCTIONS,
                value: ObservedValue::Present(SourceValue::Files {
                    files: vec![InstructionFile {
                        path: "/project/AGENTS.md".to_owned(),
                        content: content.to_owned(),
                        kind: InstructionSourceKind::Project,
                    }],
                }),
            }
        }

        let session = "ses_preview";
        let initial = [file_observed("one")];
        let baseline = super::super::instructions::baseline(&initial);
        let baselines = Mutex::new(HashMap::from([(session.to_owned(), baseline)]));
        let rows: [Message; 0] = [];
        let changed = [file_observed("two")];
        let update =
            super::super::step::instruction_update_preview(&changed, &rows, &baselines, session)
                .expect("preview update");
        let expected = {
            let guard = baselines.lock().expect("lock baselines");
            let baseline = guard.get(session).expect("baseline seeded by caller");
            let preview = super::super::instructions::preview(&changed, &rows, Some(baseline))
                .expect("shared preview");
            (!preview.deltas.is_empty())
                .then(|| super::super::instructions::render_updates(&preview.deltas))
        };
        assert_eq!(
            update, expected,
            "the read-only helper renders exactly the shared preview's update"
        );
        assert!(
            update.as_deref().is_some_and(|text| text.contains("two")),
            "changed source produces the live update text: {update:?}"
        );
        let unchanged =
            super::super::step::instruction_update_preview(&initial, &rows, &baselines, session)
                .expect("unchanged preview");
        assert_eq!(
            unchanged, None,
            "an unchanged source emits no instruction update"
        );
        assert!(
            super::super::step::instruction_update_preview(
                &changed,
                &rows,
                &baselines,
                "missing-session"
            )
            .is_err(),
            "a missing baseline must fail closed"
        );
    }

    #[test]
    fn same_model_gate_requires_provider_id_and_variant() {
        let session = ModelRef {
            id: "model-a".to_owned(),
            provider_id: "provider-a".to_owned(),
            variant: Some("high".to_owned()),
        };
        assert!(
            same_session_model(&session, &session),
            "identical provider/id/variant is the same model"
        );
        let different_variant = ModelRef {
            variant: Some("low".to_owned()),
            ..session.clone()
        };
        assert!(
            !same_session_model(&different_variant, &session),
            "a different variant changes the cache key and must not claim a live prefix"
        );
        let different_id = ModelRef {
            id: "model-b".to_owned(),
            ..session.clone()
        };
        assert!(
            !same_session_model(&different_id, &session),
            "a different model id must not claim a live prefix"
        );
        let different_provider = ModelRef {
            provider_id: "provider-b".to_owned(),
            ..session.clone()
        };
        assert!(
            !same_session_model(&different_provider, &session),
            "a different provider must not claim a live prefix"
        );
    }

    #[test]
    fn flat_fallback_keeps_head_tail_content_without_claiming_live_prefix() {
        let model = test_model();
        let m0 = Some("<session-history>m0</session-history>");
        let m1 = Some("<new-compartments>m1</new-compartments>");
        let tail_text = "<project-memory>tail memory</project-memory>";
        let tail = Some(tail_text);
        let (tool_message, output) = long_tool_row();
        let rows = vec![media_row(), tool_message];
        let request = build_flat_summary_request(&model, "session-1", m0, m1, tail, &rows);

        let Some(ChatMessage::System { content }) = request.messages.first() else {
            panic!("flat summary opens with its system prompt");
        };
        assert_eq!(
            content, COMPACTION_SYSTEM,
            "flat summary uses the compaction system prompt, not the live static layer"
        );
        assert!(
            request.tools.as_ref().is_empty(),
            "flat summary must not advertise tools"
        );
        let wire = serde_json::to_string(&request).expect("serialize flat request");
        for needle in [
            "<session-history>m0</session-history>",
            "<new-compartments>m1</new-compartments>",
            "<project-memory>tail memory</project-memory>",
        ] {
            assert!(
                wire.contains(needle),
                "flat fallback must keep preview content {needle}: {wire:.200}"
            );
        }
        assert!(
            !wire.contains(&output),
            "flat fallback tiers tool outputs and must not carry the 8 KiB body"
        );
        assert!(
            wire.contains("output truncated for summary"),
            "flat fallback keeps the 4 KiB tool-output cap: {wire:.200}"
        );
        assert!(
            !wire.contains("image_url") && wire.contains(IMAGE_PLACEHOLDER),
            "flat fallback replaces media up front: {wire:.200}"
        );
    }

    #[test]
    fn prefixed_first_attempt_keeps_media_until_explicit_fallback() {
        let model = test_model();
        let rows = [media_row()];
        let tools = Arc::new(Vec::new());
        let mut request = prefixed_request(PrefixRequest {
            model: &model,
            system_static: "",
            instructions: "",
            head: &[],
            region: &rows,
            tail: None,
            instruction_update: None,
            recall: None,
            tools: &tools,
            role_prompt: COMPACTION_SYSTEM,
            instruction: SUMMARY_PROMPT,
            reasoning_effort: None,
        });
        let before =
            crate::runner::request_budget::measure(&request, 1.0).expect("measure request");
        assert!(
            before.unsupported_media,
            "the fixture must actually carry unsupported media"
        );
        prepare_first_attempt(&mut request, SummaryShape::Prefixed);
        let kept = crate::runner::request_budget::measure(&request, 1.0).expect("measure request");
        assert!(
            kept.unsupported_media,
            "prefixed first attempt must keep media for an exact live prefix"
        );
        let wire = serde_json::to_string(&request).expect("serialize request");
        assert!(
            wire.contains("image_url"),
            "prefixed first attempt keeps the image part: {wire:.200}"
        );

        prepare_first_attempt(&mut request, SummaryShape::Flat);
        let after = crate::runner::request_budget::measure(&request, 1.0).expect("measure request");
        assert!(
            !after.unsupported_media,
            "flat policy strips media before admission"
        );
        let wire = serde_json::to_string(&request).expect("serialize request");
        assert!(
            !wire.contains("image_url") && wire.contains(IMAGE_PLACEHOLDER),
            "flat policy replaces the image with its placeholder: {wire:.200}"
        );
    }

    #[test]
    fn admission_recovery_strips_media_before_tool_output_elision() {
        let media_guard: anyhow::Error = UnsupportedMedia.into();
        let budget_error: anyhow::Error =
            crate::runner::request_budget::NeedsCompaction("input limit exceeded").into();
        assert_eq!(
            admission_recovery(SummaryShape::Prefixed, &media_guard, true, false, false),
            AdmissionRecovery::StripMedia(MediaFallbackReason::UnsupportedMediaLocalGuard),
            "an explicit local media guard result strips media first and reports its own reason"
        );
        assert_eq!(
            admission_recovery(SummaryShape::Prefixed, &budget_error, true, false, false),
            AdmissionRecovery::StripMedia(MediaFallbackReason::LocalAdmissionWithMedia),
            "a recoverable admission failure on a media request strips media before eliding tool output"
        );
        assert_eq!(
            admission_recovery(SummaryShape::Prefixed, &budget_error, false, false, false),
            AdmissionRecovery::Elide,
            "a media-free recoverable failure falls back to eliding tool outputs"
        );
        assert_eq!(
            admission_recovery(SummaryShape::Prefixed, &budget_error, true, true, false),
            AdmissionRecovery::Elide,
            "after the one media fallback, a recoverable failure may still elide"
        );
        assert_eq!(
            admission_recovery(SummaryShape::Prefixed, &media_guard, true, true, false),
            AdmissionRecovery::Fail,
            "the media guard is not retried twice"
        );
        assert_eq!(
            admission_recovery(SummaryShape::Flat, &budget_error, false, false, false),
            AdmissionRecovery::Elide,
            "flat requests already stripped media and keep their elision fallback"
        );
        assert_eq!(
            admission_recovery(SummaryShape::Prefixed, &budget_error, false, false, true),
            AdmissionRecovery::Fail,
            "tool outputs are elided only once"
        );
    }

    #[test]
    fn checkpoint_head_summary_uses_the_baseline_without_m1_delta() {
        use crate::mctx::render::M1_PLACEHOLDER;

        let m0 = "<session-history>old summary</session-history>";
        let summary = checkpoint_head_summary(Some(m0.to_owned()))
            .expect("a non-empty baseline is a usable head summary");
        assert_eq!(
            summary, m0,
            "m1 is only a placeholder; the head summary is the unchanged baseline"
        );
        assert!(
            !summary.contains(M1_PLACEHOLDER),
            "the placeholder never enters the checkpoint summary: {summary}"
        );
        assert_eq!(
            checkpoint_head_summary(None),
            None,
            "without a baseline the template fallback takes over"
        );
    }

    #[test]
    fn prefixed_ladder_elides_tool_outputs_only_as_fallback() {
        let model = test_model();
        let (tool_message, output) = long_tool_row();
        let rows = [tool_message];
        let tools = Arc::new(Vec::new());
        let mut request = build_prefixed_summary_request(
            PrefixRequest {
                model: &model,
                system_static: "system",
                instructions: "",
                head: &[],
                region: &rows,
                tail: None,
                instruction_update: None,
                recall: None,
                tools: &tools,
                role_prompt: COMPACTION_SYSTEM,
                instruction: summary_prompt_for_rows(&rows),
                reasoning_effort: None,
            },
            "session-1",
        );
        let before = serde_json::to_string(&request).expect("serialize request");
        assert!(
            before.contains(&output),
            "the prefixed request starts with the full tool output"
        );

        let mut ladder = OverflowLadder::new(request.max_tokens, SummaryShape::Prefixed);
        assert!(
            ladder.elide(&mut request, "local_admission"),
            "the overflow ladder can fall back by eliding tool outputs"
        );
        let after = serde_json::to_string(&request).expect("serialize request");
        assert!(
            !after.contains(&output),
            "the elision fallback removes the long tool output"
        );
        assert!(
            request.messages.iter().any(|message| matches!(
                message,
                ChatMessage::Tool { content, .. } if content == fold_input::ELIDED_TOOL_OUTPUT
            )),
            "the elision fallback replaces it with the fixed marker"
        );
        assert!(
            !ladder.elide(&mut request, "local_admission"),
            "the ladder elides only once"
        );
    }

    #[test]
    fn pressure_fold_triggers_at_the_soft_band() {
        let budget = fold_budget();
        assert_eq!(budget.soft_pct, 68.0, "70% config derives a 68% soft band");
        assert_eq!(
            fold_decision(FoldTrigger::Pressure, &budget, false, 0, 10, false, None),
            FoldDecision::SkipUnderThreshold,
            "no reported usage means no automatic fold"
        );
        assert_eq!(
            fold_decision(
                FoldTrigger::Pressure,
                &budget,
                false,
                0,
                10,
                false,
                Some(67.9)
            ),
            FoldDecision::SkipUnderThreshold,
            "just below the soft band the fold waits"
        );
        assert_eq!(
            fold_decision(
                FoldTrigger::Pressure,
                &budget,
                false,
                0,
                10,
                false,
                Some(68.0)
            ),
            FoldDecision::Fold,
            "usage at the soft band triggers the fold"
        );
    }

    #[test]
    fn budget_and_recovery_fold_without_usage() {
        let budget = fold_budget();
        assert_eq!(
            fold_decision(FoldTrigger::Budget, &budget, false, 0, 10, false, Some(1.0)),
            FoldDecision::Fold,
            "budget overflow folds regardless of low usage"
        );
        assert_eq!(
            fold_decision(
                FoldTrigger::Recovery,
                &budget,
                false,
                0,
                10,
                false,
                Some(1.0)
            ),
            FoldDecision::Fold,
            "recovery after a failed compaction folds regardless of low usage"
        );
    }

    #[test]
    fn stale_head_skips_pressure_but_falls_back_for_budget_and_recovery() {
        assert_eq!(
            head_coverage_gate(FoldTrigger::Pressure, 3, 5, 9),
            HeadCoverageGate::Skip,
            "a pressure fold stays opportunistic when the head lags the checkpoint"
        );
        assert_eq!(
            head_coverage_gate(FoldTrigger::Budget, 3, 5, 9),
            HeadCoverageGate::Template,
            "budget overflow falls through to template when the head lags a newer checkpoint"
        );
        assert_eq!(
            head_coverage_gate(FoldTrigger::Recovery, 3, 5, 9),
            HeadCoverageGate::Template,
            "recovery falls through to template when the head lags a newer checkpoint"
        );
        assert_eq!(
            head_coverage_gate(FoldTrigger::Budget, 8, 5, 9),
            HeadCoverageGate::Cut,
            "a head that advanced past the checkpoint still cuts"
        );
        assert_eq!(
            head_coverage_gate(FoldTrigger::Budget, 3, 5, 5),
            HeadCoverageGate::Skip,
            "no rows past the checkpoint means nothing to template-fold"
        );
    }

    #[test]
    fn over_budget_cut_skips_pressure_and_templates_budget_and_recovery_from_coverage() {
        assert_eq!(
            cut_declined_fallback(FoldTrigger::Pressure, 8),
            CutFallback::Skip,
            "a pressure fold stays opportunistic when the post-cut tail exceeds the recent budget"
        );
        assert_eq!(
            cut_declined_fallback(FoldTrigger::Budget, 8),
            CutFallback::Template { start: 9 },
            "budget overflow templates after the head's coverage, not the old checkpoint"
        );
        assert_eq!(
            cut_declined_fallback(FoldTrigger::Recovery, 8),
            CutFallback::Template { start: 9 },
            "recovery templates after the head's coverage, not the old checkpoint"
        );
    }

    #[tokio::test]
    async fn waiting_overflow_resumes_when_the_fold_releases() {
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let done = std::sync::Arc::new(tokio::sync::Notify::new());
        let token = CancellationToken::new();
        let waiter = tokio::spawn({
            let flag = std::sync::Arc::clone(&flag);
            let done = std::sync::Arc::clone(&done);
            let token = token.clone();
            async move { wait_for_fold_slot(&flag, &done, &token).await }
        });
        tokio::task::yield_now().await;
        assert!(
            !waiter.is_finished(),
            "an overflow waits for the running fold instead of failing closed"
        );
        // The running fold releases the slot and wakes the waiter.
        flag.store(false, std::sync::atomic::Ordering::Release);
        done.notify_one();
        assert_eq!(
            waiter.await.expect("waiter task"),
            BudgetFold::Waited,
            "the wait ends once the slot is free"
        );
    }

    #[tokio::test]
    async fn a_stale_release_permit_does_not_skip_a_running_fold() {
        let flag = std::sync::atomic::AtomicBool::new(true);
        let done = tokio::sync::Notify::new();
        let token = CancellationToken::new();
        // A fold that ended before this wait left a stored permit behind.
        done.notify_one();
        let wait = wait_for_fold_slot(&flag, &done, &token);
        tokio::pin!(wait);
        tokio::select! {
            result = &mut wait => panic!("the wait returned while the fold still ran: {result:?}"),
            () = tokio::task::yield_now() => {}
        }
        flag.store(false, std::sync::atomic::Ordering::Release);
        done.notify_one();
        assert_eq!(
            wait.as_mut().await,
            BudgetFold::Waited,
            "only a free slot ends the wait"
        );
    }

    #[tokio::test]
    async fn cancelled_overflow_stops_waiting() {
        let flag = std::sync::atomic::AtomicBool::new(true);
        let done = tokio::sync::Notify::new();
        let token = CancellationToken::new();
        token.cancel();
        assert_eq!(
            wait_for_fold_slot(&flag, &done, &token).await,
            BudgetFold::Cancelled,
            "cancellation wins over the wait"
        );
        assert!(
            flag.load(std::sync::atomic::Ordering::Acquire),
            "waiting must leave the running fold's slot alone"
        );
    }

    #[test]
    fn waited_overflow_reports_the_fold_it_waited_for() {
        let message = overflow_failure_message(BudgetFold::Waited, "context limit exceeded");
        assert!(
            message.contains("already in flight finished"),
            "the status names the fold this turn waited for: {message}"
        );
        assert!(
            message.contains("refusing another fold"),
            "the turn still refuses a second fold: {message}"
        );
        assert!(
            message.contains("/compact manually"),
            "the user gets a manual recovery path: {message}"
        );
        assert!(
            message.contains("context limit exceeded"),
            "the original error stays in the message: {message}"
        );
    }

    #[test]
    fn summarization_request_replaces_media() {
        let model = test_model();
        let rows = [media_row()];
        let transcript = super::super::step::build_chat_messages("", "", &[], &rows);
        let image_url = "data:image/png;base64,do-not-copy-me";

        let request = summarization_request(&model, &transcript);
        let wire = serde_json::to_string(&request).expect("serialize request");
        assert!(
            !wire.contains("image_url"),
            "no image part may reach the compaction request: {wire}"
        );
        assert!(
            !wire.contains(image_url),
            "the original image data must not be copied: {wire}"
        );
        assert!(
            wire.contains(IMAGE_PLACEHOLDER),
            "the image becomes a text placeholder: {wire}"
        );
        assert!(
            wire.contains("keep this text"),
            "text parts are preserved: {wire}"
        );
        assert!(
            request.messages.iter().all(|message| {
                !matches!(message, ChatMessage::User { content: UserContent::Parts(parts) }
                    if parts.iter().any(|part| matches!(part, UserPart::Image { .. })))
            }),
            "the request has no image parts"
        );
        let bill = crate::runner::request_budget::measure(&request, 1.0).expect("measure request");
        assert!(
            !bill.unsupported_media,
            "compaction requests must not carry unsupported media"
        );
    }

    #[test]
    fn clamp_summary_keeps_a_summary_that_fits() {
        let count = crate::mctx::tokens::counter_fn(1.0);
        let summary = "## Objective\n- ship the cut\n";
        assert_eq!(
            clamp_summary(summary.to_owned(), 40, &count),
            summary,
            "a summary inside the budget is returned verbatim"
        );
    }

    #[test]
    fn clamp_summary_drops_whole_trailing_sections() {
        let count = crate::mctx::tokens::counter_fn(1.0);
        let summary = "## Objective\n- ship the cut\n## Requirements\n- keep the wire unchanged\n## Decisions\n- no new config\n";
        let budget_tokens = 20;
        let clamped = clamp_summary(summary.to_owned(), budget_tokens, &count);
        assert!(
            count(&clamped) <= budget_tokens,
            "clamped summary of {} tokens exceeds the {budget_tokens}-token budget: {clamped}",
            count(&clamped)
        );
        let body = clamped
            .strip_suffix(TRUNCATION_MARKER)
            .unwrap_or_else(|| panic!("a clamped summary says so: {clamped}"));
        assert!(
            summary.starts_with(body),
            "clamping only drops a trailing suffix, never rewrites the kept text: {clamped}"
        );
        assert!(
            summary[body.len()..].starts_with('\n'),
            "the cut lands on a line boundary, never mid-line: {clamped}"
        );
        assert!(
            body.starts_with("## Objective"),
            "the sections the next agent needs most are the ones that survive: {clamped}"
        );
    }

    #[test]
    fn flat_summary_prepare_drops_media_before_admission() {
        let model = test_model();
        let rows = [media_row()];
        let tools = std::sync::Arc::new(Vec::new());
        let mut request = prefixed_request(PrefixRequest {
            model: &model,
            system_static: "",
            instructions: "",
            head: &[],
            region: &rows,
            tail: None,
            instruction_update: None,
            recall: None,
            tools: &tools,
            role_prompt: COMPACTION_SYSTEM,
            instruction: SUMMARY_PROMPT,
            reasoning_effort: None,
        });
        let image_url = "data:image/png;base64,do-not-copy-me";

        let before =
            crate::runner::request_budget::measure(&request, 1.0).expect("measure request");
        assert!(
            before.unsupported_media,
            "the cache-safe builder really produced a media-bearing request"
        );

        // The single helper `summarized_reply` invokes before `stream_until_fits`.
        prepare_first_attempt(&mut request, SummaryShape::Flat);

        let wire = serde_json::to_string(&request).expect("serialize request");
        assert!(
            !wire.contains("image_url"),
            "no image part may reach admission: {wire}"
        );
        assert!(
            !wire.contains(image_url),
            "the original image data must not be copied: {wire}"
        );
        assert!(
            wire.contains(IMAGE_PLACEHOLDER),
            "the image becomes a text placeholder: {wire}"
        );
        assert!(
            wire.contains("keep this text"),
            "text parts are preserved: {wire}"
        );
        assert!(
            request.messages.iter().all(|message| {
                !matches!(message, ChatMessage::User { content: UserContent::Parts(parts) }
                    if parts.iter().any(|part| matches!(part, UserPart::Image { .. })))
            }),
            "no image part survives before admission"
        );
        let after = crate::runner::request_budget::measure(&request, 1.0).expect("measure request");
        assert!(
            !after.unsupported_media,
            "the admitted request has no unsupported media"
        );
    }

    fn completed_tool_row(id: &str, call_id: &str, output: String) -> Message {
        Message::Assistant(Box::new(AssistantMessage {
            id: id.to_owned(),
            metadata: None,
            time: AssistantTime {
                created: 0,
                streamed: None,
                completed: None,
            },
            agent: "apex".to_owned(),
            model: test_model(),
            content: vec![AssistantContent::Tool {
                id: call_id.to_owned(),
                name: "read".to_owned(),
                executed: None,
                provider_state: None,
                provider_result_state: None,
                state: Box::new(ToolState::Completed {
                    input: Record::new(),
                    content: vec![Content::Text { text: output }],
                    metadata: None,
                }),
                time: ToolTime {
                    created: 0,
                    ran: None,
                    completed: None,
                },
            }],
            snapshot: None,
            finish: None,
            raw_finish: None,
            provider_state: None,
            cost: None,
            tokens: None,
            error: None,
            retry: None,
        }))
    }

    fn executed_tool_row() -> Message {
        Message::Assistant(Box::new(AssistantMessage {
            id: "assistant-executed".to_owned(),
            metadata: None,
            time: AssistantTime {
                created: 0,
                streamed: None,
                completed: None,
            },
            agent: "apex".to_owned(),
            model: test_model(),
            content: vec![AssistantContent::Tool {
                id: "call-executed".to_owned(),
                name: "read".to_owned(),
                executed: Some(true),
                provider_state: None,
                provider_result_state: None,
                state: Box::new(ToolState::Running {
                    input: Record::new(),
                    metadata: Record::new(),
                }),
                time: ToolTime {
                    created: 0,
                    ran: None,
                    completed: None,
                },
            }],
            snapshot: None,
            finish: None,
            raw_finish: None,
            provider_state: None,
            cost: None,
            tokens: None,
            error: None,
            retry: None,
        }))
    }

    #[tokio::test]
    async fn prefixed_relief_prefix_matches_live_across_unsettled_tool_cut() {
        let model = test_model();
        let system_static = "static system layer";
        let instructions = "frozen instruction baseline";
        let head: [Option<&str>; 2] = [None, None];
        let long = "x".repeat(32_750);
        let rows = vec![
            completed_tool_row("assistant-1", "call-1", long.clone()),
            executed_tool_row(),
            completed_tool_row("assistant-2", "call-2", long.clone()),
            completed_tool_row("assistant-3", "call-3", long.clone()),
            completed_tool_row("assistant-4", "call-4", long),
        ];
        let tools = Arc::new(Vec::new());
        let db = Db::open_in_memory().await.expect("in-memory database");
        let session = "session-relief-prefix";
        super::super::output_budget::activate_relief(&db, session)
            .await
            .expect("activate relief");

        let mut live_messages =
            super::super::step::build_chat_messages(system_static, instructions, &head, &rows);
        let mut summary = build_prefixed_summary_request(
            PrefixRequest {
                model: &model,
                system_static,
                instructions,
                head: &head,
                region: &rows,
                tail: None,
                instruction_update: None,
                recall: None,
                tools: &tools,
                role_prompt: COMPACTION_SYSTEM,
                instruction: summary_prompt_for_rows(&rows),
                reasoning_effort: None,
            },
            session,
        );
        assert!(
            summary.messages.iter().any(|message| matches!(
                message,
                ChatMessage::Tool { content, .. } if content.starts_with("[no result recorded")
            )),
            "fixture must trigger the pairing placeholder for the unanswered tool call"
        );
        super::super::output_budget::apply_relief_preview(&db, session, &mut summary.messages)
            .await
            .expect("relief preview");
        super::super::output_budget::apply_relief_commit(&db, session, &mut live_messages)
            .await
            .expect("relief commit");
        assert!(
            live_messages.iter().all(|message| !matches!(
                message,
                ChatMessage::Tool { content, .. }
                    if content == super::super::output_budget::AGGREGATE_MARKER
            )),
            "fixture keeps every real output within the Relief budget"
        );
        let live = ChatRequest::new(model.id.clone(), live_messages);
        assert_eq!(
            serde_json::to_vec(&summary.messages[..live.messages.len()])
                .expect("serialize summary prefix"),
            serde_json::to_vec(&live.messages).expect("serialize live messages"),
            "prefixed Relief prefix must match live even when pairing inserts a placeholder"
        );
    }
}
