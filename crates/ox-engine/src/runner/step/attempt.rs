use std::time::Duration;

use anyhow::Result;
use tokio_util::sync::CancellationToken;

use ox_llm::chat_completions::ChatError;
use ox_llm::chat_completions::wire::ChatMessage;
use ox_schema::event::SessionEventData;
use ox_schema::id;
use ox_schema::support::{FinishReason, ModelRef, SessionError, SnapshotId, TokenUsage};

use super::super::compaction;
use super::super::compression::FoldRecovery;
use super::super::drain::DrainCtx;
use super::super::output_budget::ToolView;
use super::super::request_budget::NeedsCompaction;
use super::super::retry::{self, RetryKind};
use super::error::{
    invalid_output_error, pairing_rejection_ids, to_session_error, tool_call_digest,
};
use super::request;
use super::stream::consume;
use super::usage;
use super::usage::RequestKind;
/// Upstream `STEP_INTERRUPTED` (runner/step.ts).
const STEP_INTERRUPTED: &str = "Step interrupted";
/// Upstream `TOOLS_INTERRUPTED` (runner/step.ts).
pub(super) const TOOLS_INTERRUPTED: &str = "Tool execution interrupted";
/// Upstream `CONTINUE_AFTER_INCOMPLETE_STREAM` (runner/llm.ts): the
/// continuation prompt published after an interrupted stream so the model
/// resumes where it left off.
const CONTINUE_AFTER_INCOMPLETE_STREAM: &str = "The previous response was interrupted. Continue from where you left off without repeating completed content.";

/// A second consecutive no-output failure changes the wire body once, so a
/// provider stuck on one request body gets a chance to recover within the
/// existing retry budget.
const NO_OUTPUT_REBUILD_AFTER: usize = 2;

/// Terminal states of one step, consumed by the drain loop.
#[derive(Debug)]
pub(crate) enum StepOutcome {
    /// The stream finished. `FinishReason::ToolCalls` continues the turn
    /// (the tool parts are already settled in the assistant row);
    /// `needs_continuation` records whether tool calls were executed, which
    /// owns the length-continuation boundary (upstream
    /// `Outcome.Completed.needsContinuation`).
    Completed {
        finish: FinishReason,
        needs_continuation: bool,
        /// Fingerprints of the tool calls this step settled, in stream
        /// index order (input for the repeated-call detector).
        calls: Vec<u64>,
        /// Calls refused because the model sent no arguments for a tool that
        /// declares parameters. The drain stops the turn after two such steps.
        empty_inputs: u32,
    },
    /// Local or provider overflow before output. A retry may have already
    /// opened a row; it is settled before the drain can replace its ID.
    Overflow { error: SessionError, settled: bool },
    /// The cancellation token fired. The assistant row is settled
    /// (`step.failed` / `aborted`) when the step had started.
    Interrupted,
    /// The step failed terminally; the drain turns this into
    /// `session.execution.failed`.
    Failed(SessionError),
}

/// Everything one step needs, resolved by the drain loop per turn.
pub(crate) struct StepParams<'a> {
    pub assistant_message_id: String,
    pub agent: &'a str,
    pub model: &'a ModelRef,
    /// The turn's last step: tools stay in the request (cache prefix) but
    /// are disabled, and any call the model still makes is rejected.
    pub final_step: bool,
    /// Tool-result view for this step's outbound request; the drain switches
    /// to relief once an overflow has triggered its one fold.
    pub tool_view: ToolView,
    /// Tree captured before the first attempt's tools ran; published with
    /// `step.started` and the anchor for the end capture's file list.
    /// `None` outside a git worktree or when capture failed (best effort).
    pub snapshot_start: Option<SnapshotId>,
}

/// Per-attempt result of consuming the stream.
pub(super) enum Attempt {
    /// Terminal step outcome.
    Done(StepOutcome),
    /// The attempt failed; `published` says whether provider output/events
    /// already went out. A published failure retries only as an upstream
    /// continuation (`Outcome.Continue`), never transparently.
    Failed {
        failure: AttemptFailure,
        published: bool,
        tokens: Option<TokenUsage>,
    },
}

