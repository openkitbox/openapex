//! The drain loop, ported from `packages/core/src/session/runner/llm.ts`.
//!
//! Upstream shape (kept here so later tasks slot in without re-deriving):
//!
//! - **settleStaleCompactions** and **settleStaleToolCalls** run before
//!   anything else: compaction rows / tool parts left `running` by a process
//!   death are published as failed, newest-first.
//! - Boundary scan (`advanceToStep`): pick the next promotable item — steer
//!   items first (a compaction control at the head of the steers is unshifted
//!   ahead of earlier steers), else the oldest queue item at an *input*
//!   boundary. A non-steer pending head re-opens the entry boundary
//!   (llm.ts:109-112), so queued items chain across turns inside one busy
//!   period. A queued item on a steer-scoped drain ends the drain.
//! - Controls: a compaction publishes `inbox.delivered` +
//!   `compaction.started`, then the summarization request runs and the row
//!   settles via `compaction.ended`/`compaction.failed`; a move publishes
//!   `inbox.delivered` and would re-root the session (ox fails the
//!   execution).
//! - Input: `SessionInbox.promote` delivers every steer item in order, then
//!   exactly one queue item at input boundaries; a turn runs consecutive
//!   steps until a step finishes without tool calls (`needsContinuation`).
//!   Between steps, steer items that arrived mid-turn are delivered (a
//!   compaction control at the steer head owns that boundary and runs
//!   first). A 400 context-overflow before any output starts one quiet
//!   background fold, waits for its checkpoint to land, and then retries the
//!   step with a relief tool-output view; a second overflow fails the turn
//!   without another fold or a visible compaction event. Manual `/compact`
//!   still runs its visible compaction.
//!   A mid-stream interrupted stream settles its partial row and continues
//!   via a synthetic prompt (upstream `Outcome.Continue`).
//! - Quiet inbox → the drain completes and the actor publishes the terminal.

use std::sync::Arc;

use anyhow::Result;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use ox_core::config::Config;
use ox_core::event_bus::EventBus;
use ox_db::Db;
use ox_llm::chat_completions::chat::Chat;
use ox_schema::event::SessionEventData;
use ox_schema::id;
use ox_schema::inbox::{Delivery, Item, UNATTENDED_KEY, UNATTENDED_RULES_KEY};
use ox_schema::message::{CompactionReason, Message};
use ox_schema::permission::Rule;
use ox_schema::support::{FinishReason, ModelRef, SessionError};
use ox_tools::agent::Agent;
use ox_tools::execute;

use super::ToolRegistry;
use super::compaction;
use super::empty_input::{EmptyInputGuard, EmptyInputVerdict};
use super::loop_guard::{LoopGuard, Verdict};
use super::muse;
use super::muse::RequestScope;
use super::output_budget::ToolView;
use super::resolve_selection;
use super::step::usage::CacheLedger;
use super::unknown_error;

/// Which delivery classes a drain pass may promote. Upstream `Promotable`:
/// `"input"` (steer + queue) or `"steer"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Promotable {
    /// Any delivery (turn entry).
    Input,
    /// Steer-delivered items only (mid-turn boundaries, interrupt resume).
    Steer,
}

/// Terminal states of one drain pass, consumed by the actor.
#[derive(Debug)]
pub(crate) enum DrainOutcome {
    /// No promotable input remains; the actor may publish the terminal.
    Complete,
    /// The cancellation token fired; the actor publishes `interrupted`.
    Interrupted,
    /// The drain failed terminally; the actor publishes `failed`.
    Failed(SessionError),
}

/// A pending inbox row (decoded `session_inbox` entry).
#[derive(Debug, Clone)]
pub(crate) struct InboxRow {
    pub id: String,
    pub item: Item,
}

impl InboxRow {
    fn is_control(&self) -> bool {
        matches!(self.item, Item::Compaction { .. } | Item::Move { .. })
    }

    /// Decode a `session_inbox` row into its [`Item`].
    fn from_columns(id: String, kind: &str, payload: Value, delivery: &str) -> Result<Self> {
        let adapter = json!({ "type": kind, "payload": payload, "delivery": delivery });
        Ok(InboxRow {
            id,
            item: serde_json::from_value(adapter)?,
        })
    }
}

/// Everything one busy period's drains and steps share.
#[derive(Clone)]
pub(crate) struct DrainCtx {
    pub session_id: String,
    /// The session's agent record: it picks the toolset and the static
    /// system layer. Resolved once per busy period, so prompt assembly does
    /// not query the DB per step.
    pub agent: &'static Agent,
    pub directory: std::path::PathBuf,
    /// The ox home directory (`~/.ox`) the global AGENTS.md lives in.
    pub home: std::path::PathBuf,
    pub config: Arc<Config>,
    pub db: Db,
    pub bus: EventBus,
    pub chat: Arc<dyn Chat>,
    pub tools: Arc<ToolRegistry>,
    pub model_catalog: Arc<ox_llm::model_catalog::ModelCatalog>,
    /// MCP servers whose instructions join the system prompt.
    pub mcp: Arc<ox_mcp::Hub>,
    /// Source of the config-derived fields above, and the generation they
    /// were taken from; [`DrainCtx::refresh`] re-points them at a newer one.
    pub live: Arc<super::Live>,
    pub generation: u64,
    /// Per-session keyed-instruction baselines, shared by every actor of the
    /// process (the instruction layer's frozen initial render rides system[1]).
    pub instruction_baselines: std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<String, super::instructions::Baseline>>,
    >,
    /// Per-session provider ÷ local token ratio (see
    /// [`crate::mctx::calibration`]): the unit every budget walk is measured in.
    pub calibrations: crate::mctx::calibration::Store,
    /// Process-wide per-session prompt-cache accounting ([`CacheLedger`]):
    /// diagnostics only, never read on the request path.
    pub cache_ledger: Arc<CacheLedger>,
    /// The one permission service: pending requests are shared with the HTTP
    /// reply endpoints, saved rules live only in the DB.
    pub permissions: Arc<crate::permission::PermissionService>,
    /// Unattended rules for *this request only*. Set on the per-turn clone in
    /// [`run_turn`], never on the busy-period context that outlives a turn.
    pub unattended: Option<Vec<Rule>>,
    /// The session's cached git-toplevel anchor, cloned from the session
    /// handle so step and generate share the same per-directory slot.
    pub instruction_root: super::InstructionRootCache,
    /// The session's background-fold slot (plan D3): shared with the handle so the
    /// drain entry knows a running compaction row is alive, and so a manual
    /// compaction never runs beside a fold.
    pub fold_in_flight: Arc<std::sync::atomic::AtomicBool>,
    /// Woken when the fold holding [`Self::fold_in_flight`] exits, so a
    /// budget overflow can wait for that checkpoint instead of racing it.
    /// The flag stays authoritative; this only carries the wake-up.
    pub fold_done: Arc<tokio::sync::Notify>,
    pub(super) tasks: super::tasks::Tasks,
    /// The session directory's snapshot store, resolved once per busy
    /// period (`None` outside a git worktree). Steps capture against it and
    /// the revert orchestration restores through it.
    pub snapshots: Option<std::sync::Arc<crate::snapshot::SnapshotStore>>,
}

