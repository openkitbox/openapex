use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};

use crate::completion;
use crate::mctx::compartments::{self, NewCompartment, Tiers};
use crate::mctx::historian_validate::{self, ValidateOptions, ValidationFailure};
use crate::mctx::promotion;
use crate::runner::step::usage;
use crate::runner::step::usage::{RequestKind, WireDiagnostic};
use crate::runner::wire_prefix;
use crate::runner::wire_prefix::WireLayout;
use ox_core::config::Config;
use ox_llm::chat_completions::chat::Chat;
use ox_llm::chat_completions::wire::{ChatRequest, ToolDef};
use ox_schema::id::{id, now_millis};
use ox_schema::message::{Compaction, Message};

use super::chunk::Chunk;
use super::prompt::{
    CompartmentPromptInputs, HISTORIAN_SYSTEM_PROMPT, PrefixRequest,
    build_compartment_agent_prompt, build_historian_repair_prompt, build_prefixed_instruction,
    historian_request_with_prompt, prefixed_request,
};

/// Lifecycle of one `mc_historian_run` row (the `state` column).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    /// Claimed, completion in flight.
    Running,
    /// Completion returned, validated and published.
    Completed,
    /// The completion failed; the row carries the error text.
    Failed,
    /// Left `running` by a process that died, settled at startup.
    Aborted,
}

impl RunState {
    /// The column spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            RunState::Running => "running",
            RunState::Completed => "completed",
            RunState::Failed => "failed",
            RunState::Aborted => "aborted",
        }
    }
}

/// What one run needs from its host: the store, the policy and catalogue its
/// slices use, and the mockable chat seam (the same one the runner drives).
pub struct RunCtx<'a, 'historian> {
    pub db: &'a ox_db::Db,
    pub config: &'a Config,
    pub chat: &'a Arc<dyn Chat>,
    /// The current physical route limits, never the display projection.
    pub catalog: &'a ox_llm::model_catalog::ModelCatalog,
    /// Looked up against the actual provider and model on every ordinary attempt.
    pub(crate) calibrations: &'a crate::mctx::calibration::Store,
    /// The compression model resolved by the caller. It is both the primary
    /// wire model and the anchor for the budget's fold window: no second
    /// resolution and no catalogue default happens on this path.
    pub primary_model: &'a ox_schema::support::ModelRef,
    /// The session's policy captured at trigger time; detached runs never
    /// re-read a mutable session selection.
    ///
    /// Borrowed, not owned: the host (the pressure event) lives for the whole
    /// run it starts and lends the same policy to every fold it executes, so
    /// a per-fold copy of the string would buy nothing.
    pub reasoning_effort: Option<&'historian str>,
    /// The session's live model, the one the user is actually talking to.
    /// A run whose primary model fails before producing output retries once
    /// through it ([`ModelChain`]); `None` leaves no transport fallback.
    pub(crate) session_model: Option<&'a ox_schema::support::ModelRef>,
    /// Shared embeddings client for best-effort semantic dedup and vector
    /// persistence during promotion (always invoked before opening `WriteTx`).
    pub embedder: Option<&'a crate::mctx::embed::Embedder>,
}

/// The models a hidden completion may try, in order: the caller's resolved
/// primary and, when it is a different one, the model the session runs with.
/// The fallback exists because the two are usually different deployments: a
/// cheap summarizer behind one gateway going down must not stall every fold
/// while the main model is answering fine.
///
/// Only a failure *before any output* moves down the chain — a transport
/// error, a timeout, an endpoint the router could not reach. A completion that
/// arrived but did not validate is a model answer and is repaired on the same
/// model; switching would mix two models' readings of one chunk.
///
/// Reference: codex `compact_model_fallback.rs` — compaction that failed on
/// the previous model is retried once on the current one when they differ.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ModelChain<'a> {
    primary: &'a ox_schema::support::ModelRef,
    fallback: Option<&'a ox_schema::support::ModelRef>,
}

impl<'a> ModelChain<'a> {
    pub(crate) fn from_primary(
        primary: &'a ox_schema::support::ModelRef,
        fallback: Option<&'a ox_schema::support::ModelRef>,
    ) -> Self {
        let fallback = fallback
            .filter(|model| model.provider_id != primary.provider_id || model.id != primary.id);
        Self { primary, fallback }
    }

    /// The model a completion starts with.
    pub(crate) fn primary(&self) -> &ox_schema::support::ModelRef {
        self.primary
    }

    /// The model to try after `current` failed before producing output:
    /// the fallback when `current` is the primary, nothing further after
    /// that (one step down, never a loop).
    pub(crate) fn next_after(
        &self,
        current: &ox_schema::support::ModelRef,
    ) -> Option<&ox_schema::support::ModelRef> {
        if current.provider_id != self.primary.provider_id || current.id != self.primary.id {
            return None;
        }
        self.fallback
    }
}

/// The live request a run's messages can begin with (plan A3): the bytes the
/// step request sent for the same rows, so the hidden completion reuses the
/// provider's cached prefix instead of re-reading the conversation cold.
///
/// Every field borrows from the live request's own assembly — the frozen head
/// halves, the static system layer and the session's initial instruction render
/// come from `runner::step::request`, the region from
/// [`build_chat_messages`](crate::runner::step::build_chat_messages) — because a
/// value rebuilt here would be a second renderer and drift from the bytes the
/// provider already holds.
pub struct Prefix<'a> {
    /// The request's first message: the static system layer.
    pub system_static: &'a str,
    /// The request's second message: the session's initial instruction render.
    pub instructions: &'a str,
    /// The frozen head halves (`m[0]`, `m[1]`), as the live request sends them.
    pub head: [Option<&'a str>; 2],
    /// The live transcript rows the prefix covers, decoded and overlaid. It
    /// **must begin at the head boundary** — see [`prefixed_request`].
    pub region: &'a [Message],
    /// The live request's tool definitions, borrowed from the step that fired
    /// this run: providers render the tools array ahead of the messages, so it
    /// is part of the prefix ([`prefixed_request`]).
    pub tools: &'a Arc<Vec<ToolDef>>,
}

/// One run's inputs. The caller (Task 9) resolves the chunk and the context
/// blocks; this keeps [`run`] a pure orchestration.
pub struct RunPlan<'a> {
    /// Owning session.
    pub session_id: &'a str,
    /// The session's project: promoted facts land in its memories.
    pub project: &'a str,
    /// The chunk to summarize, with the ordinals validation checks against.
    pub chunk: &'a Chunk,
    /// The first attempt this run makes; a retry increments the row's attempt.
    pub attempt: i64,
    /// The context blocks assembled for the prompt (the chunk text is taken from
    /// [`Chunk::text`], not from this).
    pub prompt: CompartmentPromptInputs<'a>,
    /// The live request this run's messages continue, when the caller could
    /// produce it. `None` sends the fail-open shape: the chunk rendered as the
    /// prompt's transcript, in an independent two-message request.
    pub prefix: Option<Prefix<'a>>,
    /// Original merged row and token calibration for an oversized checkpoint.
    pub(crate) checkpoint: Option<CheckpointRun<'a>>,
}