/// Why an attempt died (upstream error classes on the retry/continue path).
pub(super) enum AttemptFailure {
    /// A transport-grade failure: connect error, mid-stream read failure
    /// (`EarlyClose`), malformed SSE framing, or a connection error.
    Transport(ChatError),
    /// The stream ended without a recognized finish reason (upstream
    /// `unknownFinish` → `InvalidProviderOutput` classified
    /// `incomplete-stream`).
    IncompleteStream,
    /// The stream ended without a single output event. Settles exactly like
    /// `EarlyClose` but retries bounded: a healthy connection that keeps
    /// answering with nothing must not loop forever.
    EmptyStream,
}

impl AttemptFailure {
    /// Tell the provider quota guard about a transport failure, so a
    /// throttle seen by a live turn also holds the dreamer back.
    fn observe_quota(&self) {
        if let AttemptFailure::Transport(error) = self {
            crate::mctx::quota::observe(error, id::now_millis());
        }
    }

    /// How this failure is retried; an incomplete stream is bounded.
    fn retry_kind(&self) -> RetryKind {
        match self {
            AttemptFailure::Transport(error) => retry::classify(error),
            AttemptFailure::IncompleteStream | AttemptFailure::EmptyStream => RetryKind::Bounded,
        }
    }

    /// Upstream `isInterruptedStream` (step.ts): interrupted streams
    /// continue via a continuation prompt; content errors (HTTP rejections,
    /// in-band provider failures) fail the step.
    fn is_interrupted_stream(&self) -> bool {
        match self {
            AttemptFailure::Transport(
                ChatError::EarlyClose | ChatError::Sse(_) | ChatError::Transport(_),
            ) => true,
            AttemptFailure::Transport(
                ChatError::Http { .. }
                | ChatError::Upstream(_)
                // A configuration error, not a stream event.
                | ChatError::NoRoute { .. }
                | ChatError::PrivacyBlocked,
            ) => false,
            AttemptFailure::IncompleteStream => true,
            // Retried through the `!published` arm, never as a continuation.
            AttemptFailure::EmptyStream => false,
        }
    }

    /// Upstream gates `Outcome.Compacted` on `!outputStarted`: overflow
    /// recovery is a pre-output concern.
    fn is_overflow(&self) -> bool {
        match self {
            AttemptFailure::Transport(error) => {
                super::super::provider_error::is_overflow_error(error)
            }
            AttemptFailure::IncompleteStream | AttemptFailure::EmptyStream => false,
        }
    }

    /// The session error the row settles with (upstream `toSessionError`).
    fn session_error(&self) -> SessionError {
        match self {
            AttemptFailure::Transport(error) => to_session_error(error),
            AttemptFailure::IncompleteStream => invalid_output_error(),
            AttemptFailure::EmptyStream => to_session_error(&ChatError::EarlyClose),
        }
    }
}

/// Only an in-memory nudge needs reattaching after a pressure rebuild.
/// A published continuation already supplies the same user turn in history.
#[derive(Default)]
enum Continuation {
    #[default]
    None,
    InMemory,
    Published,
}

impl Continuation {
    fn suffix(&self) -> Option<&'static str> {
        matches!(self, Self::InMemory).then_some(CONTINUE_AFTER_INCOMPLETE_STREAM)
    }

    fn on_empty_retry(&mut self, failure: &AttemptFailure, attempt: usize) -> Option<&'static str> {
        if matches!(self, Self::None)
            && attempt >= NO_OUTPUT_REBUILD_AFTER
            && matches!(
                failure,
                AttemptFailure::EmptyStream | AttemptFailure::Transport(ChatError::EarlyClose)
            )
        {
            *self = Self::InMemory;
            return self.suffix();
        }
        None
    }
}