impl DrainCtx {
    /// Re-point the config-derived services at the newest generation. A
    /// cheap no-op (one read lock) while the generation is unchanged.
    pub(crate) fn refresh(&mut self) {
        if self.live.generation() == self.generation {
            return;
        }
        let svc = self.live.current();
        self.config = Arc::clone(&svc.config);
        self.chat = Arc::clone(&svc.chat);
        self.model_catalog = Arc::clone(&svc.model_catalog);
        self.mcp = Arc::clone(&svc.mcp);
        self.tools = svc.tools_for(self.agent);
        self.generation = svc.generation;
    }

    /// The session's budgets for a step running `model_id`, with the fixed
    /// layers this context sends on every request — the static system layer
    /// and the tools array — measured as the usage baseline. The static layer
    /// is rendered by the caller once for both assembly and measurement;
    /// the tools array's size is cached by the registry.
    pub(crate) fn budget_for(
        &self,
        model: &ox_schema::support::ModelRef,
        system_bytes: usize,
    ) -> crate::mctx::budget::Budget {
        let frozen_bytes = super::lock(&self.instruction_baselines)
            .get(&self.session_id)
            .map_or(0, |baseline| baseline.initial_render.len());
        let local = crate::mctx::tokens::heuristic_bytes(
            system_bytes + frozen_bytes + self.tools.definitions_bytes(),
        );
        let ratio = crate::mctx::calibration::ratio_for(
            &self.calibrations,
            &self.session_id,
            &model.provider_id,
            &model.id,
        );
        let baseline = (local as f64 * ratio).ceil() as usize;
        crate::mctx::budget_for(
            &self.config,
            &self.model_catalog,
            model.provider_id.as_str(),
            model.id.as_str(),
            u32::try_from(baseline).unwrap_or(u32::MAX),
        )
    }