pub(crate) struct CheckpointRun<'a> {
    pub row: &'a serde_json::Value,
    pub ratio: f64,
}

/// A settled run: the published compartments and the raw completion that
/// produced them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutcome {
    /// The `mc_historian_run` row id.
    pub run_id: String,
    /// The completion's text, verbatim (the last attempt's).
    pub text: String,
    /// The attempt the run settled with.
    pub attempt: i64,
    /// The `mc_compartments` rows published, in covered order. Shorter than the
    /// model's compartment count when validation withheld the provisional last
    /// one (the default boundary healing), never empty.
    pub compartment_ids: Vec<String>,
    /// The run's memory-promotion side channels, also stored on the run row.
    pub side_channels: SideChannels,
}

/// Total completion attempts one run may make, including the first
/// (`plan.attempt` counts up from there).
///
/// The reference retries an invalid output by re-prompting the *next* model in
/// its fallback chain (`historian.rs::run_historian_firing`), so its bound is the
/// chain's length; ox drives a single model, so it re-prompts the same one a
/// fixed number of times. Three is one original plus two repairs — enough for the
/// common truncation and mismatched-close failures to self-correct. A validation
/// failure is a *model* failure, so the same chunk is retried on the same
/// model; a transport failure is retried only as one step down the
/// [`ModelChain`], and counts against the same bound.
pub const HISTORIAN_MAX_ATTEMPTS: i64 = 3;

/// The longest one historian completion may take before it counts as a
/// transport failure: five minutes. A stream that stalls without closing
/// would otherwise hold the session's run slot for the life of the process.
pub const HISTORIAN_COMPLETION_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// How long a `running` row stays authoritative without a heartbeat:
/// [`HISTORIAN_COMPLETION_TIMEOUT`] with a full attempt's margin, so a live
/// run — whose every attempt stamps `updated_at` — is never pre-empted, and
/// one orphaned by a process that lost its connection (not its life, which
/// [`settle_running_runs`] handles) is reclaimed by the next pressure event
/// instead of blocking the session until restart.
pub const HISTORIAN_LEASE: Duration = Duration::from_secs(2 * 5 * 60 + 60);

/// Output reserved by both checkpoint preflight and final slice preparation.
const CHECKPOINT_OUTPUT_TOKENS: usize = 4096;

/// Longest failure string persisted to `mc_historian_run.error` (bytes).
const MAX_FAILURE_DETAIL_BYTES: usize = 500;

/// Longest head of a rejected completion the validation-failure WARN carries
/// (characters). A completion is worth reading where the parser stopped and how
/// the model opened, not in full: one line per attempt must stay bounded.
const REJECTED_HEAD_CHARS: usize = 1500;

/// A chunk became stale after its run was claimed; it must settle aborted.
#[derive(Debug, thiserror::Error)]
#[error("historian chunk no longer starts at the stored coverage boundary")]
struct StaleBoundary;

/// A timeout is a transport failure with a stable type for terminal diagnostics.
#[derive(Debug, thiserror::Error)]
#[error("historian completion timed out after {0}s")]
struct HistorianTimeout(u64);

/// Diagnostic-only terminal failure categories. Business decisions continue to
/// use concrete error types at their owners; this classification never drives
/// retry or publication behavior.
#[derive(Debug, Clone, Copy)]
enum TerminalFailureClass {
    Validation,
    Transport,
    Timeout,
    OutputLimit,
    Admission,
    StaleBoundary,
    Other,
}

impl TerminalFailureClass {
    fn as_str(self) -> &'static str {
        match self {
            Self::Validation => "validation",
            Self::Transport => "transport",
            Self::Timeout => "timeout",
            Self::OutputLimit => "output_limit",
            Self::Admission => "admission",
            Self::StaleBoundary => "stale_boundary",
            Self::Other => "other",
        }
    }
}

fn classify_terminal_error(error: &anyhow::Error) -> TerminalFailureClass {
    if error.is::<ValidationFailure>() {
        TerminalFailureClass::Validation
    } else if error.is::<StaleBoundary>() {
        TerminalFailureClass::StaleBoundary
    } else if error.is::<HistorianTimeout>() {
        TerminalFailureClass::Timeout
    } else if error.is::<completion::OutputByteLimit>() {
        TerminalFailureClass::OutputLimit
    } else if error.is::<ArchiveTooLarge>() {
        TerminalFailureClass::Admission
    } else if error
        .chain()
        .any(|cause| cause.downcast_ref::<ox_llm::error::ChatError>().is_some())
    {
        TerminalFailureClass::Transport
    } else {
        TerminalFailureClass::Other
    }
}

/// Bound [`completion::collect_text_with_limit`] by the final reserve of this
/// attempt (including repairs and model changes) and the per-attempt deadline.
async fn collect_text_bounded(
    chat: &Arc<dyn Chat>,
    request: &ChatRequest,
    provider: &str,
) -> Result<String> {
    // Match checkpoint slices' byte ceiling; never fall back to unbounded buffering.
    let max_bytes = request
        .max_tokens
        .filter(|&tokens| tokens > 0)
        .and_then(|tokens| usize::try_from(tokens).ok())
        .and_then(|tokens| tokens.checked_mul(16))
        .context("invalid historian output reserve")?;
    let collect = completion::collect_text_with_limit(
        chat,
        request,
        Some(provider),
        "historian",
        Some(max_bytes),
    );
    match tokio::time::timeout(HISTORIAN_COMPLETION_TIMEOUT, collect).await {
        Ok(result) => result,
        Err(_) => Err(HistorianTimeout(HISTORIAN_COMPLETION_TIMEOUT.as_secs()).into()),
    }
}

/// Importance a validated compartment gets when the model omitted the attribute.
const DEFAULT_COMPARTMENT_IMPORTANCE: i64 = 50;

/// The request shape one attempt sends, carrying that shape's task text.
///
/// The two shapes differ only in what the model is asked to read: the prefixed
/// one continues the live conversation the provider already holds and states its
/// task after it ([`prefixed_request`]); the flat one formats the whole chunk as
/// the prompt's own transcript ([`historian_request_with_prompt`]). The prefixed
/// shape is the normal path because it hits the provider's cached prefix; the
/// flat one is the fallback for a model that answered the live conversation
/// instead of the chunk ([`needs_flat_retry`]).
#[derive(Debug, Clone, Copy)]
enum AttemptShape<'a> {
    /// The live prefix, with the instruction naming the chunk's blocks.
    Prefixed(&'a str),
    /// The chunk formatted as the prompt itself.
    Flat,
}

impl AttemptShape<'_> {
    /// The shape's name in logs.
    fn as_str(self) -> &'static str {
        match self {
            AttemptShape::Prefixed(_) => "prefixed",
            AttemptShape::Flat => "flat",
        }
    }
}

