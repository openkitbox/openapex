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
//! generation failures go to the log and overflow owner, not the transcript.
//! Other operational failures retain their `SessionSynthetic` notice.
//! Unlike MC's per-model firing budget, one historian deadline covers the
//! entire quiet summary; joining adds MC's minute of settlement margin.
//!
//! Afterwards history selection starts at the completed row (upstream
//! `SessionHistory` boundary), so later requests open with the checkpoint
//! user message instead of the compacted transcript.
//!
//! As in OpenCode's `buildPrompt(true)`, the previous checkpoint is input,
//! not a list of bullets to restore after the update. A quiet template fold
//! replaces only its stable prefix: `recent` protects pending prompts, while
//! everything newer stays raw. Only the strict cut serializes its entire tail.

mod segments;

use std::borrow::Cow;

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

use super::compression::{failure_description, fold_pressure};
use super::context_updates;
use super::drain::DrainCtx;
use super::fold_input;
use super::historian_trigger;
use super::instructions;
use super::resolve_selection;
use super::step::usage;
use super::step::usage::RequestKind;
use super::unknown_error;
use super::wire_prefix::WireLayout;
use crate::mctx::attachment_ref;
use crate::mctx::historian::{HISTORIAN_COMPLETION_TIMEOUT, PrefixRequest, prefixed_request};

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
pub(crate) const SUMMARY_PROMPT: &str = "You MUST summarize the conversation above into a structured summary that will be given to another agent to resume the work.\n\nOutput budget: the caller enforces a token budget on this reply and truncates it at a line boundary when it exceeds one. A summary shorter than the budget is correct: drop whole trailing sections (Relevant Files, Important Context) before shortening the ones that matter.\n\nSummarize only what the user and the assistant said and did. Leave out instructions and setup the assistant was given rather than told by the user: repository conventions, instruction files such as AGENTS.md, and environment details like the session ID. The next agent receives current versions of all of these separately.\n\nYou MUST use this format for your response (you may omit sections that aren't applicable). Do not include the <template> tags in your response.\n<template>\n## Objective\n- [one or two brief sentences describing what the user is trying to accomplish]\n\n## Requirements\n- [constraints, preferences, requirements, and scope boundaries stated by the user, or \"(none)\"]\n\n## Decisions\n- [decisions already made and why, or \"(none)\"]\n\n## Work State\nBreak the objective into smaller goals and report which are completed, which are being worked on, and which are blocked.\n### Completed\n- [goals that have been completed; otherwise \"(none)\"]\n\n### Active\n- [goals currently being worked on; otherwise \"(none)\"]\n\n### Blocked\n- [anything blocking progress, and why; otherwise \"(none)\"]\n\n## Next Move\n1. [ordered list of next actions, or \"(none)\"]\n\n## Relevant Files\nList the files and directories, other than the current working directory, that another agent would need to open to continue this work. Include at most 15, most important first. Do not list every file that was read or changed. Include paths outside the current working directory when relevant. If none, write \"(none)\".\n- `[file or directory path]`: [brief reason it matters]\n\n## Important Context\n- [facts the next agent cannot continue without and cannot easily find on its own; or \"(none)\"]\n</template>\n\nRules:\n- Keep each section concise. Use terse, single-line bullets, not prose paragraphs or nested lists.\n- Prefer short references over detailed restatement. It is fine to leave out information the next agent can recover from the code or the files listed above.\n- Preserve exact file paths, symbols, commands, error strings, URLs, and identifiers.\n- Preserve every `[attachment ref=...]` placeholder verbatim; do not drop, shorten, or invent these references.\n- Carry forward only user questions or requests that remain unanswered or require further action. Do not repeat ones that newer history has answered or resolved. Preserve exact wording when carrying one forward.\n- Preserve consequential workflow state, including whether changes are uncommitted, committed, pushed, under review, or merged.\n- Do not mention the summary process or that context was compacted.\n\nDo not continue the task or call tools.\n\nReturn only the structured summary in the requested format. Do not include a preamble, explanation, or other commentary.";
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
pub(crate) const UPDATE_PROMPT: &str = "Update the existing checkpoint in the conversation above into one consolidated summary.\n\nNewer history always takes precedence over the existing checkpoint. You may drop previous information: remove anything newer history contradicts, supersedes, resolves or makes stale, and remove anything that does not fit the output budget below. A checkpoint that is shorter than the previous one is correct whenever that is what the budget requires.\n\nIncorporate newer requirements, decisions, progress, and context. Reconcile Work State and Next Move: move completed work out of Active, remove resolved blockers and answered questions, and preserve unresolved or pending work.\n\nOutput budget: the caller gives every checkpoint request a token budget and truncates your reply at a line boundary when it exceeds that budget. Your response MUST fit within the budget the caller supplied. Dropping older detail to fit is the correct trade: keep the newest Objective, Work State and Next Move, and drop whole trailing sections (Relevant Files, Important Context) rather than shortening the sections that matter.\n\nReturn only the updated Markdown sections. Do not reproduce the `<conversation-checkpoint>`, `<summary>`, or `<recent-context>` wrapper tags from the previous checkpoint.\n\nSummarize only what the user and the assistant said and did. Leave out instructions and setup the assistant was given rather than told by the user: repository conventions, instruction files such as AGENTS.md, and environment details like the session ID. The next agent receives current versions of all of these separately.\n\nYou MUST use this format for your response (you may omit sections that aren't applicable). Do not include the <template> tags in your response.\n<template>\n## Objective\n- [one or two brief sentences describing what the user is trying to accomplish]\n\n## Requirements\n- [constraints, preferences, requirements, and scope boundaries stated by the user, or \"(none)\"]\n\n## Decisions\n- [decisions already made and why, or \"(none)\"]\n\n## Work State\nBreak the objective into smaller goals and report which are completed, which are being worked on, and which are blocked.\n### Completed\n- [goals that have been completed; otherwise \"(none)\"]\n\n### Active\n- [goals currently being worked on; otherwise \"(none)\"]\n\n### Blocked\n- [anything blocking progress, and why; otherwise \"(none)\"]\n\n## Next Move\n1. [ordered list of next actions, or \"(none)\"]\n\n## Relevant Files\nList the files and directories, other than the current working directory, that another agent would need to open to continue this work. Include at most 15, most important first. Do not list every file that was read or changed. Include paths outside the current working directory when relevant. If none, write \"(none)\".\n- `[file or directory path]`: [brief reason it matters]\n\n## Important Context\n- [facts the next agent cannot continue without and cannot easily find on its own; or \"(none)\"]\n</template>\n\nRules:\n- Keep each section concise. Use terse, single-line bullets, not prose paragraphs or nested lists.\n- Prefer short references over detailed restatement. It is fine to leave out information the next agent can recover from the code or the files listed above.\n- Preserve exact file paths, symbols, commands, error strings, URLs, and identifiers.\n- Preserve every `[attachment ref=...]` placeholder verbatim; do not drop, shorten, or invent these references.\n- Carry forward only user questions or requests that remain unanswered or require further action. Do not repeat ones that newer history has answered or resolved. Preserve exact wording when carrying one forward.\n- Preserve consequential workflow state, including whether changes are uncommitted, committed, pushed, under review, or merged.\n- Do not mention the summary process or that context was compacted.\n\nDo not continue the task or call tools.\n\nReturn only the structured summary in the requested format. Do not include a preamble, explanation, or other commentary.";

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
/// `stream_admitted` can turn that local admission result into the
/// cache-busting media fallback before any provider call; it is not a provider
/// rejection.
#[derive(Debug, thiserror::Error)]
#[error("media input cannot be estimated")]
struct UnsupportedMedia;

/// Summary admission errors never carry provider bodies, endpoint URLs or
/// request text into session errors or the quiet fold's diagnostics.
#[derive(Debug, thiserror::Error)]
enum AdmissionFailure {
    #[error("model catalog refresh failed")]
    Refresh,
    #[error("model catalog refresh timed out")]
    Timeout,
    #[error("shared context capacity is unknown")]
    UnknownCapacity,
}

const CATALOG_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// `refresh_if_stale` is a no-op on a fresh snapshot. Otherwise join the
/// catalog's discovery slot; the limit includes both queue and network time.
async fn refresh_for_summary(
    catalog: &ox_llm::model_catalog::ModelCatalog,
    budget: std::time::Duration,
) -> Result<()> {
    tokio::time::timeout(budget, catalog.refresh_if_stale())
        .await
        .map_err(|_| AdmissionFailure::Timeout)?
        .map_err(|_| AdmissionFailure::Refresh)?;
    Ok(())
}

/// Apply admission and output reservation to the actual compaction request.
async fn apply_compaction_budget(
    catalog: &ox_llm::model_catalog::ModelCatalog,
    request: &mut ChatRequest,
    provider: &str,
    ladder: &mut OverflowLadder,
    ratio: f64,
    refresh_budget: std::time::Duration,
) -> anyhow::Result<()> {
    refresh_for_summary(catalog, refresh_budget).await?;
    let limits = catalog.runtime_limits_for(Some(provider), &request.model)?;
    admit(request, limits, ratio)?;
    if ladder.base_max_tokens.is_none() && ladder.shrink_step == 0 {
        ladder.base_max_tokens = request.max_tokens;
    }
    Ok(())
}

