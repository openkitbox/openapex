//! Archive older history after a successful template fold. Unknown windows
//! retain the step-boundary live-tail fallback instead.
//!
//! Two properties are worth knowing when reading the logs. First, the chunker
//! admits an oversize block (a single message bigger than the request budget)
//! only as the first block of a run, so a huge message that follows small ones
//! costs one cheap run to reach it and the next run folds it. Second, the
//! context fence is absolute: when the *only* foldable block is bigger than
//! what the fence leaves room for, no run starts — folding it would leave the
//! model almost no verbatim history, which is worse than waiting. Such a tail
//! usually becomes foldable as it grows (the fence keeps a fixed share of the
//! end, and the fence shrinks as usage rises); a message that dominates the
//! tail can outlast that, and then the overflow path is the fallback. That case
//! logs a warning, because it is the one shape where mctx cannot make progress.
//!
//! Every number here comes from the session's [`Budget`], derived at the step
//! boundary from the model catalogue — never a module constant. A 1M-window
//! model folds in 8.5k-token tail steps and one historian run reads at most a
//! quarter of *its own* window; a 32k model folds much sooner.
//!
//! One pressure event may fold several chunks back to back, until the
//! low-water target ([`Budget::target`]). Two details make that loop honest:
//! the trigger measures the **foldable** part of the tail (the whole tail minus
//! the protected fence), not the whole tail — the fence alone used to keep the
//! trigger armed, so every step boundary folded again; and the post-fold
//! estimate is `reported usage − Σ chunk.context_tokens`, because the
//! provider's usage number is stale until the next completion and re-reading it
//! would show the same pressure forever. That estimate is a lower bound: it
//! does not count the compartment summaries added back into `m[0]`.
//! [`MAX_FOLDS_PER_EVENT`] bounds the folds one event may publish and
//! [`MAX_SHRINKS_PER_EVENT`] bounds the retries a rejection may add. Each pass
//! deliberately re-renders the remaining tail in memory and may spend up to
//! `HISTORIAN_MAX_ATTEMPTS` repair completions on it, so one event is bounded
//! by nine passes and twenty-seven completions; the trade is repeated
//! estimation work for correctness, not a memory leak.
//!
//! A fold whose document does not validate converges instead of repeating: one
//! completion cannot legally emit a valid document for an unbounded number of
//! blocks, so a rejection halves the chunk's block ceiling
//! ([`smaller_block_ceiling`], [`MAX_SHRINKS_PER_EVENT`] times at most) and the
//! event retries at the same floor, where coverage has not advanced. An event
//! therefore either publishes at least one fold or ends after a bounded number
//! of attempts, and it never re-asks an unchanged chunk. The rung *below* the
//! ceiling the failed fold reached is remembered per session ([`LadderStore`],
//! [`halved_ceiling`]) and is where the next event for that session starts,
//! because an event-local ladder alone restarted at the full chunk each time and
//! re-asked the identical rejected document forever — and remembering the failed
//! ceiling itself still re-asked that document once per event. A published fold
//! clears the entry; a rejection already down at one block — the smallest legal
//! document — suppresses only the same rejected input and model.
//!
//! A checkpoint whose slice validation fails has no smaller document to fall
//! back to: unlike a fold it cannot shrink, so the next event would re-ask the
//! same prompt and re-post the same failure notice forever. Its compaction
//! message id is remembered per session ([`CheckpointFailureStore`]). Only a
//! validation rejection skips the next attempt. Repeated admission rejections
//! silence the notice, never the catalogue check; transport failures retry.

use std::sync::Arc;

use anyhow::{Result, bail};

use super::model_roles::compression_model;
use crate::mctx::budget::Budget;
use crate::mctx::calibration;
use crate::mctx::checkpoint_slices::CheckpointAdmissionFailure;
use crate::mctx::compartments::{self, Compartment};
use crate::mctx::historian::{self, ChunkLimits};
use crate::mctx::memory;
use crate::mctx::tokens;
use crate::runner::drain::DrainCtx;
use crate::runner::step::{
    compaction_boundary, load_overlaid_tail_with_ordinals, rows_after_with_seq,
};
use ox_core::config::Config;
use ox_db::Db;
use ox_llm::chat_completions::chat::Chat;
use ox_llm::chat_completions::wire::ToolDef;
use ox_schema::message::Message;
use ox_schema::support::ModelRef;

// ---------------------------------------------------------------------------
// Historian trigger (step boundary)
// ---------------------------------------------------------------------------

/// How many folds one pressure event may run back to back. Four times the
/// historian's chunk budget (32k rendered tokens by default) covers a descent
/// from a 139k-token prompt to the 73k low-water target of a 262,144-token
/// window; the cap is what bounds the hidden-completion cost of a single event
/// when the tail keeps offering foldable history.
const MAX_FOLDS_PER_EVENT: usize = 4;

/// How many times one rejected fold may shrink its chunk before the event
/// gives up. Halving is the ladder: a 51-block chunk becomes 25 → 12 → 6 → 3,
/// and a chunk of 16 or fewer blocks reaches a single block — the smallest
/// legal document — within the same bound. The cap is what keeps a model that
/// keeps rejecting from buying unbounded hidden completions per event.
const MAX_SHRINKS_PER_EVENT: usize = 4;

/// The block ceiling the next attempt is cut under after `shrinks_used`
/// rejections — the only decision in the shrink ladder, so it is pure and
/// testable without a session.
///
/// `None` means the chunk cannot shrink any further: the event has spent
/// [`MAX_SHRINKS_PER_EVENT`], or halving would not produce a smaller non-empty
/// ceiling (a one-block chunk is the smallest legal document, and a zero-block
/// chunk folds nothing at all).
#[must_use]
fn smaller_block_ceiling(blocks: usize, shrinks_used: usize) -> Option<usize> {
    if shrinks_used >= MAX_SHRINKS_PER_EVENT {
        return None;
    }
    halved_ceiling(blocks)
}

/// One step of the shrink ladder: half of `blocks`, or `None` when that is not a
/// smaller non-empty ceiling (one block is the smallest legal document, and a
/// zero-block chunk folds nothing at all).
///
/// The one formula for "the next chunk is half of this one": the in-event ladder
/// and the ceiling a failed fold leaves for the next event both step through
/// here, so the two can never disagree about where the ladder goes.
#[must_use]
fn halved_ceiling(blocks: usize) -> Option<usize> {
    let next = blocks / 2;
    (next >= 1 && next < blocks).then_some(next)
}

/// The per-session shrink ladder, held by the runner beside its other
/// per-session tables (process memory only, exactly like
/// [`crate::mctx::calibration::Store`]: a restart starts from the full chunk
/// again, which costs one event).
///
/// The ladder has to outlive the event that walked it. Event-local state alone
/// restarted every event at `usize::MAX` blocks, re-derived the very chunk the
/// model had just rejected, and never advanced coverage: a session whose
/// document cannot validate looped forever on the same range. One entry per
/// session remembers the next ceiling and at most one rejected block.
pub(super) type LadderStore = Arc<std::sync::Mutex<std::collections::HashMap<String, Ladder>>>;

pub(crate) struct Ladder {
    ceiling: usize,
    rejected: Option<RejectedBlock>,
}

#[derive(PartialEq)]
struct RejectedBlock {
    covered: std::ops::RangeInclusive<i64>,
    digest: [u8; 32],
    model: ModelRef,
}

impl RejectedBlock {
    fn new(chunk: &historian::Chunk, model: &ModelRef) -> Self {
        use sha2::{Digest, Sha256};
        Self {
            covered: chunk.covered.clone(),
            digest: Sha256::digest(chunk.text.as_bytes()).into(),
            model: model.clone(),
        }
    }
}

/// The block ceiling a session's next pressure event starts from; `None` when
/// the session has not failed a fold since its last published one.
fn ladder_ceiling(store: &LadderStore, session_id: &str) -> Option<usize> {
    super::lock(store)
        .get(session_id)
        .map(|entry| entry.ceiling)
}

