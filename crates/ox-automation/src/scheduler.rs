//! Tokio scheduling loop, run dispatch and completion guards.
//!
//! A tick reads due row ids, applies the pure [`due_decision`] to each row and
//! dispatches at most four actions concurrently. Every write is guarded by the
//! lease and by the run ticket issued by [`AutomationStore::claim`].

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use futures_util::stream::{self, StreamExt};
use ox_db::Db;
use serde_json::Value;

use crate::decision::{
    Decision, DueInput, RunOutcome, SettleInput, TriggerKind, due_decision, next_due,
    schedule_finished, settle,
};
use crate::lease::Lease;
use crate::running::RunningBook;
use crate::store::{AutomationStore, Completion, FinishResult, is_invalid_row};
use crate::types::{Info, Outcome, Status, Trigger};

/// An action handed to the caller with the ticket that authorises its result.
#[derive(Debug)]
pub struct ClaimedRun {
    pub info: Info,
    pub late: bool,
    /// Scheduler lease fence for this run; manual claims carry `None`.
    pub fence: Option<String>,
}

/// What an executor reports back. `terminal` marks a run that ended the
/// automation (a code program returned `done`, or a one-shot `at` trigger).
/// `cancelled` is only set before the action starts, e.g. when shutdown or
/// disable wins the race after claiming; it settles as a diagnostic.
#[derive(Debug)]
pub struct RunResult {
    pub success: bool,
    pub output: Option<String>,
    pub state: Option<Value>,
    pub terminal: bool,
    pub cancelled: bool,
}

impl RunResult {
    #[must_use]
    pub fn success(output: Option<String>) -> Self {
        Self {
            success: true,
            output,
            state: None,
            terminal: false,
            cancelled: false,
        }
    }

    #[must_use]
    pub fn failed(output: Option<String>) -> Self {
        Self {
            success: false,
            output,
            state: None,
            terminal: false,
            cancelled: false,
        }
    }

    #[must_use]
    pub fn cancelled(output: Option<String>) -> Self {
        Self {
            success: false,
            output,
            state: None,
            terminal: false,
            cancelled: true,
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct TickReport {
    pub lease_held: bool,
    pub fired: usize,
    pub missed: usize,
    pub expired: usize,
    /// Claim lost to another tick or writer.
    pub not_claimed: usize,
    /// Due id skipped before claiming because the caller's guard holds it.
    pub already_running: usize,
    /// Row vanished between listing and reading.
    pub missing: usize,
    /// Number of due rows rejected as malformed persisted data.
    pub invalid: usize,
    /// Settlement rejected by the ticket/state guard.
    pub stale_finish: usize,
    /// Pre-dispatch cancellations recorded as skipped diagnostics.
    pub cancelled: usize,
}

/// Injected clock: the decision path never calls `SystemTime::now` directly.
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> i64;
}

/// Wall-clock source used by the production loop.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        jiff::Timestamp::now().as_millisecond()
    }
}

/// Loop deadlines. The heartbeat must stay well below the lease TTL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedulerConfig {
    pub ttl: Duration,
    pub heartbeat: Duration,
    pub poll: Duration,
    pub concurrency: usize,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl SchedulerConfig {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            ttl: Duration::from_secs(15),
            heartbeat: Duration::from_secs(5),
            poll: Duration::from_secs(1),
            concurrency: 4,
        }
    }
}

/// Pre-claim predicate: returns `false` when the id is already held/running.
pub type ClaimGuard = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Scheduler bound to one database, one store and one held lease.
pub struct Scheduler<'a> {
    db: &'a Db,
    store: AutomationStore<'a>,
    lease: Lease<'a>,
    config: SchedulerConfig,
    enabled: bool,
    claim_guard: Option<ClaimGuard>,
    running: Option<Arc<RunningBook>>,
}

impl<'a> Scheduler<'a> {
    #[must_use]
    pub const fn new(db: &'a Db, store: AutomationStore<'a>, lease: Lease<'a>) -> Self {
        Self {
            db,
            store,
            lease,
            config: SchedulerConfig::new(),
            enabled: true,
            claim_guard: None,
            running: None,
        }
    }

    /// Check whether a due id may be claimed. Returning `false` skips the id
    /// without touching its ticket or schedule, so in-flight manual runs keep
    /// their claim; prefer [`Self::with_running_book`] to hold the exclusion
    /// continuously from pre-claim through settlement.
    #[must_use]
    pub fn with_claim_guard(mut self, guard: ClaimGuard) -> Self {
        self.claim_guard = Some(guard);
        self
    }