    /// Render the fixed layer once for `model`, the model this request goes to;
    /// both budgeting and request assembly use it.
    ///
    /// This is the single owner of the Muse-family enforcement paragraph and of
    /// the blank line separating it from the layer above: `prompt` renders a
    /// layer and knows no model, while this context knows the request. `model`
    /// must be the model the request is actually sent to — a layer measured for
    /// one model and sent to another would either order tool calls a hidden
    /// completion cannot make or omit guidance the live turn needs. `scope`
    /// decides that: only a [`RequestScope::LiveTurn`] can execute a tool call.
    pub(crate) fn system_static(&self, model: &ModelRef, scope: RequestScope) -> Arc<str> {
        let guidance: Vec<(&str, Option<&'static str>)> = self.tools.guidances().collect();
        let mut layer = crate::prompt::system_static(&guidance, self.agent);
        if muse::enforces_tool_use(scope, &model.id, !self.tools.is_empty()) {
            let end = layer.trim_end_matches('\n').len();
            layer.truncate(end);
            layer.push_str("\n\n");
            layer.push_str(muse::tool_enforcement());
        }
        Arc::from(layer)
    }

    /// Observe this step's instruction sources (`prompt::gather`) off the
    /// async executor. The observation is filesystem work — the repository
    /// anchor (libgit2 discovery + canonicalize, cached per directory), the
    /// skills directory walk and the AGENTS.md ancestor reads — and it runs
    /// on every step so a mid-session edit lands as a delta; a slow disk or a
    /// large skills tree must stall this turn, not every actor sharing the
    /// worker thread. The MCP block is read first, on the executor: it is a
    /// memory snapshot, and the hub is not `'static`-movable.
    /// The Code Mode catalog is read from the same registry that supplies this
    /// step's tool definitions, before the blocking move, so it is one snapshot
    /// and never a cached second list.
    ///
    /// The gather runs on the anchor's canonical directory, not
    /// `self.directory`: the instruction chain and the repository root share
    /// one namespace only in that spelling (a symlink component the root lost
    /// would degrade the chain to the leaf alone).
    pub(crate) async fn observe_sources(&self) -> Result<Vec<crate::prompt::Observed>> {
        let directory = self.directory.clone();
        let home = self.home.clone();
        let anchor = self.instruction_root.clone();
        let catalog = code_mode_catalog(&self.tools);
        let mcp_instructions = self.mcp.instructions_block();
        let discovery = self.tools.get("capability_search").is_some();
        tokio::task::spawn_blocking(move || {
            let (directory, project_root) = anchor.get_or_compute(&directory);
            crate::prompt::gather(
                &directory,
                &home,
                project_root.as_deref(),
                catalog.as_deref(),
                mcp_instructions.as_deref(),
                discovery,
            )
        })
        .await
        .map_err(|error| anyhow::anyhow!("instruction observation task failed: {error}"))?
        .map_err(Into::into)
    }
}

/// An agent that cannot call `execute` must not be told to route tools through it.
fn code_mode_catalog(tools: &ToolRegistry) -> Option<String> {
    tools
        .get("execute")
        .map(|_| codemode_catalog_lines(tools.catalog()))
}

/// Format one registry listing as the Code Mode catalog: one `- name:
/// description` line per scriptable tool, with multiline descriptions flattened
/// to one line. Takes the listing by value because `ToolRegistry::catalog`
/// already builds an owned snapshot for each observation.
fn codemode_catalog_lines(entries: Vec<(String, String)>) -> String {
    let mut catalog = String::new();
    for (name, description) in entries {
        if execute::is_codemode_denied(&name) {
            continue;
        }
        if !catalog.is_empty() {
            catalog.push('\n');
        }
        let flat = description.lines().collect::<Vec<_>>().join(" ");
        catalog.push_str(&format!("- {name}: {flat}"));
    }
    catalog
}

/// Run drains until the inbox is quiet, a control interrupts, or a turn
/// fails. One call covers every queued turn (upstream's `drain` only returns
/// on `Complete`/`Moved`/`Reloaded`).
pub(crate) async fn drain(
    ctx: &DrainCtx,
    token: &CancellationToken,
    scope: Promotable,
) -> DrainOutcome {
    // A process death skips compaction/tool finalizers; settle orphans
    // first (upstream settleStaleCompactions + settleStaleToolCalls).
    // Failures only warn: a broken settle must not wedge the turn.
    // Background folds publish no running row, so a running row here belongs
    // to a blocking compaction; the flag check stays as belt-and-suspenders
    // in case a fold ever regains a durable in-flight marker.
    if ctx
        .fold_in_flight
        .load(std::sync::atomic::Ordering::Acquire)
    {
        tracing::debug!(session = %ctx.session_id, "compaction row running for a live fold; not settling");
    } else if let Err(error) = settle_stale_compactions(&ctx.bus, &ctx.db, &ctx.session_id).await {
        tracing::warn!(session = %ctx.session_id, error = %error, "settleStaleCompactions failed");
    }
    if let Err(error) = settle_stale_tool_calls(&ctx.bus, &ctx.db, &ctx.session_id).await {
        tracing::warn!(session = %ctx.session_id, error = %error, "settleStaleToolCalls failed");
    }

    let mut entering = true;
    let mut continuing = false;

    loop {
        if token.is_cancelled() {
            return DrainOutcome::Interrupted;
        }

        // Pending scope: input at turn boundaries, steer-only mid-turn.
        let input_scope = entering || !continuing;
        let next = match next_promotable(&ctx.db, &ctx.session_id, input_scope).await {
            Ok(next) => next,
            Err(error) => return DrainOutcome::Failed(unknown_error(error.to_string())),
        };

        let Some(next) = next else {
            tracing::debug!(session = %ctx.session_id, input_scope, "inbox scan: nothing promotable");
            return DrainOutcome::Complete;
        };
        tracing::debug!(session = %ctx.session_id, inbox = %next.id, input_scope, continuing, "inbox scan: head");

        // llm.ts:109-112: a non-steer pending head re-opens the entry
        // boundary, so queued items chain across turns within one busy
        // period — no mailbox doorbell is needed to pick up the next turn.
        if !continuing && next.item.delivery() != Delivery::Steer {
            entering = true;
        }

        // Upstream guard: a quiet inbox ends the drain; so does a queued item
        // when this drain itself is steer-scoped (it belongs to the next
        // turn entry, not this pass).
        if !continuing && scope == Promotable::Steer && next.item.delivery() == Delivery::Queue {
            return DrainOutcome::Complete;
        }

        match &next.item {
            Item::Compaction { .. } => {
                // Upstream: deliver the control, run the summarization
                // compaction (reason "manual", the inbox row as input), then
                // loop back with force=false. A failed compaction settles
                // its row and does NOT fail the execution.
                if let Err(error) = deliver(ctx, &next.id).await {
                    return DrainOutcome::Failed(unknown_error(error.to_string()));
                }
                // Single flight (plan D3): an in-flight fold owns the
                // session's one compaction slot. Skipping (not queueing)
                // keeps two running rows from ever crossing — the fold will
                // land the checkpoint in seconds anyway.
                if ctx
                    .fold_in_flight
                    .load(std::sync::atomic::Ordering::Acquire)
                {
                    tracing::info!(
                        session = %ctx.session_id,
                        "manual compaction skipped: a background fold is running"
                    );
                } else if let Err(error) = compaction::compact(
                    ctx,
                    token,
                    CompactionReason::Manual,
                    Some(next.id.clone()),
                    // A manual compaction is its own control, not part of a
                    // turn: no snapshot to inherit, so the role decides.
                    None,
                )
                .await
                {
                    tracing::warn!(session = %ctx.session_id, error = %error.message, "compaction failed");
                }
                entering = true;
                continuing = false;
            }
            Item::Move { .. } => {
                if let Err(error) = deliver(ctx, &next.id).await {
                    return DrainOutcome::Failed(unknown_error(error.to_string()));
                }
                // Upstream returns Moved and re-roots the session (task 9+).
                return DrainOutcome::Failed(SessionError {
                    kind: "unknown".to_owned(),
                    message: "session.move is not supported by ox".to_owned(),
                    status: None,
                    response: None,
                });
            }
            Item::User { .. } | Item::Synthetic { .. } => {
                let promotable = if entering && !continuing {
                    scope
                } else {
                    Promotable::Steer
                };
                let promoted = match promote(ctx, promotable).await {
                    Ok(count) => count,
                    Err(error) => return DrainOutcome::Failed(unknown_error(error.to_string())),
                };
                tracing::debug!(session = %ctx.session_id, promoted, "promote returned");
                if promoted == 0 {
                    // Nothing delivered: at a re-opened entry boundary the
                    // scanned row raced away between scan and promote
                    // (cancelled). Upstream would run a forced step; ox has
                    // no force paths, so the drain ends.
                    return DrainOutcome::Complete;
                }
                // Upstream llm.ts:177: the first promoted steer of an untitled
                // root session spawns one title generation. `onlyIfMissing`
                // keeps it to a single attempt per session under the same
                // FiberMap key; ox spawns per promotion, and the guard below
                // (untitled + generated titles are never untitled) keeps it to
                // one completion in practice.
                maybe_spawn_title_generation(ctx).await;
                // A one-turn model override rides the request that carries it
                // (its inbox metadata), and only that request: the turn after it
                // starts from the session model again. Synthetic items carry
                // metadata too — the client can enqueue one — so they are read
                // the same way; controls (compaction, move) never carry one.
                let requested = match &next.item {
                    Item::User { payload, .. } => payload
                        .metadata
                        .as_ref()
                        .and_then(super::model_roles::override_id),
                    Item::Synthetic { payload, .. } => payload
                        .metadata
                        .as_ref()
                        .and_then(super::model_roles::override_id),
                    _ => None,
                };
                let unattended = match &next.item {
                    Item::User { payload, .. } => unattended_of(payload.metadata.as_ref()),
                    Item::Synthetic { payload, .. } => unattended_of(payload.metadata.as_ref()),
                    _ => None,
                };
                match run_turn(ctx, token, requested, unattended.as_deref()).await {
                    Ok(TurnOutcome::Ended) => {
                        // The next scan re-opens the entry boundary when the
                        // head is a queued item (llm.ts:109-112), chaining
                        // turns inside this busy period.
                        entering = false;
                        continuing = false;
                    }
                    Ok(TurnOutcome::Interrupted) => return DrainOutcome::Interrupted,
                    Ok(TurnOutcome::Failed(error)) => return DrainOutcome::Failed(error),
                    Err(error) => return DrainOutcome::Failed(unknown_error(error.to_string())),
                }
            }
        }
    }
}

/// How one turn ended (consumed by the drain loop).
enum TurnOutcome {
    /// Every step settled and no tool calls remain open.
    Ended,
    Interrupted,
    Failed(SessionError),
}

/// One overflow per turn gets a quiet fold that is awaited before the retry;
/// a second one fails closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OverflowRecovery {
    FoldAndRetry,
    Fail(compaction::BudgetFold),
}