/// Whether a reply is a non-answer the other request shape should be tried on:
/// a completion carrying no compartment at all.
///
/// The observed failure is a completion that is the bare `<output>` tag — the
/// model wrote the envelope and nothing inside it — while the same historian
/// answers other sessions. That is a shape failure: the prefixed request
/// continues an unrelated live conversation, and the model answered that
/// conversation. The test is the structural marker the contract asks for, the
/// opening `<compartment start=` of a compartment element: a reply that merely
/// mentions the tag in prose ("the model wrote `<compartment>` here") is not a
/// document and is retried too, while a reply that does open a compartment,
/// however wrong its ranges, is a content answer and is repaired in the same
/// shape instead.
#[must_use]
fn needs_flat_retry(text: &str) -> bool {
    let text = text.trim();
    text.is_empty() || !text.contains("<compartment start=")
}

/// The flat shape's task text, built at the first flat attempt and kept for any
/// later one: the whole chunk rendered as the prompt's transcript. A prefixed
/// run pays this cost only when it falls back — the normal path never builds it.
fn flat_prompt_for<'prompt>(
    plan: &RunPlan<'_>,
    cache: &'prompt mut Option<String>,
) -> &'prompt str {
    cache
        .get_or_insert_with(|| build_compartment_agent_prompt(&plan.prompt))
        .as_str()
}

/// Only capacity rejections can improve by shrinking the chunk. In particular,
/// do not retry missing metadata or transport failures on the shrink ladder.
#[derive(Debug, thiserror::Error)]
#[error("historian request does not fit the routed model")]
pub(crate) struct ArchiveTooLarge;

/// Like MC's historian_producer, ask for up to 32k for a full XML document.
/// A short window may cap that, but must still hold a checkpoint-sized reply
/// (or the provider's entire smaller output allowance). Never invent a window.
fn admit_archive(
    request: &mut ChatRequest,
    limits: ox_llm::model_catalog::RuntimeLimits,
    ratio: f64,
) -> Result<()> {
    anyhow::ensure!(!limits.stale, "historian catalogue is stale");
    anyhow::ensure!(
        limits.shared_context.tokens().is_some(),
        "historian window is unknown"
    );
    const MAX_OUTPUT: u64 = 32_000;
    let requested = limits
        .output
        .known_cap()
        .unwrap_or(MAX_OUTPUT)
        .min(MAX_OUTPUT);
    request.max_tokens = Some(requested);
    let bill = crate::runner::measure_request(request, ratio)?;
    let output = crate::runner::request_output(&bill, limits, request.max_tokens)
        .map_err(|_| ArchiveTooLarge)?
        .ok_or(ArchiveTooLarge)?;
    if bill.unsupported_media || output < requested.min(CHECKPOINT_OUTPUT_TOKENS as u64) {
        return Err(ArchiveTooLarge.into());
    }
    // The selected cap cannot add digits to the measured wire body.
    request.max_tokens = Some(output);
    Ok(())
}

struct ArchiveRequest {
    request: ChatRequest,
    layout: WireLayout,
    kind: RequestKind,
}

fn build_archive_request(
    ctx: &RunCtx<'_, '_>,
    plan: &RunPlan<'_>,
    model: &ox_schema::support::ModelRef,
    shape: AttemptShape<'_>,
    flat_prompt: &mut Option<String>,
    repair: Option<&(String, String)>,
) -> ArchiveRequest {
    let base = match shape {
        AttemptShape::Prefixed(instruction) => instruction,
        AttemptShape::Flat => flat_prompt_for(plan, flat_prompt),
    };
    let repaired = repair.map(|(text, error)| build_historian_repair_prompt(base, text, error));
    let instruction = repaired.as_deref().unwrap_or(base);
    let (mut request, layout, kind) = match &plan.prefix {
        Some(prefix) if matches!(shape, AttemptShape::Prefixed(_)) => {
            let request = prefixed_request(PrefixRequest {
                model,
                system_static: prefix.system_static,
                instructions: prefix.instructions,
                head: &prefix.head,
                region: prefix.region,
                tail: None,
                instruction_update: None,
                recall: None,
                tools: prefix.tools,
                role_prompt: HISTORIAN_SYSTEM_PROMPT,
                instruction,
                reasoning_effort: ctx.reasoning_effort,
            });
            let layout = WireLayout::prefixed(
                request.messages.len(),
                !prefix.instructions.is_empty(),
                prefix.head.iter().flatten().count(),
                false,
            );
            (request, layout, RequestKind::HistorianPrefixed)
        }
        _ => {
            let request = historian_request_with_prompt(model, instruction, ctx.reasoning_effort);
            let layout = WireLayout::flat_hidden(request.messages.len());
            (request, layout, RequestKind::HistorianFlat)
        }
    };
    request.set_routing_session_id(plan.session_id);
    ArchiveRequest {
        request,
        layout,
        kind,
    }
}

/// A prefix is only a cache optimization. If it cannot fit, try the complete
/// flat transcript for the same ordinals, including any repair, before shrinking.
fn prepare_archive(
    ctx: &RunCtx<'_, '_>,
    plan: &RunPlan<'_>,
    model: &ox_schema::support::ModelRef,
    shape: &mut AttemptShape<'_>,
    flat_prompt: &mut Option<String>,
    repair: Option<&(String, String)>,
    prepared: Option<ArchiveRequest>,
) -> Result<ArchiveRequest> {
    let limits = ctx
        .catalog
        .runtime_limits_for(Some(&model.provider_id), &model.id)?;
    let ratio = crate::mctx::calibration::ratio_for(
        ctx.calibrations,
        plan.session_id,
        &model.provider_id,
        &model.id,
    );
    let mut attempt = prepared
        .unwrap_or_else(|| build_archive_request(ctx, plan, model, *shape, flat_prompt, repair));
    match admit_archive(&mut attempt.request, limits, ratio) {
        Err(error)
            if error.is::<ArchiveTooLarge>() && matches!(shape, AttemptShape::Prefixed(_)) =>
        {
            drop(attempt);
            *shape = AttemptShape::Flat;
            let mut flat = build_archive_request(ctx, plan, model, *shape, flat_prompt, repair);
            admit_archive(&mut flat.request, limits, ratio)?;
            Ok(flat)
        }
        result => result.map(|()| attempt),
    }
}