    /// Share the process-local running book so each due id acquires its
    /// [`crate::running::RunningGuard`] before claiming or settling in the
    /// store and holds it until settlement finishes.
    #[must_use]
    pub fn with_running_book(mut self, running: Arc<RunningBook>) -> Self {
        self.running = Some(running);
        self
    }

    #[must_use]
    pub const fn with_config(mut self, config: SchedulerConfig) -> Self {
        self.config = config;
        self
    }

    /// The config gate can be flipped on reload; disabled never dispatches.
    #[must_use]
    pub const fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// Process every currently due row once. The legacy info-only callback is
    /// retained for callers that do not need the late marker.
    pub async fn tick<C, F, Fut>(&self, clock: &C, handler: F) -> Result<TickReport>
    where
        C: Clock,
        F: Fn(&Info) -> Fut,
        Fut: Future<Output = Result<RunResult>> + 'static,
    {
        self.tick_claimed(clock, |run: Arc<ClaimedRun>| handler(&run.info))
            .await
    }

    /// Process every currently due row once using the claimed run context.
    /// The handler receives a cheap shared handle; settlement retains its own
    /// handle until the completion guard has finished. The clock is read at
    /// entry for the due decisions, again for each heartbeat and again for
    /// each completion: no settlement derives its instant from the tick start.
    pub async fn tick_claimed<C, F, Fut>(&self, clock: &C, handler: F) -> Result<TickReport>
    where
        C: Clock,
        F: Fn(Arc<ClaimedRun>) -> Fut,
        Fut: Future<Output = Result<RunResult>> + 'static,
    {
        let now_ms = clock.now_ms();
        let mut report = TickReport {
            lease_held: self.lease.valid(now_ms),
            ..TickReport::default()
        };
        if !report.lease_held || !self.enabled {
            return Ok(report);
        }

        let conn = self.db.acquire().await?;
        let mut stmt = conn
            .prepare(
                "SELECT id, retry_at FROM automation
                 WHERE status = 'active'
                   AND ((next_due_at IS NOT NULL AND next_due_at <= ?1)
                     OR (expires_at IS NOT NULL AND expires_at <= ?1))
                 ORDER BY COALESCE(next_due_at, expires_at), id LIMIT 64",
            )
            .await?;
        let mut cursor = stmt.query([now_ms]).await?;
        let mut candidates = Vec::new();
        while let Some(row) = cursor.next().await? {
            candidates.push((row.get::<String>(0)?, row.get::<Option<i64>>(1)?));
        }
        drop(cursor);
        drop(stmt);
        drop(conn);

        let mut claims = Vec::new();
        for (id, retry_at) in candidates {
            let Some(info) = (match self.store.get(&id).await {
                Ok(info) => info,
                Err(error) if is_invalid_row(&error) => {
                    report.invalid += 1;
                    tracing::warn!(automation_id = %id, error = %error, "skipping invalid automation row");
                    continue;
                }
                Err(error) => return Err(error),
            }) else {
                report.missing += 1;
                continue;
            };
            let decision = due_decision(&DueInput {
                now_ms,
                kind: TriggerKind::of(&info.trigger),
                status: info.status,
                enabled: self.enabled,
                next_due_at: info.next_due_at,
                expires_at: info.expires_at,
                retry_at,
            });
            if matches!(decision, Decision::Skip) {
                continue;
            }
            if let Some(guard) = &self.claim_guard
                && !guard(id.as_str())
            {
                report.already_running += 1;
                continue;
            }
            let running_guard = if let Some(running) = &self.running {
                let Some(guard) = running.try_begin(&info.id) else {
                    report.already_running += 1;
                    continue;
                };
                Some(guard)
            } else {
                None
            };
            match decision {
                Decision::Skip => {}
                Decision::Expire => {
                    // Expiry settles through the same active+ticket guard as a
                    // run, so a concurrent edit or completion wins cleanly.
                    let completion = Completion {
                        id: &info.id,
                        run_count: info.run_count,
                        status: Status::Done,
                        next_due_at: None,
                        retry_at: None,
                        outcome: Outcome::Expired,
                        output: None,
                        state: None,
                        now_ms,
                        count_failure: false,
                        fence: Some(self.lease.token()),
                        trigger: &info.trigger,
                        state_snapshot: info.state.as_ref(),
                        expires_snapshot: info.expires_at,
                    };
                    match self
                        .store
                        .finish_fenced(&completion, self.lease.name())
                        .await?
                    {
                        FinishResult::Applied => report.expired += 1,
                        FinishResult::MissingTicket => report.stale_finish += 1,
                    }
                    drop(running_guard);
                }
                Decision::Missed => {
                    let at = matches!(info.trigger, Trigger::At { .. });
                    let (status, next_due_at) = if at {
                        (Status::Done, None)
                    } else {
                        (Status::Active, next_due(&info, now_ms)?)
                    };
                    let completion = Completion {
                        id: &info.id,
                        run_count: info.run_count,
                        status,
                        next_due_at,
                        retry_at: None,
                        outcome: Outcome::Skipped,
                        output: None,
                        state: None,
                        now_ms,
                        count_failure: false,
                        fence: Some(self.lease.token()),
                        trigger: &info.trigger,
                        state_snapshot: info.state.as_ref(),
                        expires_snapshot: info.expires_at,
                    };
                    match self
                        .store
                        .finish_fenced(&completion, self.lease.name())
                        .await?
                    {
                        FinishResult::Applied => report.missed += 1,
                        FinishResult::MissingTicket => report.stale_finish += 1,
                    }
                    drop(running_guard);
                }
                Decision::Fire { late } => {
                    if let Some(claimed) = self
                        .store
                        .claim_due(
                            &id,
                            now_ms,
                            info.run_count,
                            self.lease.name(),
                            self.lease.token(),
                        )
                        .await?
                    {
                        claims.push((
                            Arc::new(ClaimedRun {
                                info: claimed,
                                late,
                                fence: Some(self.lease.token().to_owned()),
                            }),
                            running_guard,
                        ));
                    } else {
                        drop(running_guard);
                        report.not_claimed += 1;
                    }
                }
            }
        }

        if claims.is_empty() {
            return Ok(report);
        }

        let mut aborts = Vec::with_capacity(claims.len());
        let mut futures = Vec::with_capacity(claims.len());
        for (run, running_guard) in claims {
            let future = handler(Arc::clone(&run));
            let (future, abort) = futures_util::future::abortable(future);
            aborts.push(abort);
            futures.push(async move { (run, running_guard, future.await) });
        }
        let mut in_flight = stream::iter(futures).buffer_unordered(self.config.concurrency);
        let heartbeat = tokio::time::sleep(self.config.heartbeat);
        tokio::pin!(heartbeat);
        loop {
            tokio::select! {
                next = in_flight.next() => {
                    let Some((run, running_guard, outcome)) = next else { break; };
                    // An aborted handler produced no result; never settle it.
                    let Ok(result) = outcome else {
                        drop(running_guard);
                        continue;
                    };
                    let result = result?;
                    let cancelled = result.cancelled;
                    let applied = self.complete(clock, &run, result).await?;
                    drop(running_guard);
                    if applied {
                        if cancelled {
                            report.cancelled += 1;
                        } else {
                            report.fired += 1;
                        }
                    } else {
                        report.stale_finish += 1;
                    }
                }
                _ = &mut heartbeat => {
                    if !self.heartbeat(clock).await? {
                        for abort in &aborts {
                            abort.abort();
                        }
                        bail!("scheduler lease lost while handlers were running");
                    }
                    heartbeat.as_mut().reset(
                        tokio::time::Instant::now() + self.config.heartbeat,
                    );
                }
            }
        }
        Ok(report)
    }