/// Pure decision from the turn-local fold budget: no DB, no events.
#[must_use]
fn overflow_recovery(fold_outcome: Option<compaction::BudgetFold>) -> OverflowRecovery {
    match fold_outcome {
        Some(outcome) => OverflowRecovery::Fail(outcome),
        None => OverflowRecovery::FoldAndRetry,
    }
}

/// The second overflow's detail: never claim a checkpoint the fold did not
/// publish, and point the user at a fresh session or a manual compact when
/// the fold skipped, failed or was cancelled.
#[must_use]
fn overflow_failure_message(outcome: compaction::BudgetFold, error: &str) -> String {
    let status = match outcome {
        compaction::BudgetFold::Published => {
            return format!(
                "context overflow persists after one quiet background fold and the relief tool-output view; refusing another fold: {error}"
            );
        }
        compaction::BudgetFold::Skipped => "skipped",
        compaction::BudgetFold::Failed => "failed",
        compaction::BudgetFold::Cancelled => "cancelled",
    };
    format!(
        "context overflow persists after quiet fold {status} and the relief tool-output view; refusing another fold. Start a new session or run /compact manually: {error}"
    )
}

/// One turn: consecutive steps sharing one model snapshot (upstream `drain`
/// step loop). A step that finished with tool calls
/// continues into the next step after its tools settled; a step rejected as
/// context overflow starts one quiet background fold, waits for it to land,
/// and retries with an aggregate tool-output relief view; a second overflow
/// fails the turn explicitly instead of folding again. A length-truncated
/// step continues via the tool-call boundary when the
/// truncated response carried tool calls (`needsContinuation`), else via a
/// synthetic user prompt, giving up after three consecutive truncations
/// (upstream `Outcome.OutputLimit`).
///
/// A Muse-family step that stops naturally without calling a tool is not
/// always finished: when it left a structural sign of unfinished work (an open
/// todo item, or a fragment of text where an answer belongs) the turn is
/// re-entered, twice at most, with the continuation prompt and — only on models
/// whose endpoint accepts a `tool_choice` other than `auto` — a forced tool
/// call (`muse::stall_verdict`, `muse::accepts_tool_choice_override`). A Muse
/// endpoint rejects every other `tool_choice`, so there the prompt text and the
/// bounded continuation count are the whole enforcement. Any other natural
/// stop ends the turn as before.
///
/// The turn is bounded: after `[turn] max_steps` steps, or when the repeated
/// tool-call detector asks for a wrap-up, the next step is a tool-less final
/// step (`StepParams::final_step`) and the turn ends with it, whatever it
/// finished with.
///
/// The turn works on its own copy of the busy period's context (one clone of
/// Arc/String fields per turn) so it can follow a services reload: the copy
/// is re-pointed at the newest generation when the turn starts and at the top
/// of every step.
///
/// `requested` is the one-turn model override of the inbox item that opened
/// this turn (a user prompt, or a synthetic item a client enqueued); the turn
/// resolves it once, up front, into the single
/// [`ModelRef`] every step, retry, continuation and auto compaction of the turn
/// then uses. The session's own model row is never written or re-read
/// mid-turn: the override lives only in the inbox item, so the next turn starts
/// from the session model again.
async fn run_turn(
    busy: &DrainCtx,
    token: &CancellationToken,
    requested: Option<&str>,
    unattended: Option<&[Rule]>,
) -> Result<TurnOutcome> {
    let mut local = busy.clone();
    local.refresh();
    // The marker belongs to one inbox item, so it rides on this turn's copy
    // only. Later prompts in the same busy period start unmarked.
    local.unattended = unattended.map(<[Rule]>::to_vec);
    let (agent, session_model) = match resolve_selection(
        &local.db,
        &local.session_id,
        &local.config,
        &local.model_catalog,
    )
    .await
    {
        Ok(selection) => selection,
        Err(error) => return Ok(TurnOutcome::Failed(unknown_error(error.to_string()))),
    };
    // The snapshot is taken from the refreshed generation, the same one the
    // agent selection above came from, so the two cannot cross revisions.
    let model = super::model_roles::turn_model(&local.model_catalog, requested, session_model);
    let mut fold_outcome: Option<compaction::BudgetFold> = None;
    let mut tool_view = ToolView::Full;
    // Per-turn state: loop iterations started, the repeated-call detector,
    // and whether it asked for the next step to be the final one.
    let mut steps: u32 = 0;
    let mut guard = LoopGuard::new();
    let mut wrap_up = false;
    // A turn-local breaker for steps whose tool calls carried no arguments.
    let mut empty_input_breaker = EmptyInputGuard::new();
    // Consecutive stall continuations the Muse rule has spent, and whether an
    // earlier step of this turn already executed tool work. Both are turn-local.
    // The count is consecutive, not whole-turn: a step that settles tool work
    // and continues the turn resets it, so a long turn making real progress
    // keeps its chances while a model that only ever announces still spends
    // them and stops (see `muse::MAX_CONTINUATIONS`).
    // Muse cannot be forced at all — its endpoint rejects every `tool_choice`
    // but `auto` — so steering is the prompt text plus this bounded count; the
    // two facts below only decide when that steering is worth spending.
    let mut continuations: u32 = 0;
    let mut turn_did_work = false;
    loop {
        if token.is_cancelled() {
            return Ok(TurnOutcome::Interrupted);
        }
        local.refresh();
        let ctx = &local;
        let final_step = is_final_step(steps, ctx.config.turn.max_steps, wrap_up);
        steps += 1;
        let mut params = super::step::StepParams {
            assistant_message_id: id::id("msg"),
            agent: &agent,
            model: &model,
            final_step,
            tool_view,
            snapshot_start: None,
        };
        match super::step::run(ctx, token, &mut params).await? {
            super::step::StepOutcome::Completed {
                finish,
                needs_continuation,
                calls,
                empty_inputs,
            } => {
                if empty_input_breaker.observe(empty_inputs) == EmptyInputVerdict::Stop {
                    // The model is not producing tool arguments at all. Another
                    // step would ask for approval on another empty call, so the
                    // turn stops with an error that names the cause instead.
                    tracing::warn!(
                        session = %ctx.session_id,
                        provider = %params.model.provider_id,
                        model = %params.model.id,
                        "stopping the turn: consecutive steps produced argument-free tool calls"
                    );
                    return Ok(TurnOutcome::Failed(empty_input_turn_error(
                        &params.model.id,
                    )));
                }
                if final_step {
                    // The final step is the last of the turn whatever it
                    // finished with: its tool calls were rejected, and a
                    // length truncation is not continued. Skip the todo
                    // reminder too: it enqueues a steer that would open a
                    // fresh turn with the step count reset, bypassing the cap.
                    return Ok(TurnOutcome::Ended);
                }
                if !calls.is_empty() {
                    // The turn has executed tool work, which the stall rule
                    // needs even when this step ends on a plain stop.
                    turn_did_work = true;
                    match guard.observe(&calls) {
                        Verdict::Ok => {}
                        Verdict::Warn => {
                            ctx.bus
                                .publish(SessionEventData::SessionSynthetic {
                                    session_id: ctx.session_id.clone(),
                                    text: repeat_reminder_text().to_owned(),
                                    description: None,
                                    metadata: None,
                                })
                                .await?;
                        }
                        Verdict::WrapUp => wrap_up = true,
                    }
                }
                if finish == FinishReason::ToolCalls {
                    // Real progress was just made and the turn continues:
                    // the stall budget counts consecutive stalls, so reset
                    // it here. A model that keeps calling tools keeps its
                    // chances; one that only ever announces spends them.
                    continuations = 0;
                    // The step settled its tool parts (success/failed rows);
                    // steer items that arrived mid-turn join before the
                    // continuation step (upstream step boundary: steer-only).
                    deliver_pending_steers(ctx, token, &model).await?;
                    continue;
                }
                if finish != FinishReason::Length {
                    // A Muse-family step can stop while work it declared is
                    // still open. The rule is pure; this loop only supplies the
                    // facts and spends the budget. What the branch guarantees
                    // is that ONE stall gets a continuation instead of the todo
                    // reminder; a run of consecutive stalls that spends the
                    // whole continuation budget falls through to the reminder
                    // on the next stall, because by then there is no
                    // continuation left to offer until real tool progress
                    // resets the budget. A
                    // continuation can also only do the work it promises when
                    // the next step may still call tools: when that step is
                    // already the final one the cycle is spent and no call is
                    // executed, so a continuation there would burn one of the
                    // budget and publish a prompt that cannot be honoured.
                    // `steps` was incremented for the step that just ran, so
                    // this is exactly the argument the next iteration hands
                    // `is_final_step`.
                    let next_step_is_final =
                        is_final_step(steps, ctx.config.turn.max_steps, wrap_up);
                    if !next_step_is_final
                        && stall_continues(
                            ctx,
                            &params.model.id,
                            finish,
                            turn_did_work,
                            continuations,
                        )
                        .await?
                    {
                        continuations += 1;
                        ctx.bus
                            .publish(SessionEventData::SessionSynthetic {
                                session_id: ctx.session_id.clone(),
                                text: CONTINUE_STALLED_MUSE_TURN.to_owned(),
                                description: None,
                                metadata: None,
                            })
                            .await?;
                        // Same boundary as the tool-call continuation above: a
                        // steer that arrived while the stalled step ran joins
                        // this turn instead of waiting for the next one.
                        deliver_pending_steers(ctx, token, &model).await?;
                        continue;
                    }
                    // A natural stop with open todo work gets one reminder; the
                    // item is enqueued as a steer, so the drain loop picks it up
                    // on its next scan (upstream `checkCompletion` →
                    // `scheduleAgentContinue`).
                    if !token.is_cancelled()
                        && !ctx.tasks.gate.is_closed()
                        && !ctx.tools.owes_wakeup(&ctx.session_id)
                    {
                        super::todo_reminder::on_turn_ended(&ctx.db, &ctx.bus, &ctx.session_id)
                            .await;
                    }
                    return Ok(TurnOutcome::Ended);
                }
                // Upstream Outcome.OutputLimit (llm.ts): a tool-call length
                // truncation continues without a prompt (`needsContinuation`).
                if needs_continuation {
                    deliver_pending_steers(ctx, token, &model).await?;
                    continue;
                }
                // A text truncation continues via a synthetic user prompt;
                // after two continuations that still end `length`, the turn
                // gives up.
                if output_limit_exhausted(&ctx.db, &ctx.session_id).await? {
                    // Upstream raises StepFailedError with only
                    // execution.failed as the terminal: the last assistant
                    // keeps `finish: "length"`, no step.failed event.
                    //
                    // The message names a remedy because the failure is
                    // actionable and cannot heal itself: a reasoning-heavy
                    // model can spend the whole output budget on hidden
                    // reasoning before any visible answer, so the same request
                    // retried identically truncates identically. It does not
                    // claim that cause — only that it is one the user can rule
                    // out by lowering the effort or changing the model.
                    return Ok(TurnOutcome::Failed(SessionError {
                        kind: "output-limit".to_owned(),
                        message: format!(
                            "The model `{}` hit the output token limit on {OUTPUT_LIMIT_STRIKES} \
                             consecutive attempts, so the turn stopped. A reasoning-heavy model \
                             can spend the whole output budget on hidden reasoning before it \
                             emits any visible answer, and retrying the identical request cannot \
                             converge. Lower this model's reasoning effort, or switch models, to \
                             continue.",
                            model.id
                        ),
                        status: None,
                        response: None,
                    }));
                }
                ctx.bus
                    .publish(SessionEventData::SessionSynthetic {
                        session_id: ctx.session_id.clone(),
                        text: CONTINUE_AFTER_OUTPUT_LIMIT.to_owned(),
                        description: None,
                        metadata: None,
                    })
                    .await?;
            }
            super::step::StepOutcome::Overflow { mut error } => {
                match overflow_recovery(fold_outcome) {
                    OverflowRecovery::FoldAndRetry => {
                        tool_view = ToolView::Relief;
                        // Quiet but awaited: no compaction events reach the
                        // client, and the retry only starts once the fold
                        // has released its slot (or cancellation ends it).
                        // The gate runs again inside the fold.
                        fold_outcome = Some(compaction::fold_for_budget(ctx, token).await);
                    }
                    OverflowRecovery::Fail(outcome) => {
                        // Relief did not fit either: fail closed instead of
                        // folding twice or falling back to visible compaction.
                        error.message = overflow_failure_message(outcome, &error.message);
                        super::step::fail_step(ctx, &params, error.clone(), None, false).await?;
                        return Ok(TurnOutcome::Failed(error));
                    }
                }
            }
            super::step::StepOutcome::Interrupted => return Ok(TurnOutcome::Interrupted),
            super::step::StepOutcome::Failed(error) => return Ok(TurnOutcome::Failed(error)),
        }
    }
}

