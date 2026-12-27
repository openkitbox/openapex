use std::borrow::Cow;
use std::sync::Arc;

use anyhow::Result;

use crate::mctx::cache::{CacheBustReason, PassOutcome};
use crate::mctx::temporal;
use ox_llm::chat_completions::wire::{
    ChatMessage, FunctionCall, FunctionType, ImageUrl, ToolCall, UserPart,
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
    /// Volatile memory context produced by a successful pass (`Some("")` when
    /// every block is empty), or `None` when the integration is off or the pass
    /// failed and no snapshot is available.
    pub context_snapshot: Option<String>,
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
/// failed the head is empty (`m0`/`m1`/`context_snapshot` `None`, floor `0`), so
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
            context_snapshot: None,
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
                context_snapshot: None,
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
        Ok((mut result, applied_drops)) => {
            // A background fold may commit after the pass read its snapshot.
            // The persisted checkpoint is then the authoritative boundary: do
            // not let an older mctx head hide that checkpoint or the raw rows
            // between its covered-through marker and its physical seq.
            let previous_floor = result.floor;
            match checkpoint_boundary(&ctx.db, &ctx.session_id, last_seq, previous_floor).await {
                Ok((floor, checkpoint_advanced)) => {
                    if checkpoint_advanced {
                        // The frozen head came from before the checkpoint. It
                        // is not a second source of history: reload the durable
                        // checkpoint row plus its uncovered seq tail on the
                        // next assembly. Keep the fresh memory snapshot, but
                        // discard the stale pass outcome and its local drops.
                        return MctxHead {
                            m0: None,
                            m1: None,
                            context_snapshot: result.context_snapshot,
                            floor,
                            applied_drops: Vec::new(),
                            diagnostic: mctx_diagnostic(None, None, "checkpoint_reloaded", None),
                        };
                    }
                    result.floor = floor;
                }
                Err(error) => {
                    tracing::warn!(
                        session = %ctx.session_id,
                        error = %error,
                        "mctx checkpoint boundary read failed; continuing without a head"
                    );
                    return MctxHead {
                        m0: None,
                        m1: None,
                        context_snapshot: None,
                        floor: 0,
                        applied_drops: Vec::new(),
                        diagnostic: mctx_diagnostic(None, None, "failed", None),
                    };
                }
            }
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
                context_snapshot: result.context_snapshot,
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
                context_snapshot: None,
                floor: 0,
                applied_drops: Vec::new(),
                diagnostic: mctx_diagnostic(None, None, "failed", None),
            }
        }
    }
}

impl DrainCtx {
    /// Preview the live head, context snapshot and tail rows together without
    /// persisting their decisions. Returned as `(m0, m1, context_snapshot, rows)`.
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
        let (m0, m1, context_snapshot, floor, applied) = match crate::mctx::pass::preview(request)
            .await
        {
            Ok((head, applied)) => (
                head.head_m0,
                head.head_m1,
                head.context_snapshot,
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
        Ok((m0, m1, context_snapshot, rows))
    }
}

/// Reconcile an mctx pass with a checkpoint that landed while it was reading.
/// The checkpoint's covered-through marker is the logical floor; its physical
/// session-message seq is retained by the history loader as the checkpoint row
/// and must not be mistaken for the covered boundary.
async fn checkpoint_boundary(
    db: &ox_db::Db,
    session_id: &str,
    last_seq: i64,
    previous_floor: i64,
) -> Result<(i64, bool)> {
    let conn = db.acquire().await?;
    let checkpoint = crate::mctx::budget::latest_checkpoint(&conn, session_id).await?;
    let Some(checkpoint) = checkpoint else {
        return Ok((previous_floor, false));
    };
    if checkpoint.physical > last_seq || checkpoint.covered > last_seq {
        return Err(anyhow::anyhow!(
            "checkpoint boundary exceeds the request snapshot"
        ));
    }
    if checkpoint.physical > previous_floor || checkpoint.covered > previous_floor {
        return Ok((previous_floor, true));
    }
    Ok((previous_floor, false))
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

/// Index into *logical* history, never physical event order. The loaders
/// place the latest checkpoint at its coverage point before discarding seq;
/// older checkpoints do not participate. Rendering, context updates and
/// instruction replay all use this same boundary.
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

/// Provider measurement for one decoded assistant in the live history window.
pub(super) fn assistant_tokens(message: &Message) -> Option<i64> {
    let Message::Assistant(assistant) = message else {
        return None;
    };
    let tokens = assistant.tokens.as_ref()?;
    crate::mctx::budget::reported_input(
        tokens.input,
        tokens.cache.read,
        tokens.cache.write,
        tokens.estimated,
    )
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
/// instruction layer, then the logical checkpoint and raw tail. An empty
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
                // Media rides one user turn after ALL tool results: a user turn
                // between two tool messages makes strict providers see fewer
                // contiguous tool answers than tool_calls (HTTP 400).
                let mut tool_media: Vec<UserPart> = Vec::new();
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
                                    // content, so it rides one parts-list user
                                    // turn after every tool result.
                                    tool_media.extend(media);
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
                if !tool_media.is_empty() {
                    out.push(ChatMessage::User {
                        content: tool_media.into(),
                    });
                }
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

/// Append the automatic-recall block as its own trailing user message, the
/// same message the persisted `SessionSynthetic` row renders as on the next
/// step. Returns the bytes this request adds for [`Layers::recall`]
/// attribution, or `None` when the block is empty. Shared by live assembly and
/// [`prefixed_request`] so a hidden summary reproduces the live request with
/// the same rule.
///
/// [`Layers::recall`]: crate::runner::request_budget::Layers
/// [`prefixed_request`]: crate::mctx::historian::prefixed_request
pub(crate) fn append_recall_block(messages: &mut Vec<ChatMessage>, block: &str) -> Option<usize> {
    if block.is_empty() {
        return None;
    }
    messages.push(ChatMessage::user(block.to_owned()));
    Some(block.len())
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
/// their user turn after all of that assistant row's tool results.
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