    /// Renew using a freshly read clock. A rejected CAS leaves the local lease
    /// invalid, so callers must stop acting on it.
    async fn heartbeat<C: Clock>(&self, clock: &C) -> Result<bool> {
        self.lease
            .renew(clock.now_ms(), i64::try_from(self.config.ttl.as_millis())?)
            .await
    }

    /// Settle a claimed run. Both the lease and the issued ticket are checked:
    /// a late callback from an older run, or from a lost lease, writes nothing.
    pub async fn complete<C: Clock>(
        &self,
        clock: &C,
        run: &ClaimedRun,
        result: RunResult,
    ) -> Result<bool> {
        let now_ms = clock.now_ms();
        if !self.lease.valid(now_ms) {
            return Ok(false);
        }
        let conn = self.db.acquire().await?;
        let mut stmt = conn
            .prepare("SELECT failures FROM automation WHERE id = ?1")
            .await?;
        let failures = match ox_db::optional(&mut stmt, [run.info.id.as_str()]).await? {
            Some(row) => row.get::<i64>(0)?,
            None => 0,
        };
        drop(stmt);
        drop(conn);
        let failures = u32::try_from(failures.max(0))?;

        let outcome = if result.success {
            RunOutcome::Succeeded
        } else {
            RunOutcome::Failed
        };
        let one_shot = matches!(run.info.trigger, Trigger::At { .. }) || result.terminal;
        let completion = if result.cancelled {
            // Pre-dispatch cancellation did not run the action: record the
            // diagnostic and leave the pending slot for the next tick.
            Completion {
                id: &run.info.id,
                run_count: run.info.run_count,
                status: Status::Active,
                next_due_at: run.info.next_due_at,
                retry_at: None,
                outcome: Outcome::Skipped,
                output: result.output,
                state: None,
                now_ms,
                count_failure: false,
                trigger: &run.info.trigger,
                state_snapshot: run.info.state.as_ref(),
                expires_snapshot: run.info.expires_at,
                fence: run.fence.as_deref(),
            }
        } else {
            let next_due_at = if result.success {
                if one_shot {
                    None
                } else {
                    next_due(&run.info, now_ms)?
                }
            } else if one_shot {
                None
            } else {
                run.info.next_due_at
            };
            let finished_schedule = result.success
                && !one_shot
                && schedule_finished(&run.info.trigger, run.info.expires_at, next_due_at);
            let settled = settle(&SettleInput {
                now_ms,
                outcome,
                failures,
                next_due_at,
                one_shot: one_shot || finished_schedule,
                late: run.late,
            });
            Completion {
                id: &run.info.id,
                run_count: run.info.run_count,
                status: settled.status,
                next_due_at: settled.next_due_at,
                retry_at: settled.retry_at,
                outcome: settled.outcome,
                output: result.output,
                state: result.state,
                now_ms,
                count_failure: !result.success,
                trigger: &run.info.trigger,
                state_snapshot: run.info.state.as_ref(),
                expires_snapshot: run.info.expires_at,
                fence: run.fence.as_deref(),
            }
        };
        let settled = if run.fence.is_some() {
            self.store
                .finish_fenced(&completion, self.lease.name())
                .await?
        } else {
            self.store.finish(&completion).await?
        };
        Ok(settled == FinishResult::Applied)
    }