/// Whether the step about to start is the turn's final (tool-less) one:
/// the detector asked for a wrap-up, or `steps_done` has spent the cap
/// (`max_steps == 0` means no cap).
fn is_final_step(steps_done: u32, max_steps: u32, wrap_up: bool) -> bool {
    wrap_up || (max_steps != 0 && steps_done >= max_steps)
}

/// Whether this natural stop is a Muse-family stall the turn should continue
/// (`muse::stall_verdict`), with the two signals the turn does not already
/// hold read from the tail of its own transcript: the open items of the todo
/// list and the step's visible text.
///
/// The cheap facts short-circuit first — family, available tools, the finish
/// reason, and the remaining continuation budget — because any of them alone
/// decides Stop and the two transcript reads are the part that costs. A Muse
/// stop of any other kind therefore reads nothing and costs what any other
/// stop costs. The facts that survive that gate are the ones handed to the
/// rule; the rule itself is not re-derived here.
///
/// A failed read is treated as "no signal" rather than an error: this is a
/// completed turn, and a detector that cannot read its evidence must not turn
/// it into a failed one. `todo_reminder::on_turn_ended` degrades the same way.
async fn stall_continues(
    ctx: &DrainCtx,
    model_id: &str,
    finish: FinishReason,
    turn_did_work: bool,
    continuations: u32,
) -> Result<bool> {
    if !muse::is_muse_family(model_id)
        || ctx.tools.is_empty()
        || finish != FinishReason::Stop
        || continuations >= muse::MAX_CONTINUATIONS
    {
        return Ok(false);
    }
    let open_todo = match super::todo_reminder::has_open_items(&ctx.db, &ctx.session_id).await {
        Ok(open) => open,
        Err(error) => {
            tracing::debug!(session = %ctx.session_id, %error, "stall check: todo read failed");
            false
        }
    };
    // No assistant row at all and an empty row say the same thing here: the
    // step produced no visible prose. Both are degenerate (see
    // [`muse::degenerate_final`]), so `None` deliberately maps to `true` — a
    // reasoning-only step leaves no visible text and is still a stall.
    let degenerate_final = match super::step::last_assistant_text(&ctx.db, &ctx.session_id).await {
        Ok(text) => text.as_deref().is_none_or(muse::degenerate_final),
        Err(error) => {
            tracing::debug!(session = %ctx.session_id, %error, "stall check: tail read failed");
            false
        }
    };
    let facts = muse::StallFacts {
        muse: true,
        tools_available: true,
        turn_did_work,
        finish,
        open_todo,
        degenerate_final,
        continuations,
    };
    Ok(muse::stall_verdict(facts) == muse::StallVerdict::Continue)
}