/// Run one historian completion, validate it and publish the result.
///
/// The durable row is written `running` BEFORE the completion starts, so a
/// process that dies mid-completion leaves evidence ([`settle_running_runs`]
/// cleans it up). A completion that cannot be parsed or does not validate is a
/// model failure: the same chunk is re-prompted through
/// [`build_historian_repair_prompt`] until [`HISTORIAN_MAX_ATTEMPTS`] attempts
/// have been made, then the row settles `failed` and the error is returned. A
/// transport failure moves once down the [`ModelChain`] (the session's own
/// model) when there is a step left to take; otherwise it settles the row
/// `failed` at once — retrying it is the caller's decision, not this run's.
///
/// The request shape follows [`RunPlan::prefix`]: with a live prefix the
/// completion continues the conversation the provider already holds and states
/// its task after it (see [`prefixed_request`]); without one it sends the
/// fail-open two-message request. The caller decides and logs which, and the two
/// shapes are otherwise identical — same model, same validation, same
/// publication.
///
/// A prefixed completion that comes back with no compartments at all is retried
/// once in the flat shape inside the same run ([`needs_flat_retry`]): the same
/// chunk, formatted as the prompt instead of named behind a live conversation,
/// while the same attempt budget pays for it. That fallback runs at most once
/// per run, so the two shapes can never ping-pong.
///
/// `None` means the session already has a run in flight and this one did not
/// claim the slot: it has done nothing at all, and the winner's compartments are
/// what the next pass picks up.
pub async fn run(ctx: &RunCtx<'_, '_>, plan: &RunPlan<'_>) -> Result<Option<RunOutcome>> {
    let chain = ModelChain::from_primary(ctx.primary_model, ctx.session_model);
    let mut model = chain.primary();
    if let Some(checkpoint) = &plan.checkpoint {
        crate::mctx::checkpoint_slices::check_checkpoint_admission(
            ctx.catalog,
            model,
            CHECKPOINT_OUTPUT_TOKENS,
            checkpoint.ratio,
        )?;
    }
    // Only assemble the flat transcript if there is no live prefix, if it
    // cannot fit, or after a prefixed non-answer (`needs_flat_retry`).
    let prefixed_instruction = plan
        .prefix
        .as_ref()
        .map(|_| build_prefixed_instruction(&plan.prompt, &plan.chunk.blocks));
    let mut attempt_shape = match prefixed_instruction.as_deref() {
        Some(instruction) => AttemptShape::Prefixed(instruction),
        None => AttemptShape::Flat,
    };
    let mut flat_prompt: Option<String> = None;
    // Whether the run has already spent its one fallback from the prefixed shape
    // to the flat one. One fallback per run, never a loop between shapes.
    let mut flat_retried = false;
    // Carry the built request, not an admission decision, across the claim.
    let mut prepared = if plan.checkpoint.is_none() {
        Some(prepare_archive(
            ctx,
            plan,
            model,
            &mut attempt_shape,
            &mut flat_prompt,
            None,
            None,
        )?)
    } else {
        None
    };
    let chunk_ref = format!("{}..{}", plan.chunk.start_ordinal, plan.chunk.end_ordinal);
    let Some((run_id, prior)) =
        claim_run(ctx.db, plan.session_id, &chunk_ref, plan.attempt).await?
    else {
        tracing::debug!(
            session = %plan.session_id,
            chunk = %chunk_ref,
            "historian claim lost to a run already in flight"
        );
        return Ok(None);
    };
    let continuity = check_chunk_continuity(ctx.db, plan.session_id, plan.chunk, &prior).await;
    let continuity = match continuity {
        Ok(continuity) => continuity,
        Err(error) => {
            settle_failed(ctx.db, &run_id, &error).await;
            return Err(error);
        }
    };
    if !continuity {
        let error = StaleBoundary;
        let detail = error.to_string();
        settle_run(ctx.db, &run_id, RunState::Aborted, Some(&detail), None).await?;
        tracing::debug!(
            session = %plan.session_id,
            chunk = %chunk_ref,
            class = TerminalFailureClass::StaleBoundary.as_str(),
            error = %error,
            "historian skipped a stale chunk after claiming"
        );
        return Ok(None);
    }

    if let Some(checkpoint) = &plan.checkpoint {
        let result = run_checkpoint(ctx, plan, checkpoint, model, &run_id, &prior).await;
        if let Err(error) = &result {
            settle_failed(ctx.db, &run_id, error).await;
        }
        return result.map(Some);
    }

    let last_attempt = plan.attempt + HISTORIAN_MAX_ATTEMPTS - 1;
    let mut attempt = plan.attempt;
    // The rejected attempt's raw text and the message that rejected it; both feed
    // the next attempt's repair prompt.
    let mut repair: Option<(String, String)> = None;
    loop {
        if attempt != plan.attempt
            && let Err(error) = update_run_attempt(ctx.db, &run_id, attempt).await
        {
            settle_failed(ctx.db, &run_id, &error).await;
            return Err(error);
        }
        let ArchiveRequest {
            request,
            layout,
            kind,
        } = match prepare_archive(
            ctx,
            plan,
            model,
            &mut attempt_shape,
            &mut flat_prompt,
            repair.as_ref(),
            prepared.take(),
        ) {
            Ok(request) => request,
            Err(error) => {
                settle_failed(ctx.db, &run_id, &error).await;
                return Err(error);
            }
        };
        let fingerprint = wire_prefix::fingerprint(&request, &layout);
        usage::log_wire_diagnostic(
            plan.session_id,
            kind,
            &WireDiagnostic {
                fingerprint,
                drift: None,
            },
        );

        let text = match collect_text_bounded(ctx.chat, &request, &model.provider_id).await {
            Ok(text) => text,
            // An oversized reply is already output, even on a repair attempt.
            Err(error) if error.is::<completion::OutputByteLimit>() => {
                settle_failed(ctx.db, &run_id, &error).await;
                return Err(error);
            }
            Err(error) => {
                // Nothing came back: one step down the chain, as one more
                // attempt of this run, while the attempt budget allows it.
                let Some(next) = chain.next_after(model).filter(|_| attempt < last_attempt) else {
                    settle_failed(ctx.db, &run_id, &error).await;
                    return Err(error);
                };
                let detail = failure_detail(&error);
                tracing::warn!(
                    session = %plan.session_id,
                    failed_model = %format!("{}/{}", model.provider_id, model.id),
                    fallback_model = %format!("{}/{}", next.provider_id, next.id),
                    error = %detail,
                    "historian completion failed before output; retrying on the fallback model"
                );
                model = next;
                attempt += 1;
                continue;
            }
        };

        match validate_text(&text, plan.chunk, &prior) {
            Ok(validated) => {
                // The publish plan is single use: its compartment strings move
                // into the store rows and its side channels into the run
                // outcome, so nothing is cloned out of the validated plan.
                let historian_validate::ValidatedChunk {
                    mut compartments,
                    facts,
                    events,
                    user_observations,
                    ..
                } = validated;
                let user_facts = promotion::user_candidates(user_observations);
                let side_channels = SideChannels { facts, events };
                let promotable = Promotable {
                    facts: &side_channels.facts,
                    user_facts: &user_facts,
                };
                let compartment_ids = match publish_compartments(
                    ctx,
                    plan,
                    &run_id,
                    &prior,
                    &mut compartments,
                    promotable,
                    &side_channels,
                )
                .await
                {
                    Ok(ids) => ids,
                    Err(error) => {
                        settle_failed(ctx.db, &run_id, &error).await;
                        return Err(error);
                    }
                };
                // Which shape answered: the prefixed one reuses the live
                // request's cached prefix, the flat one stands alone, and only
                // this field tells the two apart in production logs.
                tracing::info!(
                    session = %plan.session_id,
                    run = %run_id,
                    attempt,
                    shape = attempt_shape.as_str(),
                    compartments = compartment_ids.len(),
                    "historian output validated and published"
                );
                return Ok(Some(RunOutcome {
                    run_id,
                    text,
                    attempt,
                    compartment_ids,
                    side_channels,
                }));
            }
            Err(failure) => {
                // The rejected text is not persisted anywhere; without it,
                // recurring validation failures are undebuggable. Only its length
                // and its head are logged: the line stays bounded however large
                // the completion was.
                tracing::warn!(
                    session = %plan.session_id,
                    run = %run_id,
                    attempt,
                    shape = attempt_shape.as_str(),
                    chunk = %chunk_ref,
                    error = %failure.message,
                    raw_len = text.len(),
                    raw_head = %head_chars(&text, REJECTED_HEAD_CHARS),
                    "historian output failed validation; raw completion"
                );
                // A prefixed reply with no compartments at all is a shape
                // failure, not a content one: retry the same chunk once in the
                // flat shape before the shrink ladder spends attempts re-sending
                // the same request shape.
                if matches!(attempt_shape, AttemptShape::Prefixed(_))
                    && !flat_retried
                    && attempt < last_attempt
                    && needs_flat_retry(&text)
                {
                    let previous_shape = attempt_shape.as_str();
                    flat_retried = true;
                    attempt_shape = AttemptShape::Flat;
                    attempt += 1;
                    tracing::info!(
                        session = %plan.session_id,
                        run = %run_id,
                        attempt,
                        chunk = %chunk_ref,
                        previous_shape,
                        shape = attempt_shape.as_str(),
                        "historian retrying the chunk in the flat shape after a reply with no compartments"
                    );
                    repair = Some((text, failure.message));
                    continue;
                }
                if attempt >= last_attempt {
                    if flat_retried {
                        tracing::warn!(
                            session = %plan.session_id,
                            run = %run_id,
                            chunk = %chunk_ref,
                            error = %failure.message,
                            "historian failed validation in both the prefixed and the flat shape"
                        );
                    }
                    let error = anyhow::Error::new(failure);
                    tracing::warn!(
                        session = %plan.session_id,
                        run = %run_id,
                        class = TerminalFailureClass::Validation.as_str(),
                        "historian terminal validation failure"
                    );
                    settle_failed(ctx.db, &run_id, &error).await;
                    return Err(error);
                }
                attempt += 1;
                repair = Some((text, failure.message));
            }
        }
    }
}