/// Record that a fold cut under `blocks` blocks did not validate, and return the
/// ceiling the session's next event starts from.
///
/// The recorded value is the *next* rung, not the block count that failed: the
/// next event starts one halving step below the rejected chunk
/// ([`halved_ceiling`]), which is exactly the ceiling this event's ladder would
/// have tried next. Recording the failed count made the next event re-derive the
/// identical document once before shrinking again — one guaranteed rejection per
/// event. The step is floored at one: one block is the smallest legal document,
/// so a chunker asked for zero would fold nothing at all and the session would
/// loop without a signal.
fn ladder_failed(
    store: &LadderStore,
    session_id: &str,
    blocks: usize,
    rejected: Option<RejectedBlock>,
) -> usize {
    let reached = halved_ceiling(blocks).unwrap_or(1);
    super::lock(store).insert(
        session_id.to_owned(),
        Ladder {
            ceiling: reached,
            rejected,
        },
    );
    reached
}

/// Drop a session's ladder entry: a published fold proves the model produces
/// valid documents again, and a forgotten session must not keep an entry after
/// its other per-session tables are gone.
pub(super) fn ladder_forget(store: &LadderStore, session_id: &str) {
    super::lock(store).remove(session_id);
}

/// One failed checkpoint per session, in process memory like [`LadderStore`].
pub(super) type CheckpointFailureStore = std::sync::Arc<std::sync::Mutex<CheckpointFailures>>;

type CheckpointFailures = std::collections::HashMap<String, CheckpointFailure>;

/// Validation blocks a repeat request; admission only quiets the same notice.
pub(crate) enum CheckpointFailure {
    Validation {
        checkpoint_id: String,
    },
    Admission {
        checkpoint_id: String,
        provider_id: String,
        model_id: String,
        reason: CheckpointAdmissionFailure,
    },
}

/// Only a rejected document is deterministic across catalogue refreshes.
#[must_use]
fn should_skip_checkpoint(
    failures: &CheckpointFailures,
    session_id: &str,
    checkpoint_id: &str,
) -> bool {
    matches!(
        failures.get(session_id),
        Some(CheckpointFailure::Validation { checkpoint_id: failed }) if failed == checkpoint_id
    )
}

impl CheckpointFailure {
    fn admission_reason(&self, id: &str, model: &ModelRef) -> Option<CheckpointAdmissionFailure> {
        match self {
            Self::Admission {
                checkpoint_id,
                provider_id,
                model_id,
                reason,
            } if checkpoint_id == id && same_model(provider_id, model_id, model) => Some(*reason),
            _ => None,
        }
    }
}

/// Publishing a checkpoint retires its admission notice regardless of model.
/// Without a publish, recovery only applies to the model that was checked.
fn checkpoint_finished(
    failures: &mut CheckpointFailures,
    session_id: &str,
    checkpoint_id: Option<&str>,
    model: &ModelRef,
    published: bool,
) {
    let Some(previous) = failures.get(session_id) else {
        return;
    };
    let recovered = match previous {
        CheckpointFailure::Validation { .. } => published,
        CheckpointFailure::Admission {
            checkpoint_id: failed,
            provider_id,
            model_id,
            ..
        } => {
            checkpoint_id == Some(failed.as_str())
                && (published || same_model(provider_id, model_id, model))
        }
    };
    if recovered {
        forget_checkpoint(failures, session_id);
    }
}

/// Decide whether to report this error and update the table in one critical
/// section. Borrow the identity on repeats; never retain a prompt or error.
#[must_use]
fn should_report_checkpoint_failure(
    failures: &mut CheckpointFailures,
    session_id: &str,
    checkpoint_id: Option<&str>,
    model: &ModelRef,
    error: &anyhow::Error,
) -> bool {
    let Some(id) = checkpoint_id else {
        return true;
    };
    let failure = if let Some(&reason) = error.downcast_ref::<CheckpointAdmissionFailure>() {
        if failures
            .get(session_id)
            .and_then(|previous| previous.admission_reason(id, model))
            == Some(reason)
        {
            return false;
        }
        CheckpointFailure::Admission {
            checkpoint_id: id.to_owned(),
            provider_id: model.provider_id.clone(),
            model_id: model.id.clone(),
            reason,
        }
    } else if error.is::<historian::ValidationFailure>() {
        CheckpointFailure::Validation {
            checkpoint_id: id.to_owned(),
        }
    } else {
        checkpoint_finished(failures, session_id, checkpoint_id, model, false);
        return true;
    };
    failures.insert(session_id.to_owned(), failure);
    true
}

/// Clear a session's checkpoint failure identity. Both forget sites — a
/// published checkpoint and session cleanup — share this one removal; the
/// caller owns the lock.
pub(super) fn forget_checkpoint(failures: &mut CheckpointFailures, session_id: &str) {
    failures.remove(session_id);
}

/// Whether one pressure event folds another chunk or stops, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FoldStep {
    /// Fold the next chunk: pressure, foldable history, and headroom above the
    /// low-water target all remain.
    Fold,
    /// Stop the event; the reason names which condition ended it.
    Stop(FoldStop),
}

/// Why a pressure event stopped folding. Each variant is a distinct log signal:
/// only some mean "there was nothing to do".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
enum FoldStop {
    /// The event has spent [`MAX_FOLDS_PER_EVENT`] folds. Anything left waits
    /// for the next step boundary rather than making one event unbounded.
    Cap,
    /// The foldable tail is below both pressure bands: nothing is large enough
    /// to be worth another hidden completion.
    NoPressure,
    /// Everything left sits inside the protected tail, which a fold may never
    /// touch — the model keeps what it is working on verbatim.
    NothingFoldable,
    /// The post-fold estimate is at or below the low-water target: the event
    /// has done its job and further folds would only buy prompt-cache misses.
    TargetReached,
    /// No completion has reported usage, so the target cannot be measured
    /// against anything. The first pass still folds once, exactly as before
    /// the loop; a later pass stops here.
    NoUsage,
}

/// The facts [`fold_step`] reads. Named fields keep the trigger, remaining
/// estimate, target, and fold count from being swapped at a call site.
#[derive(Debug, Clone, Copy)]
struct FoldInput {
    /// Current pressure classification.
    trigger: historian::Trigger,
    /// Context tokens outside the protected tail.
    foldable: usize,
    /// Post-fold estimate (`reported usage − Σ folded context tokens`).
    remaining: Option<i64>,
    /// Low-water target; `None` means there is no low-water stop.
    target: Option<u32>,
    /// Folds already completed in this pressure event.
    folds: usize,
}

/// Decide the next step of a pressure event.
///
/// Pure on purpose: the whole stop ladder is testable without a session, and
/// the caller keeps the side effects — the render, the run, the log line. The
/// check order is the contract: the cap and the cheap gates decide before the
/// target arithmetic. Without usage the first pass folds once; only a later
/// pass stops, because the target still cannot be consulted.
#[must_use]
fn fold_step(input: FoldInput) -> FoldStep {
    if input.folds >= MAX_FOLDS_PER_EVENT {
        return FoldStep::Stop(FoldStop::Cap);
    }
    if input.trigger == historian::Trigger::No {
        return FoldStep::Stop(FoldStop::NoPressure);
    }
    if input.foldable == 0 {
        return FoldStep::Stop(FoldStop::NothingFoldable);
    }
    let Some(remaining) = input.remaining else {
        if input.folds == 0 {
            return FoldStep::Fold;
        }
        return FoldStep::Stop(FoldStop::NoUsage);
    };
    if input
        .target
        .is_some_and(|target| remaining <= i64::from(target))
    {
        return FoldStep::Stop(FoldStop::TargetReached);
    }
    FoldStep::Fold
}

/// The accounting of one pressure event.
///
/// A pressure event may fold several chunks back to back. This type owns the
/// numbers that event has to stay honest about — how deep it is, which ordinals
/// it covered, how many compartments it published, and what the prompt is
/// estimated to be after those folds — so the loop body stays orchestration and
/// the invariants sit in one place: the floor only advances, the aggregate range
/// is contiguous, and a fold that published nothing cannot grow the count.
///
/// The estimate is a lower bound: a fold adds its compartment summary back into
/// `m[0]`, which the subtraction does not account for, so an event may stop
/// slightly early and never late — the cap still bounds it.
struct EventFolds {
    /// The floor the next chunk starts above.
    floor: i64,
    /// Folds published so far in this event.
    folds: usize,
    /// The ordinal range the event folded, `first..last`.
    covered: Option<(i64, i64)>,
    /// Compartments the event published.
    compartments: usize,
    /// The low-water target; `None` when the model window is unknown, which
    /// means there is no low-water stop rather than "fold once".
    target: Option<u32>,
    /// Estimated prompt after the folds so far. `None` when no completion has
    /// reported a usage number: the event then folds once, because there is
    /// nothing to subtract the folds from.
    remaining: Option<i64>,
}

