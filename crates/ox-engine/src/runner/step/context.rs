use std::borrow::Cow;
use std::sync::Arc;

use anyhow::Result;

use crate::mctx::cache::{CacheBustReason, PassOutcome};
use crate::mctx::temporal;
use ox_llm::chat_completions::wire::{
    ChatMessage, FunctionCall, FunctionType, ImageUrl, ToolCall, UserContent, UserPart,
};
use ox_llm::messages::replay::from_provider_state;
use ox_llm::responses::replay::{
    ResponsesReplayState, from_provider_state as responses_from_provider_state,
};
use ox_schema::message::{
    AssistantContent, Compaction, CompactionCompleted, CompactionMessage, Message, ToolState,
};
use ox_schema::support::{Content, Record, SessionError};

use super::super::compaction;
use super::super::drain::DrainCtx;
use super::super::output_budget::bound_tool_output;
use super::content::{content_is_blank, prefix_content, user_message_content};
// ---------------------------------------------------------------------------
// Context assembly (one named mapping; the e2e suite trusts this function)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MctxDiagnostic {
    pub outcome: &'static str,
    pub m0_bytes: usize,
    pub m1_bytes: usize,
    pub head_bytes: usize,
    pub m0_hash: u64,
    pub m1_hash: u64,
    pub mctx_head_hash: u64,
    pub bust_reason: Option<CacheBustReason>,
    pub bust_hard: bool,
}

