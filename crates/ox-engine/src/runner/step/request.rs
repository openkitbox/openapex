use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::Result;

use crate::mctx::search;
use crate::prompt;
use ox_core::copied_tags::strip_copied_tag_notation;
use ox_llm::chat_completions::wire::{ChatMessage, ChatRequest, ToolChoice};
use ox_llm::config::Protocol;
use ox_llm::responses::client::responses_url;
use ox_llm::responses::options::{ResponsesStateMode, merge_options};
use ox_llm::responses::replay::{ResponsesOrigin, ResponsesReplayState};
use ox_schema::event::SessionEventData;
use ox_schema::message::Message;

use super::super::compression::{self, Pressure};
use super::super::context_updates;
use super::super::drain::DrainCtx;
use super::super::instructions;
use super::super::output_budget::{apply_relief_commit, should_sweep, try_proactive_sweep};
use super::super::request_budget::{self, Layers};
use super::super::wire_prefix::WireLayout;
use super::attempt::StepParams;
use super::context::{
    assistant_tokens, build_chat_messages, responses_compacted, responses_replay_state,
};
use super::history::load_history_after;
use super::{load_overlaid_tail, mctx_head};
/// Candidates fetched for one turn's recall: the renderer still caps the hint
/// at three lines, so a few extra hits let dedup fill those lines.
const RECALL_CANDIDATE_LIMIT: usize = 9;
/// Shortest joined query worth searching: the current prompt plus up to two
/// earlier user turns, separators included. A greeting without useful recent
/// history retrieves nothing, and every turn that clears this bar pays one
/// indexed query.
const RECALL_MIN_QUERY_CHARS: usize = 8;
/// The current prompt plus up to two earlier user turns; older turns are
/// already covered by the historian and would only dilute the query.
const RECALL_TURN_LIMIT: usize = 3;
/// Caps in characters, applied per turn and then to the joined query.
const RECALL_TURN_CHARS: usize = 200;
const RECALL_QUERY_CHARS: usize = 600;
/// Upstream `MAX_STEPS_PROMPT` (runner/max-steps.ts): the trailing assistant
/// message of a final step. Never persisted.
const MAX_STEPS_PROMPT: &str = "The maximum number of steps allowed for this task has been reached. Tools are disabled until next user input. Respond with text only.";

/// Keep the wire layout and byte attribution with the body across retries.
pub(super) struct PreparedRequest {
    pub request: ChatRequest,
    pub layout: WireLayout,
    layers: Layers,
    pub origin: RequestBoundary,
    recorded: bool,
    foldable: bool,
    /// A background checkpoint may replace the prefix during backoff.
    pub refresh_on_retry: bool,
}

/// The history can move while opening a stream. Keep the served boundary,
/// not the rows or a fresh lookup at settlement time.
pub(super) struct RequestBoundary {
    floor: i64,
    checkpoint: Option<String>,
    reported: Option<i64>,
}

impl RequestBoundary {
    /// A no-output attempt records its own origin before consuming the stream.
    /// Keep the validated reading through retries, but never across a new head.
    fn prior_input(&self, floor: i64, checkpoint: Option<&str>) -> Option<i64> {
        self.reported
            .filter(|_| self.floor == floor && self.checkpoint.as_deref() == checkpoint)
    }
}

impl PreparedRequest {
    /// Record once, after opening the stream but before consuming any usage.
    /// A transparent retry uses the same assistant and history boundary.
    pub(super) async fn record_origin(&mut self, ctx: &DrainCtx, assistant: &str) -> Result<()> {
        if !self.recorded {
            crate::mctx::budget::InputOrigin {
                assistant,
                floor: self.origin.floor,
                checkpoint: self.origin.checkpoint.as_deref(),
            }
            .record(&ctx.db, &ctx.session_id)
            .await?;
            self.recorded = true;
        }
        Ok(())
    }

    pub(super) async fn readmit(
        self,
        ctx: &DrainCtx,
        params: &StepParams<'_>,
        schedule: &mut bool,
        prior: &mut Option<RequestBoundary>,
    ) -> Result<Option<Self>> {
        let budget = ctx.budget_for(params.model, self.layers.system_static);
        self.admit(ctx, params, budget, schedule, prior).await
    }