impl EventFolds {
    /// Start an event at `floor` with `remaining` as the estimated prompt.
    fn new(floor: i64, target: Option<u32>, remaining: Option<i64>) -> Self {
        Self {
            floor,
            folds: 0,
            covered: None,
            compartments: 0,
            target,
            remaining,
        }
    }

    /// The facts [`fold_step`] reads for the pass about to run.
    fn fold_input(&self, trigger: historian::Trigger, foldable: usize) -> FoldInput {
        FoldInput {
            trigger,
            foldable,
            remaining: self.remaining,
            target: self.target,
            folds: self.folds,
        }
    }

    /// Record one published fold: advance the floor, extend the range, add the
    /// compartments, and subtract what the fold removed from the estimate.
    fn record(&mut self, start: i64, executed: &Executed) {
        // A fold may not move the floor backwards: the chunker cuts above the
        // requested start, so a violation means the coverage bookkeeping broke,
        // and carrying on would re-fold or skip ordinals.
        debug_assert!(
            executed.covered_end >= self.floor,
            "a fold must advance the floor: covered_end {} is below the floor {}",
            executed.covered_end,
            self.floor
        );
        self.floor = executed.covered_end;
        self.folds += 1;
        self.compartments += executed.compartments;
        self.covered = Some(match self.covered {
            None => (start, executed.covered_end),
            Some((first, _)) => (first, executed.covered_end),
        });
        self.remaining = self
            .remaining
            .map(|remaining| remaining.saturating_sub(executed.context_tokens as i64));
    }

    /// The floor the next chunk starts above.
    fn floor(&self) -> i64 {
        self.floor
    }

    /// Folds published so far in this event.
    fn folds(&self) -> usize {
        self.folds
    }

    /// The estimated prompt after the folds so far.
    fn remaining(&self) -> Option<i64> {
        self.remaining
    }

    /// The ordinal range the event folded, `first..last`.
    fn covered(&self) -> Option<(i64, i64)> {
        self.covered
    }

    /// What the event folded, as the transcript notice reports it: one row for
    /// the whole event, not one per chunk.
    #[must_use]
    fn published(self) -> Option<Published> {
        let (first, last) = self.covered?;
        Some(Published {
            covered: format!("{first}..{last}"),
            compartments: self.compartments,
        })
    }
}

/// The live step request a fold can continue (plan A3): the bytes the provider
/// already holds for this conversation, so the historian's hidden completion
/// re-reads them at the prompt-cache price instead of paying a full miss.
///
/// Owned, not borrowed: the fold is detached and outlives the step that fired
/// it. `system_static` and `instructions` are `Arc<str>` so handing them to that
/// task is a refcount bump, not a copy of the static layer on every step
/// boundary — the step made this allocation anyway, and the common case is a
/// fold that never starts.
pub(in crate::runner) struct PrefixContext {
    /// The request's first message: the static system layer.
    pub(in crate::runner) system_static: Arc<str>,
    /// The request's second message: the session's initial instruction render.
    pub(in crate::runner) instructions: Arc<str>,
    /// The frozen head halves (`m[0]`, `m[1]`), as the live request sent them.
    pub(in crate::runner) head_m0: Option<String>,
    pub(in crate::runner) head_m1: Option<String>,
    /// The model identity used by the live request; both provider and id are
    /// needed because a hidden completion may otherwise reuse the wrong prefix.
    pub(in crate::runner) model_id: String,
    pub(in crate::runner) provider_id: String,
    /// The tool definitions the step request advertises
    /// (`ctx.tools.definitions_shared()`, the same `Arc` the request itself
    /// carries). They are part of the prefix: providers render the tools array
    /// ahead of the system prompt and the messages, so a fold that offered none
    /// would share no cached prefix at all.
    pub(in crate::runner) tools: Arc<Vec<ToolDef>>,
}

/// Unknown-window fallback. Only this path continues a live step prefix;
/// already checkpointed history no longer belongs to that prefix.
pub(in crate::runner) fn mctx_historian(
    ctx: &DrainCtx,
    budget: Budget,
    floor: i64,
    reasoning_effort: Option<String>,
    live: PrefixContext,
) {
    let model = ModelRef {
        id: live.model_id.clone(),
        provider_id: live.provider_id.clone(),
        variant: reasoning_effort,
    };
    let tasks = ctx.tasks.clone();
    let ctx = ctx.clone();
    if let Err(error) = tasks.spawn_auxiliary(async move {
        archive(&ctx, budget, floor, &model, Archive::Live(live)).await;
    }) {
        tracing::debug!(%error, "historian registration closed");
    }
}

/// The two inputs are mutually exclusive. The backlog's exclusive fence is
/// just past the *previous* logical coverage, never its retained tail. The
/// missing-window path still scans physical history for archive continuity.
pub(super) enum Archive {
    Live(PrefixContext),
    Backlog { before: i64, pressure: i64 },
}

async fn refresh_for_archive(catalog: &ox_llm::model_catalog::ModelCatalog) -> Result<()> {
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        catalog.refresh_if_stale(),
    )
    .await
    .map_err(|_| anyhow::anyhow!("historian catalog refresh timed out"))?
    .map_err(|_| anyhow::anyhow!("historian catalog refresh failed"))
}

pub(super) async fn archive(
    ctx: &DrainCtx,
    mut budget: Budget,
    floor: i64,
    session_model: &ModelRef,
    archive: Archive,
) {
    let session_id = &ctx.session_id;
    let bus = &ctx.bus;
    if let Err(error) = refresh_for_archive(&ctx.model_catalog).await {
        tracing::warn!(%session_id, %error, "historian archive deferred");
        return;
    }
    let model = match compression_model(&ctx.config, &ctx.model_catalog, session_model) {
        Ok(model) => model,
        Err(error) => {
            tracing::warn!(%session_id, %error, "no model for the hidden historian fold");
            return;
        }
    };
    budget.historian_chunk = crate::mctx::budget_for(
        &ctx.config,
        &ctx.model_catalog,
        &session_model.provider_id,
        &session_model.id,
        Some(&model),
        0,
    )
    .historian_chunk;
    let project = ctx.directory.to_string_lossy();
    let (prefix, backlog) = match archive {
        Archive::Live(live) => (Some(live), None),
        Archive::Backlog { before, pressure } => (None, Some((before, pressure))),
    };
    let services = ctx.live.current();
    let firing = Firing {
        db: &ctx.db,
        config: &ctx.config,
        chat: &ctx.chat,
        catalog: &ctx.model_catalog,
        embedder: services.embedder.as_deref(),
        calibrations: &ctx.calibrations,
        model: &model,
        budget,
        session_id,
        project: &project,
        ratio: calibration::ratio_for(
            &ctx.calibrations,
            session_id,
            &session_model.provider_id,
            &session_model.id,
        ),
        ladder: &ctx.historian_ladder,
        checkpoint_failures: &ctx.checkpoint_failures,
        reasoning_effort: session_model.variant.clone(),
        prefix,
    };
    match firing.run(floor, backlog).await {
        Ok(Some(published)) => {
            // A transcript notice: a fold is background work with no tool
            // call of its own, so without this the only trace is the head
            // changing under the conversation. `text` is empty — the model
            // already has the compartments — so only the human-facing
            // `description` is set (the TUI renders it as a `◈` row).
            let notice = ox_schema::event::SessionEventData::SessionSynthetic {
                session_id: session_id.clone(),
                text: String::new(),
                description: Some(format!(
                    "historian folded {} · {} compartment{}",
                    published.covered,
                    published.compartments,
                    if published.compartments == 1 { "" } else { "s" }
                )),
                metadata: None,
            };
            if let Err(error) = bus.publish(notice).await {
                tracing::warn!(
                    session = %session_id,
                    error = %error,
                    "publish the fold notice failed"
                );
            }
        }
        Ok(None) => {}
        Err(error) => {
            // One owned message: the log and the user-facing description
            // read the same text, and the description moves into the event.
            let message = error.to_string();
            tracing::warn!(session = %session_id, error = %message, "historian run failed");
            let notice = ox_schema::event::SessionEventData::SessionSynthetic {
                session_id: session_id.clone(),
                text: String::new(),
                description: Some(super::compression::failure_description(
                    "historian",
                    &message,
                )),
                metadata: None,
            };
            if let Err(publish) = bus.publish(notice).await {
                tracing::warn!(
                    session = %session_id,
                    error = %publish,
                    "publish the historian failure notice failed"
                );
            }
        }
    }
}