#[derive(Debug)]
pub(crate) struct MctxHead {
    pub m0: Option<String>,
    pub m1: Option<String>,
    /// Volatile memory context consumed by the trailing user message.
    pub tail_context: Option<String>,
    pub floor: i64,
    /// Drop tags applied by the preview pass, so a previewing caller can render
    /// the same overlaid tail the live request sees after commit.
    pub applied_drops: Vec<u64>,
    pub diagnostic: MctxDiagnostic,
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn hash_head(m0: Option<&str>, m1: Option<&str>) -> u64 {
    let mut hash = 0xcbf29ce484222325;
    for part in [m0.unwrap_or(""), m1.unwrap_or("")] {
        for byte in part.bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn mctx_diagnostic(
    m0: Option<&str>,
    m1: Option<&str>,
    outcome: &'static str,
    bust: Option<(CacheBustReason, bool)>,
) -> MctxDiagnostic {
    let m0_bytes = m0.map_or(0, str::len);
    let m1_bytes = m1.map_or(0, str::len);
    MctxDiagnostic {
        outcome,
        m0_bytes,
        m1_bytes,
        head_bytes: m0_bytes.saturating_add(m1_bytes),
        m0_hash: hash_bytes(m0.unwrap_or("").as_bytes()),
        m1_hash: hash_bytes(m1.unwrap_or("").as_bytes()),
        mctx_head_hash: hash_head(m0, m1),
        bust_reason: bust.map(|(reason, _)| reason),
        bust_hard: bust.is_some_and(|(_, hard)| hard),
    }
}

/// How the head pass meets the step: a normal step commits it, while a consumer
/// that needs the same head and floor later in the same turn only previews it so
/// the cache, floor and drop lifecycle are not advanced twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Execution {
    Commit,
    Preview,
}

/// The magic-context head for one step: the frozen `m[0]`/`m[1]` halves, the
/// volatile tail context consumed by the trailing user message, and the
/// transcript floor the head covers. When the integration is off or the pass
/// failed the head is empty (`m0`/`m1`/`tail_context` `None`, floor `0`), so
/// the prompt stays byte-identical to the integration-off one — a broken head
/// must never fail the turn.
pub(crate) async fn mctx_head(
    ctx: &DrainCtx,
    budget: crate::mctx::budget::Budget,
    model: &ox_schema::support::ModelRef,
) -> MctxHead {
    mctx_head_with(ctx, budget, model, Execution::Commit).await
}

/// The same head and floor as [`mctx_head`], but computed with a preview pass:
/// no cache write, no floor advance, no queued drop consumed.
pub(crate) async fn mctx_head_preview(
    ctx: &DrainCtx,
    budget: crate::mctx::budget::Budget,
    model: &ox_schema::support::ModelRef,
) -> MctxHead {
    mctx_head_with(ctx, budget, model, Execution::Preview).await
}

async fn mctx_head_with(
    ctx: &DrainCtx,
    budget: crate::mctx::budget::Budget,
    model: &ox_schema::support::ModelRef,
    execution: Execution,
) -> MctxHead {
    if !ctx.config.magic_context.enabled {
        return MctxHead {
            m0: None,
            m1: None,
            tail_context: None,
            floor: 0,
            applied_drops: Vec::new(),
            diagnostic: mctx_diagnostic(None, None, "disabled", None),
        };
    }
    let last_seq = match latest_seq(&ctx.db, &ctx.session_id).await {
        Ok(seq) => seq,
        Err(error) => {
            tracing::warn!(session = %ctx.session_id, error = %error, "mctx pass failed; continuing without a head");
            return MctxHead {
                m0: None,
                m1: None,
                tail_context: None,
                floor: 0,
                applied_drops: Vec::new(),
                diagnostic: mctx_diagnostic(None, None, "failed", None),
            };
        }
    };
    let project = ctx.directory.to_string_lossy().into_owned();
    let tools = ctx.tools.definitions_shared();
    let request = crate::mctx::pass::PassRequest {
        db: &ctx.db,
        session_id: &ctx.session_id,
        project: &project,
        last_seq,
        budget,
        forced: false,
        run_started: false,
        // The session's measured provider ÷ local ratio: the pass fills `m[0]`
        // in the units its budget is written in.
        calibration: crate::mctx::calibration::ratio_for(
            &ctx.calibrations,
            &ctx.session_id,
            &model.provider_id,
            &model.id,
        ),
        provider_id: &model.provider_id,
        model_id: &model.id,
        tools: &tools,
    };
    let result = match execution {
        Execution::Commit => crate::mctx::pass::run(request)
            .await
            .map(|result| (result, Vec::new())),
        Execution::Preview => crate::mctx::pass::preview(request).await,
    };
    match result {
        Ok((result, applied_drops)) => {
            let bust = match &result.outcome {
                PassOutcome::DeferReplayed { .. } => None,
                PassOutcome::BustApplied { hard, reason, .. } => Some((*reason, *hard)),
            };
            // The commit pass is the only writer: a preview must not count a
            // bust that the pass itself did not apply.
            if execution == Execution::Commit
                && let Some((reason, hard)) = bust
            {
                ctx.cache_ledger.record_bust(&ctx.session_id, reason, hard);
            }
            let diagnostic = mctx_diagnostic(
                result.head_m0.as_deref(),
                result.head_m1.as_deref(),
                match &result.outcome {
                    PassOutcome::DeferReplayed { .. } => "defer_replayed",
                    PassOutcome::BustApplied { .. } => "bust_applied",
                },
                bust,
            );
            MctxHead {
                m0: result.head_m0,
                m1: result.head_m1,
                tail_context: result.tail_context,
                floor: result.floor,
                applied_drops,
                diagnostic,
            }
        }
        Err(error) => {
            tracing::warn!(
                session = %ctx.session_id,
                error = %error,
                "mctx pass failed; continuing without a head"
            );
            MctxHead {
                m0: None,
                m1: None,
                tail_context: None,
                floor: 0,
                applied_drops: Vec::new(),
                diagnostic: mctx_diagnostic(None, None, "failed", None),
            }
        }
    }
}

impl DrainCtx {
    /// Preview the live head, tail context and tail rows together without
    /// persisting their decisions. Returned as `(m0, m1, tail_context, rows)`.
    pub(crate) async fn preview_context(
        &self,
        budget: crate::mctx::budget::Budget,
        model: &ox_schema::support::ModelRef,
    ) -> Result<(
        Option<String>,
        Option<String>,
        Option<String>,
        Vec<ox_schema::message::Message>,
    )> {
        if !self.config.magic_context.enabled {
            let rows = super::history::load_history_after(&self.db, &self.session_id, 0).await?;
            return Ok((None, None, None, rows));
        }
        let project = self.directory.to_string_lossy();
        let tools = self.tools.definitions_shared();
        let request = crate::mctx::pass::PassRequest {
            db: &self.db,
            session_id: &self.session_id,
            project: &project,
            last_seq: latest_seq(&self.db, &self.session_id).await?,
            budget,
            forced: false,
            run_started: false,
            calibration: crate::mctx::calibration::ratio_for(
                &self.calibrations,
                &self.session_id,
                &model.provider_id,
                &model.id,
            ),
            provider_id: &model.provider_id,
            model_id: &model.id,
            tools: &tools,
        };
        let (m0, m1, tail_context, floor, applied) = match crate::mctx::pass::preview(request).await
        {
            Ok((head, applied)) => (
                head.head_m0,
                head.head_m1,
                head.tail_context,
                head.floor,
                applied,
            ),
            Err(error) => {
                tracing::warn!(session = %self.session_id, error = %error, "mctx preview failed; continuing without a head");
                (None, None, None, 0, Vec::new())
            }
        };
        let rows =
            super::history::preview_overlaid_tail(&self.db, &self.session_id, floor, &applied)
                .await?;
        Ok((m0, m1, tail_context, rows))
    }
}

/// The highest transcript ordinal in a session.
async fn latest_seq(db: &ox_db::Db, session_id: &str) -> Result<i64> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare("SELECT COALESCE(MAX(seq), 0) FROM session_message WHERE session_id = ?1")
        .await?;
    let mut rows = stmt.query([session_id]).await?;
    let seq = match rows.next().await? {
        Some(row) => row.get::<i64>(0)?,
        None => 0,
    };
    Ok(seq)
}

/// Upstream `messageEntries`: history starts at the latest completed
/// compaction row, so the checkpoint replaces everything before it. Shared
/// by `build_chat_messages` and the instruction wire fold.
///
/// The answer is an *index into the rows it was given*, and 0 reads as "no
/// completed checkpoint here" (the render starts at the first row either way).
/// A caller that indexes the same history by ordinal maps this index back
/// through its own rows — the historian's region load does exactly that, so both
/// renderers start the conversation at the same row. The rows are an iterator so
/// such a caller does not have to build a vector of references first.
pub(crate) fn compaction_boundary<'row>(
    messages: impl DoubleEndedIterator<Item = &'row Message> + ExactSizeIterator,
) -> usize {
    let len = messages.len();
    messages
        .rev()
        .position(|message| {
            matches!(
                message,
                Message::Compaction(CompactionMessage {
                    compaction: Compaction::Completed(_),
                    ..
                })
            )
        })
        .map_or(0, |from_end| len - 1 - from_end)
}