    /// Initial and retry admissions share the same proactive Relief sweep and
    /// fold trigger. Backoff can change limits, and a continuation can grow an
    /// otherwise identical body.
    async fn admit(
        mut self,
        ctx: &DrainCtx,
        params: &StepParams<'_>,
        budget: crate::mctx::budget::Budget,
        schedule: &mut bool,
        prior: &mut Option<RequestBoundary>,
    ) -> Result<Option<Self>> {
        self.request.max_tokens = None;
        let ratio = crate::mctx::calibration::ratio_for(
            &ctx.calibrations,
            &ctx.session_id,
            &params.model.provider_id,
            &self.request.model,
        );
        let prelim = request_budget::measure(&self.request, ratio)?;
        if should_sweep(&budget, self.origin.reported, prelim.estimated_input)
            && let Some(outcome) = try_proactive_sweep(
                &ctx.db,
                &ctx.session_id,
                &ctx.relief,
                &mut self.request.messages,
            )
            .await?
        {
            self.origin.reported = None;
            tracing::info!(
                session = %ctx.session_id,
                elided = outcome.elided_count,
                reclaimed_bytes = outcome.reclaimed_bytes,
                estimated_before = prelim.estimated_input,
                window = ?budget.window(),
                "proactive tool-output relief sweep"
            );
        }
        let bill = request_budget::apply(
            ctx,
            &mut self.request,
            &params.model.provider_id,
            self.layers,
        )?;
        let pressure = compression::before_send(
            &budget,
            self.origin.reported,
            bill.estimated_input,
            self.foldable,
        );
        match admitted_pressure(pressure, schedule) {
            Pressure::Pause => {
                *prior = Some(self.origin);
                return Ok(None);
            }
            Pressure::Background(input) => {
                self.refresh_on_retry = true;
                super::super::compaction::spawn_admitted_fold(
                    ctx,
                    params.model,
                    self.origin.floor,
                    self.origin.checkpoint.as_deref(),
                    input,
                );
            }
            Pressure::Send => {}
        }
        Ok(Some(self))
    }
}

/// Sending below threshold leaves a retry free to cross it for the first
/// time. Neither a retry nor a pressure rebuild can start a second fold.
#[must_use]
fn admitted_pressure(pressure: Pressure, schedule: &mut bool) -> Pressure {
    match pressure {
        Pressure::Background(_) if !*schedule => Pressure::Send,
        Pressure::Send => Pressure::Send,
        action => {
            *schedule = false;
            action
        }
    }
}