/// The live archive must retain physical ordinals for continuity checks.
/// A marked checkpoint is redundant with its raw rows: keep its ordinal as
/// noise, never use it to advance the fence over the retained tail.
fn physical_tail(rows: &mut [(i64, serde_json::Value)], last: i64) -> Result<i64> {
    let mut fence = last;
    let mut stable_end = last;
    for (physical, row) in rows {
        if !ox_core::checkpoint_window::settled(row) || !super::compaction::representable(row) {
            stable_end = stable_end.min(*physical);
        }
        if row["type"] == "compaction" && row["status"] == "completed" {
            let covered = ox_core::checkpoint_window::covered_through(*physical, row)?;
            if covered < *physical {
                mute_checkpoint(row);
                fence = covered + 1;
            } else {
                fence = last;
            }
        }
    }
    Ok(fence.min(stable_end))
}

/// Use the logical boundary for reports, never the physical archive fence.
/// The raw rows are already in memory; borrow their identities for the same
/// origin check used by the live request.
async fn live_usage(
    db: &Db,
    session: &str,
    floor: i64,
    rows: &[(i64, serde_json::Value)],
) -> Result<Option<i64>> {
    let mut after = floor;
    let mut checkpoint = None;
    if let Some((physical, row)) = rows
        .iter()
        .rev()
        .find(|(_, row)| row["type"] == "compaction" && row["status"] == "completed")
    {
        let covered = ox_core::checkpoint_window::covered_through(*physical, row)?;
        if covered > floor {
            after = covered;
            checkpoint = row["id"].as_str();
        }
    }
    let mut tail = rows.iter().rev().take_while(|(seq, _)| *seq > after);
    let Some((assistant, tokens)) = tail.find_map(|(_, row)| {
        if row["type"] != "assistant" {
            return None;
        }
        Some((
            row["id"].as_str()?,
            crate::mctx::budget::reported_tokens(&row["tokens"])?,
        ))
    }) else {
        return Ok(None);
    };
    let origin = crate::mctx::budget::InputOrigin {
        assistant,
        floor,
        checkpoint,
    };
    Ok(origin.accepts(db, session).await?.then_some(tokens))
}

#[test]
fn archive_never_jumps_over_a_retained_turn() -> Result<()> {
    use serde_json::json;
    let mut rows = [
        (3, json!({"type":"user", "text":"covered"})),
        (5, json!({"type":"user", "text":"retained"})),
        (
            7,
            json!({"type":"compaction", "status":"completed", "reason":"idle",
            "summary":"summary", "recent":"old", "providerState":{"ox.fold.covered-through.v1":3}}),
        ),
        (9, json!({"type":"user", "text":"new"})),
    ];
    assert_eq!(
        physical_tail(&mut rows, 9)?,
        4,
        "only through the previous logical boundary"
    );
    assert_eq!(rows[2].0, 7);
    assert_eq!(rows[2].1["summary"], "");
    rows[0].1 = json!({"type":"shell", "status":"running"});
    assert_eq!(
        physical_tail(&mut rows, 9)?,
        3,
        "an unsafe row stops even an older archive"
    );
    Ok(())
}

fn mute_checkpoint(row: &mut serde_json::Value) {
    row["summary"] = serde_json::Value::String(String::new());
    row["recent"] = serde_json::Value::String(String::new());
}

/// The tail's total `session_message.data` size in bytes, above `floor`.
/// One aggregate row lets the unknown-window path skip small tails.
async fn tail_bytes(db: &Db, session_id: &str, floor: i64) -> Result<i64> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare(
            "SELECT COALESCE(SUM(LENGTH(CAST(data AS BLOB))), 0) FROM session_message \
             WHERE session_id = ?1 AND seq > ?2",
        )
        .await?;
    let mut rows = stmt.query((session_id, floor)).await?;
    match rows.next().await? {
        Some(row) => Ok(row.get::<i64>(0)?),
        None => Ok(0),
    }
}

/// The raw archive is read-only, unlike a checkpoint publication: no
/// fingerprint is needed. Old checkpoints represent the same raw history
/// already scanned or archived. Preserve their ordinals as pending noise
/// without sending their summary/recent through either chunking path.
async fn archive_rows(
    db: &Db,
    session: &str,
    floor: i64,
    before: i64,
) -> Result<Vec<(i64, serde_json::Value)>> {
    let conn = db.acquire().await?;
    let mut rows = conn
        .query(
            "SELECT seq, id, type, data FROM session_message
            WHERE session_id = ?1 AND seq > ?2 AND seq < ?3 ORDER BY seq",
            (session, floor, before),
        )
        .await?;
    let mut archive = Vec::new();
    while let Some(row) = rows.next().await? {
        let kind: String = row.get(2)?;
        let mut message: serde_json::Value = serde_json::from_str(&row.get::<String>(3)?)?;
        Message::merge_row_columns(&row.get::<String>(1)?, &kind, &mut message);
        if !ox_core::checkpoint_window::settled(&message)
            || !super::compaction::representable(&message)
        {
            break;
        }
        if kind == "compaction" && message["status"] == "completed" {
            mute_checkpoint(&mut message);
        }
        archive.push((row.get(0)?, message));
    }
    Ok(archive)
}

/// Which request shape a historian run sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestShape {
    /// The live request's own bytes, then the historian's task tail: the shape
    /// an endpoint with automatic prefix caching bills at the cache price.
    Prefixed,
    /// The independent two-message request: the chunk is rendered into the
    /// prompt and no prefix is reused. This is the fail-open shape, and the
    /// reason says why a run fell back to it.
    FlatChunk(FlatReason),
}

/// Why a run sends the flat shape. Each variant is a distinct operator signal:
/// two are routine, three mean the feature could not do its job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlatReason {
    /// `magic_context.historian_prefix_cache = false`: expected, quiet.
    ConfiguredOff,
    /// Archived history is outside the live request.
    /// Structural, not a degradation.
    NoLiveContext,
    /// The hidden completion is not routed to the session's model, so the
    /// prefix it would reuse belongs to a different model's byte history.
    ModelDiffers,
    /// The live render starts after the fold's first ordinal, so the prefix
    /// cannot include all of the history the chunk claims to cover.
    FoldBeforeLiveStart,
    /// The fold's region renders no transcript at all: there is no conversation
    /// above the instruction to fold.
    EmptyRegion,
}

impl FlatReason {
    /// The reason as a log field value.
    #[must_use]
    fn as_str(self) -> &'static str {
        match self {
            FlatReason::ConfiguredOff => "historian_prefix_cache is off",
            FlatReason::NoLiveContext => "no live step request on this path",
            FlatReason::ModelDiffers => {
                "the hidden completion is not routed to the session's model"
            }
            FlatReason::FoldBeforeLiveStart => {
                "the live render starts after the fold's first ordinal"
            }
            FlatReason::EmptyRegion => "the fold's region renders no transcript",
        }
    }

    /// Whether falling back is a degradation worth a warning. A switch the
    /// operator turned off and a path that never had a prefix are how the system
    /// is supposed to work; a lost prefix on a path that had one is not.
    #[must_use]
    fn is_degradation(self) -> bool {
        match self {
            FlatReason::ConfiguredOff | FlatReason::NoLiveContext => false,
            FlatReason::ModelDiffers
            | FlatReason::FoldBeforeLiveStart
            | FlatReason::EmptyRegion => true,
        }
    }
}

/// The facts [`request_shape`] reads. Named fields, because five positional
/// flags at a call site are a swap waiting to happen.
#[derive(Debug, Clone, Copy)]
struct ShapeFacts {
    /// `magic_context.historian_prefix_cache`.
    switch_on: bool,
    /// Whether the caller held the step request's prefix.
    live_context: bool,
    /// Whether the hidden completion resolves to the session's own model.
    same_model: bool,
    /// Whether the live render starts after the fold's first ordinal
    /// ([`region_start`]), omitting part or all of the covered chunk.
    fold_starts_before_live: bool,
    /// The region's row count. Only read once the checks above hold: a caller
    /// that skipped the load passes 0, and an earlier check decides.
    region_len: usize,
}