#[test]
fn published_continuation_replaces_the_in_memory_suffix() {
    let empty = AttemptFailure::EmptyStream;
    let mut continuation = Continuation::default();
    assert_eq!(continuation.on_empty_retry(&empty, 1), None);
    assert_eq!(
        continuation.on_empty_retry(&empty, 2),
        Some(CONTINUE_AFTER_INCOMPLETE_STREAM)
    );
    assert_eq!(continuation.on_empty_retry(&empty, 3), None);
    assert_eq!(
        continuation.suffix(),
        Some(CONTINUE_AFTER_INCOMPLETE_STREAM)
    );
    continuation = Continuation::Published;
    assert_eq!(continuation.suffix(), None);
    assert_eq!(
        continuation.on_empty_retry(&empty, 4),
        None,
        "already durable"
    );
}

/// Run one step end-to-end (context assembly → stream → durable settlement).
pub(crate) async fn run(
    ctx: &DrainCtx,
    token: &CancellationToken,
    params: &mut StepParams<'_>,
    folds: &mut FoldRecovery,
) -> Result<StepOutcome> {
    // Request dispatch time, published with step.started (before any output).
    let mut dispatch = id::now_millis();
    let mut started = false;
    // Snapshot the worktree before the first attempt runs any tool, so the
    // assistant row carries the pre-step tree for a later revert. Best
    // effort: a non-git directory or a failed capture leaves `None`.
    if params.snapshot_start.is_none()
        && let Some(store) = ctx.snapshots.as_ref()
    {
        params.snapshot_start = store.capture_option(&ctx.directory).await;
    }

    let mut attempt: usize = 0;
    // Retry delay and caps; `attempt` stays monotonic for the events.
    let mut backoff = retry::Backoff::default();
    // Keep the exact body and layout on no-output retries unless a fold
    // could have changed the prefix. The request-only suffix survives either way.
    let mut prepared: Option<request::PreparedRequest> = None;
    let mut continuation = Continuation::default();
    let mut prior = None;
    let mut schedule = matches!(folds, FoldRecovery::Fresh);
    loop {
        if token.is_cancelled() {
            return settle_interrupted(ctx, params, started, None).await;
        }
        // Do not retry a body that could predate a background checkpoint.
        // A rebuild is not a provider attempt: preserve the row, backoff,
        // snapshot and any in-memory no-output continuation.
        let admitted = match prepared.take() {
            Some(retry) if !retry.refresh_on_retry => {
                retry.readmit(ctx, params, &mut schedule, &mut prior)
            }
            stale => {
                if let Some(request) = stale {
                    prior = Some(request.origin);
                }
                request::build_request(
                    ctx,
                    params,
                    continuation.suffix(),
                    &mut schedule,
                    &mut prior,
                )
                .await
            }
        };
        if token.is_cancelled() {
            return settle_interrupted(ctx, params, started, None).await;
        }
        let mut current = match admitted {
            Ok(Some(current)) => {
                prior = None;
                current
            }
            Ok(None) => {
                if let Some(outcome) = folds.spent() {
                    return fail_step(ctx, params, pressure_error(outcome), None, started).await;
                }
                let outcome = compaction::fold_for_budget(ctx, params.model, token).await;
                if !folds.rebuild(outcome) {
                    return settle_interrupted(ctx, params, started, None).await;
                }
                continue;
            }
            Err(error) if error.is::<NeedsCompaction>() => {
                let error = SessionError {
                    kind: "context-overflow".to_owned(),
                    message: error.to_string(),
                    status: None,
                    response: None,
                };
                return overflow(ctx, params, started, error).await;
            }
            Err(error) => return internal_failure(ctx, params, started, error).await,
        };
        attempt += 1;
        let request = &current.request;
        let diagnostic = ctx.cache_ledger.observe_wire(
            &ctx.session_id,
            RequestKind::Live,
            request,
            &current.layout,
        );
        usage::log_wire_diagnostic(&ctx.session_id, RequestKind::Live, &diagnostic);

        // The connect / endpoint-queue phase is interruptible too: a request
        // parked behind a concurrency gate (or a hung connect) must not pin
        // the turn past an interrupt. Dropping the open future abandons the
        // queue slot or half-open connection.
        let opened = tokio::select! {
            biased;
            () = token.cancelled() => {
                return settle_interrupted(ctx, params, started, None).await;
            }
            opened = ctx.chat.stream_chat_for(request, Some(&params.model.provider_id)) => opened,
        };
        let stream = match opened {
            Ok(stream) => stream,
            Err(error) => {
                crate::mctx::quota::observe(&error, id::now_millis());
                // The flight recorder for the pairing-400 class
                // (docs/tool-call-pairing-400.md): what ox put on the wire
                // (post pairing-guard) beside what the upstream named as
                // unanswered. One log line decides ox-vs-downstream on the
                // next recurrence — the id the upstream complained about
                // cannot be in `sent` if the fault is not ours.
                if let ChatError::Http {
                    status: 400, body, ..
                } = &error
                {
                    let complained = pairing_rejection_ids(body);
                    let rejected = complained.is_some()
                        || body.contains("tool_call_id")
                        || body.contains("tool_calls");
                    if rejected {
                        tracing::warn!(
                            session = %ctx.session_id,
                            upstream_unanswered = ?complained,
                            sent_tool_calls = %tool_call_digest(request),
                            "upstream rejected tool-call pairing"
                        );
                    }
                }
                // Context overflow → the drain starts one silent background
                // fold and retries with a bounded tool view; a second overflow
                // fails the turn, and connect errors never carry output.
                if super::super::provider_error::is_overflow_error(&error) {
                    return overflow(ctx, params, started, to_session_error(&error)).await;
                }
                // Connect failure: nothing was published for this attempt.
                if let Some(delay) = backoff.on_failure(retry::classify(&error), false) {
                    let delay = delay.max(error.retry_after().unwrap_or_default());
                    if let Err(error) = schedule_retry(
                        ctx,
                        params,
                        &mut started,
                        attempt,
                        delay,
                        &to_session_error(&error),
                    )
                    .await
                    {
                        return internal_failure(ctx, params, started, error).await;
                    }
                    if !sleep_backoff(token, delay).await {
                        return settle_interrupted(ctx, params, started, None).await;
                    }
                    prepared = Some(current);
                    continue;
                }
                return fail_step(ctx, params, to_session_error(&error), None, started).await;
            }
        };
        if let Err(error) = current
            .record_origin(ctx, &params.assistant_message_id)
            .await
        {
            return internal_failure(ctx, params, started, error).await;
        }
        let result = consume(
            ctx,
            token,
            params,
            &current.request,
            dispatch,
            &mut started,
            stream,
        )
        .await;
        match result {
            Err(error) => return internal_failure(ctx, params, started, error).await,
            Ok(Attempt::Done(outcome)) => return Ok(outcome),
            Ok(Attempt::Failed {
                failure,
                published,
                tokens,
            }) => {
                failure.observe_quota();
                // Overflow recovery is a pre-output concern (upstream gates
                // Outcome.Compacted on `!outputStarted`).
                if !published && failure.is_overflow() {
                    return overflow(ctx, params, started, failure.session_error()).await;
                }
                let error = failure.session_error();
                // Upstream retry policy (step.ts): transparent retry before
                // any output; after it, only an interrupted stream continues
                // (Outcome.Continue).
                let delay = backoff
                    .on_failure(failure.retry_kind(), published)
                    .map(|delay| {
                        let advice = match &failure {
                            AttemptFailure::Transport(error) => error.retry_after(),
                            _ => None,
                        };
                        delay.max(advice.unwrap_or_default())
                    });
                if let Some(delay) = delay
                    && (failure.is_interrupted_stream() || !published)
                {
                    if published {
                        // The partial assistant settles `step.failed` with
                        // the stream error first (upstream failAssistant —
                        // no step.ended, finish `error`).
                        publish_failed(ctx, params, error.clone(), tokens).await?;
                    }
                    if let Err(error) =
                        schedule_retry(ctx, params, &mut started, attempt, delay, &error).await
                    {
                        return internal_failure(ctx, params, started && !published, error).await;
                    }
                    if !sleep_backoff(token, delay).await {
                        if published {
                            // The row already settled; the interrupt only
                            // ends the turn (upstream: retry.wait aborts
                            // without further step events).
                            return Ok(StepOutcome::Interrupted);
                        }
                        return settle_interrupted(ctx, params, started, None).await;
                    }
                    if published {
                        // The continuation prompt lands as a synthetic user
                        // message; the next attempt runs against a fresh
                        // assistant row (upstream runStep Continue branch).
                        ctx.bus
                            .publish(SessionEventData::SessionSynthetic {
                                session_id: ctx.session_id.clone(),
                                text: CONTINUE_AFTER_INCOMPLETE_STREAM.to_owned(),
                                description: None,
                                metadata: None,
                            })
                            .await?;
                        params.assistant_message_id = id::id("msg");
                        started = false;
                        dispatch = id::now_millis();
                        continuation = Continuation::Published;
                        prior = None;
                    } else {
                        if let Some(text) = continuation.on_empty_retry(&failure, attempt) {
                            current.request.messages.push(ChatMessage::user(text));
                        }
                        // The perturbation appends after `prefix_end`, so the
                        // cached prefix bounds stay valid.
                        prepared = Some(current);
                    }
                    continue;
                }
                return fail_step(ctx, params, error, tokens, started).await;
            }
        }
    }
}