/// A pause returns no body: all rows, prefix bytes and the prepared request
/// must be released before waiting on a checkpoint. A retry's in-memory
/// continuation is part of the new measurement, not the stored transcript.
pub(super) async fn build_request(
    ctx: &DrainCtx,
    params: &StepParams<'_>,
    continuation: Option<&str>,
    schedule: &mut bool,
    retry: &mut Option<RequestBoundary>,
) -> Result<Option<PreparedRequest>> {
    let in_flight = ctx
        .fold_in_flight
        .load(std::sync::atomic::Ordering::Acquire);
    // The magic-context head replaces everything it covers: the pass mints
    // the frozen bytes and reports the ordinal floor, so the transcript
    // starts after the covered range.
    let system_static = ctx.system_static();
    let observed = ctx.observe_sources().await?;
    let fresh_baseline =
        instructions::cached_initial(&ctx.instruction_baselines, &ctx.session_id).is_none();
    instructions::ensure(
        &ctx.db,
        &ctx.instruction_baselines,
        &ctx.session_id,
        &observed,
    )
    .await;
    // Stale geometry is unknown for folding, not permission to skip admission.
    ctx.refresh_catalog();
    let budget = ctx.budget_for(params.model, system_static.len());
    let head = mctx_head(ctx, budget, params.model).await;
    let super::context::MctxHead {
        m0: head_m0,
        m1: head_m1,
        context_snapshot,
        floor,
        diagnostic,
        applied_drops: _,
    } = head;
    tracing::debug!(
        session = %ctx.session_id,
        mctx_pass = diagnostic.outcome != "disabled" && diagnostic.outcome != "failed",
        mctx_outcome = diagnostic.outcome,
        mctx_m0_bytes = diagnostic.m0_bytes,
        mctx_m1_bytes = diagnostic.m1_bytes,
        mctx_head_bytes = diagnostic.head_bytes,
        mctx_context_snapshot_bytes = context_snapshot.as_ref().map_or(0, String::len),
        mctx_m0_hash = diagnostic.m0_hash,
        mctx_m1_hash = diagnostic.m1_hash,
        mctx_head_only_hash = diagnostic.mctx_head_hash,
        mctx_bust_reason = diagnostic
            .bust_reason
            .map(crate::mctx::cache::bust_reason_label)
            .unwrap_or("none"),
        mctx_bust_hard = diagnostic.bust_hard,
        "mctx request prefix diagnostic"
    );
    let rows = if ctx.config.magic_context.enabled {
        // The §N§ overlay (tag prefixes + drop placeholders) is part of the
        // integration: with it off the request must stay byte-identical to
        // the integration-free one.
        load_overlaid_tail(&ctx.db, &ctx.session_id, floor).await?
    } else {
        load_history_after(&ctx.db, &ctx.session_id, floor).await?
    };
    // Filesystem work (repository anchor, skills walk, AGENTS.md reads) runs
    // off the executor; see `DrainCtx::observe_sources`.
    let tool_count = ctx.tools.guidances().count();
    // The baseline log needs the static layer's size, so it is built
    // before the sync: assembling it is pure string work over the
    // registry's guidance, unaffected by the keyed sources.
    let (instructions_initial, instruction_update) = sync_instructions(
        ctx,
        &observed,
        &rows,
        system_static.len(),
        tool_count,
        fresh_baseline,
    )
    .await?;
    let instructions_present = !instructions_initial.is_empty();
    let head_len = [head_m0.as_deref(), head_m1.as_deref()]
        .iter()
        .flatten()
        .count();
    let mut chat_messages = build_chat_messages(
        &system_static,
        &instructions_initial,
        &[head_m0.as_deref(), head_m1.as_deref()],
        &rows,
    );
    let mut layers = Layers {
        system_static: system_static.len(),
        frozen: instructions_initial.len(),
        m0: head_m0.as_ref().map_or(0, String::len),
        m1: head_m1.as_ref().map_or(0, String::len),
        context_snapshot: 0,
        delta: instruction_update.as_ref().map_or(0, String::len),
        ..Default::default()
    };
    // The delta row is durable for future steps; this step's already-loaded
    // rows predate it, so the text rides this request in memory after the
    // transcript, matching the durable row's seq order.
    instructions::insert_update(&mut chat_messages, instruction_update);
    // Automatic recall: the turn's opening request gets the top few
    // memories/notes/compartments matching the prompt's own text. It is
    // published as a durable synthetic row and appended as its own user turn,
    // so the next step replays identical bytes and never rewrites the prompt.
    if matches!(rows.last(), Some(Message::User { .. }))
        && let Some(block) = recall_block(ctx, &rows, context_snapshot.as_deref()).await
    {
        let text = block.clone();
        let mut metadata = ox_schema::support::Record::new();
        metadata.insert(
            "source".to_owned(),
            serde_json::Value::String("recall".to_owned()),
        );
        match ctx
            .bus
            .publish(SessionEventData::SessionSynthetic {
                session_id: ctx.session_id.clone(),
                text: block,
                description: Some("Automatic recall".to_owned()),
                metadata: Some(metadata),
            })
            .await
        {
            Ok(()) => {
                layers.recall = text.len();
                chat_messages.push(ChatMessage::user(text));
            }
            Err(error) => {
                tracing::warn!(session = %ctx.session_id, %error, "automatic recall publish failed; skipping append");
            }
        }
    }
    // Context updates: compare the current snapshot against the durable baseline
    // and append only the changed lines (or a full snapshot after reset). The
    // text is committed as a synthetic row before it reaches this request, so a
    // failed commit never leaves a request byte the next step cannot replay.
    if let Some(plan) =
        context_updates::preview(&ctx.db, &ctx.session_id, context_snapshot.as_deref(), &rows).await
        && let Some(text) = context_updates::commit(&ctx.bus, &ctx.db, &ctx.session_id, plan).await
    {
        layers.context_snapshot = text.len();
        chat_messages.push(ChatMessage::user(text));
    }

    // Once Relief is active (via a proactive watermark sweep or overflow
    // recovery), replay the persisted projection snapshot for old completed
    // tool results and background-shell notices (durable rows stay untouched)
    // so consecutive requests remain cache-stable. Inactive sessions leave
    // every byte as rendered until a sweep or overflow activates Relief.
    if ctx.relief.is_active(&ctx.db, &ctx.session_id).await? {
        apply_relief_commit(&ctx.db, &ctx.session_id, &mut chat_messages).await?;
    }
    let messages_before_pairing = chat_messages.len();
    let mut request = ChatRequest::new(
        // The router resolves the bare model id; the providerID/modelID
        // qualified form is upstream's provider-adapter vocabulary and
        // has no route here.
        params.model.id.clone(),
        chat_messages,
    );
    // `ChatRequest::new` pairs tool calls by splicing placeholder results into
    // the body, so indices after an assistant message shift. Head layers are
    // before the body; the tail stays immediately after the body.
    let paired = request
        .messages
        .len()
        .saturating_sub(messages_before_pairing);
    // `prefix_end` excludes the final-step assistant suffix appended below:
    // that request-only suffix is never part of the cached transcript prefix.
    let layout = WireLayout::new(
        1 + usize::from(instructions_present),
        head_len,
        None,
        messages_before_pairing + paired,
    );
    // The live turn owns this session: consecutive steps share the identity,
    // so the endpoint can keep their cache prefix on one key.
    request.set_routing_session_id(&ctx.session_id);
    request.responses_replay_state = responses_replay_for(ctx, params, &rows)?;
    request.tools = ctx.tools.definitions_shared();
    // The session's selected reasoning level (model variant) rides every
    // chat turn; no selection leaves the field off the wire.
    request.apply_reasoning_effort(params.model.variant.as_deref());
    if params.final_step {
        apply_final_step(&mut request);
        layers.final_step = MAX_STEPS_PROMPT.len();
    }
    let live = &rows[super::context::compaction_boundary(rows.iter())..];
    let checkpoint = match live.first() {
        Some(Message::Compaction(item))
            if matches!(
                item.compaction,
                ox_schema::message::Compaction::Completed(_)
            ) =>
        {
            Some(item.id.as_str())
        }
        _ => None,
    };
    let previous = live.iter().rev().find_map(|row| {
        let Message::Assistant(assistant) = row else {
            return None;
        };
        Some((assistant, assistant_tokens(row)?))
    });
    let reported = if let Some(prior) = retry.as_ref() {
        prior.prior_input(floor, checkpoint)
    } else if let Some((assistant, input)) = previous
        && assistant.model == *params.model
    {
        let prior = crate::mctx::budget::InputOrigin {
            assistant: &assistant.id,
            floor,
            checkpoint,
        };
        prior
            .accepts(&ctx.db, &ctx.session_id)
            .await?
            .then_some(input)
    } else {
        None
    };
    if let Some(text) = continuation {
        request.messages.push(ChatMessage::user(text));
    }
    // Admit once after assembling the final request body, before letting background work claim a slot.
    let budget = ctx.budget_for(params.model, system_static.len());
    let prepared = PreparedRequest {
        request,
        layout,
        layers,
        recorded: false,
        foldable: has_foldable_history(live),
        refresh_on_retry: in_flight,
        origin: RequestBoundary {
            floor,
            checkpoint: checkpoint.map(str::to_owned),
            reported,
        },
    }
    .admit(ctx, params, budget, schedule, retry)
    .await?;
    if *schedule && retry.is_none() && budget.window().is_none() && ctx.config.magic_context.enabled
    {
        super::super::historian_trigger::mctx_historian(
            ctx,
            budget,
            floor,
            params.model.variant.clone(),
            super::super::historian_trigger::PrefixContext {
                system_static,
                instructions: instructions_initial,
                head_m0,
                head_m1,
                model_id: params.model.id.clone(),
                provider_id: params.model.provider_id.clone(),
                tools: ctx.tools.definitions_shared(),
            },
        );
    }
    Ok(prepared)
}