/// Which shape a run sends, decided by the first failing precondition — in the
/// order the checks cost (a switch and a caller's context are free, the model is
/// a config/catalog lookup, the region is a tail load).
///
/// Pure on purpose: the whole fallback ladder is testable without a session, and
/// the caller keeps the only side effects — the load and the log line.
#[must_use]
fn request_shape(facts: ShapeFacts) -> RequestShape {
    if !facts.switch_on {
        return RequestShape::FlatChunk(FlatReason::ConfiguredOff);
    }
    if !facts.live_context {
        return RequestShape::FlatChunk(FlatReason::NoLiveContext);
    }
    if !facts.same_model {
        return RequestShape::FlatChunk(FlatReason::ModelDiffers);
    }
    if facts.fold_starts_before_live {
        return RequestShape::FlatChunk(FlatReason::FoldBeforeLiveStart);
    }
    if facts.region_len == 0 {
        return RequestShape::FlatChunk(FlatReason::EmptyRegion);
    }
    RequestShape::Prefixed
}

/// Prefix reuse is gated by the complete logical model identity. The provider
/// comparison is intentionally beside the id comparison: equal wire model ids
/// from different endpoints must never share a cached prefix.
#[must_use]
fn same_model(live_provider: &str, live_model: &str, model: &ModelRef) -> bool {
    live_provider == model.provider_id && live_model == model.id
}

/// The ordinal the fold's region starts at: where the live render starts, never
/// below `floor + 1`.
///
/// The live render does not begin at the history floor. `build_chat_messages`
/// starts at the newest *completed compaction* row (`compaction_boundary`), so
/// a checkpoint above the fold makes a region starting at `floor + 1` summarize
/// rows the model was never shown — and share no prefix with the request it is
/// supposed to continue. The boundary is reported as an index into the rows it
/// was given, so the index is mapped back through those very rows; index 0 means
/// "no completed checkpoint in the tail", which the render reads as "start at
/// the first row", and an empty tail keeps the floor.
///
/// `rows` are the live tail's `(ordinal, message)` pairs, in ordinal order.
#[must_use]
fn region_start(rows: &[(i64, Message)], floor: i64) -> i64 {
    let boundary = compaction_boundary(rows.iter().map(|(_, message)| message));
    let start = rows
        .get(boundary)
        .map_or(floor + 1, |(ordinal, _)| *ordinal);
    start.max(floor + 1)
}

/// The fold's region: the rows inside `start..=end`, moved out of the loaded
/// tail rather than copied.
///
/// Empty when `start > end`; the caller falls back to the flat chunk whenever
/// the live boundary leaves any covered ordinal outside the prefix.
fn region_rows(rows: Vec<(i64, Message)>, start: i64, end: i64) -> Vec<Message> {
    rows.into_iter()
        .filter(|(ordinal, _)| (start..=end).contains(ordinal))
        .map(|(_, message)| message)
        .collect()
}

fn prefix_region(
    rows: Vec<(i64, Message)>,
    floor: i64,
    chunk: &historian::Chunk,
) -> (Vec<Message>, bool) {
    let start = region_start(&rows, floor);
    let end = *chunk.covered.end();
    // A marked checkpoint at the first ordinal is a summary, not the raw
    // row that the physical chunk actually covers. It can prefix a later
    // chunk, but cannot stand in for that first archived message.
    let substituted = match rows.first() {
        Some((ordinal, Message::Compaction(item))) if *ordinal == chunk.start_ordinal => {
            matches!(&item.compaction, ox_schema::message::Compaction::Completed(done)
                if done.provider_state.as_ref().is_some_and(|state|
                    state.contains_key(ox_core::checkpoint_window::COVERED_THROUGH)))
        }
        _ => false,
    };
    (
        region_rows(rows, start, end),
        substituted || start > *chunk.covered.start(),
    )
}

/// One firing decision's context: the session, its derived budgets, and the
/// collaborators a run needs. Grouped because they are invariantly the same for
/// the whole decision — only the floor varies — and eight positional arguments
/// invite a swap that still compiles.
struct Firing<'a> {
    db: &'a Db,
    config: &'a Config,
    chat: &'a Arc<dyn Chat>,
    catalog: &'a ox_llm::model_catalog::ModelCatalog,
    /// Shared embeddings client from the current [`Services`] snapshot.
    embedder: Option<&'a crate::mctx::embed::Embedder>,
    /// The resolved primary model of the hidden completion. The caller owns it
    /// for the whole firing; the budget's fold window was derived from it too.
    model: &'a ModelRef,
    budget: Budget,
    session_id: &'a str,
    project: &'a str,
    /// The session's provider ÷ local token ratio
    /// ([`crate::mctx::calibration`]): every count this decision takes is scaled
    /// by it, because the two token ceilings of `ChunkLimits` are in provider
    /// tokens. Its third ceiling counts blocks, which is not a token count and
    /// so does not pass through the ratio.
    ratio: f64,
    /// Per-session calibration keyed by the exact provider/model identity.
    calibrations: &'a calibration::Store,
    /// The session's shrink ladder: where this event's block ceiling starts and
    /// where a failed fold leaves the next one ([`LadderStore`]).
    ladder: &'a LadderStore,
    /// The session's validation skip or most recent admission notice.
    checkpoint_failures: &'a CheckpointFailureStore,
    /// Snapshot of the owning session's reasoning policy for this firing.
    reasoning_effort: Option<String>,
    /// Only live-tail events can continue the request prefix.
    prefix: Option<PrefixContext>,
}