fn admit(
    request: &mut ChatRequest,
    limits: ox_llm::model_catalog::RuntimeLimits,
    ratio: f64,
) -> Result<()> {
    if limits.stale {
        return Err(AdmissionFailure::Refresh.into());
    }
    let window = limits.shared_context.tokens();
    if window.is_none() {
        return Err(AdmissionFailure::UnknownCapacity.into());
    }
    // Reserve the summary's reply before admission so the guarded input fits
    // *with* that reply. An existing cap from a previous rung is a requested
    // limit too: taking the minimum keeps the overflow ladder's shrink instead
    // of restoring the original reserve on every retry.
    let requested = request
        .max_tokens
        .into_iter()
        .chain(limits.output.known_cap())
        .min();
    if let Some(reserve) = summary_reserve(window, requested) {
        request.max_tokens = Some(reserve);
    }
    // Unlike a live turn we need the full reserved reply, not whatever
    // positive room is left. Measure after installing the cap (wire bytes).
    let bill = super::request_budget::measure(request, ratio)?;
    let output = super::request_budget::output(&bill, limits, request.max_tokens)?;
    if bill.unsupported_media {
        return Err(UnsupportedMedia.into());
    }
    if output != request.max_tokens {
        return Err(super::request_budget::NeedsCompaction("summary reserve does not fit").into());
    }
    Ok(())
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
/// removing media may admit it. Never copy the surrounding text or tool calls.
fn drop_media_before_admission(request: &mut ChatRequest) {
    for message in &mut request.messages {
        let ChatMessage::User {
            content: UserContent::Parts(parts),
        } = message
        else {
            continue;
        };
        for part in parts {
            if matches!(part, UserPart::Image { .. }) {
                *part = UserPart::Text {
                    text: IMAGE_PLACEHOLDER.to_owned(),
                };
            }
        }
    }
}

/// Build the summarization request: system prompt + transcript (no working
/// system prompt, no tools) + the summary instruction as the last user
/// turn. Upstream `summarize`: `prepared.request` + `Message.user(prompt)`.
fn summarization_request(model: &ModelRef, mut messages: Vec<ChatMessage>) -> ChatRequest {
    let prompt = summary_prompt_for(&messages);
    // Replace only the renderer's static layer. Historical system rows are
    // transcript data, not a second copy of the live instructions.
    if let Some(ChatMessage::System { content }) = messages.first_mut() {
        *content = COMPACTION_SYSTEM.to_owned();
    } else {
        messages.insert(0, ChatMessage::system(COMPACTION_SYSTEM));
    }
    messages.push(ChatMessage::user(prompt));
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

/// One real template section, not a list of headings or a clamp marker.
fn filled(summary: &str) -> bool {
    let mut section = false;
    for line in summary.lines().map(str::trim) {
        if line.starts_with("##") || line.starts_with("# ") {
            section = SUMMARY_PROMPT.lines().any(|heading| heading == line);
        } else if section && summary_content(line) {
            return true;
        }
    }
    false
}

fn summary_wrapper(tag: &str) -> bool {
    let name = tag.trim_matches('/').trim();
    [
        "template",
        "summary",
        "conversation-checkpoint",
        "recent-context",
    ]
    .iter()
    .any(|known| name.eq_ignore_ascii_case(known))
}

/// Peel only edge decorations for validation. Each step shortens the borrowed
/// slice; a dot inside a version or decimal is not a list delimiter.
fn summary_body(mut body: &str) -> &str {
    while let Some((rest, tag)) = body.strip_suffix('>').and_then(|s| s.rsplit_once('<'))
        && summary_wrapper(tag)
    {
        body = rest.trim_end();
    }
    loop {
        if let Some((tag, rest)) = body.strip_prefix('<').and_then(|s| s.split_once('>'))
            && summary_wrapper(tag)
        {
            body = rest.trim_start();
            continue;
        }
        let suffix = body.trim_start_matches(|c: char| c.is_ascii_digit());
        let item = if suffix.len() < body.len() {
            suffix.strip_prefix(['.', ')'])
        } else {
            body.strip_prefix(['-', '*', '+'])
        };
        if let Some(rest) = item
            && (rest.is_empty()
                || rest.starts_with(char::is_whitespace)
                || rest.starts_with(['<', '[', '(']))
        {
            body = rest.trim_start();
        } else {
            return body;
        }
    }
}

fn summary_content(line: &str) -> bool {
    let body = summary_body(line);
    if body == TRUNCATION_MARKER.trim()
        || body.starts_with("```")
        || body.starts_with("~~~")
        || !body.chars().any(char::is_alphanumeric)
    {
        return false;
    }
    let bare = body.trim_matches(['(', ')', '[', ']', '*', ' ']);
    if ["none", "n/a", "empty", "无", "暂无", "placeholder"]
        .iter()
        .any(|word| bare.eq_ignore_ascii_case(word))
    {
        return false;
    }
    ![SUMMARY_PROMPT, UPDATE_PROMPT].iter().any(|prompt| {
        prompt
            .lines()
            .any(|hint| hint == line || hint == body || hint.strip_prefix("- ") == Some(body))
    })
}

/// Stream one summarization request to completion, publishing
/// `compaction.delta` per fragment when `emit_deltas` (upstream `stream`).
/// The background fold passes `false`: `compaction.delta` is ephemeral —
/// broadcasting is its only existence — so its silence means not publishing
/// the deltas at all (plan D4: no compaction frame may reach the wire).
async fn stream_summary(
    sender: &SummarySender<'_>,
    request: &ChatRequest,
    emit_deltas: bool,
    wire: SummaryWire,
) -> std::result::Result<String, SessionError> {
    let ctx = sender.ctx;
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
    // Like checkpoint_slices, bound untrusted text before buffering it, using
    // the actual admitted reserve (including every overflow-ladder shrink).
    let max_bytes = if !sender.quiet {
        None
    } else {
        Some(
            request
                .max_tokens
                .and_then(|tokens| usize::try_from(tokens).ok())
                .and_then(|tokens| tokens.checked_mul(16))
                .ok_or_else(|| unknown_error("Invalid summary output reserve"))?,
        )
    };
    let completion = crate::completion::collect_with_limit(
        &ctx.chat,
        request,
        Some(sender.provider),
        max_bytes,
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
        let provider = error.downcast_ref::<ox_llm::error::ChatError>();
        let kind = if provider.is_some_and(super::provider_error::is_overflow_error) {
            "compaction.overflow"
        } else if sender.quiet && error.is::<crate::completion::OutputByteLimit>() {
            "compaction.output-limit"
        } else if sender.quiet && provider.is_some() {
            "compaction.provider"
        } else {
            "compaction.failed"
        };
        if !sender.quiet {
            failure(kind, format!("compaction completion failed: {error:#}"))
        } else {
            // The provider's body and even its finish reason are untrusted.
            failure(kind, "Hidden compaction completion failed".into())
        }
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
        biased;
        () = token.cancelled() => Err(interrupted()),
        run = summarize(ctx, &model, &session_model) => run,
    };
    let outcome = publish_outcome(ctx, reason, input_id, model, budget, run, token).await;
    if should_recover(&outcome, token) {
        // The running row is settled by `publish_outcome` before this point,
        // so a recovery fold can land a quiet checkpoint without racing the
        // failed lifecycle. The low usage that blocked the blocking path is
        // exactly why the recovery fold must bypass the usage gate.
        spawn_recovery_fold(ctx, token);
    }
    outcome
}

fn interrupted() -> SessionError {
    SessionError {
        kind: "compaction.interrupted".to_owned(),
        message: "Compaction was interrupted".to_owned(),
        status: None,
        response: None,
    }
}

fn should_recover(outcome: &Result<String, SessionError>, cancel: &CancellationToken) -> bool {
    !cancel.is_cancelled()
        && outcome
            .as_ref()
            .is_err_and(|error| error.kind != "compaction.interrupted")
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
    let run = SummaryRun::new(SummarySender {
        ctx,
        provider: &model.provider_id,
        quiet: false,
    });
    // Preview the head using the same fresh limits as the send path.
    refresh_for_summary(&ctx.model_catalog, CATALOG_WAIT)
        .await
        .map_err(admission_error)?;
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
        let context_update = context_updates::preview(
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
        bounded_reply(
            request,
            SummaryWire {
                kind: RequestKind::CompactionPrefixed,
                layout,
            },
            true,
            &run,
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
        bounded_reply(
            request,
            SummaryWire {
                kind: RequestKind::CompactionFlat,
                layout,
            },
            true,
            &run,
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

impl SummaryWire {
    fn flat(request: &ChatRequest) -> Self {
        Self {
            kind: RequestKind::CompactionFlat,
            layout: WireLayout::flat_hidden(request.messages.len()),
        }
    }
}

/// One allowance covers every chunk, merge, admission probe and re-ask.
struct SummaryRun<A> {
    sender: A,
    remaining: std::sync::atomic::AtomicUsize,
}

impl<A: AskSummary> SummaryRun<A> {
    fn new(sender: A) -> Self {
        Self {
            sender,
            remaining: MAX_SUMMARY_ATTEMPTS.into(),
        }
    }

    async fn ask(
        &self,
        request: &mut ChatRequest,
        wire: SummaryWire,
        emit: bool,
    ) -> Result<String, SessionError> {
        let shape = if wire.kind == RequestKind::CompactionFlat {
            SummaryShape::Flat
        } else {
            SummaryShape::Prefixed
        };
        let mut ladder = OverflowLadder::new(request.max_tokens, shape);
        prepare_first_attempt(request, shape);
        let mut nudged = false;
        loop {
            // Both lanes borrow the same run. This ticket only counts attempts;
            // no other data is published by the counter.
            use std::sync::atomic::Ordering::Relaxed;
            self.remaining
                .try_update(Relaxed, Relaxed, |n| n.checked_sub(1))
                .map_err(|_| request_limit())?;
            match self.sender.ask(request, wire, emit, &mut ladder).await {
                Err(error) if error.kind == "compaction.overflow" && ladder.descend(request) => {
                    continue;
                }
                Err(error) => return Err(error),
                Ok(summary) if filled(&summary) => return Ok(summary),
                Ok(summary) if nudged => {
                    return Err(SessionError {
                        kind: "compaction.failed".to_owned(),
                        message: if summary.trim().is_empty() {
                            "Compaction produced no summary"
                        } else {
                            "Compaction summary did not match the required template"
                        }
                        .to_owned(),
                        status: None,
                        response: None,
                    });
                }
                Ok(_) => {
                    append_nudge(request);
                    nudged = true;
                }
            }
        }
    }
}

trait AskSummary: Sync {
    fn ask(
        &self,
        request: &mut ChatRequest,
        wire: SummaryWire,
        emit: bool,
        ladder: &mut OverflowLadder,
    ) -> impl Future<Output = Result<String, SessionError>> + Send;
}

struct SummarySender<'a> {
    ctx: &'a DrainCtx,
    provider: &'a str,
    // A blocking compaction can also suppress deltas for intermediate pieces.
    quiet: bool,
}

impl AskSummary for SummarySender<'_> {
    async fn ask(
        &self,
        request: &mut ChatRequest,
        wire: SummaryWire,
        emit: bool,
        ladder: &mut OverflowLadder,
    ) -> Result<String, SessionError> {
        stream_admitted(self, request, ladder, emit, wire).await
    }
}

const TOO_LARGE: &str = "compaction.capacity";
const MAX_SUMMARY_ATTEMPTS: usize = 512;
const MAX_REDUCTIONS: usize = 8;

fn request_limit() -> SessionError {
    summary_error(
        "compaction.request-limit",
        "Compaction exceeded its request limit",
    )
}

fn summary_error(kind: &str, message: &'static str) -> SessionError {
    SessionError {
        kind: kind.into(),
        message: message.into(),
        status: None,
        response: None,
    }
}

fn admission_error(error: anyhow::Error) -> SessionError {
    let (kind, message) = match error.downcast_ref::<AdmissionFailure>() {
        Some(AdmissionFailure::Refresh) => {
            ("compaction.catalog-refresh", "Model catalog refresh failed")
        }
        Some(AdmissionFailure::Timeout) => (
            "compaction.catalog-timeout",
            "Model catalog refresh timed out",
        ),
        Some(AdmissionFailure::UnknownCapacity) => (
            "compaction.unknown-capacity",
            "Shared context capacity is unknown",
        ),
        None if error.is::<UnsupportedMedia>() => {
            ("compaction.media", "Media input cannot be estimated")
        }
        None if recoverable_admission(&error) => (TOO_LARGE, "Compaction exceeds route capacity"),
        None => (
            "compaction.admission",
            "Compaction request was not admitted",
        ),
    };
    summary_error(kind, message)
}

/// Every candidate, including the original prefix and every merge, goes
/// through the same route-aware admission and provider retry path. No partial
/// reply escapes. Only a local capacity rejection opens a smaller request.
async fn bounded_reply(
    mut request: ChatRequest,
    wire: SummaryWire,
    emit: bool,
    ask: &SummaryRun<impl AskSummary>,
) -> Result<String, SessionError> {
    match ask.ask(&mut request, wire, emit).await {
        Err(error) if error.kind == TOO_LARGE => {}
        result => return result,
    }
    let mut body = take_body(&mut request, wire)?;
    if wire.kind != RequestKind::CompactionFlat {
        tracing::warn!("compaction prefix exceeds route capacity; falling back to flat input");
        fold_input::tighten_tool_outputs(&mut body);
        request.tools = Default::default();
        request.tool_choice = Default::default();
        set_body(&mut request, body);
        let flat = SummaryWire::flat(&request);
        match ask.ask(&mut request, flat, emit).await {
            Err(error) if error.kind == TOO_LARGE => body = take_body(&mut request, flat)?,
            result => return result,
        }
    }
    for _ in 0..MAX_REDUCTIONS {
        let input_len = fold_input::body_bytes(&body);
        let merged = reduce_body(&mut request, body, ask).await?;
        if merged.len() >= input_len {
            return Err(unknown_error("Compaction segments did not shrink"));
        }
        set_body(&mut request, vec![ChatMessage::user(merged)]);
        let flat = SummaryWire::flat(&request);
        match ask.ask(&mut request, flat, emit).await {
            Err(error) if error.kind == TOO_LARGE => body = take_body(&mut request, flat)?,
            result => return result,
        }
    }
    Err(unknown_error("Compaction exceeded its reduction limit"))
}

/// Preserve every transcript message, including head and tail. Only the
/// static live layers and hidden suffix are replaced on a flat fallback.
fn take_body(
    request: &mut ChatRequest,
    wire: SummaryWire,
) -> Result<Vec<ChatMessage>, SessionError> {
    let mut body = std::mem::take(&mut request.messages);
    if wire.layout.head_start >= wire.layout.prefix_end || wire.layout.prefix_end >= body.len() {
        return Err(unknown_error("Compaction has no smaller transcript"));
    }
    body.truncate(wire.layout.prefix_end);
    body.drain(..wire.layout.head_start);
    Ok(body)
}

fn set_body(request: &mut ChatRequest, mut body: Vec<ChatMessage>) {
    let prompt = summary_prompt_for(&body);
    body.insert(0, ChatMessage::system(COMPACTION_SYSTEM));
    body.push(ChatMessage::user(prompt));
    request.messages = body;
}

/// Depth-first traversal keeps pending messages owned once, not a collection
/// of built requests. Do not retry the rejected body as its own segment.
async fn reduce_body(
    request: &mut ChatRequest,
    mut body: Vec<ChatMessage>,
    ask: &SummaryRun<impl AskSummary>,
) -> Result<String, SessionError> {
    let mut pending = Vec::new();
    let mut summaries = String::new();
    loop {
        if let Some(right) = fold_input::split_body(&mut body) {
            pending.push(right);
            pending.push(body);
        } else if let Some(text) = fold_input::plain_text(&body) {
            let assistant = matches!(body.first(), Some(ChatMessage::Assistant { .. }));
            reduce_text(request, text, assistant, &mut summaries, ask).await?;
        } else if fold_input::elide_tool_outputs(&mut body) > 0 {
            tracing::warn!("oversized atomic tool turn: eliding large results for compaction");
            pending.push(body);
        } else {
            return Err(unknown_error(
                "Atomic compaction input cannot fit the model",
            ));
        }
        loop {
            let Some(next) = pending.pop() else {
                return Ok(summaries);
            };
            set_body(request, next);
            let wire = SummaryWire::flat(request);
            if !try_segment(request, wire, &mut summaries, ask).await? {
                body = take_body(request, wire)?;
                break;
            }
        }
    }
}

/// Borrow UTF-8 slices, owning only the current outbound piece. The first
/// successful size becomes a ceiling for the remaining text; escaping and
/// multibyte boundaries can still force further reductions.
async fn reduce_text(
    request: &mut ChatRequest,
    mut text: &str,
    assistant: bool,
    summaries: &mut String,
    ask: &SummaryRun<impl AskSummary>,
) -> Result<(), SessionError> {
    if text.chars().nth(1).is_none() {
        return Err(unknown_error("Compaction cannot split a single character"));
    }
    let mut size = text.len().div_ceil(2);
    while !text.is_empty() {
        let end = text.floor_char_boundary(size.min(text.len()));
        let end = if end == 0 {
            text.ceil_char_boundary(1)
        } else {
            end
        };
        let (piece, rest) = text.split_at(end);
        let message = if assistant {
            ChatMessage::assistant(piece)
        } else {
            ChatMessage::user(piece)
        };
        set_body(request, vec![message]);
        let wire = SummaryWire::flat(request);
        if try_segment(request, wire, summaries, ask).await? {
            text = rest;
        } else if piece.chars().nth(1).is_none() {
            return Err(unknown_error(
                "Compaction fixed overhead leaves no room for text",
            ));
        } else {
            size = end / 2;
        }
    }
    Ok(())
}

async fn try_segment(
    request: &mut ChatRequest,
    wire: SummaryWire,
    summaries: &mut String,
    ask: &SummaryRun<impl AskSummary>,
) -> Result<bool, SessionError> {
    match ask.ask(request, wire, false).await {
        Ok(summary) => {
            if !summaries.is_empty() {
                summaries.push_str("\n\n");
            }
            summaries.push_str(&summary);
            Ok(true)
        }
        Err(error) if error.kind == TOO_LARGE => Ok(false),
        Err(error) => Err(error),
    }
}

/// Only local capacity errors can be fixed by repartitioning the body.
fn recoverable_admission(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<super::request_budget::NeedsCompaction>()
        .is_some_and(|super::request_budget::NeedsCompaction(reason)| {
            matches!(
                *reason,
                "input limit exceeded" | "no positive output room" | "summary reserve does not fit"
            )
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
    /// A smaller body may fit. Keep all tools until we isolate a single unit.
    Split,
    /// Return the admission error.
    Fail,
}

/// Decide the fallback for a failed compaction admission. A prefixed request
/// reproduces the live prefix, so media stripping is a warned cache-busting
/// fallback and wins over tool-output elision in two local cases: the
/// hidden-completion media guard fires (`UnsupportedMedia`), or a recoverable
/// admission failure (`NeedsCompaction`) hits a media-bearing request and
/// removing media may admit it. Flat requests already stripped media before
/// admission and can split immediately on a capacity error.
fn admission_recovery(
    shape: SummaryShape,
    error: &anyhow::Error,
    has_media: bool,
    media_fallback: bool,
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
    if recoverable {
        return AdmissionRecovery::Split;
    }
    AdmissionRecovery::Fail
}

async fn stream_admitted(
    sender: &SummarySender<'_>,
    request: &mut ChatRequest,
    ladder: &mut OverflowLadder,
    emit_deltas: bool,
    wire: SummaryWire,
) -> std::result::Result<String, SessionError> {
    let ctx = sender.ctx;
    let mut media_fallback = false;
    loop {
        let ratio = crate::mctx::calibration::ratio_for(
            &ctx.calibrations,
            &ctx.session_id,
            sender.provider,
            &request.model,
        );
        if let Err(error) = apply_compaction_budget(
            &ctx.model_catalog,
            request,
            sender.provider,
            ladder,
            ratio,
            CATALOG_WAIT,
        )
        .await
        {
            match admission_recovery(
                ladder.shape,
                &error,
                request_has_media(request),
                media_fallback,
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
                AdmissionRecovery::Split | AdmissionRecovery::Fail => {
                    return Err(admission_error(error));
                }
            }
        }
        return stream_summary(sender, request, emit_deltas, wire).await;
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
    const SHRINK_LADDER: [u64; 3] = [70, 50, 35];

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
        while let Some(&percent) = Self::SHRINK_LADDER.get(self.shrink_step) {
            if self.shrink_step == Self::SHRINKS_BEFORE_ELISION
                && self.elide(request, "provider_overflow")
            {
                return true;
            }
            self.shrink_step += 1;
            if let (Some(base), Some(current)) = (self.base_max_tokens, request.max_tokens) {
                let next = (base.saturating_mul(percent) / 100).max(1);
                if next < current {
                    request.max_tokens = Some(next);
                    return true;
                }
            }
        }
        false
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
    let mut request = summarization_request(model, messages);
    request.set_routing_session_id(session_id);
    request
}

/// The global consolidation's summarization over its synthetic input region:
/// reuse the live system layers and tools with no head or tail, stream it,
/// re-ask once when the reply skipped the template. The background fold has no
/// session-model snapshot, so this path has no same-model gate and does not
/// claim exact live-prefix alignment; it keeps the prefixed system/tools shape
/// only for cache reuse of those leading layers. Background calls stay silent.
async fn summarize_transcript(
    ctx: &DrainCtx,
    model: &ModelRef,
    rows: &[Message],
    run: &SummaryRun<SummarySender<'_>>,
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
            head: &[],
            region: rows,
            tail: None,
            instruction_update: None,
            recall: None,
            tools: &tools,
            role_prompt: COMPACTION_SYSTEM,
            instruction: summary_prompt_for_rows(rows),
            reasoning_effort: model.variant.as_deref(),
        },
        &ctx.session_id,
    );
    let layout = prefixed_wire_layout(&request, instructions.as_ref(), &[], None);
    bounded_reply(
        request,
        SummaryWire {
            kind: RequestKind::CompactionGlobal,
            layout,
        },
        false,
        run,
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
    use std::fmt::Write as _;
    let mut input = String::new();
    for (start, end, summary) in segments {
        if !input.is_empty() {
            input.push_str("\n\n");
        }
        writeln!(input, "[seq {start}..{end}]").expect("writing to a String cannot fail");
        input.push_str(summary);
    }
    input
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
    rows: Vec<(i64, serde_json::Value)>,
    count_tokens: &(impl Fn(&str) -> usize + Sync),
) -> std::result::Result<String, SessionError> {
    let run = SummaryRun::new(SummarySender {
        ctx,
        provider: &model.provider_id,
        quiet: true,
    });
    let (input, segment_count) =
        match segments::summarize(&run, model, &ctx.session_id, rows, count_tokens).await? {
            segments::Output::Single(summary) => return Ok(summary),
            segments::Output::Consolidate { input, count } => (input, count),
        };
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
    let global = summarize_transcript(ctx, model, &region, &run).await?;
    // The consolidation is the checkpoint. The segment count is the one number
    // that says whether the fold's input range was right: an incremental fold
    // sees one or two segments, and a rising count means it is re-reading rows
    // an earlier fold already folded.
    tracing::debug!(
        session = %ctx.session_id,
        segments = segment_count,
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
/// `session.compaction.failed` to `failed`. A successful update is already
/// consolidated; only the session budget still applies.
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
    cancel: &CancellationToken,
) -> std::result::Result<String, SessionError> {
    let run = run.and_then(|summary| {
        let summary = budget.clamp(summary);
        filled(&summary)
            .then_some(summary)
            .ok_or_else(|| unknown_error("No summary content fits the fold budget"))
    });
    // Settle exactly once; never cancel the durable publication itself.
    let run = if cancel.is_cancelled() {
        Err(interrupted())
    } else {
        run
    };
    match run {
        Ok(summary) => {
            ctx.bus
                .publish(SessionEventData::CompactionEnded {
                    session_id: ctx.session_id.clone(),
                    reason,
                    model: Some(model),
                    provider_state: Some(responses_compaction_marker()),
                    provider_context: None,
                    text: summary.clone(),
                    recent: String::new(),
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
const RECENT_KEEP_TOKENS: usize = 15_000;

/// Upstream `TOOL_OUTPUT_MAX_CHARS` (recent-text.ts): one tool result's
/// verbatim cap inside the recent part.
const RECENT_TOOL_OUTPUT_MAX_CHARS: usize = 1_250;

/// An admitted step has already crossed the threshold, possibly on its
/// estimate alone. A turn-end check has only a fresh provider report.
#[derive(Debug)]
enum FoldTrigger {
    Admitted {
        model: ModelRef,
        floor: i64,
        checkpoint: Option<String>,
        pressure: i64,
    },
    TurnEnd,
    Recovery,
    Budget(ModelRef),
}

/// A fold can complete after request assembly but before the next claim.
/// Compare only checkpoints visible above that request's frozen floor.
fn same_boundary(
    floor: i64,
    expected: Option<&str>,
    checkpoint: i64,
    current: Option<&str>,
) -> bool {
    expected == current.filter(|_| checkpoint > floor)
}

#[test]
fn fold_eighty_rechecks_the_boundary_after_claiming_the_slot() {
    assert!(same_boundary(0, None, -1, None));
    assert!(same_boundary(8, None, 8, Some("covered")));
    assert!(same_boundary(8, Some("live"), 9, Some("live")));
    assert!(!same_boundary(8, None, 9, Some("new")));
    assert!(!same_boundary(8, Some("old"), 10, Some("new")));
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

/// The summary request has no lossless representation of attachments. Stop
/// at the first such row even if its turn has already ended. Tool size alone
/// is not a barrier: the summary input has its own bounded tool renderer.
pub(super) fn representable(row: &serde_json::Value) -> bool {
    match row["type"].as_str() {
        Some("user") => plain_user_text(row).is_some(),
        Some("assistant") => row["content"].as_array().is_some_and(|parts| {
            parts
                .iter()
                .all(|part| part["type"] != "tool" || text_only_tool(part))
        }),
        _ => true,
    }
}

/// The quiet template fold summarizes attachment rows by replacing payloads
/// with stable placeholders. Strict cut and historian archive keep the
/// stricter [`representable`] boundary.
pub(super) fn fold_representable(row: &serde_json::Value) -> bool {
    match row["type"].as_str() {
        Some("user") => attachment_ref::user_row_text_with_placeholders(row).is_some(),
        Some("assistant") => row["content"].as_array().is_some_and(|parts| {
            parts
                .iter()
                .all(|part| part["type"] != "tool" || foldable_tool(part))
        }),
        _ => true,
    }
}

fn foldable_tool(part: &serde_json::Value) -> bool {
    let state = &part["state"];
    match state["status"].as_str() {
        Some("completed") => state["content"].as_array().is_some_and(|items| {
            items.iter().all(|item| {
                (item["type"] == "text" && item["text"].is_string()) || item["type"] == "file"
            })
        }),
        Some("error") => state["error"]["message"].is_string() && state["content"].is_null(),
        _ => false,
    }
}

/// A user with attachments cannot be represented just by its typed text.
fn plain_user_text(row: &serde_json::Value) -> Option<&str> {
    for field in ["files", "skills", "agents"] {
        if let Some(value) = row.get(field).filter(|value| !value.is_null())
            && !value.as_array()?.is_empty()
        {
            return None;
        }
    }
    row.get("text")?.as_str()
}

/// A busy period can chain queued turns before idle. Tool calls, length
/// continuations and failed attempts followed by recovery are not answers.
fn active_start(rows: &[(i64, serde_json::Value)]) -> usize {
    rows.iter()
        .rposition(|(_, row)| match row["type"].as_str() {
            Some("idle") => true,
            Some("assistant") => match row["finish"].as_str() {
                Some("stop" | "content-filter" | "unknown") => true,
                Some("length" | "tool-calls" | "error") => {
                    row["providerState"][super::step::FINAL_STEP_KEY] == true
                }
                _ => false,
            },
            _ => false,
        })
        .map_or(0, |i| i + 1)
}

/// `recent` can include history from before the last idle. Carry only its
/// active suffix across another fold. Record the byte boundary alongside the
/// existing checkpoint marker, never infer it from untrusted role labels.
const PENDING_START: &str = "ox.fold.pending-start.v1";

/// No offset is known for legacy text. Preserve just the evidence that a
/// continuation was absorbed; it cannot be recovered from the rendered text.
const LEGACY_CONTINUATION: &str = "ox.fold.legacy-continuation.v1";

#[derive(Debug, Clone, Copy)]
enum PendingBoundary {
    Known(usize),
    Legacy,
    LegacyContinuation,
}

impl PendingBoundary {
    /// A direct user retires legacy text. After an unfinished step it
    /// may be a steer: neither reviving old grants nor dropping limits is safe.
    fn carry(
        mut self,
        active: &[(i64, serde_json::Value)],
    ) -> Result<Option<Self>, SummaryFailure> {
        if matches!(self, Self::Known(_)) {
            return Ok(Some(self));
        }
        for (_, row) in active {
            match row["type"].as_str() {
                Some("assistant") => self = Self::LegacyContinuation,
                Some("user") if matches!(self, Self::LegacyContinuation) => {
                    return Err(SummaryFailure("ambiguous legacy pending user boundary"));
                }
                Some("user") => return Ok(None),
                _ => {}
            }
        }
        Ok(Some(self))
    }
}

#[derive(Debug)]
struct Recent {
    text: String,
    boundary: PendingBoundary,
}

impl Recent {
    fn marker(&self) -> Record {
        let mut marker = responses_compaction_marker();
        match self.boundary {
            PendingBoundary::Known(start) if !self.text.is_empty() => {
                marker.insert(PENDING_START.into(), start.into());
            }
            PendingBoundary::LegacyContinuation => {
                marker.insert(LEGACY_CONTINUATION.into(), true.into());
            }
            PendingBoundary::Legacy | PendingBoundary::Known(_) => {}
        }
        marker
    }
}

/// A synthetic prompt is consumed by a reply, not by another steer in
/// the same drain. Keep the batch raw rather than turning a one-step
/// continuation into a standing instruction in pending user text.
fn pending_synthetic(rows: &[(i64, serde_json::Value)]) -> Option<usize> {
    let mut pending = None;
    for (index, (_, row)) in rows.iter().enumerate().rev() {
        if row["type"] == "idle"
            || (row["type"] == "assistant"
                && row["content"]
                    .as_array()
                    .is_some_and(|parts| !parts.is_empty()))
        {
            break;
        }
        if row["type"] == "synthetic"
            && context_updates::row_marker(row).is_none()
            && row["text"] != ""
        {
            pending = Some(index);
        }
    }
    pending
}

/// Unlike magic-context's last-prompt floor, a drain can deliver several
/// steers at once. Preserve every authored row of the unfinished turn, in
/// order, before moving the snapshot into the summarizer.
fn pending_recent(
    rows: &[(i64, serde_json::Value)],
    count_tokens: &dyn Fn(&str) -> usize,
) -> Result<Recent, SummaryFailure> {
    let active = &rows[active_start(rows)..];
    let mut text = String::new();
    let mut boundary = PendingBoundary::Known(0);
    let mut remaining = RECENT_KEEP_TOKENS;
    if let Some((_, checkpoint)) = active.first()
        && checkpoint["type"] == "compaction"
        && checkpoint["status"] == "completed"
    {
        let (pending, source) = checkpoint_pending(checkpoint)?;
        if let Some(carried) = source.carry(active)?
            && !pending.is_empty()
        {
            remaining = remaining
                .checked_sub(count_tokens(pending).saturating_add(1))
                .ok_or(SummaryFailure("pending user context exceeds recent budget"))?;
            text.push_str(pending);
            boundary = carried;
        }
    }
    for (_, row) in active {
        if row["type"] == "user" {
            remaining = append_user(
                &mut text,
                row,
                remaining,
                count_tokens,
                UserFilePolicy::Placeholders,
            )?;
        }
    }
    Ok(Recent { text, boundary })
}

fn checkpoint_pending(
    checkpoint: &serde_json::Value,
) -> Result<(&str, PendingBoundary), SummaryFailure> {
    let previous = checkpoint["recent"].as_str().unwrap_or_default();
    let state = &checkpoint["providerState"];
    let invalid = SummaryFailure("invalid pending user boundary");
    match (state.get(PENDING_START), state.get(LEGACY_CONTINUATION)) {
        (Some(offset), None) => {
            let pending = offset
                .as_u64()
                .and_then(|n| previous.get(usize::try_from(n).ok()?..))
                .ok_or(invalid)?;
            Ok((pending, PendingBoundary::Known(0)))
        }
        (None, None) if previous.is_empty() => Ok((previous, PendingBoundary::Known(0))),
        (None, None) => Ok((previous, PendingBoundary::Legacy)),
        (None, Some(flag)) if flag == true && !previous.is_empty() => {
            Ok((previous, PendingBoundary::LegacyContinuation))
        }
        _ => Err(invalid),
    }
}

/// How [`append_user`] renders `files` on a pending user row.
#[derive(Clone, Copy)]
enum UserFilePolicy {
    /// Strict cut: attachment rows cannot ride `recent`.
    Reject,
    /// Template fold: attachments ride as stable placeholders.
    Placeholders,
}

fn has_user_files(row: &serde_json::Value) -> bool {
    row.get("files")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|files| !files.is_empty())
}

/// Check borrowed text first, then bill the exact labeled line and separator.
/// The destination is discarded on failure; no excerpt can be published.
fn append_user(
    recent: &mut String,
    row: &serde_json::Value,
    remaining: usize,
    count_tokens: &dyn Fn(&str) -> usize,
    files: UserFilePolicy,
) -> Result<usize, SummaryFailure> {
    let text: Cow<'_, str> = match files {
        UserFilePolicy::Placeholders if has_user_files(row) => Cow::Owned(
            attachment_ref::user_row_text_with_placeholders(row)
                .ok_or(SummaryFailure("cannot preserve pending user attachments"))?,
        ),
        UserFilePolicy::Reject | UserFilePolicy::Placeholders => Cow::Borrowed(
            plain_user_text(row)
                .ok_or(SummaryFailure("cannot preserve pending user attachments"))?,
        ),
    };
    if text.is_empty() {
        return Ok(remaining);
    }
    const TOO_LONG: &str = "pending user input exceeds the verbatim recent budget";
    if count_tokens(&text) >= remaining {
        return Err(SummaryFailure(TOO_LONG));
    }
    if !recent.is_empty() {
        recent.push('\n');
    }
    let start = recent.len();
    recent.push_str("[User]: ");
    recent.push_str(&text);
    remaining
        .checked_sub(count_tokens(&recent[start..]).saturating_add(1))
        .ok_or(SummaryFailure(TOO_LONG))
}

/// One tail row as the recent, verbatim part of a checkpoint shows it
/// (upstream `messageToText`, recent-text.ts, over ox's row vocabulary).
/// Empty for rows the checkpoint part leaves out. Tool results here are
/// capped by the recent-text rule; the segment counter substitutes the
/// summary request's own bound so it counts what the wire actually sends.
fn recent_row_text(row: &serde_json::Value) -> Option<String> {
    match row.get("type")?.as_str()? {
        "user" => {
            plain_user_text(row)?;
        }
        "assistant" => {
            // Match step::context: a failed/interrupted turn replays its
            // reasoning as text, as does a turn with no other visible part.
            // Never copy private reasoning into the checkpoint to compensate.
            let mut visible = false;
            let mut reasoning = false;
            let mut interrupted = !row["error"].is_null();
            for part in row.get("content")?.as_array()? {
                match part.get("type")?.as_str()? {
                    "text" => visible |= !part["text"].as_str()?.is_empty(),
                    "reasoning" => {
                        reasoning |= !part["text"].as_str()?.is_empty();
                        interrupted |=
                            !part["time"].is_null() && part["time"]["completed"].is_null();
                    }
                    "tool" if text_only_tool(part) => visible = true,
                    _ => return None,
                }
            }
            if reasoning && (!visible || interrupted) {
                return None;
            }
        }
        "synthetic" => {
            row.get("text")?.as_str()?;
        }
        "idle" | "agent-switched" | "model-switched" | "location-switched" | "shell" => {}
        "compaction" if row["status"] == "failed" => {}
        _ => return None,
    }
    recent_row_text_with(row, |content| {
        let output = fold_input::limited_json(content, RECENT_TOOL_OUTPUT_MAX_CHARS * 4)?;
        (output.chars().nth(RECENT_TOOL_OUTPUT_MAX_CHARS).is_none()).then_some(output)
    })
}

fn text_only_tool(part: &serde_json::Value) -> bool {
    let state = &part["state"];
    match state["status"].as_str() {
        Some("completed") => state["content"].as_array().is_some_and(|items| {
            items
                .iter()
                .all(|item| item["type"] == "text" && item["text"].is_string())
        }),
        Some("error") => state["error"]["message"].is_string() && state["content"].is_null(),
        _ => false,
    }
}

fn recent_row_text_with(
    row: &serde_json::Value,
    render_output: impl Fn(&serde_json::Value) -> Option<String>,
) -> Option<String> {
    let kind = row.get("type").and_then(serde_json::Value::as_str);
    Some(match kind {
        Some("user") => {
            let text = row
                .get("text")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            format!("[User]: {text}")
        }
        Some("assistant") => {
            let mut parts: Vec<String> = Vec::new();
            let content = row.get("content")?.as_array()?;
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
                                let output = render_output(&part["state"]["content"])?;
                                parts.push(format!("[Tool result]: {output}"));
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
    })
}

#[test]
fn only_stable_text_can_ride_a_cut_or_enter_a_template() {
    use serde_json::json;
    for row in [
        json!({"type":"assistant","content":[{"type":"text","text":"partial"}],"time":{"created":1}}),
        json!({"type":"shell","status":"running"}),
        json!({"type":"user","text":"see photo","files":[{"url":"image"}]}),
        json!({"type":"assistant","time":{"completed":2},"content":[{"type":"tool","state":{"status":"completed","content":[{"type":"file"}]}}]}),
    ] {
        assert!(
            !ox_core::checkpoint_window::settled(&row) || !representable(&row),
            "unsafe prefix row: {row}"
        );
        assert!(
            head_recent(0, &[(1, row)], &str::len).is_none(),
            "strict cut cannot skip or replace a live row"
        );
    }
}

#[test]
fn fold_representable_accepts_attachment_rows_while_representable_does_not() {
    use serde_json::json;
    let user = json!({
        "id": "msg_user", "type": "user", "time": {"created": 1},
        "text": "see photo",
        "files": [{"name": "shot.png", "mime": "image/png", "data": "QUJDREVGRw==", "source": {"type": "inline"}}]
    });
    assert!(fold_representable(&user), "user files fold as placeholders");
    assert!(
        !representable(&user),
        "strict cut still rejects attachments"
    );
    for (field, attachment) in [
        ("skills", json!([{"id": "s", "name": "skill"}])),
        ("agents", json!([{"name": "agent"}])),
    ] {
        let mut row = user.clone();
        row[field] = attachment;
        assert!(!fold_representable(&row), "user {field} must stay rejected");
    }
    let completed = json!({
        "id": "msg_tool", "type": "assistant", "time": {"created": 2, "completed": 3},
        "content": [{
            "type": "tool", "id": "call_1", "name": "read", "time": {"created": 2},
            "state": {
                "status": "completed", "input": {"path": "a/b.png"},
                "content": [
                    {"type": "text", "text": "read image"},
                    {"type": "file", "uri": "data:image/png;base64,QUJDREVGRw==", "mime": "image/png", "name": "a/b.png"}
                ]
            }
        }]
    });
    assert!(fold_representable(&completed), "completed tool file folds");
    assert!(
        !representable(&completed),
        "strict tool boundary stays text-only"
    );
    for state in [
        json!({"status": "running", "input": {}}),
        json!({"status": "streaming", "input": "partial"}),
        json!({"status": "error", "error": {"message": "boom"}, "content": [{"type": "text", "text": "partial"}]}),
    ] {
        let mut row = completed.clone();
        row["content"][0]["state"] = state.clone();
        assert!(
            !fold_representable(&row),
            "unsettled or error-with-content tool row must stay rejected: {state}"
        );
    }
    let mut error_without_content = completed.clone();
    error_without_content["content"][0]["state"] =
        json!({"status": "error", "error": {"message": "boom"}});
    assert!(
        fold_representable(&error_without_content),
        "an error result without content remains foldable"
    );
}

#[test]
fn pending_recent_renders_user_files_with_placeholders() {
    use serde_json::json;
    let rows = [(
        1,
        json!({
            "id": "msg_user", "type": "user", "time": {"created": 1},
            "text": "see photo",
            "files": [{"name": "shot.png", "mime": "image/png", "data": "QUJDREVGRw==", "source": {"type": "inline"}}]
        }),
    )];
    let recent = pending_recent(&rows, &str::len).expect("user files must ride recent");
    assert_eq!(
        recent.text, "[User]: see photo\n[attachment ref=msg_user#files[0] shot.png (image/png)]",
        "pending user files must render as stable placeholders"
    );
    assert!(
        !recent.text.contains("QUJDREVGRw=="),
        "payload must not enter recent"
    );
}

#[test]
fn summary_prompts_preserve_attachment_placeholders() {
    for prompt in [SUMMARY_PROMPT, UPDATE_PROMPT] {
        assert!(
            prompt.contains("`[attachment ref=...]` placeholder verbatim"),
            "summary prompt must tell the model to preserve attachment refs"
        );
    }
}

#[tokio::test]
async fn read_prefix_folds_attachment_rows() {
    use serde_json::json;
    let db = Db::open_in_memory().await.expect("in-memory database");
    let conn = db.acquire().await.expect("connection pool");
    conn.execute(
        "INSERT INTO session_v2 (id, project_id, slug, directory, version, time_created, time_updated) VALUES ('s','p','s','/test','1',1,1)",
        (),
    )
    .await
    .expect("insert session row");
    let rows = [
        (
            "u",
            "user",
            1,
            json!({
                "time": {"created": 1}, "text": "see photo",
                "files": [{"name": "shot.png", "mime": "image/png", "data": "QUJDREVGRw==", "source": {"type": "inline"}}]
            }),
        ),
        (
            "a",
            "assistant",
            2,
            json!({
                "time": {"created": 2, "completed": 3}, "agent": "apex",
                "model": {"id": "m", "providerID": "p"},
                "content": [{
                    "type": "tool", "id": "call_1", "name": "read", "time": {"created": 2},
                    "state": {
                        "status": "completed", "input": {"path": "a/b.png"},
                        "content": [{"type": "file", "uri": "data:image/png;base64,QUJDREVGRw==", "mime": "image/png", "name": "a/b.png"}]
                    }
                }]
            }),
        ),
        (
            "s",
            "user",
            3,
            json!({
                "time": {"created": 4}, "text": "load skill",
                "skills": [{"id": "skill", "name": "skill"}]
            }),
        ),
    ];
    for (id, kind, seq, data) in rows {
        conn.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) VALUES (?1, 's', ?2, ?3, ?3, ?3, ?4)",
            (id, kind, seq, data.to_string()),
        )
        .await
        .expect("insert session_message row");
    }
    drop(conn);
    let (window, prefix) = CheckpointWindow::read_prefix(&db, "s", 0, 3, fold_representable)
        .await
        .expect("read prefix")
        .expect("attachment rows must enter the template prefix");
    assert_eq!(prefix.len(), 2, "the skills row stops the prefix");
    assert_eq!(
        window.range(),
        (0, 2),
        "the prefix covers both attachment rows"
    );
    assert!(
        CheckpointWindow::read_prefix(&db, "s", 0, 3, representable)
            .await
            .expect("read strict prefix")
            .is_none(),
        "the strict prefix predicate still rejects attachments"
    );
}

/// Carry every visible row or decline: partial tails are never published.
fn head_recent(
    covered: i64,
    tail: &[(i64, serde_json::Value)],
    count_tokens: &dyn Fn(&str) -> usize,
) -> Option<Recent> {
    let start = active_start(tail);
    if pending_synthetic(tail).is_some() {
        return None; // Only a prefix checkpoint can retain a raw tail.
    }
    let mut recent = String::new();
    let mut boundary = None;
    let mut remaining = RECENT_KEEP_TOKENS;
    for (index, (physical, row)) in tail.iter().enumerate() {
        if !ox_core::checkpoint_window::settled(row) {
            return None;
        }
        // A previous prefix may physically trail the head that already
        // represents it. Keep its bytes in the strict fingerprint, not recent.
        if row["type"] == "compaction"
            && row["status"] == "completed"
            && ox_core::checkpoint_window::covered_through(*physical, row).ok()? <= covered
        {
            continue;
        }
        // Flattening an update loses its marker. Let the baseline owner
        // deliver the snapshot once when it sees the cut on reload.
        if context_updates::row_marker(row).is_some() {
            continue;
        }
        if row["type"] == "user" {
            let before = recent.len();
            remaining = append_user(
                &mut recent,
                row,
                remaining,
                count_tokens,
                UserFilePolicy::Reject,
            )
            .ok()?;
            if index >= start && recent.len() > before {
                let offset = before + usize::from(before != 0);
                boundary.get_or_insert(PendingBoundary::Known(offset));
            }
            continue;
        }
        if row["type"] == "synthetic" && count_tokens(row["text"].as_str()?) > remaining {
            return None;
        }
        let text = recent_row_text(row)?;
        if text.is_empty() {
            continue;
        }
        remaining = remaining.checked_sub(count_tokens(&text).saturating_add(1))?;
        if !recent.is_empty() {
            recent.push('\n');
        }
        recent.push_str(&text);
    }
    Some(Recent {
        boundary: boundary.unwrap_or(PendingBoundary::Known(recent.len())),
        text: recent,
    })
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
        // This is a sizing hint, not the wire: charge a full tool allowance
        // plus marker for large JSON. Admission measures the actual head/tail.
        _ => recent_row_text_with(row, |output| {
            let cap = fold_input::SUMMARY_TOOL_OUTPUT_CAP_BYTES;
            Some(fold_input::limited_json(output, cap).unwrap_or_else(|| "x".repeat(cap + 128)))
        })
        .unwrap_or_default(),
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
    /// Archive only work left over from an earlier checkpoint, after the
    /// checkpoint slot is released. Never on a cut or overflow recovery.
    backlog: Option<Box<ArchiveBacklog>>,
    source: FoldSource,
    rows_before: i64,
    duration_ms: u128,
}

/// Where one fold's checkpoint summary came from (plan D6/D11) — the log's
/// only record of which path a fold took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FoldSource {
    /// The bounded digest of the published compartments at the head's
    /// coverage — zero completions, and no growing summary.
    Cut,
    /// The template summarization over the snapshot — the fail-open.
    Template,
}

/// The step passes a boundary, not its prompt or the large request bill.
pub(super) fn spawn_admitted_fold(
    ctx: &DrainCtx,
    model: &ModelRef,
    floor: i64,
    checkpoint: Option<&str>,
    pressure: i64,
) {
    spawn_fold(
        ctx,
        FoldTrigger::Admitted {
            model: model.clone(),
            floor,
            checkpoint: checkpoint.map(str::to_owned),
            pressure,
        },
        None,
    );
}

pub(super) fn spawn_turn_end_fold(ctx: &DrainCtx) {
    spawn_fold(ctx, FoldTrigger::TurnEnd, None);
}

/// Land a quiet checkpoint after a failed blocking compaction. The fold is
/// detached and single-flight for the same reason as the pressure path; the
/// caller's failed row is already settled before the fold reads its input, so
/// it falls inside the window rather than landing past it.
fn spawn_recovery_fold(ctx: &DrainCtx, cancel: &CancellationToken) {
    spawn_fold(ctx, FoldTrigger::Recovery, Some(cancel.clone()));
}

fn spawn_fold(ctx: &DrainCtx, trigger: FoldTrigger, cancel: Option<CancellationToken>) {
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
        let guard = FoldGuard {
            flag: &ctx.fold_in_flight,
            done: &ctx.fold_done,
        };
        let mut outcome = run_background_fold(&ctx, trigger, cancel.as_ref()).await;
        let backlog = match &mut outcome {
            Ok(Some(stats)) => stats.backlog.take(),
            _ => None,
        };
        let _ = log_background_fold(&ctx, outcome).await;
        drop(guard);
        if let Some(work) = backlog {
            historian_trigger::archive(
                &ctx,
                work.budget,
                work.floor,
                &work.session_model,
                historian_trigger::Archive::Backlog {
                    before: work.before,
                    pressure: work.pressure,
                },
            )
            .await;
        }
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
    WaitTimedOut,
    SummaryFailed(&'static str),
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
    budget: std::time::Duration,
) -> BudgetFold {
    let deadline = tokio::time::sleep(budget);
    tokio::pin!(deadline);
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
            biased;
            () = token.cancelled() => return BudgetFold::Cancelled,
            () = &mut deadline => return BudgetFold::WaitTimedOut,
            () = released => {}
        }
    }
}

/// A budget overflow folds silently: another fold in flight is waited out
/// (see [`wait_for_fold_slot`]); cancellation can abandon preparation but
/// cannot interrupt the checkpoint transaction.
pub(crate) async fn fold_for_budget(
    ctx: &DrainCtx,
    model: &ModelRef,
    token: &CancellationToken,
) -> BudgetFold {
    if token.is_cancelled() {
        return BudgetFold::Cancelled;
    }
    if !claim_fold_slot(&ctx.fold_in_flight) {
        tracing::debug!(name: "ox.fold.wait", session = %ctx.session_id, "waiting for in-flight fold before rebuilding request");
        // MC's completion_wait_budget gives the owner a minute to settle.
        // Here one deadline covers the whole model chain, not one per try.
        return wait_for_fold_slot(
            &ctx.fold_in_flight,
            &ctx.fold_done,
            token,
            HISTORIAN_COMPLETION_TIMEOUT + std::time::Duration::from_secs(60),
        )
        .await;
    }
    let guard = FoldGuard {
        flag: &ctx.fold_in_flight,
        done: &ctx.fold_done,
    };
    let result = run_background_fold(ctx, FoldTrigger::Budget(model.clone()), Some(token)).await;
    let outcome = log_background_fold(ctx, result).await;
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
        Err(error) if error.is::<FoldCancelled>() => BudgetFold::Cancelled,
        Err(error) => {
            // A bad provider or missing route may recur on every pressure
            // check. Report one safe reason to the log and overflow owner,
            // never append a synthetic row for each failed generation.
            if let Some(failure) = error.downcast_ref::<SummaryFailure>() {
                tracing::warn!(session = %ctx.session_id, error = %failure, "background fold failed");
                return BudgetFold::SummaryFailed(failure.0);
            }
            let message = "checkpoint preparation or publication failed";
            tracing::warn!(session = %ctx.session_id, error = message, "background fold failed");
            let notice = SessionEventData::SessionSynthetic {
                session_id: ctx.session_id.clone(),
                text: String::new(),
                description: Some(failure_description("fold", message)),
                metadata: None,
            };
            if ctx.bus.publish(notice).await.is_err() {
                tracing::warn!(
                    session = %ctx.session_id,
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
        BudgetFold::WaitTimedOut => {
            return format!(
                "context overflow persists after the relief tool-output view; timed out waiting for the in-flight fold, refusing another fold: {error}"
            );
        }
        BudgetFold::SummaryFailed(reason) => {
            return format!(
                "context overflow persists after quiet fold failed ({reason}) and the relief tool-output view; refusing another fold. Start a new session or run /compact manually: {error}"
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

#[derive(Debug)]
struct ArchiveBacklog {
    floor: i64,
    before: i64,
    pressure: i64,
    budget: Budget,
    session_model: ModelRef,
}

/// A complete candidate. Only preparation can be cancelled; once started,
/// the publication transaction must run to completion under the slot guard.
struct FoldDraft {
    model: ModelRef,
    summary: String,
    recent: Recent,
    window: CheckpointWindow,
    stats: FoldStats,
}

async fn run_background_fold(
    ctx: &DrainCtx,
    trigger: FoldTrigger,
    cancel: Option<&CancellationToken>,
) -> Result<Option<FoldStats>> {
    let prepare = prepare_fold(ctx, trigger);
    let candidate = if let Some(cancel) = cancel {
        tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(FoldCancelled.into()),
            result = prepare => result,
        }
    } else {
        prepare.await
    };
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(FoldCancelled.into());
    }
    let Some(draft) = candidate? else {
        return Ok(None);
    };
    let settled =
        settle_quiet_summary(ctx, draft.model, draft.summary, draft.recent, &draft.window).await?;
    Ok(settled.then_some(draft.stats))
}

#[derive(Debug, thiserror::Error)]
#[error("fold cancelled")]
struct FoldCancelled;

/// Pressure folds need a known session denominator. Recovery has no pressure
/// gate and still admits the actual summary route separately.
fn pressure_allows_fold(budget: &Budget, pressure: Option<i64>) -> Result<bool, SummaryFailure> {
    if pressure.is_none() {
        return Ok(true);
    }
    if budget.fold_threshold.is_none() {
        return Err(SummaryFailure("session input capacity is unknown"));
    }
    Ok(fold_pressure(budget, pressure, 0).is_some())
}

/// One checkpoint writer. Prefer a completion-free cut. With no usable cut,
/// summarize only the uncovered range, without waiting for the historian.
async fn prepare_fold(ctx: &DrainCtx, trigger: FoldTrigger) -> Result<Option<FoldDraft>> {
    let started_at = std::time::Instant::now();

    let latest = latest_seq(&ctx.db, &ctx.session_id).await?;
    let (checkpoint, id, archive_before) = {
        let conn = ctx.db.acquire().await?;
        match crate::mctx::budget::latest_checkpoint(&conn, &ctx.session_id).await? {
            Some(item) => {
                // The legacy fence excludes the checkpoint row itself. A
                // marked boundary names the final eligible raw row instead.
                let before = item.physical.min(item.covered.saturating_add(1));
                (item.covered, Some(item.id), before)
            }
            None => (-1, None, -1),
        }
    };
    if latest <= checkpoint
        || (!matches!(trigger, FoldTrigger::Recovery)
            && has_running_compaction(&ctx.db, &ctx.session_id).await?)
    {
        return Ok(None);
    }
    let floor = if ctx.config.magic_context.enabled {
        crate::mctx::cut::covered_through(&ctx.db, &ctx.session_id)
            .await?
            .filter(|floor| *floor <= latest)
            .unwrap_or(0)
    } else {
        0
    };
    let (session_model, pressure) = match trigger {
        FoldTrigger::Admitted {
            model,
            floor: observed,
            checkpoint: expected,
            pressure,
        } => {
            if !same_boundary(observed, expected.as_deref(), checkpoint, id.as_deref()) {
                return Ok(None);
            }
            (model, Some(pressure))
        }
        FoldTrigger::TurnEnd => {
            let Some(report) = crate::mctx::budget::live_report(
                &ctx.db,
                &ctx.session_id,
                floor,
                id.as_deref().map(|id| (checkpoint, id)),
            )
            .await?
            else {
                return Ok(None);
            };
            let Some(model) = report.model else {
                return Ok(None);
            };
            (model, Some(report.input))
        }
        FoldTrigger::Budget(model) => (model, None),
        FoldTrigger::Recovery => (
            resolve_selection(&ctx.db, &ctx.session_id, &ctx.config, &ctx.model_catalog)
                .await?
                .1,
            None,
        ),
    };
    // A stale window would erase the pressure threshold and silently skip
    // the fold before it reaches request admission. Resolve the model and
    // size the checkpoint against the refreshed snapshot as well.
    refresh_for_summary(&ctx.model_catalog, CATALOG_WAIT)
        .await
        .map_err(|error| summary_failure(admission_error(error)))?;
    let budget = ctx.budget_for(&session_model, ctx.system_static().len());
    if !pressure_allows_fold(&budget, pressure)? {
        return Ok(None);
    }
    let model =
        super::model_roles::compression_model(&ctx.config, &ctx.model_catalog, &session_model)?;
    // The cut and the template use the same calibrated counter.
    let ratio = crate::mctx::calibration::ratio_for(
        &ctx.calibrations,
        &ctx.session_id,
        &session_model.provider_id,
        &session_model.id,
    );
    let count_tokens = crate::mctx::tokens::counter_fn(ratio);
    let mut covered = floor;
    if ctx.config.magic_context.enabled {
        let compartments = crate::mctx::compartments::load(&ctx.db, &ctx.session_id).await?;
        covered = compartments
            .iter()
            .filter_map(crate::mctx::compartments::Compartment::end_ordinal)
            .filter(|end| *end <= latest)
            .max()
            .unwrap_or(0)
            .max(floor);
        if covered > checkpoint.max(0) {
            let digest =
                crate::mctx::cut::digest(&compartments, covered, CUT_DIGEST_TOKENS, &count_tokens);
            drop(compartments);
            if let Some((window, recent)) = cut_tail(ctx, covered, &count_tokens).await? {
                return Ok(Some(FoldDraft {
                    model,
                    summary: digest,
                    recent,
                    window,
                    stats: FoldStats {
                        backlog: None,
                        source: FoldSource::Cut,
                        rows_before: covered.saturating_sub(checkpoint),
                        duration_ms: started_at.elapsed().as_millis(),
                    },
                }));
            }
        }
    }
    let mut result = template_fold(
        ctx,
        model,
        budget,
        latest,
        covered,
        started_at,
        &count_tokens,
    )
    .await?;
    if ctx.config.magic_context.enabled
        && checkpoint > covered
        && let (Some(draft), Some(pressure)) = (&mut result, pressure)
    {
        draft.stats.backlog = Some(Box::new(ArchiveBacklog {
            floor: covered,
            before: archive_before,
            pressure,
            budget,
            session_model,
        }));
    }
    Ok(result)
}

/// Prepare a cut checkpoint (plan T2): the head already covers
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
async fn cut_tail(
    ctx: &DrainCtx,
    covered: i64,
    count_tokens: &(impl Fn(&str) -> usize + Send + Sync),
) -> Result<Option<(CheckpointWindow, Recent)>> {
    // Raw JSON includes invisible metadata: size the actual rendered tail
    // before deciding whether a paid fallback is necessary.
    // The rows above the cut are the completion's own turn: the head floor is
    // read from a request-time pass, so the assistant and tool rows of that
    // pass are always newer. They are carried verbatim instead of being cut
    // with no carrier — `recent` is empty only when no row exists past
    // `covered`.
    let (window, tail) = CheckpointWindow::read_to_end(&ctx.db, &ctx.session_id, covered).await?;
    let Some(recent) = head_recent(covered, &tail, count_tokens) else {
        tracing::info!(session = %ctx.session_id, "background fold cut declined: unseen tail cannot be carried verbatim");
        return Ok(None);
    };
    Ok(Some((window, recent)))
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct SummaryFailure(&'static str);

/// One deadline for all chunks, nudges, retries and the final merge. Tokio
/// polls the operation first, so reject even a ready but late result.
async fn generate_summary(
    budget: std::time::Duration,
    generate: impl Future<Output = Result<String, SessionError>>,
) -> Result<String, SummaryFailure> {
    let deadline = tokio::time::Instant::now() + budget;
    if budget.is_zero() {
        return Err(SummaryFailure("summary generation timed out"));
    }
    match tokio::time::timeout_at(deadline, generate).await {
        Ok(result) if tokio::time::Instant::now() < deadline => result.map_err(summary_failure),
        _ => Err(SummaryFailure("summary generation timed out")),
    }
}

fn summary_failure(error: SessionError) -> SummaryFailure {
    SummaryFailure(match error.kind.as_str() {
        "compaction.provider" => "summary provider failed",
        "compaction.overflow" => "summary provider rejected the input size",
        "compaction.output-limit" => "summary exceeded its output byte budget",
        "compaction.failed" => "invalid summary completion or template",
        "compaction.catalog-refresh" => "summary catalog refresh failed",
        "compaction.catalog-timeout" => "summary catalog refresh timed out",
        "compaction.unknown-capacity" => "summary shared context capacity is unknown",
        "compaction.media" => "summary media cannot be estimated",
        "compaction.request-limit" => "summary request limit exhausted",
        TOO_LARGE => "summary exceeds route capacity",
        "compaction.admission" => "summary request not admitted",
        _ => "summary preparation or reduction failed",
    })
}

/// Replace only the stable prefix visible at startup. The read supplies the
/// previous checkpoint at its logical boundary unless the head represents
/// it already. Only protected prompts from this input ride `recent`; active
/// and mid-fold rows stay raw even when the new event lands after them.
async fn template_fold(
    ctx: &DrainCtx,
    model: ModelRef,
    budget: Budget,
    snapshot: i64,
    floor: i64,
    started_at: std::time::Instant,
    count_tokens: &(impl Fn(&str) -> usize + Send + Sync),
) -> Result<Option<FoldDraft>> {
    let Some((mut window, mut rows)) = CheckpointWindow::read_prefix(
        &ctx.db,
        &ctx.session_id,
        floor,
        snapshot,
        fold_representable,
    )
    .await?
    else {
        return Ok(None);
    };
    // Re-read only when a synthetic would be swallowed: truncating `rows`
    // alone would leave the checkpoint covering the omitted raw tail. Keep
    // the original snapshot since a predecessor can physically trail it.
    if let Some(index) = pending_synthetic(&rows) {
        let stop = rows[index].1["id"].take();
        drop(rows);
        let Some(prefix) =
            CheckpointWindow::read_prefix(&ctx.db, &ctx.session_id, floor, snapshot, |row| {
                row["id"] != stop && fold_representable(row)
            })
            .await?
        else {
            return Ok(None);
        };
        (window, rows) = prefix;
        if pending_synthetic(&rows).is_some() {
            return Ok(None);
        }
    }
    let recent = pending_recent(&rows, count_tokens)?;
    let summary = generate_summary(
        HISTORIAN_COMPLETION_TIMEOUT.saturating_sub(started_at.elapsed()),
        summarize_hierarchical(ctx, &model, rows, count_tokens),
    )
    .await?;
    let summary = clamp_summary(summary, summary_token_budget(&budget), count_tokens);
    if !filled(&summary) {
        return Err(SummaryFailure("no summary content fits the fold budget").into());
    }
    // A late user may steer or supersede legacy pending text. Only the
    // publication transaction can rule that out, including while queued.
    if !matches!(recent.boundary, PendingBoundary::Known(_)) {
        window.reject_later_users();
    }
    let (start, end) = window.range();
    let stats = FoldStats {
        backlog: None,
        source: FoldSource::Template,
        rows_before: end.saturating_sub(start),
        duration_ms: started_at.elapsed().as_millis(),
    };
    Ok(Some(FoldDraft {
        model,
        summary,
        recent,
        window,
        stats,
    }))
}

/// Land one quiet checkpoint (plan D4): unlike [`publish_outcome`] there is no
/// failed event — the summary either becomes a quiet `idle` checkpoint row or
/// the whole result is discarded.
///
/// Coalescing comes first: a running compaction row means a blocking
/// compaction owns the session's compaction state, so the result is dropped
/// wholesale. The event bus re-checks both ownership and `window` — the rows
/// this checkpoint stands in for — inside the event/projection transaction; a
/// rewrite or a changed predecessor discards the result. Strict cuts reject
/// all appends; a prefix carrying legacy pending text rejects later users.
/// Returns whether a checkpoint row landed.
async fn settle_quiet_summary(
    ctx: &DrainCtx,
    model: ModelRef,
    summary: String,
    recent: Recent,
    window: &CheckpointWindow,
) -> Result<bool> {
    let mut marker = recent.marker();
    if let Some(covered) = window.covered_through() {
        ox_core::checkpoint_window::set_covered_through(&mut marker, covered)?;
    }
    let settled = ctx
        .bus
        .publish_quiet_checkpoint(
            SessionEventData::CompactionEnded {
                session_id: ctx.session_id.clone(),
                reason: CompactionReason::Idle,
                model: Some(model),
                provider_state: Some(marker),
                provider_context: None,
                text: summary,
                recent: recent.text,
                cost: None,
                tokens: None,
            },
            window,
        )
        .await
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    if !settled {
        // The publish's bool cannot say why it refused: a compaction owning the
        // session, a changed predecessor or interval, a strict cut's tail
        // growing, or a session row that is gone. Pay one query to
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
                prefix = window.covered_through().is_some(),
                "background fold discarded: window, predecessor or session changed"
            );
        }
    }
    Ok(settled)
}