/// Pending user text has to survive verbatim. A checkpoint alone, a retry's
/// empty assistant row and request decorations aren't new work for a fold.
/// The checkpoint writer has the final say on the safe prefix and its size.
fn has_foldable_history(live: &[Message]) -> bool {
    // Synthetic inputs are user turns on the wire. A trailing batch has not
    // been consumed; decorating it doesn't turn it into compressible history.
    let consumed = live.iter().rposition(|row| match row {
        Message::Idle { .. } => true,
        Message::Assistant(reply) => reply.time.completed.is_some() && !reply.content.is_empty(),
        _ => false,
    });
    for (index, row) in live.iter().enumerate() {
        match row {
            Message::Synthetic { .. } if consumed.is_none_or(|end| index > end) => continue,
            Message::User { prompt, .. }
                if !prompt.skills.as_deref().unwrap_or_default().is_empty()
                    || !prompt.agents.as_deref().unwrap_or_default().is_empty() =>
            {
                return false;
            }
            Message::Assistant(assistant) => {
                if assistant.time.completed.is_none()
                    || !assistant.content.iter().all(foldable_part)
                {
                    return false;
                }
                if !assistant.content.is_empty() {
                    return true;
                }
            }
            Message::Synthetic { text, metadata, .. } | Message::System { text, metadata, .. }
                if !text.is_empty() =>
            {
                let decoration = context_updates::message_marker(row).is_some()
                    || metadata.as_ref().is_some_and(|meta| {
                        meta.get("source").and_then(serde_json::Value::as_str) == Some("recall")
                            || meta.contains_key("instructions")
                            || meta
                                .get("notice")
                                .is_some_and(|notice| notice == "instructions")
                    });
                if !decoration {
                    return true;
                }
            }
            Message::Skill { text, .. } if !text.is_empty() => {
                return true;
            }
            Message::Shell {
                status: ox_schema::support::ShellStatus::Running,
                ..
            } => return false,
            _ => {}
        }
    }
    false
}