impl Firing<'_> {
    /// Measure the tail, classify the pressure, and fold down to the low-water
    /// target: one pressure event may run several folds back to back.
    ///
    /// Each pass re-measures the tail above the current floor, so the trigger
    /// and the fence both speak about the history that is actually left. What
    /// cannot be re-measured is the provider's usage number — stale until the
    /// next completion — so the post-fold estimate subtracts what the folds
    /// covered instead ([`fold_step`]).
    async fn run(
        &self,
        event_floor: i64,
        backlog: Option<(i64, i64)>,
    ) -> Result<Option<Published>> {
        let db = self.db;
        let budget = self.budget;
        let session_id = self.session_id;
        let ratio = self.ratio;
        // One pending run per session: a second step in the same burst must not
        // summarize the same range twice. This pre-check is only a shortcut —
        // it avoids loading the whole tail while a run is in flight; the
        // authoritative claim is `historian::run`'s, which checks and inserts in
        // one write transaction. `settle_running_runs` clears the row a crash
        // leaves behind.
        if historian::has_running_run(db, session_id).await? {
            return Ok(None);
        }
        let (rows, usage, eligible_end) = if let Some((before, pressure)) = backlog {
            // Never consult reports from the archived portion of the transcript.
            let rows = archive_rows(db, session_id, event_floor, before).await?;
            (rows, Some(pressure), before)
        } else {
            let bytes = tail_bytes(db, session_id, event_floor).await?;
            if (bytes as f64) / 4.0 * ratio < f64::from(budget.trigger) {
                return Ok(None);
            }
            let mut rows = rows_after_with_seq(db, session_id, event_floor).await?;
            let Some((last, _)) = rows.last() else {
                return Ok(None);
            };
            let last = *last;
            let end = physical_tail(&mut rows, last)?;
            let usage = live_usage(db, session_id, event_floor, &rows).await?;
            (rows, usage, end)
        };
        let usage_pct = usage.and_then(|tokens| budget.usage_percentage(tokens));
        let count = tokens::counter_fn(ratio);
        let target = budget.target;
        // The provider's usage number is stale until the next completion, so
        // each pass's estimate subtracts what this event's folds covered.
        let mut event = EventFolds::new(event_floor, target, usage);
        // Why the event started, kept for the single line that summarises it:
        // the trigger falls to `No` as the event folds, and the entry
        // measurement is the one an operator needs when asking "why did this
        // session fold thirty times".
        let mut first_trigger: Option<historian::Trigger> = None;
        let mut first_foldable: Option<usize> = None;
        // The shrink ladder's state for this event: the block ceiling the next
        // chunk is cut under (`None` = the token ceilings alone), and how many
        // rejections have already shrunk it. The event starts at the rung below
        // the session's last failed fold, so a chunk this model keeps rejecting
        // is neither re-derived at full size nor re-asked at the size that just
        // failed. A *successful* fold deliberately resets neither: the rest of
        // the event keeps the block count that demonstrably validated, and the
        // retry total stays bounded per event rather than per fold. `shrinks` stays
        // event-local on purpose — every event may walk the ladder down from
        // wherever it starts.
        let mut block_ceiling: Option<usize> = ladder_ceiling(self.ladder, session_id);
        let mut shrinks: usize = 0;
        loop {
            // Zero-copy: re-measure the tail above the current floor as a
            // subslice of the rows already loaded — no fresh load, no clone.
            let floor = event.floor();
            let start = rows.partition_point(|(ordinal, _)| *ordinal <= floor);
            let above = &rows[start..];
            // The whole tail's estimate, measured by the chunker itself so the
            // pressure and the budget speak the same units. `None` (nothing
            // renderable above the floor) ends the event: on the first pass
            // that is the old empty-tail answer, later it means the fold is
            // done — the aggregate below answers `Ok(None)` either way when
            // nothing folded.
            let Some(whole) =
                historian::chunk(above, floor + 1, i64::MAX, ChunkLimits::unbounded(), &count)
            else {
                break;
            };
            // What a run could actually fold: the tail's real size minus the
            // fence. Both numbers are context tokens (`Chunk::context_tokens`),
            // the unit the provider's usage speaks — a tool result counts by
            // the body it cost, not by the `TC:` line that renders it. The
            // trigger reads this, not the whole tail: the fence is history a
            // fold can never remove, so counting it would keep the trigger
            // armed no matter how much the event already folded.
            let protected = budget.protected_tail(usage_pct.unwrap_or(0.0));
            let foldable = whole.context_tokens.saturating_sub(protected as usize);
            let trigger = historian::trigger(usage_pct, foldable as f64, budget.trigger, &budget);
            first_trigger.get_or_insert(trigger);
            first_foldable.get_or_insert(foldable);
            tracing::debug!(
                session = %session_id,
                tail_tokens = whole.context_tokens,
                foldable,
                protected_tail = protected,
                rendered_tokens = whole.token_estimate,
                // `None` = no completion has reported usage yet; it is not 0%.
                usage_pct = ?usage_pct,
                trigger_budget = budget.trigger,
                trigger = ?trigger,
                target = ?target,
                remaining = ?event.remaining(),
                messages = above.len(),
                bytes = whole.text.len(),
                first_ordinal = above.first().map(|(ordinal, _)| *ordinal),
                last_ordinal = above.last().map(|(ordinal, _)| *ordinal),
                floor,
                folds = event.folds(),
                "historian pressure"
            );
            match fold_step(event.fold_input(trigger, foldable)) {
                FoldStep::Fold => {}
                FoldStep::Stop(reason) => {
                    tracing::debug!(
                        session = %session_id,
                        reason = ?reason,
                        folds = event.folds(),
                        foldable,
                        remaining = ?event.remaining(),
                        target = ?target,
                        "historian event stopped"
                    );
                    break;
                }
            }

            // The chunk is cut against two limits: the historian's read budget
            // (the rendered text it sends) and the fence (what the region may
            // cost the conversation). Nothing fitting means the oldest eligible
            // block alone would leave less than the fence's worth of verbatim
            // tail; a fold that did that would hand the model a summarized old
            // block plus almost no recent history, so the run waits instead.
            let Some(chunk) = historian::chunk(
                above,
                floor + 1,
                eligible_end,
                ChunkLimits {
                    request: budget.historian_chunk as usize,
                    context: foldable,
                    blocks: block_ceiling.unwrap_or(usize::MAX),
                },
                &count,
            ) else {
                if let Some((checkpoint_chunk, row)) = checkpoint_chunk(
                    above,
                    floor + 1,
                    eligible_end,
                    foldable,
                    budget.historian_chunk as usize,
                    &count,
                ) {
                    // A checkpoint cannot shrink: the same compaction message
                    // would produce the same rejected document on every event.
                    // A missing id cannot identify a retry, so that row skips
                    // the convergence path entirely instead of sharing "".
                    let checkpoint_id = row
                        .get("id")
                        .and_then(|id| id.as_str())
                        .filter(|id| !id.is_empty());
                    let store = self.checkpoint_failures;
                    if let Some(id) = checkpoint_id
                        .filter(|id| should_skip_checkpoint(&super::lock(store), session_id, id))
                    {
                        tracing::debug!(
                            session = %session_id,
                            checkpoint_id = id,
                            "historian checkpoint skipped: this identity already failed validation"
                        );
                        break;
                    }
                    let executed = match self
                        .execute_checkpoint(&checkpoint_chunk, row, trigger)
                        .await
                    {
                        Ok(outcome) => {
                            checkpoint_finished(
                                &mut super::lock(store),
                                session_id,
                                checkpoint_id,
                                self.model,
                                outcome.is_some(),
                            );
                            let Some(executed) = outcome else { break };
                            executed
                        }
                        Err(error) => {
                            if !should_report_checkpoint_failure(
                                &mut super::lock(store),
                                session_id,
                                checkpoint_id,
                                self.model,
                                &error,
                            ) {
                                break;
                            }
                            tracing::warn!(session = %session_id, error = %error, "historian checkpoint fold failed");
                            return Err(error);
                        }
                    };
                    event.record(*checkpoint_chunk.covered.start(), &executed);
                    ladder_forget(self.ladder, session_id);
                    continue;
                }
                // Under real pressure this is the one shape mctx cannot resolve
                // by itself, so it is an operator signal, not just a trace: a
                // tail dominated by a single block stays unfolded until it
                // grows past the fence. Below the pressure band the same skip
                // is routine (a short session whose whole tail is protected),
                // hence debug.
                let message = "historian skipped: the oldest eligible block crosses the protected tail or checkpoint request budget";
                if usage_pct.unwrap_or(0.0) >= budget.soft_pct {
                    tracing::warn!(
                        session = %session_id,
                        foldable,
                        protected_tail = protected,
                        usage_pct = ?usage_pct,
                        "{message}"
                    );
                } else {
                    tracing::debug!(
                        session = %session_id,
                        foldable,
                        protected_tail = protected,
                        usage_pct = ?usage_pct,
                        "{message}"
                    );
                }
                break;
            };
            let single = (chunk.blocks.len() == 1).then(|| RejectedBlock::new(&chunk, self.model));
            if let Some(key) = &single
                && super::lock(self.ladder)
                    .get(session_id)
                    .and_then(|entry| entry.rejected.as_ref())
                    == Some(key)
            {
                break;
            }
            let executed = match self.execute(&chunk, trigger, event_floor).await {
                Ok(Some(executed)) => executed,
                Ok(None) => {
                    // Another run holds the claim; it will publish, and the next
                    // pass picks the compartments up.
                    break;
                }
                Err(error) => {
                    // A rejected document is a *size* failure, not a transient
                    // one: re-asking the same chunk buys the same rejection, and
                    // the next step boundary would only re-derive it at least as
                    // large. Shrink the block ceiling and retry at the same
                    // floor — coverage does not advance, so nothing is skipped,
                    // and the next attempt has a smaller document to produce.
                    // `historian::run` wraps the validator's message in
                    // `ValidationFailure`, which is what tells a rejection apart
                    // from a transport failure.
                    let oversized = error.is::<historian::ArchiveTooLarge>();
                    let rejected = oversized || error.is::<historian::ValidationFailure>();
                    if rejected
                        && let Some(next) = smaller_block_ceiling(chunk.blocks.len(), shrinks)
                    {
                        block_ceiling = Some(next);
                        shrinks += 1;
                        tracing::debug!(
                            session = %session_id,
                            chunk = %format!("{}..{}", chunk.covered.start(), chunk.covered.end()),
                            blocks = chunk.blocks.len(),
                            retry_blocks = next,
                            shrinks,
                            error = %error,
                            "historian fold rejected; shrinking the chunk"
                        );
                        continue;
                    }
                    let covered_so_far = event.covered().map_or_else(
                        || "none".to_owned(),
                        |(first, last)| format!("{first}..{last}"),
                    );
                    // The ladder never leaves coverage stuck without a signal:
                    // a validation rejection records the rung below the chunk
                    // that failed for the next event, and a rejection down at one
                    // block is the one shape that cannot converge by shrinking —
                    // the next event would start on the same document again.
                    if rejected {
                        let next_ceiling = ladder_failed(
                            self.ladder,
                            session_id,
                            chunk.blocks.len(),
                            single.filter(|_| !oversized),
                        );
                        if oversized {
                            tracing::debug!(
                                session = %session_id,
                                next_ceiling,
                                %error,
                                "historian archive deferred"
                            );
                            break;
                        }
                        if chunk.blocks.len() == 1 {
                            tracing::warn!(
                                session = %session_id,
                                blocks = chunk.blocks.len(),
                                next_ceiling,
                                chunk = %format!("{}..{}", chunk.covered.start(), chunk.covered.end()),
                                "historian cannot shrink below the block floor"
                            );
                        }
                    }
                    tracing::warn!(
                        session = %session_id,
                        folds = event.folds(),
                        // The chunk this iteration failed on, not just the
                        // aggregate already folded: the two ranges separate a
                        // first-fold failure from a later one.
                        chunk = %format!("{}..{}", chunk.covered.start(), chunk.covered.end()),
                        covered = %covered_so_far,
                        // The terminal line names the smallest chunk that was
                        // rejected and how many shrinks it took to reach it.
                        blocks = chunk.blocks.len(),
                        shrinks,
                        error = %error,
                        "historian event stopped by a failed fold"
                    );
                    break;
                }
            };
            // Coverage advances, and the shrink state deliberately does not move:
            // the block ceiling that just validated stays in force for the rest
            // of this event, and `shrinks` keeps counting against
            // `MAX_SHRINKS_PER_EVENT` across folds, so a later rejection cannot
            // restart the ladder. The session's stored ceiling is cleared: this
            // document validated, so the next event starts from the full chunk.
            // A later rejection in this same event records its own ceiling.
            event.record(*chunk.covered.start(), &executed);
            ladder_forget(self.ladder, session_id);
        }
        let folds = event.folds();
        let last_remaining = event.remaining();
        let covered_to = event.floor();
        let Some(published) = event.published() else {
            return Ok(None);
        };
        // One line per event, at `info` because production runs at that level:
        // how many hidden completions the pressure bought, why it started, and
        // where the estimate landed. The transcript notice reports the fact to
        // the human; this line is what answers "did the policy converge"
        // without opening the database.
        tracing::info!(
            session = %session_id,
            folds,
            trigger = ?first_trigger,
            first_foldable = ?first_foldable,
            last_remaining = ?last_remaining,
            target = ?target,
            covered = %published.covered,
            covered_to,
            compartments = published.compartments,
            "historian fold event"
        );
        Ok(Some(published))
    }

    /// Assemble and submit one archive chunk.
    ///
    /// The chunk is borrowed: the pressure loop needs its range and context
    /// cost after the run, and its rendered text is tens of KB — copying it
    /// just to hand it over would be the event's largest allocation. The run's
    /// outcome comes back as [`Executed`] instead.
    ///
    /// `prefix_floor` is the event's original floor: the prefix region must
    /// still be loaded and bounded from where the live request was rendered.
    /// The borrowed chunk already carries the current floor's advanced bounds.
    async fn execute(
        &self,
        chunk: &historian::Chunk,
        trigger: historian::Trigger,
        prefix_floor: i64,
    ) -> Result<Option<Executed>> {
        let db = self.db;
        let config = self.config;
        let chat = self.chat;
        let catalog = self.catalog;
        let session_id = self.session_id;
        let project = self.project;
        let live = self.prefix.as_ref();
        let compartments = compartments::load(db, session_id).await?;
        let references: Vec<historian::ReferenceCompartment<'_>> = compartments
            .iter()
            .map(Compartment::reference_input)
            .collect();
        let blocks =
            historian::build_reference_blocks(session_id, chunk.start_ordinal, &references);
        let memories = memory::active_memories(db, project).await?;
        let memory_block = historian::render_historian_memory_block(&memories);
        let profile = memory::user_profile(db).await?;
        let profile_block = historian::render_historian_user_profile_block(&profile);
        let prompt = historian::CompartmentPromptInputs {
            seed_examples: &blocks.seed_examples,
            session_references: &blocks.session_references,
            project_memory: &memory_block,
            user_profile: &profile_block,
            input_source: &chunk.text,
            memory_enabled: true,
            // The publish promotes `<user_observations>` into the user tier
            // alongside the project facts, so they ride with memory itself.
            user_observations_requested: true,
            extraction_free: false,
        };
        let session_model = live.map(|live| ox_schema::support::ModelRef {
            id: live.model_id.clone(),
            provider_id: live.provider_id.clone(),
            variant: None,
        });
        let run_ctx = historian::RunCtx {
            db,
            config,
            chat,
            catalog,
            calibrations: self.calibrations,
            primary_model: self.model,
            // The policy is borrowed: `Firing` lives for the whole pressure
            // event and lends the same string to every run it executes, so
            // the field never outlives the event it came from.
            reasoning_effort: self.reasoning_effort.as_deref(),
            session_model: session_model.as_ref(),
            embedder: self.embedder,
        };
        // The request shape, decided before the region is loaded because only a
        // prefix-shaped run pays for it. `same_model` compares against the very
        // model the run starts on, so the two can never disagree about the route.
        let switch_on = config.magic_context.historian_prefix_cache;
        let same_model =
            live.is_some_and(|live| same_model(&live.provider_id, &live.model_id, self.model));
        let (region, fold_starts_before_live) = if switch_on && live.is_some() && same_model {
            // THE REGION MUST START WHERE THE LIVE RENDER STARTS. The loop's
            // current `floor` is not that point: after the first fold it has
            // advanced past rows the live request still contains, so the load
            // and its boundary stay anchored at `prefix_floor`.
            // `build_chat_messages` skips rows it cannot render,
            // but every row still advances its temporal-marker cursor, so a slice
            // that starts later loses the `<!-- +2h -->` marker the live request
            // rendered and stops being a byte prefix of what the provider cached
            // — the whole point of this shape. The render also skips everything
            // up to the newest *completed compaction* row, which can sit above
            // `floor`; [`region_start`] maps that boundary back to an ordinal over
            // the same rows the live request decided it over, so the whole tail is
            // loaded here (exactly what the live step loaded) rather than the
            // chunk's window.
            let tail = load_overlaid_tail_with_ordinals(db, session_id, prefix_floor).await?;
            prefix_region(tail, prefix_floor, chunk)
        } else {
            (Vec::new(), false)
        };
        let shape = request_shape(ShapeFacts {
            switch_on,
            live_context: live.is_some(),
            same_model,
            fold_starts_before_live,
            region_len: region.len(),
        });
        let prefix = match shape {
            RequestShape::Prefixed => live.map(|live| historian::Prefix {
                system_static: live.system_static.as_ref(),
                instructions: live.instructions.as_ref(),
                head: [live.head_m0.as_deref(), live.head_m1.as_deref()],
                region: &region,
                tools: &live.tools,
            }),
            RequestShape::FlatChunk(reason) => {
                if reason.is_degradation() {
                    tracing::warn!(
                        session = %session_id,
                        reason = reason.as_str(),
                        "historian sends the flat chunk instead of the cached prefix"
                    );
                } else {
                    tracing::debug!(
                        session = %session_id,
                        reason = reason.as_str(),
                        "historian sends the flat chunk"
                    );
                }
                None
            }
        };
        let plan = historian::RunPlan {
            session_id,
            project,
            chunk,
            attempt: 1,
            prompt,
            prefix,
            checkpoint: None,
        };
        tracing::debug!(
            session = %session_id,
            chunk_start = chunk.start_ordinal,
            chunk_end = chunk.end_ordinal,
            chunk_tokens = chunk.token_estimate,
            present = chunk.present_ordinals.len(),
            shape = ?shape,
            region = region.len(),
            "historian chunk"
        );
        refresh_for_archive(catalog).await?;
        let Some(outcome) = historian::run(&run_ctx, &plan).await? else {
            // Another run holds the claim; it will publish, and the next pass
            // picks the compartments up.
            return Ok(None);
        };
        let published_compartments = compartments::load(db, session_id).await?;
        let covered_end =
            published_coverage_end(&published_compartments, &outcome.compartment_ids)?;
        tracing::info!(
            session = %session_id,
            trigger = ?trigger,
            run = %outcome.run_id,
            covered = format!("{}..{}", chunk.start_ordinal, covered_end),
            compartments = outcome.compartment_ids.len(),
            "historian published"
        );
        Ok(Some(Executed {
            covered_end,
            context_tokens: if covered_end == *chunk.covered.end() {
                chunk.context_tokens
            } else {
                // The chunk includes an unpublished suffix; its full cost cannot
                // be subtracted from the event's estimate.
                0
            },
            compartments: outcome.compartment_ids.len(),
        }))
    }

    async fn execute_checkpoint(
        &self,
        chunk: &historian::Chunk,
        row: &serde_json::Value,
        trigger: historian::Trigger,
    ) -> Result<Option<Executed>> {
        // Refresh stale metadata before slice admission: it rechecks freshness
        // and every routed candidate, and a refresh failure must surface before
        // a run is claimed.
        refresh_for_archive(self.catalog).await?;
        let model = self.model;
        let prompt = historian::CompartmentPromptInputs {
            seed_examples: "",
            session_references: "",
            project_memory: "",
            user_profile: "",
            input_source: &chunk.text,
            memory_enabled: true,
            user_observations_requested: true,
            extraction_free: false,
        };
        let plan = historian::RunPlan {
            session_id: self.session_id,
            project: self.project,
            chunk,
            attempt: 1,
            prompt,
            prefix: None,
            checkpoint: Some(historian::CheckpointRun {
                row,
                ratio: calibration::ratio_for(
                    self.calibrations,
                    self.session_id,
                    &model.provider_id,
                    &model.id,
                ),
            }),
        };
        let run_ctx = historian::RunCtx {
            db: self.db,
            config: self.config,
            chat: self.chat,
            catalog: self.catalog,
            calibrations: self.calibrations,
            primary_model: model,
            reasoning_effort: self.reasoning_effort.as_deref(),
            // Sliced checkpoints cannot switch models after admission.
            session_model: None,
            embedder: self.embedder,
        };
        let Some(outcome) = historian::run(&run_ctx, &plan).await? else {
            return Ok(None);
        };
        let published = compartments::load(self.db, self.session_id).await?;
        let covered_end = published_coverage_end(&published, &outcome.compartment_ids)?;
        tracing::info!(session = %self.session_id, trigger = ?trigger, covered = %format!("{}..{}", chunk.start_ordinal, covered_end), compartments = outcome.compartment_ids.len(), "historian checkpoint published");
        Ok(Some(Executed {
            covered_end,
            context_tokens: if covered_end == *chunk.covered.end() {
                chunk.context_tokens
            } else {
                0
            },
            compartments: outcome.compartment_ids.len(),
        }))
    }
}