async fn run_checkpoint(
    ctx: &RunCtx<'_, '_>,
    plan: &RunPlan<'_>,
    checkpoint: &CheckpointRun<'_>,
    model: &ox_schema::support::ModelRef,
    run_id: &str,
    prior: &[historian_validate::MessageRange],
) -> Result<RunOutcome> {
    let message = crate::runner::step::decode_row(checkpoint.row)?;
    let Message::Compaction(message) = message else {
        anyhow::bail!("checkpoint row changed type")
    };
    let Compaction::Completed(completed) = message.compaction else {
        anyhow::bail!("checkpoint is not completed")
    };
    let validated = crate::mctx::checkpoint_slices::run_checkpoint_slices(
        ctx.chat,
        ctx.catalog,
        crate::mctx::checkpoint_slices::CheckpointSliceInput {
            ordinal: plan.chunk.start_ordinal,
            summary: &completed.summary,
            recent: &completed.recent,
            model,
            extra_fields: &[],
            ratio: checkpoint.ratio,
            output_tokens: CHECKPOINT_OUTPUT_TOKENS,
            reasoning_effort: ctx.reasoning_effort,
        },
    )
    .await?;
    let historian_validate::ValidatedChunk {
        mut compartments,
        facts,
        events,
        user_observations,
        ..
    } = validated;
    let user_facts = promotion::user_candidates(user_observations);
    let side_channels = SideChannels { facts, events };
    let promotable = Promotable {
        facts: &side_channels.facts,
        user_facts: &user_facts,
    };
    let compartment_ids = publish_compartments(
        ctx,
        plan,
        run_id,
        prior,
        &mut compartments,
        promotable,
        &side_channels,
    )
    .await?;
    Ok(RunOutcome {
        run_id: run_id.to_owned(),
        text: String::new(),
        attempt: plan.attempt,
        compartment_ids,
        side_channels,
    })
}

/// Validate one completion against the chunk it was asked to summarize.
fn validate_text(
    text: &str,
    chunk: &Chunk,
    prior: &[historian_validate::MessageRange],
) -> Result<historian_validate::ValidatedChunk, ValidationFailure> {
    historian_validate::validate_historian_output(
        text,
        &chunk_view(chunk),
        prior,
        ValidateOptions::default(),
    )
    .map_err(|error| ValidationFailure {
        message: error.message,
    })
}

/// The validator's view of one chunk.
///
/// ox's chunk carries no tool metadata: [`Chunk`] records ordinals only, so the
/// invocation/result arcs and tool-only ranges the reference derives from its
/// `BoundaryMsg` list are not reconstructible here. Those two rules are
/// therefore inert on the production path (see the module docs) — they stay
/// ported and unit-tested in [`historian_validate`].
fn chunk_view(chunk: &Chunk) -> historian_validate::ChunkView<'_> {
    historian_validate::ChunkView {
        start_ordinal: chunk.start_ordinal,
        end_ordinal: chunk.end_ordinal,
        line_ordinals: &chunk.present_ordinals,
        present_ordinals: &chunk.present_ordinals,
        tool_only_ranges: &[],
        completed_tool_arcs: &[],
    }
}

/// Reject overlap or omitted decodable, non-synthetic messages above the actual floor.
/// Gaps from retired rows and skipped synthetic messages are allowed.
async fn check_chunk_continuity(
    db: &ox_db::Db,
    session_id: &str,
    chunk: &Chunk,
    prior: &[historian_validate::MessageRange],
) -> Result<bool> {
    let floor = prior.iter().map(|range| range.end).max().unwrap_or(0);
    if chunk.start_ordinal <= floor {
        return Ok(false);
    }
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare(
            "SELECT id, type, data FROM session_message
             WHERE session_id = ?1 AND seq > ?2 AND seq < ?3 ORDER BY seq",
        )
        .await?;
    let mut rows = stmt.query((session_id, floor, chunk.start_ordinal)).await?;
    while let Some(row) = rows.next().await? {
        let id: String = row.get(0)?;
        let kind: String = row.get(1)?;
        let data: String = row.get(2)?;
        let mut value: serde_json::Value = serde_json::from_str(&data)?;
        Message::merge_row_columns(&id, &kind, &mut value);
        let Ok(message) = crate::runner::step::decode_row(&value) else {
            continue;
        };
        if !matches!(message, Message::Synthetic { .. }) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Publish validated compartments, promote the run's facts, and return the
/// minted compartment row ids.
///
/// Coverage is derived from these rows, so writing the chunk's range is what
/// advances the floor a later pass reads. Everything goes in one transaction:
/// a partial publish would advance coverage past content that was never
/// summarized, and the run completion and promoted memories commit or roll back
/// with the compartments that produced them. Promotion runs only when the prompt asked
/// for facts (`memory_enabled`) and the model returned some.
///
/// The side channels one publish may promote, borrowed from the validated
/// plan. Project facts go to the project's pinboard; user facts (the
/// historian's `<user_observations>`) go to the user tier.
#[derive(Clone, Copy)]
struct Promotable<'a> {
    facts: &'a [historian_validate::FactCandidate],
    user_facts: &'a [historian_validate::FactCandidate],
}

impl Promotable<'_> {
    fn is_empty(&self) -> bool {
        self.facts.is_empty() && self.user_facts.is_empty()
    }
}