/// High water is not a local or provider rejection. Keep the failure actionable
/// without claiming a successful checkpoint or starting Relief.
fn pressure_error(outcome: compaction::BudgetFold) -> SessionError {
    let reason = match outcome {
        compaction::BudgetFold::Published => "checkpoint did not free enough space",
        compaction::BudgetFold::Waited => "in-flight fold finished",
        compaction::BudgetFold::WaitTimedOut => "timed out waiting for the in-flight fold",
        compaction::BudgetFold::Skipped => "quiet fold skipped",
        compaction::BudgetFold::Failed => "quiet fold failed",
        compaction::BudgetFold::SummaryFailed(reason) => reason,
        compaction::BudgetFold::Cancelled => "quiet fold cancelled",
    };
    SessionError {
        kind: "context-pressure".to_owned(),
        message: format!(
            "Context input is still at or above 90% ({reason}). Run /compact or start a new session before retrying."
        ),
        status: None,
        response: None,
    }
}

/// A retry opens a row even without output. Close it before recovery can
/// allocate a new ID, while keeping a first-attempt overflow silent.
async fn overflow(
    ctx: &DrainCtx,
    params: &StepParams<'_>,
    started: bool,
    error: SessionError,
) -> Result<StepOutcome> {
    if started {
        publish_failed(ctx, params, error.clone(), None).await?;
    }
    Ok(StepOutcome::Overflow {
        error,
        settled: started,
    })
}