fn checkpoint_chunk<'a>(
    rows: &'a [(i64, serde_json::Value)],
    start: i64,
    end: i64,
    context: usize,
    request: usize,
    count: &dyn Fn(&str) -> usize,
) -> Option<(historian::Chunk, &'a serde_json::Value)> {
    historian::oversized_checkpoint(
        rows,
        start,
        end,
        ChunkLimits {
            request,
            context,
            blocks: usize::MAX,
        },
        count,
    )
}

/// Resolve the last row this run actually published, never the requested chunk.
fn published_coverage_end(compartments: &[Compartment], ids: &[String]) -> Result<i64> {
    let Some(last_id) = ids.last() else {
        bail!("historian published no compartments");
    };
    let Some(last) = compartments
        .iter()
        .find(|compartment| &compartment.id == last_id)
    else {
        bail!("published historian compartment {last_id} is missing");
    };
    last.end_ordinal().ok_or_else(|| {
        anyhow::anyhow!("published historian compartment {last_id} has invalid coverage")
    })
}

/// What one executed fold covered, handed back so the pressure loop can
/// advance its floor and keep the event's accounting without cloning the chunk.
struct Executed {
    /// Last ordinal the fold covered: the next pass's floor.
    covered_end: i64,
    /// Context tokens the fold removed, subtracted from the usage estimate.
    context_tokens: usize,
    /// Compartments the run published.
    compartments: usize,
}