/// Reminder injected when the detector first sees a call repeated.
fn repeat_reminder_text() -> &'static str {
    "<system-reminder>\nYou have issued the same tool call with identical arguments several times in this turn. Repeating it is unlikely to change the result. Try a different approach, or report what is blocking you.\n</system-reminder>"
}

/// The turn-level failure after consecutive steps carried no tool arguments.
fn empty_input_turn_error(model: &str) -> SessionError {
    SessionError {
        kind: "tool.input-empty".to_owned(),
        message: format!(
            "The model `{model}` stopped producing tool arguments: consecutive steps issued tool \
             calls with no arguments. The turn was stopped instead of retrying. Switch models to \
             continue."
        ),
        status: None,
        response: None,
    }
}

/// Upstream `CONTINUE_AFTER_OUTPUT_LIMIT` (llm.ts).
const CONTINUE_AFTER_OUTPUT_LIMIT: &str = "Your last response hit the output token limit (stop reason: length). Do not apologize, recap, or repeat yourself. Break the remaining work into smaller pieces.";
/// Sent when a Muse-family step ended the turn without doing the work it had
/// open. It names the observed failure and forbids another stop.
///
/// The wording is deliberately about the *turn* rather than about this step's
/// calls: a step can settle a tool call and still report `stop` (the provider,
/// not the protocol, decides), and then "you ended without calling a tool"
/// would be false. It also promises no enforcement, because none is available
/// — the Muse endpoint rejects every `tool_choice` other than `auto`, so on the
/// only models this constant serves, this text is the steering.
const CONTINUE_STALLED_MUSE_TURN: &str = "Your last response ended the turn before the work it had open was finished. Do not describe what you will do next: call the tools and do the work now. If a step remains, execute it in this turn.";
/// Upstream exhausts the length-continuation streak on the third truncated
/// response (two continuations).
const OUTPUT_LIMIT_STRIKES: usize = 3;

/// Whether the last `OUTPUT_LIMIT_STRIKES` user/assistant rows are all
/// length-truncated assistants (upstream llm.ts OutputLimit exhaustion
/// check; compaction/other rows break the streak).
async fn output_limit_exhausted(db: &Db, session_id: &str) -> Result<bool> {
    // Only the newest strikes-worth of user/assistant rows matter; reading
    // the whole transcript here would spike memory on long sessions.
    let recent: Vec<Message> =
        super::step::recent_turns(db, session_id, OUTPUT_LIMIT_STRIKES).await?;
    Ok(recent.len() == OUTPUT_LIMIT_STRIKES
        && recent.iter().all(|message| {
            matches!(
                message,
                Message::Assistant(assistant)
                    if assistant.finish == Some(FinishReason::Length)
            )
        }))
}