/// Precomputed embedding vectors for one historian publish pass's promotable
/// project facts and user observations.
struct PromotionEmbeddings<'a> {
    identity: &'a str,
    facts: Vec<Option<Vec<f32>>>,
    user_facts: Vec<Option<Vec<f32>>>,
}

/// Best-effort batch embedding of promotable facts before the publish
/// transaction opens. Redacts secrets prior to leaving the process and never
/// fails a historian fold when the embedding endpoint is unavailable.
async fn precompute_promotion_embeddings<'a>(
    embedder: Option<&'a crate::mctx::embed::Embedder>,
    promotable: Promotable<'_>,
) -> Option<PromotionEmbeddings<'a>> {
    let embedder = embedder?;
    let total = promotable.facts.len() + promotable.user_facts.len();
    if total == 0 {
        return None;
    }
    let redacted: Vec<std::borrow::Cow<'_, str>> = promotable
        .facts
        .iter()
        .chain(promotable.user_facts.iter())
        .map(|fact| crate::mctx::redact::redact_secrets(&fact.content))
        .collect();
    let mut non_empty_indices: Vec<usize> = Vec::with_capacity(total);
    let mut texts: Vec<&str> = Vec::with_capacity(total);
    for (idx, text) in redacted.iter().enumerate() {
        if !text.trim().is_empty() {
            non_empty_indices.push(idx);
            texts.push(text.as_ref());
        }
    }
    if texts.is_empty() {
        return None;
    }
    let vectors = match embedder.embed_documents(&texts).await {
        Ok(vectors) => vectors,
        Err(error) => {
            tracing::warn!(
                %error,
                "historian promotion embedding failed; falling back to exact text dedup"
            );
            return None;
        }
    };
    let mut facts = vec![None; promotable.facts.len()];
    let mut user_facts = vec![None; promotable.user_facts.len()];
    let split = promotable.facts.len();
    for (idx, vector) in non_empty_indices.into_iter().zip(vectors) {
        if idx < split {
            facts[idx] = Some(vector);
        } else {
            user_facts[idx - split] = Some(vector);
        }
    }
    Some(PromotionEmbeddings {
        identity: embedder.identity(),
        facts,
        user_facts,
    })
}

/// Consumes the compartments' strings (`&mut` is ownership transfer here):
/// validation already produced them and the publish plan is not read again.
async fn publish_compartments(
    ctx: &RunCtx<'_, '_>,
    plan: &RunPlan<'_>,
    run_id: &str,
    prior: &[historian_validate::MessageRange],
    compartments: &mut [historian_validate::ValidatedCompartment],
    promotable: Promotable<'_>,
    side_channels: &SideChannels,
) -> Result<Vec<String>> {
    let db = ctx.db;
    let embedder = ctx.embedder;
    let session_id = plan.session_id;
    let mut pending: Vec<(String, Tiers, f64)> = Vec::with_capacity(compartments.len());
    for compartment in compartments {
        pending.push((
            id("mc"),
            Tiers {
                title: std::mem::take(&mut compartment.title),
                start_message: compartment.start_message,
                end_message: compartment.end_message,
                // The historian output carries no dates and ox's chunk tracks
                // none, so the decay renderer gets no span for a live row.
                start_date: None,
                end_date: None,
                p1: compartment.p1.take(),
                p2: compartment.p2.take(),
                p3: compartment.p3.take(),
                p4: compartment.p4.take(),
            },
            importance_of(compartment.importance),
        ));
    }

    let rows: Vec<NewCompartment<'_>> = pending
        .iter()
        .map(|(compartment_id, tiers, importance)| NewCompartment {
            id: compartment_id,
            session_id,
            importance: *importance,
            tiers,
        })
        .collect();
    // Serialized before the transaction opens (see `compartments::insert_all`).
    let tiers = compartments::serialize_tiers(&rows)?;
    let now = now_millis();
    // Promotion is withheld for a session with memory switched off or one
    // carrying external content (see `mctx::memory_mode`): the side channels
    // are still stored on the run row, but nothing becomes project memory.
    // Read before the write transaction opens so the check never extends it.
    let wanted = plan.prompt.memory_enabled && !promotable.is_empty();
    let withheld = if wanted {
        crate::mctx::memory_mode::promotion_withheld(db, session_id).await?
    } else {
        None
    };
    if let Some(reason) = withheld {
        tracing::info!(
            session = %session_id,
            facts = promotable.facts.len(),
            user_facts = promotable.user_facts.len(),
            reason = reason.as_str(),
            "historian side channels not promoted"
        );
    }
    let promote = wanted && withheld.is_none();
    let promo_embeddings = if promote {
        precompute_promotion_embeddings(embedder, promotable).await
    } else {
        None
    };
    let tx = db.begin().await?;
    verify_claim_and_coverage(&tx, session_id, run_id, prior).await?;
    if let Some(checkpoint) = &plan.checkpoint {
        let row = ox_db::optional(
            &mut tx
                .prepare(
                    "SELECT id, type, data FROM session_message WHERE session_id = ?1 AND seq = ?2",
                )
                .await?,
            (session_id, plan.chunk.start_ordinal),
        )
        .await?
        .ok_or_else(|| anyhow::anyhow!("checkpoint row is missing"))?;
        let id: String = row.get(0)?;
        let kind: String = row.get(1)?;
        let data: String = row.get(2)?;
        let mut value: serde_json::Value = serde_json::from_str(&data)?;
        Message::merge_row_columns(&id, &kind, &mut value);
        anyhow::ensure!(
            &value == checkpoint.row && id == plan.chunk.end_message_id,
            "checkpoint row changed before publication"
        );
    }
    compartments::insert_all_in(&tx, &rows, &tiers, now)
        .await
        .with_context(|| {
            format!(
                "insert {} mc_compartments rows for session {session_id}",
                rows.len()
            )
        })?;
    if promote {
        promote_side_channels(&tx, plan, promotable, promo_embeddings.as_ref(), now).await?;
    }
    let facts =
        serde_json::to_string(&side_channels.facts).context("serialize run facts side channel")?;
    let events = serde_json::to_string(&side_channels.events)
        .context("serialize run events side channel")?;
    settle_run_in(
        &tx,
        run_id,
        RunState::Completed,
        None,
        Some(&facts),
        Some(&events),
    )
    .await?;
    tx.commit()
        .await
        .with_context(|| format!("commit historian publish for session {session_id}"))?;
    Ok(pending.into_iter().map(|(id, _, _)| id).collect())
}