/// Preserve the original error for the drain; don't turn a persistence or
/// readmission error into a retryable provider failure.
async fn internal_failure(
    ctx: &DrainCtx,
    params: &StepParams<'_>,
    started: bool,
    error: anyhow::Error,
) -> Result<StepOutcome> {
    if started {
        let failure = super::super::unknown_error(error.to_string());
        if let Err(settlement) = publish_failed(ctx, params, failure, None).await {
            return Err(error.context(format!("failed to settle retry: {settlement:#}")));
        }
    }
    Err(error)
}

/// Interrupted settlement: an open assistant row settles with `step.failed`
/// carrying the upstream `aborted` error; a never-started step settles
/// silently (the actor publishes `execution.interrupted`).
pub(super) async fn settle_interrupted(
    ctx: &DrainCtx,
    params: &StepParams<'_>,
    started: bool,
    tokens: Option<TokenUsage>,
) -> Result<StepOutcome> {
    if started {
        publish_failed(
            ctx,
            params,
            SessionError {
                kind: "aborted".to_owned(),
                message: STEP_INTERRUPTED.to_owned(),
                status: None,
                response: None,
            },
            tokens,
        )
        .await?;
    }
    Ok(StepOutcome::Interrupted)
}

/// Backoff sleep, cancellable. Returns false when the token fired first.
async fn sleep_backoff(token: &CancellationToken, delay: Duration) -> bool {
    tokio::select! {
        () = tokio::time::sleep(delay) => true,
        () = token.cancelled() => false,
    }
}