/// Spawn the automatic title generation for a root session that still has no
/// title (upstream `llm.ts:177`: the first promoted steer of an untitled root
/// session, `SessionTitle.isUntitled`). Non-root sessions are skipped: a child
/// session inherits its parent's context, so a generated title there is noise.
///
/// Fire-and-forget: the completion runs off the drain, and any failure is
/// logged inside [`crate::runner::title::generate`].
async fn maybe_spawn_title_generation(ctx: &DrainCtx) {
    let untitled = match crate::runner::title::is_untitled(&ctx.db, &ctx.session_id).await {
        Ok(untitled) => untitled,
        Err(error) => {
            tracing::debug!(
                session = %ctx.session_id,
                error = %error,
                "title generation: untitled check failed"
            );
            return;
        }
    };
    if !untitled {
        return;
    }
    match crate::runner::title::is_root_session(&ctx.db, &ctx.session_id).await {
        Ok(true) => {}
        Ok(false) => return,
        Err(error) => {
            tracing::debug!(
                session = %ctx.session_id,
                error = %error,
                "title generation: root check failed"
            );
            return;
        }
    }
    let db = ctx.db.clone();
    let bus = ctx.bus.clone();
    let chat = Arc::clone(&ctx.chat);
    let config = ctx.config.clone();
    let catalog = Arc::clone(&ctx.model_catalog);
    let session_id = ctx.session_id.clone();
    if let Err(error) = ctx.tasks.spawn_auxiliary(async move {
        crate::runner::title::generate(db, bus, chat, config, catalog, session_id).await;
    }) {
        tracing::debug!(%error, "title registration closed");
    }
}

/// Deliver the steers pending at a step boundary, steer-scope only: queued
/// items wait for the next turn entry. A compaction control at the steer
/// head owns the boundary — it runs before the continuation step; a move
/// still bounds it (handled at drain level after the turn).
///
/// `turn` is the running turn's model snapshot: a compaction control at this
/// boundary belongs to the turn, so it may not re-resolve the session model.
async fn deliver_pending_steers(
    ctx: &DrainCtx,
    token: &CancellationToken,
    turn: &ModelRef,
) -> Result<()> {
    let steers = pending_steers(&ctx.db, &ctx.session_id).await?;
    let Some(head) = steers.first() else {
        return Ok(());
    };
    if matches!(head.item, Item::Compaction { .. }) {
        let inbox_id = head.id.clone();
        deliver(ctx, &inbox_id).await?;
        if let Err(error) = compaction::compact(
            ctx,
            token,
            CompactionReason::Manual,
            Some(inbox_id),
            Some(turn),
        )
        .await
        {
            tracing::warn!(session = %ctx.session_id, error = %error.message, "mid-turn compaction failed");
        }
        return Ok(());
    }
    deliver_up_to_control(ctx, steers).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Inbox scanning + promotion (packages/core/src/session/inbox.ts)
// ---------------------------------------------------------------------------

/// Read the unattended marker and its rules from one inbox item's metadata.
/// A malformed rule set becomes an *empty* set: the gate then denies every
/// tool call rather than silently falling back to interactive asking.
fn unattended_of(metadata: Option<&ox_schema::support::Record>) -> Option<Vec<Rule>> {
    let metadata = metadata?;
    if metadata.get(UNATTENDED_KEY).and_then(Value::as_bool) != Some(true) {
        return None;
    }
    Some(
        metadata
            .get(UNATTENDED_RULES_KEY)
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .unwrap_or_default(),
    )
}

/// The wire literal of a delivery class, as stored in `session_inbox.delivery`.
fn delivery_literal(delivery: Delivery) -> &'static str {
    match delivery {
        Delivery::Steer => "steer",
        Delivery::Queue => "queue",
    }
}

/// `SessionInbox.list` narrowed to one delivery class: the pending rows of
/// that class in arrival order, at most `limit` of them. Reads through
/// `session_inbox_session_delivery_seq_idx`, so a scan touches only the rows
/// it returns instead of decoding the whole inbox and filtering in Rust.
async fn list_rows(
    db: &Db,
    session_id: &str,
    delivery: Delivery,
    limit: i64,
) -> Result<Vec<InboxRow>> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare(
            "SELECT id, type, payload, delivery
             FROM session_inbox WHERE session_id = ?1 AND delivery = ?2
             ORDER BY enqueued_seq ASC LIMIT ?3",
        )
        .await?;
    let mut rows = stmt
        .query((session_id, delivery_literal(delivery), limit))
        .await?;
    let mut decoded = Vec::new();
    while let Some(row) = rows.next().await? {
        let id = row.get::<String>(0)?;
        let kind = row.get::<String>(1)?;
        let payload = row.get::<String>(2)?;
        let delivery = row.get::<String>(3)?;
        decoded.push(InboxRow::from_columns(
            id,
            &kind,
            serde_json::from_str(&payload)?,
            &delivery,
        )?);
    }
    Ok(decoded)
}

/// `pendingSteers` as one read: the steer rows in arrival order with the
/// first compaction control unshifted ahead ([`reorder_steers`]).
async fn pending_steers(db: &Db, session_id: &str) -> Result<Vec<InboxRow>> {
    Ok(reorder_steers(
        list_rows(db, session_id, Delivery::Steer, i64::MAX).await?,
    ))
}

/// The oldest queued row, if any. Only the head is ever promoted, so the
/// query stops at one row.
async fn queue_head(db: &Db, session_id: &str) -> Result<Option<InboxRow>> {
    Ok(list_rows(db, session_id, Delivery::Queue, 1)
        .await?
        .into_iter()
        .next())
}

/// `pendingSteers`: steer rows in arrival order with the first compaction
/// control unshifted ahead (a move never moves — it bounds the boundary).
fn reorder_steers(rows: Vec<InboxRow>) -> Vec<InboxRow> {
    let control = rows
        .iter()
        .position(|row| matches!(row.item, Item::Compaction { .. } | Item::Move { .. }));
    let mut rows = rows;
    if let Some(at) = control
        && at > 0
        && matches!(rows[at].item, Item::Compaction { .. })
    {
        let control_row = rows.remove(at);
        rows.insert(0, control_row);
    }
    rows
}

/// `nextPromotable`: the head steer (compaction-unshifted), else the oldest
/// queue item when the scope allows input.
async fn next_promotable(db: &Db, session_id: &str, input_scope: bool) -> Result<Option<InboxRow>> {
    if let Some(head) = pending_steers(db, session_id).await?.into_iter().next() {
        return Ok(Some(head));
    }
    if !input_scope {
        return Ok(None);
    }
    queue_head(db, session_id).await
}