async fn verify_claim_and_coverage(
    tx: &ox_db::WriteTx<'_>,
    session_id: &str,
    run_id: &str,
    prior: &[historian_validate::MessageRange],
) -> Result<()> {
    let (state, updated_at) = ox_db::optional(
        &mut tx
            .prepare(
                "SELECT state, updated_at FROM mc_historian_run WHERE id = ?1 AND session_id = ?2",
            )
            .await?,
        (run_id, session_id),
    )
    .await?
    .map(|row| -> Result<(String, i64)> { Ok((row.get(0)?, row.get(1)?)) })
    .transpose()?
    .ok_or_else(|| anyhow::anyhow!("historian claim {run_id} is missing"))?;
    if state != RunState::Running.as_str() {
        anyhow::bail!("historian claim {run_id} is no longer running");
    }
    if updated_at < lease_floor(now_millis()) {
        anyhow::bail!("historian claim {run_id} lease expired");
    }
    let current = stored_ranges_in(tx, session_id).await?;
    if current != prior {
        anyhow::bail!("stored historian coverage changed after claim");
    }
    Ok(())
}

async fn stored_ranges_in(
    conn: &ox_db::WriteTx<'_>,
    session_id: &str,
) -> Result<Vec<historian_validate::MessageRange>> {
    let mut stmt = conn
        .prepare(
            "SELECT tiers FROM mc_compartments
             WHERE session_id = ?1
             ORDER BY created_at, id",
        )
        .await?;
    let mut rows = stmt.query([session_id]).await?;
    let mut ranges = Vec::new();
    while let Some(row) = rows.next().await? {
        let tiers: String = row.get(0)?;
        let tiers: Tiers = serde_json::from_str(&tiers)
            .with_context(|| format!("decode stored historian tiers for session {session_id}"))?;
        ranges.push(historian_validate::MessageRange {
            start: tiers.start_message,
            end: tiers.end_message,
        });
    }
    Ok(ranges)
}

/// Promote the project facts into the project and the user observations into
/// the user tier, inside the publish transaction. Each tier is one promotion
/// pass over its own owner; the ids they mint are sequential because the
/// passes run back to back on one write transaction.
async fn promote_side_channels(
    tx: &ox_db::WriteTx<'_>,
    plan: &RunPlan<'_>,
    promotable: Promotable<'_>,
    embeddings: Option<&PromotionEmbeddings<'_>>,
    now: i64,
) -> Result<()> {
    let tiers = [
        (
            plan.project,
            promotable.facts,
            embeddings.map(|emb| (emb.identity, emb.facts.as_slice())),
        ),
        (
            crate::mctx::memory::USER_SCOPE,
            promotable.user_facts,
            embeddings.map(|emb| (emb.identity, emb.user_facts.as_slice())),
        ),
    ];
    for (owner, facts, tier_embeddings) in tiers {
        if facts.is_empty() {
            continue;
        }
        let summary = promotion::apply(tx, owner, facts, tier_embeddings, now).await?;
        tracing::info!(
            session = %plan.session_id,
            owner,
            facts = facts.len(),
            inserted = summary.inserted,
            bumped = summary.bumped,
            "historian side channel promoted"
        );
    }
    Ok(())
}

/// A validated importance clamped into the store's 1..100 decay band.
fn importance_of(importance: Option<i64>) -> f64 {
    importance
        .unwrap_or(DEFAULT_COMPARTMENT_IMPORTANCE)
        .clamp(1, 100) as f64
}

/// Settle a row `failed` without masking the error that caused it: a failed
/// settle only warns, so the caller still sees the original cause.
async fn settle_failed(db: &ox_db::Db, run_id: &str, error: &anyhow::Error) {
    tracing::warn!(
        run = %run_id,
        class = classify_terminal_error(error).as_str(),
        "historian terminal failure classified"
    );
    let detail = failure_detail(error);
    settle_failed_detail(db, run_id, &detail).await;
}

/// The exact string both persisted and logged for one failed run. A provider
/// failure's outer context is generic ("hidden completion request failed"), so
/// the `ChatError` in its chain carries the useful category and status; other
/// errors keep their top-level message.
fn failure_detail(error: &anyhow::Error) -> String {
    let rendered = match error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ox_llm::error::ChatError>())
    {
        Some(chat_error) => chat_error.to_string(),
        None => error.to_string(),
    };
    let redacted = crate::mctx::redact::redact_secrets(&rendered);
    truncate_utf8(&redacted, MAX_FAILURE_DETAIL_BYTES)
}

/// Cut at a UTF-8 boundary so every caller gets one valid, bounded string.
fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// The first `limit` characters of `raw`, cut on a character boundary.
///
/// Character counts, not byte counts: a completion can be mostly Chinese or
/// carry an emoji, and a byte limit would either split a sequence (panic on the
/// slice) or shrink the readable head by three times. The head is borrowed, not
/// copied — the rejected output itself is moved into the repair prompt right
/// after this logs it, so nothing here may take ownership of it.
#[must_use]
fn head_chars(raw: &str, limit: usize) -> &str {
    match raw.char_indices().nth(limit) {
        // `nth(limit)` is the start of character `limit + 1`, so everything
        // before it is exactly `limit` characters.
        Some((end, _)) => &raw[..end],
        None => raw,
    }
}

/// Persist a failure detail and log the same bytes, so the DB row and the log
/// agree on what happened.
async fn settle_failed_detail(db: &ox_db::Db, run_id: &str, detail: &str) {
    tracing::warn!(run = %run_id, error = %detail, "historian run settled failed");
    if let Err(settle) = settle_run(db, run_id, RunState::Failed, Some(detail), None).await {
        tracing::warn!(run = %run_id, error = %settle, "failed to settle historian run as failed");
    }
}

/// Record the attempt a retry is about to make, so the row's `attempt` column
/// always names the try that produced its terminal state.
async fn update_run_attempt(db: &ox_db::Db, run_id: &str, attempt: i64) -> Result<()> {
    let now = now_millis();
    let conn = db.acquire_write().await?;
    let changed = conn.execute(
        "UPDATE mc_historian_run SET attempt = ?2, updated_at = ?3 WHERE id = ?1 AND state = 'running'",
        (run_id, attempt, now),
    )
    .await
    .with_context(|| format!("record mc_historian_run attempt {attempt}"))?;
    if changed == 0 {
        anyhow::bail!("historian claim {run_id} is no longer running");
    }
    Ok(())
}