/// Mirror compaction's foldable tool boundary on typed rows without
/// serializing the transcript or copying result payloads.
fn foldable_part(part: &ox_schema::message::AssistantContent) -> bool {
    use ox_schema::message::{AssistantContent, ToolState};
    use ox_schema::support::Content;
    let AssistantContent::Tool { state, .. } = part else {
        return true;
    };
    match state.as_ref() {
        ToolState::Completed { content, .. } => content
            .iter()
            .all(|item| matches!(item, Content::Text { .. } | Content::File { .. })),
        ToolState::Error { content, .. } => content.is_none(),
        ToolState::Streaming { .. } | ToolState::Running { .. } => false,
    }
}

#[test]
fn retry_can_cross_the_background_threshold_once() {
    use ox_context::budget::{Budget, BudgetConfig};
    let original = Budget::derive(BudgetConfig::default(), Some(100), None);
    let smaller = Budget::derive(BudgetConfig::default(), Some(98), None);
    for (budget, estimate) in [(&original, 80), (&smaller, 79)] {
        let mut schedule = true;
        let first = compression::before_send(&original, None, 79, true);
        assert_eq!(admitted_pressure(first, &mut schedule), Pressure::Send);
        let retry = || compression::before_send(budget, None, estimate, true);
        assert_eq!(
            admitted_pressure(retry(), &mut schedule),
            Pressure::Background(estimate as i64)
        );
        assert_eq!(admitted_pressure(retry(), &mut schedule), Pressure::Send);
        assert_eq!(
            admitted_pressure(Pressure::Pause, &mut schedule),
            Pressure::Pause
        );
    }
}

#[test]
fn file_history_is_foldable_while_skills_and_agents_are_not() {
    use serde_json::json;
    let user = json!({"type":"user", "id":"u", "time":{"created":1}, "text":"see file",
         "files":[{"mime":"image/png", "data":"YQ==", "source":{"type":"inline"}}]});
    let assistant = json!({"type":"assistant", "id":"a", "time":{"created":2,"completed":3}, "agent":"apex",
         "model":{"id":"m","providerID":"p"}, "content":[{"type":"text","text":"done"}]});
    let rows: [Message; 2] =
        serde_json::from_value(json!([user.clone(), assistant.clone()])).unwrap();
    assert!(
        has_foldable_history(&rows),
        "attachment files fold as placeholders"
    );
    let pending: [Message; 1] = serde_json::from_value(json!([user.clone()])).unwrap();
    assert!(
        !has_foldable_history(&pending),
        "a pending file prompt is not history"
    );
    for (field, attachment) in [
        ("skills", json!([{"id":"s", "name":"skill"}])),
        ("agents", json!([{"name":"agent"}])),
    ] {
        let mut blocked = user.clone();
        blocked[field] = attachment;
        let rows: [Message; 2] =
            serde_json::from_value(json!([blocked, assistant.clone()])).unwrap();
        assert!(
            !has_foldable_history(&rows),
            "a user row with {field} cannot fold"
        );
    }
    let tool_row: [Message; 1] = serde_json::from_value(json!([{
        "type":"assistant", "id":"tool", "time":{"created":2,"completed":3}, "agent":"apex",
        "model":{"id":"m","providerID":"p"},
        "content":[{"type":"tool", "id":"call", "name":"read", "time":{"created":2},
            "state":{"status":"completed", "input":{},
                "content":[{"type":"file", "uri":"data:image/png;base64,YQ==", "mime":"image/png", "name":"shot.png"}]}}]
    }]))
    .unwrap();
    assert!(
        has_foldable_history(&tool_row),
        "a completed tool file result is foldable"
    );
}

#[test]
fn retries_only_keep_the_last_report_on_the_same_prefix() {
    let origin = RequestBoundary {
        floor: 5,
        checkpoint: Some("old".into()),
        reported: Some(90),
    };
    assert_eq!(origin.prior_input(5, Some("old")), Some(90));
    assert_eq!(origin.prior_input(6, Some("old")), None);
    assert_eq!(origin.prior_input(5, Some("new")), None);
    assert_eq!(origin.prior_input(5, None), None);
}