/// The newest Responses replay state inside the current history window.
///
/// A completed checkpoint is a hard boundary: state from before it would put
/// raw items back into a request whose readable history was compacted away.
pub(super) fn responses_replay_state(messages: &[Message]) -> Option<Arc<ResponsesReplayState>> {
    messages[compaction_boundary(messages.iter())..]
        .iter()
        .rev()
        .find_map(|message| match message {
            Message::Assistant(assistant) => {
                responses_from_provider_state(assistant.provider_state.as_ref())
            }
            _ => None,
        })
}

/// Whether the latest checkpoint explicitly dropped Responses raw items.
pub(super) fn responses_compacted(messages: &[Message]) -> bool {
    messages
        .get(compaction_boundary(messages.iter()))
        .and_then(|message| match message {
            Message::Compaction(CompactionMessage {
                compaction: Compaction::Completed(completed),
                ..
            }) => completed.provider_state.as_ref(),
            _ => None,
        })
        .is_some_and(|state| state.contains_key(super::super::compaction::RESPONSES_COMPACTED_KEY))
}

/// The provider-reported context cost of one decoded row: the decoded twin
/// of [`super::super::historian_trigger::prompt_tokens`] — the same
/// `tokens.input + tokens.cache.read` sum over the projected JSON, read
/// from the already-decoded tail so the step-boundary fold trigger costs no
/// query (plan D1: one measurement, one meaning).
///
/// Parity with the raw reader is pinned per row shape by
/// `tests::assistant_tokens_parity_with_raw_prompt_tokens`
/// (bottom of this file) — change both readers or neither.
pub(super) fn assistant_tokens(message: &Message) -> Option<i64> {
    match message {
        Message::Assistant(assistant) => {
            let tokens = assistant.tokens.as_ref()?;
            Some(tokens.input + tokens.cache.read)
        }
        _ => None,
    }
}

/// The effective end of a row for gap measurement (upstream
/// `effectiveEndMs`): an assistant's completion once it settled, otherwise its
/// creation. Shell rows use `created` too — they never reach the wire, and
/// their tool output replays through the assistant row that called them.
fn effective_end_ms(message: &Message) -> i64 {
    match message {
        Message::Assistant(assistant) => assistant.time.completed.unwrap_or(assistant.time.created),
        other => other.time_created(),
    }
}

