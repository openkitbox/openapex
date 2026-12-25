use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;

use crate::completion::collect_text;
use crate::mctx::historian::{HISTORIAN_COMPLETION_TIMEOUT, ModelChain};
use crate::mctx::memory;
use crate::runner::Live;
use ox_db::Db;
use ox_llm::chat_completions::wire::{ChatMessage, ChatRequest};
use ox_schema::id::now_millis;

use super::classify::{
    CLASSIFY_SYSTEM_PROMPT, apply_classify_manifest, parse_classify_manifest,
    render_classify_prompt, unclassified_batch, unclassified_count,
};
use super::expire::run_expire;
use super::runs::{self, DreamRunRecord, PassTotals};
use super::schedule::{
    DreamState, is_due, load_state, settle_failure, settle_skip, settle_success,
};
use super::surface_notes::{
    SURFACE_SYSTEM_PROMPT, apply_surfaced, parked_note_count, parked_notes, parse_ready_ids,
    render_surface_prompt,
};
use super::task::{
    DreamTask, FailureClass, TaskEntry, TaskFailure, TaskOutcome, TickReport, TickStatus,
};
use super::turns::{TurnPurpose, recent_user_turns};
use super::verify::{
    Candidate, VERIFY_MEMORY_LIMIT, VERIFY_SYSTEM_PROMPT, apply_verify_manifest, candidate,
    parse_verify_manifest, render_verify_prompt,
};

/// Build a dreamer's hidden completion request. Dreamer has no parent session,
/// so the request deliberately leaves reasoning effort unset and attaches no
/// cache-affinity session identity: a synthetic batch has no conversation to
/// pin to.
#[must_use]
pub fn dreamer_request(
    model: &ox_schema::support::ModelRef,
    system: &str,
    user_prompt: &str,
) -> ChatRequest {
    ChatRequest::new(
        model.id.clone(),
        vec![
            ChatMessage::System {
                content: system.to_owned(),
            },
            ChatMessage::User {
                content: user_prompt.to_owned().into(),
            },
        ],
    )
}

// ---------------------------------------------------------------------------
// The scheduler
// ---------------------------------------------------------------------------

/// The dreamer: the store and live server services handle. Construct one and
/// [`Dreamer::tick`] it, or [`Dreamer::spawn`] the interval loop.
pub struct Dreamer {
    pub(super) db: Db,
    /// Shared live services handle (`config`, `chat`, `model_catalog`, `embedder`).
    /// Snapshotted on each tick and completion so hot-reloaded endpoints and
    /// models take effect without restarting the server.
    pub(super) live: Arc<Live>,
    /// The `(project, task)` pairs currently running in this process. The
    /// re-entrancy guard: a tick that fires while another is still inside a
    /// task sees the key and leaves it alone. See the module docs for why this
    /// replaces the reference's cross-process lease.
    pub(super) in_flight: Mutex<HashSet<(String, DreamTask)>>,
}

/// Releases a claim when it leaves scope, whatever path it leaves by — an
/// early `?`, an applied verdict, or a panic. A leaked claim would wedge that
/// `(project, task)` for the life of the process.
struct TaskGuard<'a> {
    dreamer: &'a Dreamer,
    project: String,
    task: DreamTask,
}

impl Drop for TaskGuard<'_> {
    fn drop(&mut self) {
        self.dreamer
            .in_flight
            .lock()
            .expect("dreamer in-flight lock")
            .remove(&(self.project.clone(), self.task));
    }
}

impl Dreamer {
    /// A dreamer over `db`, reading its config, chat transport, and model
    /// catalog from `live` on every tick and completion.
    ///
    /// Returns `Arc<Self>`: the tick loop outlives its spawner and holds the
    /// object weakly, so nobody may own a bare `Dreamer`.
    pub fn new(db: Db, live: Arc<Live>) -> Arc<Self> {
        Arc::new(Self {
            db,
            live,
            in_flight: Mutex::new(HashSet::new()),
        })
    }