#[test]
fn pending_prompt_and_request_decorations_are_not_history() {
    let prompt: Message = serde_json::from_value(serde_json::json!({
        "type":"user", "id":"user", "time":{"created":1}, "text":"pending"
    }))
    .unwrap();
    let mut rows = vec![prompt];
    assert!(!has_foldable_history(&rows));
    rows.push(
        serde_json::from_value(serde_json::json!({
            "type":"synthetic", "id":"ctx", "time":{"created":2}, "text":"updates",
            "metadata":{"source":"context_update"}
        }))
        .unwrap(),
    );
    assert!(!has_foldable_history(&rows));
    rows.push(
        serde_json::from_value(serde_json::json!({
            "type":"system", "id":"instructions", "time":{"created":3}, "text":"updated",
            "metadata":{"notice":"instructions", "instructions":{"AGENTS.md":"changed"}}
        }))
        .unwrap(),
    );
    assert!(
        !has_foldable_history(&rows),
        "instruction deltas are decorations too"
    );
    rows.insert(
        0,
        serde_json::from_value(serde_json::json!({
            "type":"synthetic", "id":"previous", "time":{"created":0}, "text":"previous context"
        }))
        .unwrap(),
    );
    assert!(
        !has_foldable_history(&rows[..1]),
        "a synthetic prompt alone cannot shrink"
    );
    assert!(
        !has_foldable_history(&rows),
        "a later steer hasn't consumed the synthetic input"
    );
    rows.remove(0);
    rows.push(
        serde_json::from_value(serde_json::json!({
            "type":"idle", "id":"end", "time":{"created":4}, "outcome":"succeeded"
        }))
        .unwrap(),
    );
    assert!(
        has_foldable_history(&rows),
        "the client input is now history"
    );
}

/// Replay state is attached only when the current route still points at the
/// endpoint that produced it. The wire rechecks the model and protocol marker;
/// this gate owns provider and endpoint identity.
fn responses_replay_for(
    ctx: &DrainCtx,
    params: &StepParams,
    messages: &[Message],
) -> Result<Option<Arc<ResponsesReplayState>>> {
    let Some(provider) = ctx.config.llm.provider(&params.model.provider_id) else {
        return Ok(None);
    };
    if provider.protocol != Some(Protocol::Responses) {
        return Ok(None);
    }
    let Some(state) = responses_replay_state(messages) else {
        check_responses_after_compaction(
            false,
            responses_compacted(messages),
            responses_state_mode(ctx, params)?,
        )?;
        return Ok(None);
    };
    let endpoint = responses_url(&provider.base_url);
    let origin = ResponsesOrigin::new(&params.model.provider_id, &endpoint, &state.protocol_marker);
    let wire_model = ctx
        .config
        .llm
        .models
        .get(&params.model.id)
        .and_then(|route| {
            route
                .candidates
                .iter()
                .find(|candidate| candidate.provider == params.model.provider_id)
        })
        .map_or(params.model.id.as_str(), |candidate| {
            candidate.model.as_str()
        });
    Ok(state.matches(&origin, wire_model).then_some(state))
}

/// A chained Responses session cannot continue across a checkpoint: the raw
/// items it needs were intentionally dropped. Manual mode simply falls back to
/// the readable history.
fn check_responses_after_compaction(
    has_replay_state: bool,
    compacted: bool,
    mode: ResponsesStateMode,
) -> Result<()> {
    if !has_replay_state && compacted && mode != ResponsesStateMode::Manual {
        anyhow::bail!(
            "Responses: checkpoint dropped native replay state; reset the state or use manual mode"
        );
    }
    Ok(())
}

/// Effective Responses state mode for the selected route, using the same
/// provider/candidate layering as the transport (without parsing overrides).
fn responses_state_mode(ctx: &DrainCtx, params: &StepParams) -> Result<ResponsesStateMode> {
    let provider = ctx
        .config
        .llm
        .responses_options_providers
        .get(&params.model.provider_id);
    let candidate = ctx
        .config
        .llm
        .models
        .get(&params.model.id)
        .and_then(|route| {
            route
                .candidates
                .iter()
                .position(|candidate| candidate.provider == params.model.provider_id)
        })
        .and_then(|index| {
            ctx.config
                .llm
                .responses_options_candidates
                .get(&(params.model.id.clone(), index))
        });
    merge_options(provider, candidate, None)
        .map(|options| options.state_mode())
        .map_err(|error| anyhow::anyhow!("Responses options: {error}"))
}