/// Build the OpenAI message list: the static system layer, the frozen
/// instruction layer, then the session transcript in `seq` order. An empty
/// instruction layer is filtered (upstream `baseTranscript`).
///
/// Mapping (upstream `to-llm-message.ts`):
/// - `user`     → `{role: "user", content}` — a string, or a parts list when
///   the prompt carries an image ([`user_message_content`]) — dropped entirely
///   when the assembled content is empty (to-llm-message.ts:274).
/// - `synthetic`/`skill` → user-role text.
/// - `system`   → `{role: "system", content}` (to-llm-message.ts:291).
/// - `assistant` → `{role: "assistant", content: text parts joined,
///   tool_calls: the row's tool parts, reasoning_content: reasoning parts
///   joined}`; `reasoning_content` is omitted when the row has no reasoning
///   (upstream `lowerAssistantMessage`). Empty text parts are filtered, an
///   interrupted or failed row degrades its reasoning to text, and a row must
///   never go out with neither `content` nor `tool_calls` — see the arm below.
/// - A settled assistant tool part (`completed`/`error`, `executed: false`)
///   additionally becomes `{role: "tool", tool_call_id, content}` — joined
///   JSON content for completed calls, `{error: …}` for failed ones
///   (upstream `toolResult`).
/// - `compaction` (completed) → the checkpoint user message carrying the
///   summary (and `recent` when present); incomplete compactions are
///   skipped, and history selection starts at the latest completed row
///   anyway (upstream `SessionHistory` boundary).
/// - idle/shell/switch markers never reach the model.
/// - A `user` turn more than [`temporal::TEMPORAL_THRESHOLD_SECONDS`] after the
///   previous row's effective end is prefixed with `<!-- +2h -->\n`
///   (temporal awareness; the marker is never stored).
///
/// The historian's prefix reuse (`mctx::historian::prefixed_request`) depends on
/// this function staying the single renderer for both paths: the hidden
/// completion's request must start with these exact bytes, so any change here
/// moves the live request and the fold together or not at all.
pub(crate) fn build_chat_messages(
    system_static: &str,
    instructions: &str,
    head: &[Option<&str>],
    messages: &[Message],
) -> Vec<ChatMessage> {
    let boundary = compaction_boundary(messages.iter());
    let mut out = vec![ChatMessage::System {
        content: system_static.to_owned(),
    }];
    // Upstream `baseTranscript`: empty instruction parts are filtered, so a
    // session with no sources sends exactly one system message.
    if !instructions.is_empty() {
        out.push(ChatMessage::System {
            content: instructions.to_owned(),
        });
    }
    // The head halves are synthetic user messages leading the transcript: they
    // stand in for the covered history. They stay SEPARATE because the baseline
    // (`m[0]`) is the provider's cache anchor — merging them would rewrite the
    // anchored bytes on every delta.
    for half in head.iter().flatten() {
        out.push(ChatMessage::User {
            content: (*half).to_owned().into(),
        });
    }
    // Temporal awareness (upstream `injectTemporalMarkers`): a user turn whose
    // gap from the previous row's effective end crosses the threshold gets a
    // `<!-- +2h -->` prefix. The marker is request-side rendering only and is
    // never stored, so re-rendering the same rows yields the same bytes and
    // there is no double-injection path. `prev_end_ms` starts empty: the head
    // halves stand in for an unknown span, so the first row above them has no
    // predecessor to measure against.
    let mut prev_end_ms: Option<i64> = None;
    for message in messages.iter().skip(boundary) {
        // Every row advances the cursor, including rows the wire drops
        // (upstream `collectTemporalCandidates` sets `prev = msg`
        // unconditionally).
        let previous_end_ms = prev_end_ms;
        prev_end_ms = Some(effective_end_ms(message));
        match message {
            Message::User { prompt, time, .. } => {
                let content = user_message_content(prompt);
                if content_is_blank(&content) {
                    // Upstream: a user message with no assembled content is
                    // omitted from the transcript.
                    continue;
                }
                // Deliberate deviation: only an authored `user` row is marked.
                // `synthetic`/`skill` rows are host notices, not spans of human
                // time (upstream's `hasMeaningfulUserText` sees its notices as
                // user parts; ox tells them apart by row type).
                let content = match previous_end_ms
                    .and_then(|previous| temporal::marker_prefix((time.created - previous) / 1000))
                {
                    Some(prefix) => prefix_content(content, prefix),
                    None => content,
                };
                out.push(ChatMessage::User { content });
            }
            Message::Synthetic { text, metadata, .. } => {
                // A synthetic row with no text is display-only (a background
                // notice: its `description` is what the transcript shows), so
                // it must not become an empty user turn for the model.
                if text.is_empty() {
                    continue;
                }
                // A shell completion notice is tool output carried as a user
                // row: bound this request's view like any other tool output.
                // The stored row (and `ctx_search source=transcript`) keeps the
                // full text; other synthetic / skill rows stay verbatim.
                let is_shell = metadata
                    .as_ref()
                    .and_then(|metadata| metadata.get("source"))
                    .and_then(|source| source.as_str())
                    == Some("shell");
                let content: Cow<'_, str> = if is_shell {
                    bound_tool_output(text)
                } else {
                    Cow::Borrowed(text.as_str())
                };
                out.push(ChatMessage::User {
                    content: content.into_owned().into(),
                })
            }
            Message::Skill { text, .. } => {
                // A synthetic row with no text is display-only (a background
                // notice: its `description` is what the transcript shows), so
                // it must not become an empty user turn for the model.
                if text.is_empty() {
                    continue;
                }
                out.push(ChatMessage::User {
                    content: text.clone().into(),
                })
            }
            Message::System { text, .. } => out.push(ChatMessage::System {
                content: text.clone(),
            }),
            Message::Assistant(assistant) => {
                // Joined in place: the rows are borrowed, so one copy is the
                // floor, and collecting parts to `join` would copy each of them
                // a second time (replayed reasoning is the bulk of a long
                // session's wire text).
                let mut parts = String::new();
                let mut reasoning = String::new();
                let mut tool_calls: Vec<ToolCall> = Vec::new();
                let mut tool_results: Vec<ChatMessage> = Vec::new();
                // Upstream `reasoningInterrupted` (to-llm-message.ts:158): a
                // reasoning part with no completion time was cut off mid-thought.
                let reasoning_interrupted = assistant.content.iter().any(|content| {
                    matches!(
                        content,
                        AssistantContent::Reasoning { time, .. }
                            if time.as_ref().is_some_and(|time| time.completed.is_none())
                    )
                });
                // Reasoning is model-scoped proof: upstream replays it as
                // `reasoning_content` only for a clean row and degrades an
                // interrupted/failed one to readable text
                // (to-llm-message.ts:174-184).
                let replay_reasoning = assistant.error.is_none() && !reasoning_interrupted;
                // Native state is proof from this exact turn only. A failed or
                // interrupted row keeps the old reasoning-as-text fallback.
                let replay_state = replay_reasoning
                    .then(|| from_provider_state(assistant.provider_state.as_ref()))
                    .flatten();
                for content in &assistant.content {
                    match content {
                        // Upstream `meaningful`: an empty text part carries
                        // nothing and is filtered (to-llm-message.ts:202-206).
                        AssistantContent::Text { text, .. } if !text.is_empty() => {
                            parts.push_str(text)
                        }
                        AssistantContent::Text { .. } => {}
                        // Replayed as `reasoning_content`: thinking vendors
                        // (GLM/Z.ai, Kimi) 400 follow-up turns without it
                        // (upstream `lowerAssistantMessage` replays the same
                        // joined text). Replayed regardless of the row's model
                        // — upstream degrades cross-model reasoning to text
                        // (to-llm-message.ts `sameModel`); ox has no
                        // per-provider gate; the endpoint owns dialects.
                        AssistantContent::Reasoning { text, .. } if text.is_empty() => {}
                        AssistantContent::Reasoning { text, .. } if replay_reasoning => {
                            reasoning.push_str(text)
                        }
                        AssistantContent::Reasoning { text, .. } => {
                            parts.push_str(text);
                        }
                        AssistantContent::Tool {
                            id,
                            name,
                            executed,
                            state,
                            ..
                        } => {
                            tool_calls.push(ToolCall {
                                id: id.clone(),
                                kind: FunctionType::Function,
                                function: FunctionCall {
                                    name: name.clone(),
                                    arguments: serde_json::to_string(&tool_input(state))
                                        .unwrap_or_else(|_| "{}".to_owned()),
                                },
                            });
                            // Host-executed parts echo their result;
                            // provider-executed ones don't (upstream
                            // `executed !== true`).
                            if *executed != Some(true)
                                && let Some((result, media)) = tool_result_message(id, state)
                            {
                                tool_results.push(result);
                                if !media.is_empty() {
                                    // A provider accepts an image only as user
                                    // content, so it follows the tool result as
                                    // its own turn — a parts-list user turn.
                                    tool_results.push(ChatMessage::User {
                                        content: media.into(),
                                    });
                                }
                            }
                        }
                    }
                }
                // No assistant message may reach the wire with neither content
                // nor tool calls: strict upstreams reject exactly that shape
                // ("Invalid assistant message: content or tool_calls must be
                // non-empty", live 2026-10-22). A row whose only substance is
                // reasoning keeps its thought as text instead.
                if parts.is_empty() && tool_calls.is_empty() && !reasoning.is_empty() {
                    parts = std::mem::take(&mut reasoning);
                }
                if parts.is_empty() && tool_calls.is_empty() && replay_state.is_none() {
                    continue;
                }
                out.push(ChatMessage::Assistant {
                    // Upstream sends `null` only for a tool-call-only turn
                    // (openai-chat.ts:491); any other row carries its joined
                    // text, which is non-empty by the guard above.
                    content: if parts.is_empty() { None } else { Some(parts) },
                    tool_calls: if tool_calls.is_empty() {
                        None
                    } else {
                        Some(tool_calls)
                    },
                    reasoning_content: if reasoning.is_empty() {
                        None
                    } else {
                        Some(reasoning)
                    },
                    replay_state,
                });
                out.extend(tool_results);
            }
            Message::Compaction(CompactionMessage {
                compaction: Compaction::Completed(completed),
                ..
            }) => {
                let CompactionCompleted {
                    summary, recent, ..
                } = &**completed;
                out.push(ChatMessage::User {
                    content: compaction::checkpoint_message(summary, recent).into(),
                });
            }
            Message::Compaction(_) => {}
            // Every ox shell row is a background user shell, and upstream
            // skips background shells; the result reaches the model as the
            // `source: "shell"` synthetic instead.
            Message::Idle { .. }
            | Message::Shell { .. }
            | Message::AgentSwitched { .. }
            | Message::ModelSwitched { .. }
            | Message::LocationSwitched { .. } => {}
        }
    }
    out
}