    /// Production loop: renew the lease while idle, tick, then wait for the
    /// next poll or shutdown. A failed renewal returns immediately; no action
    /// runs after the lease is lost. Ticks renew concurrently with handlers.
    pub async fn serve<C, F, Fut>(
        self,
        clock: C,
        handler: F,
        shutdown: impl Future<Output = ()>,
    ) -> Result<()>
    where
        C: Clock,
        F: Fn(&Info) -> Fut,
        Fut: Future<Output = Result<RunResult>> + 'static,
    {
        self.serve_claimed(clock, |run: Arc<ClaimedRun>| handler(&run.info), shutdown)
            .await
    }

    /// Production loop using the claimed run context.
    pub async fn serve_claimed<C, F, Fut>(
        self,
        clock: C,
        handler: F,
        shutdown: impl Future<Output = ()>,
    ) -> Result<()>
    where
        C: Clock,
        F: Fn(Arc<ClaimedRun>) -> Fut,
        Fut: Future<Output = Result<RunResult>> + 'static,
    {
        let mut shutdown = std::pin::pin!(shutdown);
        let mut last_renew = i64::MIN;
        loop {
            let now = clock.now_ms();
            if !self.lease.valid(now) {
                bail!("scheduler lease expired before renewal");
            }
            if now.saturating_sub(last_renew) >= i64::try_from(self.config.heartbeat.as_millis())? {
                if !self.heartbeat(&clock).await? {
                    bail!("scheduler lease lost during heartbeat");
                }
                last_renew = now;
            }
            tokio::select! {
                _ = &mut shutdown => {
                    self.lease.release().await?;
                    return Ok(());
                }
                _ = tokio::time::sleep(self.config.poll) => {}
            }
            self.tick_claimed(&clock, &handler).await?;
        }
    }
}