/// Final-step request shape (upstream llm.ts): keep `tools` so the provider
/// cache prefix survives, forbid calling them, and end the history with
/// [`MAX_STEPS_PROMPT`] as an assistant message. Runs after
/// `ChatRequest::new` (which pairs tool results), so the appended text-only
/// message cannot disturb pairing.
fn apply_final_step(request: &mut ChatRequest) {
    request.tool_choice = ToolChoice::None;
    request.messages.push(ChatMessage::Assistant {
        content: Some(MAX_STEPS_PROMPT.to_owned()),
        tool_calls: None,
        reasoning_content: None,
        replay_state: None,
    });
}

/// The typed text of the current turn plus up to two preceding user turns,
/// when this request is that turn's opening request: `None` unless the
/// transcript's trailing row is the user prompt (a later step trails tool
/// output) and the joined text carries enough characters to retrieve anything.
///
/// The rows are the request *view*, so their text carries the overlay's `§N§`
/// prefix. That prefix is not something the user typed: leaving it in would
/// make its number a query token (the tagger's `§1§` becomes the word `1`) and
/// every turn would match whatever the corpus says about that number. The same
/// strip the persistence boundary applies removes it on every included turn.
/// The final query is the only owned `String` kept; per-turn views borrow from
/// the stripped text, but `strip_copied_tag_notation` may return `Cow::Owned`
/// when it removes an overlay tag (up to `RECALL_TURN_LIMIT` buffers).
fn recall_query(rows: &[Message]) -> Option<String> {
    if !matches!(rows.last(), Some(Message::User { .. })) {
        return None;
    }
    // `strip_copied_tag_notation` returns an owned value when it removes a
    // tag, so keep every view alive until the query has been assembled.
    let mut stripped: [Cow<'_, str>; RECALL_TURN_LIMIT] = Default::default();
    let mut found = 0;
    for message in rows.iter().rev() {
        let Message::User { prompt, .. } = message else {
            continue;
        };
        stripped[found] = strip_copied_tag_notation(&prompt.text);
        found += 1;
        if found == RECALL_TURN_LIMIT {
            break;
        }
    }

    let mut selected: [&str; RECALL_TURN_LIMIT] = ["", "", ""];
    let mut selected_count = 0;
    let mut used_chars = 0;
    for text in stripped.iter().take(found) {
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let separator = usize::from(selected_count > 0);
        let budget = (RECALL_QUERY_CHARS - used_chars - separator).min(RECALL_TURN_CHARS);
        if budget == 0 {
            break;
        }
        let end: usize = text.chars().take(budget).map(char::len_utf8).sum();
        let piece = &text[..end];
        if selected[..selected_count].contains(&piece) {
            continue;
        }
        used_chars += piece.chars().count() + separator;
        selected[selected_count] = piece;
        selected_count += 1;
    }
    if used_chars < RECALL_MIN_QUERY_CHARS {
        return None;
    }

    let capacity: usize = selected[..selected_count]
        .iter()
        .map(|piece| piece.len())
        .sum::<usize>()
        + selected_count
        - 1;
    let mut query = String::with_capacity(capacity);
    for piece in selected.iter().take(selected_count) {
        if !query.is_empty() {
            query.push(' ');
        }
        query.push_str(piece);
    }
    Some(query)
}

/// The automatic-recall block for this request, or `None` when recall is
/// inactive or nothing matched. Search is read-only and best-effort: a turn
/// must never stall or fail because a hint could not be retrieved, and a
/// session with memory switched off recalls no memories (a failed read of the
/// switch is treated as "on"). Shared by live assembly and the same-model
/// compaction prefix so both see the same block.
pub(crate) async fn recall_block(
    ctx: &DrainCtx,
    rows: &[Message],
    context_snapshot: Option<&str>,
) -> Option<String> {
    if !ctx.config.magic_context.enabled {
        return None;
    }
    let query = recall_query(rows)?;
    let project = ctx.directory.to_string_lossy();
    let sources = match crate::mctx::memory_mode::mode_of(&ctx.db, &ctx.session_id).await {
        Ok(mode) if !mode.is_on() => search::SourceFilter::RECALL.without(search::Source::Memory),
        _ => search::SourceFilter::RECALL,
    };
    let request = search::SearchRequest {
        project: project.as_ref(),
        session_id: &ctx.session_id,
        // Recall stays on this session: a wider scope adds noise and
        // puts a project-wide scan on every turn.
        compartment_scope: search::CompartmentScope::Session,
        query: &query,
        sources,
        limit: RECALL_CANDIDATE_LIMIT,
        from_ms: None,
        to_ms: None,
    };
    // No embedder on this path (it belongs to the `ctx_search` tool), so a
    // hint is lexical.
    match search::search(&ctx.db, None, &request).await {
        Ok(mut hits) => {
            // The tail context may already show these handles; drop them
            // before the renderer spends its three-line budget. This borrows
            // the tail before it moves into the trailing message.
            search::retain_visible_recall(&mut hits, context_snapshot);
            search::render_recall_block(&hits)
        }
        Err(error) => {
            tracing::debug!(session = %ctx.session_id, error = %error, "automatic recall failed");
            None
        }
    }
}

/// Read-only preview of the live request's in-memory instruction update: the
/// same `instructions::preview` + `render_updates` decision `sync_instructions`
/// makes, without publishing, applying or persisting anything. The baseline
/// must already be seeded/loaded by `instructions::ensure`; a missing entry
/// fails closed.
pub(crate) fn instruction_update_preview(
    observed: &[prompt::Observed],
    rows: &[Message],
    baselines: &Mutex<HashMap<String, instructions::Baseline>>,
    session_id: &str,
) -> Result<Option<String>> {
    let baselines = super::super::lock(baselines);
    let Some(baseline) = baselines.get(session_id) else {
        anyhow::bail!("instruction baseline missing for session {session_id} after ensure");
    };
    let preview = instructions::preview(observed, rows, Some(baseline))?;
    if preview.deltas.is_empty() {
        return Ok(None);
    }
    Ok(Some(instructions::render_updates(&preview.deltas)))
}

/// Per-step keyed-instruction sync: diff current sources against what the
/// wire shows, publish durable delta rows, and return the update text for
/// this request's tail. The baseline is seeded/loaded by `instructions::ensure`
/// in `build_request`; a fresh one logs the injection-surface accounting once
/// (`injection baseline`). If the baseline entry vanished concurrently, fail
/// closed rather than creating an unpersisted baseline here.
async fn sync_instructions(
    ctx: &DrainCtx,
    observed: &[prompt::Observed],
    rows: &[Message],
    system0_bytes: usize,
    tool_count: usize,
    fresh_baseline: bool,
) -> Result<(Arc<str>, Option<String>)> {
    let (preview, baseline_sizes) = {
        let baselines = super::super::lock(&ctx.instruction_baselines);
        let Some(baseline) = baselines.get(&ctx.session_id) else {
            anyhow::bail!(
                "instruction baseline missing for session {} after ensure",
                ctx.session_id
            );
        };
        // The sizes are pure from `observed`, so they can be reported after
        // the lock is released: tracing must not hold the baseline mutex.
        let preview = instructions::preview(observed, rows, Some(baseline))?;
        let sizes =
            fresh_baseline.then(|| prompt::injection_sizes(observed, system0_bytes, tool_count));
        (preview, sizes)
    };
    if let Some(sizes) = baseline_sizes {
        tracing::info!(
            session = %ctx.session_id,
            system0_bytes = sizes.system0_bytes,
            mcp_bytes = sizes.mcp_bytes,
            skills_bytes = sizes.skills_bytes,
            skills_catalog = ?sizes.skills_catalog,
            instructions_bytes = sizes.instructions_bytes,
            date_bytes = sizes.date_bytes,
            env_bytes = sizes.env_bytes,
            tools = sizes.tools,
            total_bytes = sizes.total_bytes,
            estimated_tokens = sizes.estimated_tokens,
            "injection baseline"
        );
    }
    let instructions::Preview { initial, deltas } = preview;
    if deltas.is_empty() {
        return Ok((initial, None));
    }
    let text = instructions::render_updates(&deltas);
    let delta = instructions::delta_record(&deltas);
    if let Err(error) = ctx
        .bus
        .publish(SessionEventData::SessionInstructionsUpdated {
            session_id: ctx.session_id.clone(),
            delta,
            sources: instructions::source_records(&deltas),
            text: Some(text.clone()),
        })
        .await
    {
        tracing::warn!(session = %ctx.session_id, %error, "instruction update publish failed");
        return Ok((initial, None));
    }
    {
        let mut baselines = super::super::lock(&ctx.instruction_baselines);
        let Some(baseline) = baselines.get_mut(&ctx.session_id) else {
            anyhow::bail!(
                "instruction baseline missing for session {} while applying deltas",
                ctx.session_id
            );
        };
        instructions::apply(deltas, baseline);
    }
    instructions::persist(&ctx.db, &ctx.instruction_baselines, &ctx.session_id).await;
    Ok((initial, Some(text)))
}