/// Settle every `running` row `aborted`.
///
/// A run cannot outlive the process that owns its connection, so any `running`
/// row found at startup is a leftover from a killed process. Call this once per
/// process, before accepting work (Task 9 wires it at startup). Returns how many
/// rows were settled.
pub async fn settle_running_runs(db: &ox_db::Db) -> Result<usize> {
    let now = now_millis();
    // The age is reported per run so an operator can see how long the
    // killed process had a run in flight (`updated_at` is the terminal
    // transition's stamp; nothing else records a run's duration).
    let settled: Result<usize> = async {
        let ages = {
            let conn = db.acquire().await?;
            let mut stmt = conn
                .prepare("SELECT created_at FROM mc_historian_run WHERE state = 'running'")
                .await?;
            let mut rows = stmt.query(()).await?;
            let mut ages = Vec::new();
            while let Some(row) = rows.next().await? {
                ages.push(row.get::<i64>(0)?);
            }
            ages
        };
        for created_at in ages {
            tracing::warn!(
                age_ms = now - created_at,
                "settled a stale running historian run as aborted: its process exited"
            );
        }
        let conn = db.acquire_write().await?;
        let changed = conn
            .execute(
                "UPDATE mc_historian_run
                 SET state = 'aborted', updated_at = ?1,
                     error = COALESCE(error, 'aborted at startup: the owning process exited')
                 WHERE state = 'running'",
                [now],
            )
            .await?;
        Ok(changed as usize)
    }
    .await;
    settled.context("settle stale running historian runs")
}

/// The one predicate saying a session's run slot is taken: a `running` row
/// whose lease (`updated_at`, stamped at claim and on every attempt) is
/// younger than `?2`. Shared by the pre-check and the claim so the two cannot
/// drift apart.
const RUNNING_RUN_SQL: &str = "SELECT count(*) FROM mc_historian_run
     WHERE session_id = ?1 AND state = 'running' AND updated_at >= ?2";

/// The oldest `updated_at` a `running` row may carry at `now` and still hold
/// its slot.
fn lease_floor(now: i64) -> i64 {
    now.saturating_sub(HISTORIAN_LEASE.as_millis() as i64)
}

/// Whether `session_id` already has a run in flight, without touching the store
/// otherwise: the trigger's cheap early exit before it loads the tail. A row is
/// `running` from before its completion starts until it settles — or until
/// its lease lapses, after which it no longer counts (and the next claim
/// settles it).
pub async fn has_running_run(db: &ox_db::Db, session_id: &str) -> Result<bool> {
    let conn = db.acquire().await?;
    let mut stmt = conn.prepare(RUNNING_RUN_SQL).await?;
    let mut rows = stmt.query((session_id, lease_floor(now_millis()))).await?;
    Ok(match rows.next().await? {
        Some(row) => row.get::<i64>(0)? > 0,
        None => false,
    })
}

/// Claim the session's run slot: write the `running` row and hand back its id,
/// or `None` when another run already holds it.
///
/// The claim is one insert, because the rule lives in the schema:
/// `mc_historian_run_running_idx` is unique over the running rows, so the
/// losing insert matches that conflict, inserts nothing and returns no row.
/// Before it, inside the same write transaction, a `running` row whose lease
/// has lapsed is settled `aborted` so the slot can be taken: with the write
/// gate held there is no window in which two claimants both see the slot
/// free, in this process or in another one over the same file.
async fn claim_run(
    db: &ox_db::Db,
    session_id: &str,
    chunk_ref: &str,
    attempt: i64,
) -> Result<Option<(String, Vec<historian_validate::MessageRange>)>> {
    let run_id = id("hrun");
    let now = now_millis();
    let tx = db.begin().await?;
    let reclaimed = tx
        .execute(
            "UPDATE mc_historian_run
                SET state = 'aborted', updated_at = ?3,
                    error = 'lease expired: no heartbeat within the historian lease'
              WHERE session_id = ?1 AND state = 'running' AND updated_at < ?2",
            (session_id, lease_floor(now), now),
        )
        .await?;
    if reclaimed > 0 {
        tracing::warn!(session = %session_id, "historian run slot reclaimed from an expired lease");
    }
    let claimed = {
        let mut stmt = tx
            .prepare(
                "INSERT INTO mc_historian_run
                     (id, session_id, state, chunk_ref, attempt, created_at, updated_at)
                 VALUES (?1, ?2, 'running', ?3, ?4, ?5, ?5)
                 ON CONFLICT (session_id) WHERE state = 'running' DO NOTHING
                 RETURNING id",
            )
            .await?;
        let mut rows = stmt
            .query((run_id.as_str(), session_id, chunk_ref, attempt, now))
            .await?;
        match rows.next().await? {
            Some(row) => Some(row.get::<String>(0)?),
            None => None,
        }
    };
    let Some(run_id) = claimed else {
        tx.commit().await?;
        return Ok(None);
    };
    let prior = stored_ranges_in(&tx, session_id).await?;
    tx.commit().await?;
    Ok(Some((run_id, prior)))
}

/// Move a run row to its terminal state.
async fn settle_run(
    db: &ox_db::Db,
    run_id: &str,
    state: RunState,
    error: Option<&str>,
    side_channels: Option<&SideChannels>,
) -> Result<()> {
    // The run row owns the side channels: the historian emits `<facts>` and
    // `<events>` once per run (a compartment has no such fields); the facts
    // were already promoted at publish, and this row keeps the record.
    // Serialized before the write, so a serialization failure never leaves a
    // half-settled row.
    let facts = match side_channels {
        Some(channels) => Some(
            serde_json::to_string(&channels.facts).context("serialize run facts side channel")?,
        ),
        None => None,
    };
    let events = match side_channels {
        Some(channels) => Some(
            serde_json::to_string(&channels.events).context("serialize run events side channel")?,
        ),
        None => None,
    };
    let tx = db.begin().await?;
    settle_run_in(
        &tx,
        run_id,
        state,
        error,
        facts.as_deref(),
        events.as_deref(),
    )
    .await?;
    tx.commit().await
}

async fn settle_run_in(
    tx: &ox_db::WriteTx<'_>,
    run_id: &str,
    state: RunState,
    error: Option<&str>,
    facts: Option<&str>,
    events: Option<&str>,
) -> Result<()> {
    let now = now_millis();
    let settled = tx
        .execute(
            "UPDATE mc_historian_run
             SET state = ?2, updated_at = ?3, error = ?4,
                 facts = COALESCE(?5, facts), events = COALESCE(?6, events)
             WHERE id = ?1 AND state = 'running'
               AND (?2 != 'completed' OR updated_at >= ?7)",
            (
                run_id,
                state.as_str(),
                now,
                error,
                facts,
                events,
                lease_floor(now),
            ),
        )
        .await
        .with_context(|| format!("settle mc_historian_run row as {}", state.as_str()))?;
    if settled == 0 {
        anyhow::bail!("no mc_historian_run row settled as {}", state.as_str());
    }
    Ok(())
}

/// The memory-promotion side channels one historian completion carries: the
/// reference parses both out of the model's output and hands them to the
/// memory path rather than to the compartment store.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SideChannels {
    /// `<facts>` candidates, as parsed (each keeps its anchor and text).
    pub facts: Vec<historian_validate::FactCandidate>,
    /// `<events>` entries, as parsed.
    pub events: Vec<historian_validate::ParsedEvent>,
}