    /// The dreamer tick interval in milliseconds. Floored at one minute, so a
    /// config that skipped [`crate::mctx::MctxConfig::validated`] still cannot
    /// turn the loop into a hot reseed.
    fn interval_millis(&self) -> i64 {
        let svc = self.live.current();
        (svc.config.magic_context.dreamer_interval_minutes.max(1) as i64).saturating_mul(60_000)
    }

    /// Spawn the interval loop. The first tick fires immediately, then every
    /// interval. The returned handle is the composition's to await; `stop` is
    /// observed only between ticks, so an inner tick that is already running is
    /// always awaited instead of being dropped mid-commit.
    ///
    /// Each tick runs in its own task, so a panic is contained to that tick
    /// (the join reports it) instead of ending the loop: memory consolidation
    /// is background work, and a bug in one pass must not stop every later
    /// pass for the life of the process.
    pub fn spawn(
        self: Arc<Self>,
        stop: tokio_util::sync::CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        let every = Duration::from_millis(self.interval_millis() as u64);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(every);
            loop {
                tokio::select! {
                    () = stop.cancelled() => return,
                    _ = ticker.tick() => {}
                }
                let dreamer = Arc::clone(&self);
                let joined = tokio::spawn(async move { dreamer.tick(now_millis()).await }).await;
                match joined {
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => tracing::error!(error = %error, "dreamer tick failed"),
                    Err(join) => tracing::error!(error = %join, "dreamer tick panicked"),
                }
            }
        })
    }

    /// One scheduler pass at `now` (epoch milliseconds; injected so a test can
    /// drive several slots without sleeping).
    ///
    /// Projects are visited in ascending order and tasks in [`DreamTask::ALL`]
    /// order. Every task is isolated: a failure is recorded on its state row
    /// and never fails the tick, the project, or a sibling task. Non-empty
    /// ticks (any task executed or archived rows purged) are recorded in
    /// `mc_dream_run`.
    pub async fn tick(&self, now: i64) -> Result<TickReport> {
        let svc = self.live.current();
        if !svc.config.magic_context.enabled || !svc.config.magic_context.dreamer_enabled {
            return Ok(TickReport::default());
        }
        let (report, run_record) = self.run_pass("scheduled", None, false, now).await?;
        if (!report.entries.is_empty() || run_record.purged > 0 || run_record.error.is_some())
            && let Err(error) = runs::record_run(&self.db, &run_record).await
        {
            tracing::warn!(
                error = %error,
                run_id = %run_record.id,
                "dreamer could not record scheduled run history"
            );
        }
        Ok(report)
    }

    /// Manually trigger a dreamer pass at `now`, bypassing `is_due` interval
    /// gating while still honoring the `in_flight` concurrency guard and the
    /// provider quota cool-down. Always persists a `mc_dream_run` record when
    /// `magic_context.enabled` is true.
    pub async fn run_now(
        &self,
        trigger: &str,
        project: Option<&str>,
        now: i64,
    ) -> Result<DreamRunRecord> {
        let svc = self.live.current();
        if !svc.config.magic_context.enabled {
            return Ok(DreamRunRecord {
                id: ox_schema::id::id("drm"),
                trigger: trigger.to_owned(),
                started_at: now,
                ended_at: Some(now_millis().max(now)),
                status: "skipped".to_owned(),
                entries: Vec::new(),
                merged: 0,
                archived: 0,
                purged: 0,
                error: Some("magic_context is disabled".to_owned()),
            });
        }
        let (_report, run_record) = self.run_pass(trigger, project, true, now).await?;
        if let Err(error) = runs::record_run(&self.db, &run_record).await {
            tracing::warn!(
                error = %error,
                run_id = %run_record.id,
                "dreamer could not record manual run history"
            );
        }
        Ok(run_record)
    }

    /// Shared pass executor for both scheduled [`Dreamer::tick`] and manual
    /// [`Dreamer::run_now`] so both share task isolation, `in_flight` locking,
    /// quota cool-down, archive retention purge, and run summary accounting.
    async fn run_pass(
        &self,
        trigger: &str,
        project_filter: Option<&str>,
        ignore_due: bool,
        now: i64,
    ) -> Result<(TickReport, DreamRunRecord)> {
        let mut report = TickReport::default();
        let mut total_merged = 0usize;
        let mut total_archived = 0usize;
        let svc = self.live.current();
        let interval = (svc.config.magic_context.dreamer_interval_minutes.max(1) as i64)
            .saturating_mul(60_000);
        // A provider that just throttled gets no background completions for
        // the cool-down: the model-free tasks still run, the rest wait for
        // the next tick (their due slot is unchanged, so nothing is lost).
        let cooling = crate::mctx::quota::cooling_until(now);
        if let Some(until) = cooling {
            tracing::debug!(
                until,
                "dreamer: provider throttled recently; model-backed tasks deferred"
            );
        }
        // Derive each task's owners from its authoritative input, not from a
        // union that would run unrelated hygiene on notes/activity-only owners.
        for (project, tasks) in self.task_owners(project_filter).await? {
            for task in tasks {
                if !task.applies_to(&project) || (cooling.is_some() && task.needs_model()) {
                    continue;
                }
                // A host failure on one task is that task's failure: it must not
                // cancel the rest of the tick (the other tasks, the other
                // projects, and the results already gathered).
                let state = match load_state(&self.db, &project, task).await {
                    Ok(state) => state,
                    Err(error) => {
                        tracing::warn!(
                            project = %project,
                            task = task.as_str(),
                            error = %error,
                            "dreamer could not read its schedule state"
                        );
                        report.entries.push(TaskEntry {
                            project: project.clone(),
                            task,
                            status: TickStatus::Failed {
                                class: FailureClass::Unknown,
                                message: error.root_cause().to_string(),
                            },
                        });
                        continue;
                    }
                };
                if !ignore_due && !is_due(&state, now, interval) {
                    continue;
                }
                tracing::debug!(
                    project = %project,
                    task = task.as_str(),
                    last_status = state.last_status.as_deref().unwrap_or("never"),
                    last_error = state.last_error.as_deref().unwrap_or("none"),
                    consecutive_failures = state.consecutive_failures,
                    "dreamer task is due"
                );
                let Some(guard) = self.claim(&project, task) else {
                    report.entries.push(TaskEntry {
                        project: project.clone(),
                        task,
                        status: TickStatus::Busy,
                    });
                    continue;
                };
                let outcome = self.run_task(&project, task, &state, now).await;
                if let TaskOutcome::Completed {
                    merged, archived, ..
                } = &outcome
                {
                    total_merged += *merged;
                    total_archived += *archived;
                }
                let status = match self.settle(&project, task, now, outcome).await {
                    Ok(status) => status,
                    Err(error) => {
                        // The task's own work is done; only recording it failed.
                        tracing::warn!(
                            project = %project,
                            task = task.as_str(),
                            error = %error,
                            "dreamer could not settle a task"
                        );
                        TickStatus::Failed {
                            class: FailureClass::Unknown,
                            message: error.root_cause().to_string(),
                        }
                    }
                };
                drop(guard);
                report.entries.push(TaskEntry {
                    project: project.clone(),
                    task,
                    status,
                });
            }
        }

        // Bounded physical archive retention purge (runs globally on scheduled
        // ticks so fully archived projects are still reclaimed, or scoped to
        // `project_filter` on single-project manual triggers).
        let mut purged = 0usize;
        let mut purge_error: Option<String> = None;
        if let Some(cutoff) =
            memory::archive_retention_cutoff(now, svc.config.magic_context.archive_retention_days)
        {
            match memory::purge_archived_memories_for(
                &self.db,
                project_filter,
                cutoff,
                memory::MAX_PURGE_PER_PASS,
            )
            .await
            {
                Ok(count) => {
                    purged = count;
                    if count > 0 {
                        tracing::info!(
                            purged = count,
                            project = project_filter.unwrap_or("*"),
                            "dreamer purged aged archived memories"
                        );
                    }
                }
                Err(error) => {
                    tracing::warn!(error = %error, "dreamer archive retention purge failed");
                    purge_error = Some(format!("archive purge: {}", error.root_cause()));
                }
            }
        }

        let run_record = DreamRunRecord::from_pass(
            trigger,
            now,
            now_millis().max(now),
            &report.entries,
            PassTotals {
                merged: total_merged,
                archived: total_archived,
                purged,
            },
            purge_error,
        );
        Ok((report, run_record))
    }

    async fn task_owners(
        &self,
        project_filter: Option<&str>,
    ) -> Result<BTreeMap<String, Vec<DreamTask>>> {
        let mut owners = BTreeMap::<String, Vec<DreamTask>>::new();
        for owner in memory::projects_with_active_memories(&self.db).await? {
            if project_filter.is_some_and(|target| target != owner) {
                continue;
            }
            owners.entry(owner).or_default().extend([
                DreamTask::Expire,
                DreamTask::Verify,
                DreamTask::Curate,
                DreamTask::Classify,
            ]);
        }
        for owner in super::turns::projects_with_eligible_activity(&self.db).await? {
            if project_filter.is_some_and(|target| target != owner) {
                continue;
            }
            owners
                .entry(owner)
                .or_default()
                .push(DreamTask::Retrospective);
        }
        for owner in super::surface_notes::projects_with_parked_notes(&self.db).await? {
            if project_filter.is_some_and(|target| target != owner) {
                continue;
            }
            owners
                .entry(owner)
                .or_default()
                .push(DreamTask::SurfaceNotes);
        }
        Ok(owners)
    }

    /// Claim `(project, task)` for this process, or `None` when it is already
    /// running. The guard releases the claim when it drops.
    fn claim(&self, project: &str, task: DreamTask) -> Option<TaskGuard<'_>> {
        let key = (project.to_owned(), task);
        let mut in_flight = self.in_flight.lock().expect("dreamer in-flight lock");
        if !in_flight.insert(key) {
            return None;
        }
        drop(in_flight);
        Some(TaskGuard {
            dreamer: self,
            project: project.to_owned(),
            task,
        })
    }

    /// Record a settled task and render its report entry.
    async fn settle(
        &self,
        project: &str,
        task: DreamTask,
        now: i64,
        outcome: TaskOutcome,
    ) -> Result<TickStatus> {
        match outcome {
            TaskOutcome::Completed {
                detail,
                cursor,
                fingerprints,
                ..
            } => {
                settle_success(&self.db, project, task, now, cursor, fingerprints.as_ref()).await?;
                tracing::info!(
                    project = %project,
                    task = task.as_str(),
                    detail = %detail,
                    "dreamer task completed"
                );
                Ok(TickStatus::Completed { detail })
            }
            TaskOutcome::Skipped { detail, cursor } => {
                settle_skip(&self.db, project, task, now, cursor).await?;
                tracing::debug!(
                    project = %project,
                    task = task.as_str(),
                    detail = %detail,
                    "dreamer task skipped"
                );
                Ok(TickStatus::Skipped { detail })
            }
            TaskOutcome::Failed(failure) => {
                // The recorded error is never a token or a raw provider body:
                // a class plus the root cause is enough to diagnose and
                // cheap enough to keep in the row.
                settle_failure(&self.db, project, task, now, &failure).await?;
                tracing::warn!(
                    project = %project,
                    task = task.as_str(),
                    class = failure.class.as_str(),
                    error = %failure.message,
                    "dreamer task failed"
                );
                Ok(TickStatus::Failed {
                    class: failure.class,
                    message: failure.message,
                })
            }
        }
    }

    /// Run one task. Errors are values, never `?`: a task failing is a normal
    /// tick outcome.
    async fn run_task(
        &self,
        project: &str,
        task: DreamTask,
        state: &DreamState,
        started_at: i64,
    ) -> TaskOutcome {
        match task {
            DreamTask::Expire => self.run_expire(project, started_at).await,
            DreamTask::Verify => self.run_verify(project, started_at).await,
            DreamTask::Curate => self.run_curate(project, state, started_at).await,
            DreamTask::Classify => self.run_classify(project).await,
            DreamTask::Retrospective => self.run_retrospective(project, state).await,
            DreamTask::SurfaceNotes => self.run_surface_notes(project, state, started_at).await,
        }
    }

    /// One hidden, tool-free completion through the historian's resolved model
    /// and transport (one route to the model, not two). A failure before any
    /// output steps once down the [`ModelChain`] (the catalogue default, since
    /// a dream has no session).
    pub(super) async fn complete(
        &self,
        system: &str,
        user_prompt: &str,
    ) -> Result<String, TaskFailure> {
        // One budget for queueing, stream-open, all deltas and all fallbacks.
        // Dropping the timed-out future also drops its live stream/permit.
        tokio::time::timeout(
            HISTORIAN_COMPLETION_TIMEOUT,
            self.complete_chain(system, user_prompt),
        )
        .await
        .unwrap_or_else(|_| {
            Err(TaskFailure {
                class: FailureClass::ProviderError,
                message: format!(
                    "dreamer completion chain timed out after {}s",
                    HISTORIAN_COMPLETION_TIMEOUT.as_secs()
                ),
            })
        })
    }

    async fn complete_chain(&self, system: &str, user_prompt: &str) -> Result<String, TaskFailure> {
        let svc = self.live.current();
        let models = crate::runner::model_roles::dreamer_models(&svc.config, &svc.model_catalog)
            .map_err(|error| TaskFailure {
                class: FailureClass::NoModels,
                message: error.root_cause().to_string(),
            })?;
        let chain = ModelChain::from_primary(&models.primary, models.fallback.as_ref());
        let mut model = chain.primary();
        let text = loop {
            let request = dreamer_request(model, system, user_prompt);
            // Dreamer has no parent session policy; the request carries no
            // reasoning effort deliberately, leaving the provider's default.
            match collect_text(&svc.chat, &request, Some(&model.provider_id), "dreamer").await {
                Ok(text) => break text,
                Err(error) => {
                    let Some(next) = chain.next_after(model) else {
                        return Err(TaskFailure {
                            class: FailureClass::ProviderError,
                            message: error.root_cause().to_string(),
                        });
                    };
                    tracing::warn!(
                        failed_model = %format!("{}/{}", model.provider_id, model.id),
                        fallback_model = %format!("{}/{}", next.provider_id, next.id),
                        error = %error,
                        "dreamer completion failed before output; retrying on the fallback model"
                    );
                    model = next;
                }
            }
        };
        // A stop with no text is an outage shape, not an answer: classify it
        // apart from a parse failure so a retry can be reasoned about
        // (`provider-output-failure.ts`).
        if text.trim().is_empty() {
            return Err(TaskFailure {
                class: FailureClass::EmptyCompletion,
                message: "the completion returned no text".to_owned(),
            });
        }
        Ok(text)
    }

    // -- expire -------------------------------------------------------------

    /// `expire`: archive the owner's historian facts that aged out unconfirmed
    /// or unused. No gate and no model: the policy is one `UPDATE`, and a
    /// pass that archives nothing is a skip.
    async fn run_expire(&self, owner: &str, started_at: i64) -> TaskOutcome {
        match run_expire(&self.db, owner, started_at).await {
            Ok(report) if report.archived == 0 => {
                TaskOutcome::skipped("no memory aged past its expiry".to_owned())
            }
            Ok(report) => TaskOutcome::completed_counts(report.describe(), 0, report.archived),
            Err(error) => TaskOutcome::Failed(TaskFailure::host("expire memories", &error)),
        }
    }

    // -- verify -------------------------------------------------------------

    /// `verify`: candidates are memories whose referenced files are newer than
    /// the memory's last check, or missing and due for a periodic recheck.
    /// Oldest checks lead the bounded batch; only then is a completion issued.
    async fn run_verify(&self, project: &str, started_at: i64) -> TaskOutcome {
        let memories = match memory::active_memories_with_watermark(&self.db, project).await {
            Ok(memories) => memories,
            Err(error) => return TaskOutcome::Failed(TaskFailure::host("read memories", &error)),
        };
        // The store returns numeric id order. Stable sorting preserves that
        // tie-break while keeping frequently changed files from starving old
        // missing references. Inspect and own only candidates up to the cap.
        let mut ordered: Vec<&memory::StoredMemory> = memories.iter().collect();
        ordered.sort_by_key(|memory| memory.verified_at);
        let batch: Vec<Candidate> = ordered
            .into_iter()
            .filter_map(|memory| candidate(project, memory, started_at))
            .take(VERIFY_MEMORY_LIMIT)
            .collect();
        if batch.is_empty() {
            return TaskOutcome::skipped(
                "no memory cites a newer file or a missing reference due for recheck".to_owned(),
            );
        }
        let prompt = render_verify_prompt(project, &batch);
        let text = match self.complete(VERIFY_SYSTEM_PROMPT, &prompt).await {
            Ok(text) => text,
            Err(failure) => return TaskOutcome::Failed(failure),
        };
        let manifest = match parse_verify_manifest(&text, &batch) {
            Ok(manifest) => manifest,
            Err(message) => {
                return TaskOutcome::Failed(TaskFailure {
                    class: FailureClass::ParseFailed,
                    message,
                });
            }
        };
        match apply_verify_manifest(&self.db, project, &batch, &manifest, started_at).await {
            Ok(report) => TaskOutcome::completed_counts(report.describe(), 0, report.archived),
            Err(error) => TaskOutcome::Failed(TaskFailure::host("apply verify manifest", &error)),
        }
    }

    // -- classify -----------------------------------------------------------

    /// `classify`: score memories that have never been scored, so the
    /// pinboard's budget walks the pool by weight instead of by recency alone.
    ///
    /// The only write is `importance`, which no render reads: a classification
    /// changes no prompt byte. Score zero memories and the task is skipped
    /// without a model call (`dreamer/task-gates.ts`).
    async fn run_classify(&self, project: &str) -> TaskOutcome {
        let pending = match unclassified_count(&self.db, project).await {
            Ok(pending) => pending,
            Err(error) => {
                return TaskOutcome::Failed(TaskFailure::host(
                    "count unclassified memories",
                    &error,
                ));
            }
        };
        if pending == 0 {
            return TaskOutcome::skipped("no unclassified memories".to_owned());
        }
        let batch = match unclassified_batch(&self.db, project).await {
            Ok(batch) => batch,
            Err(error) => {
                return TaskOutcome::Failed(TaskFailure::host(
                    "read unclassified memories",
                    &error,
                ));
            }
        };
        // A row written between the count and the read can leave the batch
        // empty; the gate's answer is still "nothing to do".
        if batch.is_empty() {
            return TaskOutcome::skipped("no unclassified memories".to_owned());
        }
        let prompt = render_classify_prompt(project, &batch);
        let text = match self.complete(CLASSIFY_SYSTEM_PROMPT, &prompt).await {
            Ok(text) => text,
            Err(failure) => return TaskOutcome::Failed(failure),
        };
        let manifest = match parse_classify_manifest(&text, &batch) {
            Ok(manifest) => manifest,
            Err(message) => {
                return TaskOutcome::Failed(TaskFailure {
                    class: FailureClass::ParseFailed,
                    message,
                });
            }
        };
        match apply_classify_manifest(&self.db, project, &manifest).await {
            Ok(applied) => TaskOutcome::completed(format!("classified {applied} memories")),
            Err(error) => TaskOutcome::Failed(TaskFailure::host("apply classify manifest", &error)),
        }
    }

    // -- surface_notes ------------------------------------------------------

    /// `surface_notes`: judge the parked notes' conditions against the user's
    /// own turns from the unswept window, and move the satisfied ones to
    /// `ready`.
    ///
    /// Two cheap gates run before the completion is paid for: no parked note
    /// with a usable condition, and no recent user turns to check against. Both
    /// are skips, because nothing was spent.
    ///
    /// "No condition holds" is `Completed`, not `Skipped` — the completion has
    /// already been paid for, and a skip would freeze `last_run_at`, so every
    /// later tick would re-read the same turns and pay for the same answer
    /// again (the same reasoning as `retrospective`).
    ///
    /// `at` is the run's start, stamped on every surfaced row: the reference's
    /// natural-boundary triggers (after a commit, after the historian, after a
    /// todo completes) have no equivalent here, so the watermark is what moves
    /// a sweep forward.
    async fn run_surface_notes(&self, project: &str, state: &DreamState, at: i64) -> TaskOutcome {
        let parked = match parked_note_count(&self.db, project).await {
            Ok(parked) => parked,
            Err(error) => {
                return TaskOutcome::Failed(TaskFailure::host("count parked notes", &error));
            }
        };
        if parked == 0 {
            return TaskOutcome::skipped("no parked notes with a condition".to_owned());
        }
        let batch = match parked_notes(&self.db, project).await {
            Ok(batch) => batch,
            Err(error) => {
                return TaskOutcome::Failed(TaskFailure::host("read parked notes", &error));
            }
        };
        // A note dismissed between the count and the read can leave the batch
        // empty; the gate's answer is still "nothing to do".
        if batch.is_empty() {
            return TaskOutcome::skipped("no parked notes with a condition".to_owned());
        }
        let turns = match recent_user_turns(
            &self.db,
            project,
            state.last_run_at.unwrap_or(0),
            TurnPurpose::NoteConditions,
        )
        .await
        {
            Ok(turns) => turns,
            Err(error) => {
                return TaskOutcome::Failed(TaskFailure::host("read recent user turns", &error));
            }
        };
        if turns.is_empty() {
            return TaskOutcome::skipped(
                "no recent activity to check conditions against".to_owned(),
            );
        }
        let texts: Vec<String> = turns.into_iter().map(|turn| turn.text).collect();
        let prompt = render_surface_prompt(project, &batch, &texts);
        let text = match self.complete(SURFACE_SYSTEM_PROMPT, &prompt).await {
            Ok(text) => text,
            // This is the one task whose contract allows an empty answer ("no
            // condition holds"), so an empty completion is a verdict, not the
            // outage shape the other tasks read it as. Nothing is surfaced
            // either way — the fail-closed direction — but recording a failure
            // would freeze `last_run_at` and re-pay for the same window on
            // every tick.
            Err(failure) if failure.class == FailureClass::EmptyCompletion => String::new(),
            Err(failure) => return TaskOutcome::Failed(failure),
        };
        let batch_ids: Vec<&str> = batch.iter().map(|note| note.id.as_str()).collect();
        let ids = match parse_ready_ids(&text, &batch_ids) {
            Ok(ids) => ids,
            Err(message) => {
                return TaskOutcome::Failed(TaskFailure {
                    class: FailureClass::ParseFailed,
                    message,
                });
            }
        };
        match apply_surfaced(&self.db, &ids, at).await {
            Ok(0) => TaskOutcome::completed("no conditions satisfied".to_owned()),
            Ok(applied) => TaskOutcome::completed(format!("surfaced {applied} notes")),
            Err(error) => TaskOutcome::Failed(TaskFailure::host("apply surfaced notes", &error)),
        }
    }
}