/// Append the volatile memory tail as the final user message, after the
/// transcript, instruction update and opening-turn recall. Keeping it last
/// means a memory write changes only bytes after the cached prefix; an absent
/// or empty tail adds no message.
pub(crate) fn append_tail_context(messages: &mut Vec<ChatMessage>, tail: Option<String>) {
    if let Some(tail) = tail
        && !tail.is_empty()
    {
        messages.push(ChatMessage::user(tail));
    }
}

/// Append the automatic-recall block to the trailing plain-text user message:
/// one blank line between the prompt and the block, no trailing newline.
/// Returns the bytes this request adds for [`Layers::recall`] attribution, or
/// `None` when the list is empty, the trailing message is not a user turn, or
/// it carries parts-list content (prompt + media keeps its bytes; the block is
/// plain text). Shared by live assembly and [`prefixed_request`] so a hidden
/// summary reproduces the live request with the same rule.
///
/// [`Layers::recall`]: crate::runner::request_budget::Layers
/// [`prefixed_request`]: crate::mctx::historian::prefixed_request
pub(crate) fn append_recall_block(messages: &mut [ChatMessage], block: &str) -> Option<usize> {
    let ChatMessage::User {
        content: UserContent::Text(text),
    } = messages.last_mut()?
    else {
        return None;
    };
    // Move the text out and put the appended version back: the only string
    // this path rewrites is that one, and it is not cloned on the way.
    let content = std::mem::take(text);
    let added = block.len() + if content.is_empty() { 0 } else { 2 };
    *text = append_recall(content, block);
    Some(added)
}

/// Join the prompt and recall block with one blank line unless the prompt is
/// empty.
fn append_recall(mut content: String, block: &str) -> String {
    if !content.is_empty() {
        content.push_str("\n\n");
    }
    content.push_str(block);
    content
}

/// A tool part's call input for the wire: parsed from the streaming state's
/// string, borrowed verbatim from the settled states (upstream `toolInput`).
///
/// Borrowed rather than cloned: every caller serializes or formats the record
/// immediately, and a settled part's input is the whole call (a `write` hunk
/// can be a file's worth of text), so the copy is one per tool part per request.
pub(crate) fn tool_input(state: &ToolState) -> Cow<'_, Record> {
    match state {
        ToolState::Streaming { input } => {
            Cow::Owned(serde_json::from_str(input).unwrap_or_default())
        }
        ToolState::Running { input, .. }
        | ToolState::Completed { input, .. }
        | ToolState::Error { input, .. } => Cow::Borrowed(input),
    }
}