/// Deliver items at one boundary (task contract + upstream inbox.ts):
/// - steer scope: the pending steers in arrival order, up to the first
///   control (a compaction unshifts ahead of earlier steers; a move bounds).
/// - input scope: steers first, then exactly one queue item, then steers
///   that arrived while delivering. A control at the steer head owns the
///   boundary — nothing is delivered and the drain rescans.
///
/// Returns the delivered count; `Ok(0)` when nothing was deliverable.
async fn promote(ctx: &DrainCtx, scope: Promotable) -> Result<usize> {
    let steers = pending_steers(&ctx.db, &ctx.session_id).await?;
    if steers.first().is_some_and(InboxRow::is_control) {
        return Ok(0);
    }
    if scope == Promotable::Steer {
        return deliver_up_to_control(ctx, steers).await;
    }
    // Input boundary: the steer batch, then one queued item, then new steers.
    let mut count = deliver_up_to_control(ctx, steers).await?;
    let queued = queue_head(&ctx.db, &ctx.session_id).await?;
    if let Some(queued) = queued.filter(|row| !row.is_control()) {
        deliver(ctx, &queued.id).await?;
        count += 1;
        let arrived = pending_steers(&ctx.db, &ctx.session_id).await?;
        count += deliver_up_to_control(ctx, arrived).await?;
    }
    Ok(count)
}

/// Publish `inbox.delivered` for each row up to the first control.
async fn deliver_up_to_control(ctx: &DrainCtx, rows: Vec<InboxRow>) -> Result<usize> {
    let mut count = 0;
    for row in rows {
        if row.is_control() {
            break;
        }
        deliver(ctx, &row.id).await?;
        count += 1;
    }
    Ok(count)
}

/// Deliver one item: `session.inbox.delivered`; the projector deletes the
/// row (and promotes user/synthetic items to messages).
async fn deliver(ctx: &DrainCtx, inbox_id: &str) -> Result<()> {
    ctx.bus
        .publish(SessionEventData::InboxDelivered {
            session_id: ctx.session_id.clone(),
            inbox_id: inbox_id.to_owned(),
        })
        .await?;
    Ok(())
}

/// `settleStaleToolCalls` (upstream runner/llm.ts): assistant tool parts
/// left `running`/`streaming` by a process death are published as failed
/// (`session.tool.failed`, upstream error "aborted") newest-message-first,
/// so no tool part stays unsettled across restarts.
async fn settle_stale_tool_calls(bus: &EventBus, db: &Db, session_id: &str) -> Result<()> {
    // Assistant rows with an unsettled tool part, newest first. The JSON
    // match mirrors the projector's stored shapes: `running` keeps
    // `{status, input, metadata}`, `streaming` keeps `{status, input}`.
    let rows: Vec<(String, String)> = {
        let conn = db.acquire().await?;
        let mut stmt = conn
            .prepare(
                "SELECT id, data FROM session_message
                 WHERE session_id = ?1 AND type = 'assistant'
                   AND (json_extract(data, '$.error') IS NULL)
                   AND EXISTS (
                     SELECT 1 FROM json_each(session_message.data, '$.content')
                     WHERE json_extract(value, '$.type') = 'tool'
                       AND json_extract(value, '$.state.status') IN ('running', 'streaming')
                   )
                 ORDER BY seq DESC",
            )
            .await?;
        let mut rows = stmt.query([session_id]).await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push((row.get::<String>(0)?, row.get::<String>(1)?));
        }
        out
    };
    for (message_id, data) in rows {
        let mut message: Value = serde_json::from_str(&data)?;
        let Some(Value::Array(content)) = message.get_mut("content").map(Value::take) else {
            continue;
        };
        for mut part in content {
            let is_tool = part.get("type").and_then(Value::as_str) == Some("tool");
            let status = part
                .get("state")
                .and_then(|state| state.get("status"))
                .and_then(Value::as_str);
            if !is_tool || !matches!(status, Some("running") | Some("streaming")) {
                continue;
            }
            let executed = part
                .get("executed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            // Move only durable facts into the existing settlement event. Child
            // identity seen only in ephemeral progress is still unrecoverable;
            // naming a child does not turn a running hand-off into delivery.
            let metadata = part
                .pointer_mut("/state/metadata")
                .map(Value::take)
                .filter(|value| !value.is_null())
                .map(serde_json::from_value)
                .transpose()?;
            let result_state = part
                .get_mut("providerResultState")
                .map(Value::take)
                .filter(|value| !value.is_null())
                .map(serde_json::from_value)
                .transpose()?;
            let Some(id) = part.get("id").and_then(Value::as_str) else {
                continue;
            };
            bus.publish(SessionEventData::ToolFailed {
                session_id: session_id.to_owned(),
                assistant_message_id: message_id.clone(),
                id: id.to_owned(),
                error: SessionError {
                    kind: "aborted".to_owned(),
                    message: "Tool execution interrupted".to_owned(),
                    status: None,
                    response: None,
                },
                content: None,
                metadata,
                executed,
                result_state,
            })
            .await?;
        }
    }
    Ok(())
}

/// `settleStaleCompactions`: publish `compaction.failed` for compaction rows
/// left running by a process death, newest first.
async fn settle_stale_compactions(bus: &EventBus, db: &Db, session_id: &str) -> Result<()> {
    let rows: Vec<(String, String)> = {
        let conn = db.acquire().await?;
        let mut stmt = conn
            .prepare(
                "SELECT id, data FROM session_message
                 WHERE session_id = ?1 AND type = 'compaction'
                   AND json_extract(data, '$.status') = 'running'
                 ORDER BY seq DESC",
            )
            .await?;
        let mut rows = stmt.query([session_id]).await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push((row.get::<String>(0)?, row.get::<String>(1)?));
        }
        out
    };
    for (message_id, data) in rows {
        let reason = serde_json::from_str::<Value>(&data)?
            .get("reason")
            .and_then(Value::as_str)
            .map(|raw| match raw {
                "auto" => CompactionReason::Auto,
                _ => CompactionReason::Manual,
            })
            .unwrap_or(CompactionReason::Manual);
        bus.publish(SessionEventData::CompactionFailed {
            session_id: session_id.to_owned(),
            reason,
            error: SessionError {
                kind: "compaction.interrupted".to_owned(),
                message: "Compaction was interrupted".to_owned(),
                status: None,
                response: None,
            },
            input_id: Some(message_id),
            cost: None,
            tokens: None,
        })
        .await?;
    }
    Ok(())
}