/// What one pressure event published, for the transcript notice.
struct Published {
    /// Aggregate ordinal range covered (`a..b`), spanning every chunk when a
    /// pressure event folded more than one.
    covered: String,
    /// Compartments the event published.
    compartments: usize,
}

#[tokio::test]
async fn repeated_single_block_rejection_only_skips_identical_requests() -> Result<()> {
    use ox_llm::chat_completions::ChatCompletionsClient;
    use ox_llm::model_catalog::ModelCatalog;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let chat: Arc<dyn Chat> = Arc::new(ChatCompletionsClient::new(
        format!("http://{}", listener.local_addr()?),
        None,
    )?);
    let mut config = Config::default();
    for provider in ["p", "q"] {
        config.llm.providers.insert(
            provider.into(),
            serde_json::from_value(
                json!({"base_url":format!("http://{}", listener.local_addr()?)}),
            )?,
        );
    }
    let catalog = ModelCatalog::new(&config.llm);
    let probes = Arc::new(AtomicUsize::new(0));
    let discoveries = probes.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let server = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let mut socket = BufReader::new(socket);
            let mut request = String::new();
            socket.read_line(&mut request).await?;
            let mut length = 0;
            loop {
                let mut line = String::new();
                if socket.read_line(&mut line).await? == 0 || line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse::<usize>()?;
                }
            }
            socket.read_exact(&mut vec![0; length]).await?;
            if request.starts_with("GET ") {
                discoveries.fetch_add(1, Ordering::SeqCst);
                let body = r#"{"data":[{"id":"model","context_length":128000}]}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await?;
                continue;
            }
            let call = counter.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                socket
                    .write_all(b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\n\r\n")
                    .await?;
                continue;
            }
            let body = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"invalid\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await?;
        }
        Ok::<_, anyhow::Error>(())
    });
    let db = Db::open_in_memory().await?;
    let conn = db.acquire().await?;
    conn.execute("INSERT INTO session_v2 (id, project_id, slug, directory, version, time_created, time_updated) VALUES ('s','p','s','/test','1',1,1)", ()).await?;
    let row =
        |text: &str| json!({"time":{"created":1},"skill":"s","name":"n","text":text}).to_string();
    conn.execute("INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) VALUES ('a','s','skill',1,1,1,?1)", [row("first input")]).await?;
    drop(conn);
    refresh_for_archive(&catalog).await?;
    let model = ModelRef {
        provider_id: "p".into(),
        id: "model".into(),
        variant: None,
    };
    let other = ModelRef {
        provider_id: "q".into(),
        ..model.clone()
    };
    let mut budget = Budget::derive(&config.magic_context, None, Some(128000));
    budget.trigger = 1;
    let mut firing = Firing {
        db: &db,
        config: &config,
        chat: &chat,
        catalog: &catalog,
        embedder: None,
        calibrations: &Default::default(),
        model: &model,
        budget,
        session_id: "s",
        project: "/test",
        ratio: 1.0,
        ladder: &Default::default(),
        checkpoint_failures: &Default::default(),
        reasoning_effort: None,
        prefix: None,
    };
    let backlog = Some((3, 100000));
    for expected in [1, 4, 4, 4] {
        firing.run(0, backlog).await?;
        assert_eq!(calls.load(Ordering::SeqCst), expected);
    }
    db.acquire()
        .await?
        .execute(
            "UPDATE session_message SET data=?1 WHERE id='a'",
            [row("other input")],
        )
        .await?;
    firing.run(0, backlog).await?;
    assert_eq!(calls.load(Ordering::SeqCst), 7);
    firing.model = &other;
    firing.run(0, backlog).await?;
    assert_eq!(calls.load(Ordering::SeqCst), 10);
    db.acquire()
        .await?
        .execute("UPDATE session_message SET seq=2 WHERE id='a'", ())
        .await?;
    firing.run(1, backlog).await?;
    assert_eq!(calls.load(Ordering::SeqCst), 13);
    assert_eq!(probes.load(Ordering::SeqCst), 2);
    server.abort();
    Ok(())
}