/// The `{role: "tool"}` result for a tool part (upstream `toolResult`):
/// joined text content for completed calls, `{error: …}` for failed ones.
/// A `streaming`/`running` part is one that never settled — the process died
/// or the row was cut off before `tool.failed` could land — and it renders
/// as the fixed [`UNSETTLED_TOOL_RESULT`]: a call with no result is a request
/// strict providers reject outright, and the deterministic text keeps the
/// rendered bytes (and so the provider cache) stable across requests.
/// Completed text is bounded for the wire ([`bound_tool_output`]): the stored
/// row keeps the full text, only this request's view is head + marker + tail.
///
/// Attachments cannot ride inside a `tool` message: providers accept an image
/// only as user content. They are returned separately so the caller can append
/// one follow-up user message directly after the result.
fn tool_result_message(id: &str, state: &ToolState) -> Option<(ChatMessage, Vec<UserPart>)> {
    let mut media: Vec<UserPart> = Vec::new();
    let content = match state {
        ToolState::Completed { content, .. } => {
            // Borrow the completed text parts; join only when the result really
            // is several parts (a `File` part contributes a marker), so one
            // output part reaches the envelope without a copy.
            let parts: Vec<Cow<'_, str>> = content
                .iter()
                .map(|content| match content {
                    Content::Text { text } => Cow::Borrowed(text.as_str()),
                    Content::File { uri, mime, name } => {
                        media.push(UserPart::Image {
                            image_url: ImageUrl { url: uri.clone() },
                        });
                        Cow::Owned(format!(
                            "[attached {} ({mime})]",
                            name.as_deref().unwrap_or("file")
                        ))
                    }
                })
                .collect();
            let text: Cow<'_, str> = match parts.as_slice() {
                [] => Cow::Borrowed(""),
                [one] => Cow::Borrowed(one.as_ref()),
                _ => Cow::Owned(parts.iter().map(|part| part.as_ref()).collect()),
            };
            // Straight into the envelope: an intermediate `json!` value would
            // own a second copy of the text before it is escaped.
            let bounded = bound_tool_output(&text);
            serde_json::to_string(&ToolOutput {
                output: bounded.as_ref(),
            })
            .ok()?
        }
        ToolState::Error { error, .. } => serde_json::to_string(&ToolError { error }).ok()?,
        ToolState::Streaming { .. } | ToolState::Running { .. } => UNSETTLED_TOOL_RESULT.to_owned(),
    };
    Some((
        ChatMessage::Tool {
            tool_call_id: id.to_owned(),
            content,
        },
        media,
    ))
}

/// The result a never-settled tool part renders as: the `{"error": …}`
/// envelope of an `aborted` error, fixed text so it is the same bytes on
/// every request (codex renders the same synthetic `aborted` output).
const UNSETTLED_TOOL_RESULT: &str =
    r#"{"error":{"type":"aborted","message":"Tool call did not settle before the turn ended"}}"#;

/// The `{"output": …}` envelope of a completed tool result. Serialized from a
/// borrowed view so the result text is escaped exactly once.
#[derive(serde::Serialize)]
struct ToolOutput<'a> {
    output: &'a str,
}

/// The `{"error": …}` envelope of a failed tool result.
#[derive(serde::Serialize)]
struct ToolError<'a> {
    error: &'a SessionError,
}

// ---------------------------------------------------------------------------
// Request-side checkpoint regression
// ---------------------------------------------------------------------------