/// Publish `session.retry.scheduled` for `attempt` (1-based), due `delay`
/// from now, starting the assistant row first (upstream `startAssistant`).
async fn schedule_retry(
    ctx: &DrainCtx,
    params: &StepParams<'_>,
    started: &mut bool,
    attempt: usize,
    delay: Duration,
    error: &SessionError,
) -> Result<()> {
    if !*started {
        publish_started(ctx, params, id::now_millis()).await?;
        *started = true;
    }
    ctx.bus
        .publish(SessionEventData::SessionRetryScheduled {
            session_id: ctx.session_id.clone(),
            assistant_message_id: params.assistant_message_id.clone(),
            attempt: attempt as i64,
            at: id::now_millis() + delay.as_millis() as i64,
            error: error.clone(),
        })
        .await?;
    Ok(())
}

/// Publish `session.step.started` for the assistant row.
async fn publish_started(ctx: &DrainCtx, params: &StepParams<'_>, dispatch: i64) -> Result<()> {
    ctx.bus
        .publish(SessionEventData::StepStarted {
            session_id: ctx.session_id.clone(),
            assistant_message_id: params.assistant_message_id.clone(),
            agent: params.agent.to_owned(),
            model: params.model.clone(),
            snapshot: params.snapshot_start.clone(),
            started: dispatch,
        })
        .await?;
    Ok(())
}

/// Settle the assistant row as failed: start the row when the failure hit
/// before `step.started`, then publish `session.step.failed` (the projector
/// writes the error onto the row and closes it with finish `error`).
/// Shared with the drain's overflow give-up and the continuation settle
/// (upstream raises `StepFailedError` / runs `failAssistant` there).
pub(crate) async fn fail_step(
    ctx: &DrainCtx,
    params: &StepParams<'_>,
    error: SessionError,
    tokens: Option<TokenUsage>,
    started: bool,
) -> Result<StepOutcome> {
    if !started {
        publish_started(ctx, params, id::now_millis()).await?;
    }
    publish_failed(ctx, params, error.clone(), tokens).await?;
    Ok(StepOutcome::Failed(error))
}

async fn publish_failed(
    ctx: &DrainCtx,
    params: &StepParams<'_>,
    error: SessionError,
    tokens: Option<TokenUsage>,
) -> Result<()> {
    ctx.bus
        .publish(SessionEventData::StepFailed {
            session_id: ctx.session_id.clone(),
            assistant_message_id: params.assistant_message_id.clone(),
            error,
            finish: None,
            raw_finish: None,
            provider_state: None,
            cost: None,
            tokens,
            snapshot: params.snapshot_start.clone(),
            files: None,
        })
        .await
}

/// Provider output arrived: mark the attempt produced and start the
/// assistant row (`step.started`) on the first output of the step.
pub(super) async fn note_output(
    ctx: &DrainCtx,
    params: &StepParams<'_>,
    dispatch: i64,
    started: &mut bool,
    produced: &mut bool,
) -> Result<()> {
    *produced = true;
    if !*started {
        publish_started(ctx, params, dispatch).await?;
        *started = true;
    }
    Ok(())
}