/// Locks the request half of a checkpoint cut: the checkpoint row is above the
/// head's floor (it is the newest row) and the head stands in for everything at
/// or below that floor, so the two carriers can neither overlap nor leave a gap
/// — and the row stops being sent once the next cut moves the floor past it.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::step::history;
    use ox_core::checkpoint_window::CheckpointWindow;
    use ox_core::event_bus::EventBus;
    use ox_db::Db;
    use ox_schema::event::SessionEventData;
    use ox_schema::message::{CompactionReason, TimeCreated};
    use ox_schema::support::Prompt;

    /// The session every phase renders.
    const SESSION: &str = "ses_cut_checkpoint";
    /// The static system layer, so the request's first message is the system one.
    const SYSTEM: &str = "static system layer";
    /// The head's floor: the head stands in for turns 1..=3.
    const HEAD_FLOOR: i64 = 3;
    /// A turn above the floor that lands while the fold runs: the head covers
    /// none of it and the digest summarizes none of it, so the fold carries it
    /// verbatim in `recent`.
    const CARRIED_TURN: i64 = 4;
    /// A turn that lands after the checkpoint row.
    const FOLLOWING_TURN: i64 = 5;
    /// The session's event watermark before the fold. Above every seeded row,
    /// because a message row's `seq` is the seq of the event it projected from,
    /// so the checkpoint lands *after* the range it stands in for.
    const EVENT_WATERMARK: i64 = 20;
    /// The bounded digest a cut checkpoint carries: it stands in for the head's
    /// covered range, never for the tail above it.
    const DIGEST: &str = "History through 3 is carried by session memory.";
    /// The renderer's checkpoint envelope — one per checkpoint row in a request.
    const CHECKPOINT: &str = "<conversation-checkpoint>";
    /// Markers for the two head halves, so a halved or doubled head is visible.
    const HEAD_BASELINE: &str = "head-baseline";
    const HEAD_DELTA: &str = "head-delta";

    /// One authored user turn encoded exactly as the projector encodes it, so
    /// the loaders decode a real row rather than a fixture shape.
    fn user_row_data(turn: i64) -> String {
        let message = Message::User {
            id: format!("msg_user_{turn}"),
            metadata: None,
            time: TimeCreated { created: turn },
            prompt: Prompt {
                text: format!("turn {turn}"),
                files: None,
                agents: None,
                skills: None,
            },
        };
        serde_json::to_string(&message.to_row_data()).expect("encode a user row")
    }

    async fn insert_turn(db: &Db, seq: i64, turn: i64) {
        let conn = db.acquire().await.expect("connection pool");
        conn.execute(
            "INSERT INTO session_message
               (id, session_id, type, seq, time_created, time_updated, data)
             VALUES (?1, ?2, 'user', ?3, ?4, ?4, ?5)",
            (
                format!("msg_user_{turn}"),
                SESSION,
                seq,
                turn + 1_000,
                user_row_data(turn),
            ),
        )
        .await
        .expect("insert a user turn");
    }

    /// The session as the fold finds it: turns 1..=4 projected, the head's floor
    /// at [`HEAD_FLOOR`], and the event watermark above both.
    async fn seeded_session() -> Db {
        let db = Db::open_in_memory().await.expect("in-memory database");
        let conn = db.acquire().await.expect("connection pool");
        conn.execute(
            "INSERT INTO session_v2
               (id, project_id, slug, directory, version, time_created, time_updated)
             VALUES (?1, 'prj_cut', 'cut', '/tmp/cut', '0.0.0', 1, 1)",
            [SESSION],
        )
        .await
        .expect("insert session row");
        conn.execute(
            "INSERT INTO event_sequence (aggregate_id, seq) VALUES (?1, ?2)",
            (SESSION, EVENT_WATERMARK),
        )
        .await
        .expect("insert event watermark");
        drop(conn);
        for turn in 1..=CARRIED_TURN {
            insert_turn(&db, turn, turn).await;
        }
        db
    }

    /// The ordinal of the session's committed checkpoint row.
    async fn checkpoint_seq(db: &Db) -> i64 {
        let conn = db.acquire().await.expect("connection pool");
        let mut rows = conn
            .query(
                "SELECT seq FROM session_message
                 WHERE session_id = ?1 AND type = 'compaction'",
                [SESSION],
            )
            .await
            .expect("query the checkpoint row");
        rows.next()
            .await
            .expect("query the checkpoint row")
            .expect("the checkpoint row must exist")
            .get::<i64>(0)
            .expect("seq column")
    }

    /// The request the live step assembles from the rows a loader returned.
    fn render(head: &[Option<&str>], rows: &[Message]) -> Vec<ChatMessage> {
        build_chat_messages(SYSTEM, "", head, rows)
    }

    /// How many messages of `request` carry `needle` in their text.
    fn mentioning(request: &[ChatMessage], needle: &str) -> usize {
        request
            .iter()
            .filter(|message| text_of(message).is_some_and(|text| text.contains(needle)))
            .count()
    }

    fn text_of(message: &ChatMessage) -> Option<&str> {
        match message {
            ChatMessage::System { content } => Some(content.as_str()),
            ChatMessage::User { content } => Some(content.as_str()),
            ChatMessage::Assistant { content, .. } => content.as_deref(),
            ChatMessage::Tool { content, .. } => Some(content.as_str()),
        }
    }

    #[tokio::test]
    async fn a_cut_checkpoint_is_carried_once_and_dropped_after_the_floor_passes_it() {
        let db = seeded_session().await;
        // The fold cuts at the head's floor and carries the tail above it
        // verbatim, so its window ends at the last row it read: nothing past the
        // checkpoint is hidden, which is what the publish guard demands.
        let (window, tail) = CheckpointWindow::read_to_end(&db, SESSION, HEAD_FLOOR)
            .await
            .expect("read the fold's window");
        assert_eq!(
            tail.len(),
            1,
            "the fold's window must carry exactly the one row that landed above the floor"
        );
        let published = EventBus::new(db.clone())
            .publish_quiet_checkpoint(
                SessionEventData::CompactionEnded {
                    session_id: SESSION.to_owned(),
                    reason: CompactionReason::Idle,
                    model: None,
                    provider_state: None,
                    provider_context: None,
                    text: DIGEST.to_owned(),
                    recent: format!("turn {CARRIED_TURN}"),
                    cost: None,
                    tokens: None,
                },
                &window,
            )
            .await
            .expect("publish the cut checkpoint");
        assert!(
            published,
            "nothing exists past the row the fold cut at, so the checkpoint must land"
        );
        let checkpoint = checkpoint_seq(&db).await;
        assert!(
            checkpoint > HEAD_FLOOR,
            "the checkpoint row is the newest row, above the head's floor {HEAD_FLOOR}: {checkpoint}"
        );

        // Phase A — the request immediately after the cut. The checkpoint row is
        // above the floor, so it is inside the window and is rendered; the rows
        // it stands in for are not rendered beside it.
        let rows = history::load_overlaid_tail(&db, SESSION, HEAD_FLOOR)
            .await
            .expect("load the live tail");
        let request = render(&[Some(HEAD_BASELINE), Some(HEAD_DELTA)], &rows);
        assert_eq!(
            request.len(),
            4,
            "system + the two head halves + one checkpoint message: {request:?}"
        );
        assert_eq!(
            mentioning(&request, CHECKPOINT),
            1,
            "the checkpoint row above the floor is sent exactly once: {request:?}"
        );
        assert_eq!(
            mentioning(&request, DIGEST),
            1,
            "the checkpoint's summary — not just its verbatim tail — reaches the request: {request:?}"
        );
        assert_eq!(
            mentioning(&request, &format!("turn {CARRIED_TURN}")),
            1,
            "the tail row the checkpoint carried appears once — inside the checkpoint, not also as its own turn: {request:?}"
        );
        assert_eq!(
            mentioning(&request, &format!("turn {HEAD_FLOOR}")),
            0,
            "a row at or below the floor is represented by the head and never re-sent: {request:?}"
        );
        assert_eq!(
            mentioning(&request, HEAD_BASELINE),
            1,
            "the head's baseline goes out once: {request:?}"
        );
        assert_eq!(
            mentioning(&request, HEAD_DELTA),
            1,
            "the head's delta goes out once: {request:?}"
        );

        // Phase B — the next turn. The checkpoint is still the render's
        // boundary, and the new row follows it exactly once.
        insert_turn(&db, EVENT_WATERMARK + 2, FOLLOWING_TURN).await;
        let rows = history::load_overlaid_tail(&db, SESSION, HEAD_FLOOR)
            .await
            .expect("load the live tail");
        let request = render(&[Some(HEAD_BASELINE), Some(HEAD_DELTA)], &rows);
        assert_eq!(
            request.len(),
            5,
            "system + the head halves + the checkpoint + the new turn: {request:?}"
        );
        assert_eq!(
            mentioning(&request, CHECKPOINT),
            1,
            "a later turn must not duplicate the checkpoint: {request:?}"
        );
        assert_eq!(
            mentioning(&request, DIGEST),
            1,
            "the summary keeps reaching the request while the checkpoint stays above the floor: {request:?}"
        );
        assert_eq!(
            mentioning(&request, &format!("turn {FOLLOWING_TURN}")),
            1,
            "the turn after the checkpoint is sent once, as its own row: {request:?}"
        );
        assert_eq!(
            mentioning(&request, &format!("turn {CARRIED_TURN}")),
            1,
            "the carried row is still sent once, and only by the checkpoint: {request:?}"
        );

        // Phase C — the next cut. The floor has advanced over the checkpoint row,
        // so it drops out of the window and nothing re-sends the range the head
        // now covers.
        let rows = history::load_overlaid_tail(&db, SESSION, checkpoint)
            .await
            .expect("load the live tail");
        let request = render(&[Some(HEAD_BASELINE), Some(HEAD_DELTA)], &rows);
        assert_eq!(
            request.len(),
            4,
            "system + the head halves + the one row above the new floor: {request:?}"
        );
        assert_eq!(
            mentioning(&request, CHECKPOINT),
            0,
            "once the floor passes it, the checkpoint is not sent at all: {request:?}"
        );
        assert_eq!(
            mentioning(&request, &format!("turn {CARRIED_TURN}")),
            0,
            "the range the head now covers is not re-sent: {request:?}"
        );
        assert_eq!(
            mentioning(&request, &format!("turn {FOLLOWING_TURN}")),
            1,
            "the row above the new floor is sent exactly once: {request:?}"
        );

        // Phase D — no head at all (`magic_context.enabled = false`): the loader
        // reads the whole transcript from ordinal 0 and the legacy checkpoint
        // path still replaces the rows before it. Nothing here assumes a head.
        let rows = history::load_history_after(&db, SESSION, 0)
            .await
            .expect("load the whole transcript");
        assert_eq!(
            rows.len(),
            6,
            "with no head every row is loaded: turns 1..=4, the checkpoint and the following turn"
        );
        let request = render(&[None, None], &rows);
        assert_eq!(
            request.len(),
            3,
            "system + one checkpoint message + the following turn: {request:?}"
        );
        assert_eq!(
            mentioning(&request, CHECKPOINT),
            1,
            "the legacy checkpoint is still rendered once with no head: {request:?}"
        );
        assert_eq!(
            mentioning(&request, DIGEST),
            1,
            "the legacy checkpoint carries its summary, not only its verbatim tail: {request:?}"
        );
        assert_eq!(
            mentioning(&request, &format!("turn {CARRIED_TURN}")),
            1,
            "the checkpoint's verbatim tail still reaches the request: {request:?}"
        );
        assert_eq!(
            mentioning(&request, &format!("turn {HEAD_FLOOR}")),
            0,
            "the checkpoint replaces the rows it stands in for: {request:?}"
        );
        assert_eq!(
            mentioning(&request, &format!("turn {FOLLOWING_TURN}")),
            1,
            "the row after the checkpoint is sent once: {request:?}"
        );
    }

    #[tokio::test]
    async fn tail_context_follows_transcript_and_leaves_prefix_stable() {
        let db = seeded_session().await;
        let rows = history::load_overlaid_tail(&db, SESSION, 0)
            .await
            .expect("load the live tail");
        let head = [Some(HEAD_BASELINE), Some(HEAD_DELTA)];
        let prefix = build_chat_messages(SYSTEM, "", &head, &rows);
        let prefix_len = prefix.len();
        assert_eq!(
            prefix_len,
            1 + head.len() + rows.len(),
            "system + two head halves + transcript rows"
        );

        let first_tail = "<project-memory>\n<PROJECT_RULES>\n#1: first rule\n</PROJECT_RULES>\n</project-memory>";
        let mut first = prefix.clone();
        append_tail_context(&mut first, Some(first_tail.to_owned()));
        assert_eq!(
            first.len(),
            prefix_len + 1,
            "tail appends exactly one trailing user message"
        );
        assert_eq!(
            &first[..prefix_len],
            &prefix[..],
            "appending tail context must not rewrite system/head/transcript bytes"
        );
        let tail = first
            .last()
            .and_then(text_of)
            .expect("tail message must carry user text");
        assert!(
            tail.contains("<project-memory>") && tail.contains("#1: first rule"),
            "tail message carries the memory block: {tail}"
        );

        let updated_tail = "<project-memory>\n<PROJECT_RULES>\n#1: changed rule\n</PROJECT_RULES>\n</project-memory>";
        let mut second = prefix.clone();
        append_tail_context(&mut second, Some(updated_tail.to_owned()));
        assert_eq!(
            &first[..prefix_len],
            &second[..prefix_len],
            "a memory write must leave every byte before the tail unchanged"
        );
        assert_ne!(
            first.last(),
            second.last(),
            "a memory write changes only the tail message"
        );

        let mut none = prefix.clone();
        append_tail_context(&mut none, None);
        append_tail_context(&mut none, Some(String::new()));
        assert_eq!(
            none, prefix,
            "no tail content must not create an empty user message"
        );
    }
}
