//! Process-local blocking registry plus durable snapshots for background jobs.
//!
//! `Jobs` owns the durable lifecycle boundary and the existing blocking registry;
//! shell and subagent execution retain process control and completion delivery.
//! Database writes are spawned after state locks are released, so synchronous
//! registry guards never cross an await.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;

use ox_db::Db;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::sync::watch;

/// Durable job status exposed by the experimental job API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Running,
    Completed,
    Error,
    Cancelled,
}

impl JobStatus {
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "running" => Self::Running,
            "completed" => Self::Completed,
            "error" => Self::Error,
            "cancelled" => Self::Cancelled,
            _ => return None,
        })
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Error => "error",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Filters accepted by the experimental job list endpoint.
#[derive(Debug, Clone, Default)]
pub struct JobFilter<'a> {
    pub session_id: Option<&'a str>,
    pub kind: Option<&'a str>,
    pub status: Option<JobStatus>,
    pub descendants: bool,
}

/// A durable job snapshot. Output is intentionally absent: shell captures stay
/// owned by `ShellSessions` and are not copied into the job table.
#[derive(Debug, Clone, PartialEq)]
pub struct JobSnapshot {
    pub id: String,
    pub session_id: String,
    pub kind: String,
    pub title: String,
    pub status: JobStatus,
    pub started: i64,
    pub completed: Option<i64>,
    pub metadata: Value,
    /// Owning session directory used to stamp ephemeral lifecycle frames.
    pub directory: Option<String>,
    pub generation: i64,
}

impl JobSnapshot {
    #[must_use]
    pub fn event_directory(&self) -> Option<&str> {
        self.directory.as_deref().or_else(|| {
            self.metadata
                .get("__ox_job_directory")
                .and_then(Value::as_str)
        })
    }

    /// Convert a durable snapshot to the public `Job.Info` wire object.
    #[must_use]
    pub fn to_info(&self) -> Option<Value> {
        let mut info = serde_json::Map::new();
        info.insert("id".to_owned(), Value::String(self.id.clone()));
        info.insert(
            "sessionID".to_owned(),
            Value::String(self.session_id.clone()),
        );
        info.insert("kind".to_owned(), Value::String(self.kind.clone()));
        info.insert(
            "status".to_owned(),
            Value::String(self.status.as_str().to_owned()),
        );
        if !self.title.is_empty() {
            info.insert("title".to_owned(), Value::String(self.title.clone()));
        }
        let mut time = serde_json::Map::new();
        time.insert("started".to_owned(), Value::from(self.started));
        if let Some(completed) = self.completed {
            time.insert("completed".to_owned(), Value::from(completed));
        }
        info.insert("time".to_owned(), Value::Object(time));

        let metadata = self.metadata.as_object()?;
        match self.kind.as_str() {
            "shell" => {
                insert_metadata_string(&mut info, metadata, "shellID")?;
                insert_metadata_string(&mut info, metadata, "command")?;
            }
            "subagent" => {
                insert_metadata_string(&mut info, metadata, "childSessionID")?;
                insert_metadata_string(&mut info, metadata, "agent")?;
                insert_metadata_string(&mut info, metadata, "description")?;
            }
            _ => return None,
        }
        Some(Value::Object(info))
    }
}

fn metadata_with_directory(metadata: Option<Value>, directory: Option<&str>) -> Value {
    let mut metadata = metadata.unwrap_or_else(|| Value::Object(serde_json::Map::new()));
    if let Some(directory) = directory
        && let Some(object) = metadata.as_object_mut()
    {
        object.insert(
            "__ox_job_directory".to_owned(),
            Value::String(directory.to_owned()),
        );
    }
    metadata
}

fn insert_metadata_string(
    info: &mut serde_json::Map<String, Value>,
    metadata: &serde_json::Map<String, Value>,
    key: &str,
) -> Option<()> {
    info.insert(
        key.to_owned(),
        Value::String(metadata.get(key)?.as_str()?.to_owned()),
    );
    Some(())
}

/// Handle returned when a running row is registered. The generation prevents a
/// late completion from settling a newer reuse of the same id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobGeneration {
    pub generation: i64,
}

/// Snapshot of one job moved to the background.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobInfo {
    pub id: String,
    pub kind: &'static str,
    pub title: String,
}

/// Shared registry of jobs that foreground tool calls are waiting on.
const MAX_RETAINED_TERMINAL_JOBS: usize = 4096;
const MAX_SESSION_PARENTS: usize = 4096;
const MAX_RETAINED_DATABASE_JOBS: usize = MAX_RETAINED_TERMINAL_JOBS;
/// Recorded on a `running` row that startup settled, so a reader learns why it
/// never finished.
const INTERRUPTED_BY_RESTART: &str = "interrupted by restart: no process owns this job";

pub struct Jobs {
    state: Mutex<State>,
    durable: Mutex<Option<Db>>,
    persistence: Mutex<Option<Persistence>>,
    persistence_error: Arc<Mutex<Option<String>>>,
    observer: Mutex<Option<JobObserver>>,
    persistence_owner: crate::contract::TaskOwner,
}

pub type JobObserver = Arc<dyn Fn(&JobSnapshot) + Send + Sync + 'static>;
/// Cancellation callback receiving `quiet` (`true` suppresses parent wakeup notices).
pub type CancelWithMode = Arc<dyn Fn(bool) -> bool + Send + Sync>;

struct Persistence {
    sender: mpsc::UnboundedSender<PersistCommand>,
}

enum PersistCommand {
    Upsert(Box<JobSnapshot>),
    Barrier(tokio::sync::oneshot::Sender<anyhow::Result<()>>),
}

impl Default for Jobs {
    fn default() -> Self {
        Self {
            state: Mutex::new(State::default()),
            durable: Mutex::new(None),
            persistence: Mutex::new(None),
            persistence_error: Arc::new(Mutex::new(None)),
            observer: Mutex::new(None),
            persistence_owner: crate::contract::TaskOwner::default(),
        }
    }
}

#[derive(Default)]
struct State {
    next_seq: u64,
    entries: HashMap<String, Entry>,
    durable: HashMap<String, JobSnapshot>,
    /// Session parent links used by the synchronous job-list snapshot filter.
    session_parents: HashMap<String, String>,
    cancel: HashMap<String, CancelWithMode>,
}

struct Entry {
    /// Registration order, so `background_all` reports jobs in creation order.
    seq: u64,
    kind: &'static str,
    title: String,
    /// Blocked session id → number of live guards for it.
    blocking: HashMap<String, usize>,
    backgrounded: watch::Sender<bool>,
}

impl Jobs {
    /// Attach the synchronous observer used for live job lifecycle frames.
    pub fn set_observer(&self, observer: Option<JobObserver>) {
        *self.observer.lock().unwrap_or_else(|p| p.into_inner()) = observer;
    }

    /// Attach the database used for durable snapshots. This does not perform I/O.
    pub fn attach_db(&self, db: Db) {
        *self.durable.lock().unwrap_or_else(|p| p.into_inner()) = Some(db.clone());
        let mut persistence = self.persistence.lock().unwrap_or_else(|p| p.into_inner());
        if persistence.is_some() {
            return;
        }
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let error_slot = self.persistence_error.clone();
        let registered = self.persistence_owner.spawn(async move {
            while let Some(command) = receiver.recv().await {
                match command {
                    PersistCommand::Upsert(snapshot) => {
                        if let Err(error) = persist_snapshot(&db, &snapshot).await {
                            *error_slot.lock().unwrap_or_else(|p| p.into_inner()) =
                                Some(error.to_string());
                        }
                    }
                    PersistCommand::Barrier(reply) => {
                        let result = error_slot
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .as_ref()
                            .map_or(Ok(()), |error| Err(anyhow::anyhow!(error.clone())));
                        let _ = reply.send(result);
                    }
                }
            }
        });
        if registered.is_ok() {
            *persistence = Some(Persistence { sender });
        } else {
            *self
                .persistence_error
                .lock()
                .unwrap_or_else(|p| p.into_inner()) =
                Some("job persistence task registration failed".to_owned());
        }
    }

    /// Record a session's persisted parent link for descendant filtering.
    pub fn record_session_parent(&self, session_id: &str, parent_id: Option<&str>) {
        let mut state = self.lock();
        if let Some(parent_id) = parent_id {
            state
                .session_parents
                .insert(session_id.to_owned(), parent_id.to_owned());
            trim_session_parents(&mut state.session_parents);
        } else {
            state.session_parents.remove(session_id);
        }
    }

    /// Load persisted session parent links used by descendant filtering.
    pub async fn load_session_parents(&self, db: &Db) -> anyhow::Result<()> {
        let conn = db.acquire().await?;
        let mut stmt = conn
            .prepare("SELECT id, parent_id FROM session_v2 WHERE parent_id IS NOT NULL")
            .await?;
        let mut rows = stmt.query(()).await?;
        let mut parents = Vec::new();
        while let Some(row) = rows.next().await? {
            parents.push((row.get::<String>(0)?, row.get::<String>(1)?));
        }
        let mut state = self.lock();
        state.session_parents.extend(parents);
        trim_session_parents(&mut state.session_parents);
        Ok(())
    }

    /// Register a running job in the durable snapshot and return its generation.
    pub fn record_running(
        &self,
        id: &str,
        session_id: &str,
        kind: &str,
        title: &str,
        metadata: Option<Value>,
    ) -> JobGeneration {
        self.record_running_at(id, session_id, kind, title, metadata, None)
    }

    pub fn record_running_at(
        &self,
        id: &str,
        session_id: &str,
        kind: &str,
        title: &str,
        metadata: Option<Value>,
        directory: Option<String>,
    ) -> JobGeneration {
        let state = self.lock();
        if let Some(job) = state.durable.get(id)
            && job.status != JobStatus::Running
            && job.metadata.get("execution_owned") == Some(&Value::Bool(true))
            && job.session_id == session_id
            && job.kind == kind
            && job.title == title
        {
            return JobGeneration {
                generation: job.generation,
            };
        }
        let generation = state.durable.get(id).map_or(0, |job| job.generation + 1);
        let snapshot =
            running_snapshot(id, session_id, kind, title, metadata, directory, generation);
        self.insert_running_locked(state, snapshot)
    }

    /// Register a running job without replacing a terminal row created by an
    /// execution callback that won the handoff race.
    pub fn register_running(
        &self,
        id: &str,
        session_id: &str,
        kind: &str,
        title: &str,
        metadata: Option<Value>,
    ) -> JobGeneration {
        self.register_running_at(id, session_id, kind, title, metadata, None)
    }

    pub fn register_running_at(
        &self,
        id: &str,
        session_id: &str,
        kind: &str,
        title: &str,
        metadata: Option<Value>,
        directory: Option<String>,
    ) -> JobGeneration {
        let state = self.lock();
        if let Some(job) = state.durable.get(id) {
            return JobGeneration {
                generation: job.generation,
            };
        }
        let snapshot = running_snapshot(id, session_id, kind, title, metadata, directory, 0);
        self.insert_running_locked(state, snapshot)
    }

    /// Ensure a completion callback has a durable row before settling it. This
    /// closes the process handoff race where a shell exits before its caller
    /// registers the row.
    pub fn ensure_running(
        &self,
        id: &str,
        session_id: &str,
        kind: &str,
        title: &str,
        metadata: Option<Value>,
    ) -> JobGeneration {
        self.ensure_running_at(id, session_id, kind, title, metadata, None)
    }

    pub fn ensure_running_at(
        &self,
        id: &str,
        session_id: &str,
        kind: &str,
        title: &str,
        metadata: Option<Value>,
        directory: Option<String>,
    ) -> JobGeneration {
        self.register_running_at(id, session_id, kind, title, metadata, directory)
    }

    fn insert_running_locked(
        &self,
        mut state: std::sync::MutexGuard<'_, State>,
        snapshot: JobSnapshot,
    ) -> JobGeneration {
        let generation = snapshot.generation;
        state.durable.insert(snapshot.id.clone(), snapshot.clone());
        trim_durable_jobs(&mut state.durable);
        drop(state);
        self.persist_upsert(&snapshot);
        self.observe(&snapshot);
        JobGeneration { generation }
    }

    /// Settle a row only when its generation is still current.
    pub fn complete(&self, id: &str, generation: i64, status: JobStatus, error: Option<&str>) {
        self.complete_with_quiet(id, generation, status, error, false);
    }

    /// Settle a row only when its generation is still current, recording
    /// `metadata.quiet = true` when settled silently so startup backfill skips
    /// replaying a notice that was suppressed.
    pub fn complete_with_quiet(
        &self,
        id: &str,
        generation: i64,
        status: JobStatus,
        error: Option<&str>,
        quiet: bool,
    ) {
        let mut state = self.lock();
        let Some(job) = state.durable.get_mut(id) else {
            return;
        };
        if job.generation != generation || job.status != JobStatus::Running {
            return;
        }
        job.status = status;
        job.completed = Some(chrono_millis());
        if let Some(object) = job.metadata.as_object_mut() {
            if let Some(error) = error {
                object.insert("error".to_owned(), Value::String(error.to_owned()));
            }
            if quiet {
                object.insert("quiet".to_owned(), Value::Bool(true));
            }
        }
        let snapshot = job.clone();
        state.cancel.remove(id);
        drop(state);
        self.persist_upsert(&snapshot);
        self.observe(&snapshot);
    }

    /// Settle the current generation, used by completion sinks that only carry
    /// the job id across the asynchronous process boundary, and by a settled
    /// subagent round reclaiming the shells it silenced.
    pub fn complete_current(&self, id: &str, status: JobStatus, error: Option<&str>) {
        let generation = self
            .lock()
            .durable
            .get(id)
            .filter(|job| job.status == JobStatus::Running)
            .map(|job| job.generation);
        if let Some(generation) = generation {
            self.complete(id, generation, status, error);
        }
    }

    /// Stop durable persistence after its queued snapshots have drained.
    ///
    /// Dropping the sender first lets the owned worker consume every queued
    /// command before [`TaskOwner::seal_and_join`] observes its completion.
    pub async fn shutdown(&self) -> anyhow::Result<()> {
        self.persistence
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        self.persistence_owner.seal_and_join().await
    }

    /// Ensure all queued durable snapshots have been committed to SQLite.
    ///
    /// No-op when no database persistence worker is attached.
    pub async fn flush(&self) -> anyhow::Result<()> {
        let persistence = self
            .persistence
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|p| p.sender.clone());
        if let Some(sender) = persistence {
            let (reply, result) = tokio::sync::oneshot::channel();
            sender
                .send(PersistCommand::Barrier(reply))
                .map_err(|_| anyhow::anyhow!("job persistence task stopped"))?;
            result
                .await
                .map_err(|_| anyhow::anyhow!("job persistence barrier stopped"))??;
        }
        Ok(())
    }

    /// Flush queued durable writes and refresh the process-local mirror from
    /// the database. API reads use this boundary so an in-memory snapshot can
    /// never outrun (or contradict) the authoritative job table.
    pub async fn durable_snapshot(
        &self,
        filter: JobFilter<'_>,
    ) -> anyhow::Result<Vec<JobSnapshot>> {
        let db = self
            .durable
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .ok_or_else(|| anyhow::anyhow!("durable job database is not attached"))?;
        self.flush().await?;
        let loaded = load_rows(&db).await?;
        let mut state = self.lock();
        state
            .durable
            .extend(loaded.into_iter().map(|job| (job.id.clone(), job)));
        trim_durable_jobs(&mut state.durable);
        if let Some(error) = self
            .persistence_error
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            return Err(anyhow::anyhow!(error));
        }
        Ok(filter_snapshots(&state, filter))
    }

    /// Attach the process-specific cancellation action without exposing its
    /// execution map to HTTP callers.
    pub fn register_cancel(&self, id: &str, cancel: Arc<dyn Fn() -> bool + Send + Sync>) {
        self.register_cancel_with_mode(id, Arc::new(move |_quiet| cancel()));
    }

    /// Attach a mode-aware cancellation action receiving `quiet`.
    pub fn register_cancel_with_mode(&self, id: &str, cancel: CancelWithMode) {
        self.lock().cancel.insert(id.to_owned(), cancel);
    }

    /// Request cancellation of a currently running job (`quiet = false`). The
    /// callback is called after releasing the registry lock; terminal
    /// settlement remains owned by the shell/subagent lifecycle.
    pub fn cancel(&self, id: &str) -> bool {
        self.cancel_with_mode(id, false)
    }

    /// Request silent cancellation of a currently running job (`quiet = true`).
    /// The callback is invoked after releasing the registry lock.
    pub fn cancel_quiet(&self, id: &str) -> bool {
        self.cancel_with_mode(id, true)
    }

    fn cancel_with_mode(&self, id: &str, quiet: bool) -> bool {
        let action = {
            let state = self.lock();
            if state
                .durable
                .get(id)
                .is_none_or(|job| job.status != JobStatus::Running)
            {
                return false;
            }
            state.cancel.get(id).cloned()
        };
        action.is_some_and(|action| action(quiet))
    }

    /// Return the known ancestor chain for `session_id`, direct parent first,
    /// terminating cleanly if `session_parents` contains a cycle.
    #[must_use]
    pub(crate) fn ancestors(&self, session_id: &str) -> Vec<String> {
        let state = self.lock();
        let mut chain: Vec<String> = Vec::new();
        let mut visited: HashSet<&str> = HashSet::new();
        visited.insert(session_id);
        let mut current = session_id;
        while let Some(parent) = state.session_parents.get(current) {
            if !visited.insert(parent.as_str()) {
                break;
            }
            chain.push(parent.clone());
            current = parent.as_str();
        }
        chain
    }

    /// Return every known session id recorded in `session_parents` that
    /// descends from `ancestor`.
    #[must_use]
    pub(crate) fn descendant_sessions(&self, ancestor: &str) -> HashSet<String> {
        let state = self.lock();
        state
            .session_parents
            .keys()
            .filter(|session_id| is_descendant(&state.session_parents, session_id, ancestor))
            .cloned()
            .collect()
    }

    /// Return a bounded, process-local snapshot. Durable recovery is loaded by
    /// `load`; this method never exposes private execution maps or output.
    pub fn snapshot(&self, filter: JobFilter<'_>) -> Vec<JobSnapshot> {
        let state = self.lock();
        filter_snapshots(&state, filter)
    }

    /// Load durable rows on startup, settling the rows that still claim to run.
    ///
    /// No process owns a `running` row here: this runs once while the server is
    /// assembled, before any tool dispatches, so the process that wrote such a
    /// row is gone (a crash, a `kill -9`, or a `cancel` that could only fire a
    /// callback registered by that process). Left alone the row stays `running`
    /// forever and reports work nothing can finish, so it is settled as
    /// cancelled with the reason recorded in `metadata.error`, and written back
    /// through the same upsert `complete` uses. A failed write is only warned
    /// about: the row is settled in memory and the next start settles it again.
    pub async fn load(&self, db: &Db) -> anyhow::Result<()> {
        let loaded = load_rows(db).await?;
        let settled = {
            let mut state = self.lock();
            let mut settled: Vec<JobSnapshot> = Vec::new();
            for job in loaded {
                let job = if job.status == JobStatus::Running {
                    let job = interrupted(job);
                    settled.push(job.clone());
                    job
                } else {
                    job
                };
                state.durable.insert(job.id.clone(), job);
            }
            trim_durable_jobs(&mut state.durable);
            settled
        };
        for job in &settled {
            if let Err(error) = persist_snapshot(db, job).await {
                tracing::warn!(job_id = %job.id, %error, "unable to settle an interrupted job row");
            }
        }
        Ok(())
    }

    fn persist_upsert(&self, snapshot: &JobSnapshot) {
        let sender = self
            .persistence
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|p| p.sender.clone());
        let Some(sender) = sender else {
            return;
        };
        if sender
            .send(PersistCommand::Upsert(Box::new(snapshot.clone())))
            .is_err()
        {
            *self
                .persistence_error
                .lock()
                .unwrap_or_else(|p| p.into_inner()) =
                Some("job persistence task stopped".to_owned());
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Publish the durable rows recovered during startup after an observer is installed.
    pub fn observe_loaded(&self) {
        let snapshots: Vec<JobSnapshot> = self.lock().durable.values().cloned().collect();
        for snapshot in snapshots {
            self.observe(&snapshot);
        }
    }

    fn observe(&self, snapshot: &JobSnapshot) {
        let observer = self
            .observer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(observer) = observer {
            observer(snapshot);
        }
    }

    /// Register `session_id` as blocked on job `id`. Creates the entry when
    /// missing; an existing entry that is not backgrounded gains one more
    /// blocking reference for that session. Dropping the guard releases it.
    pub fn block(
        self: &Arc<Self>,
        id: &str,
        kind: &'static str,
        title: &str,
        session_id: &str,
    ) -> BlockGuard {
        let mut state = self.lock();
        if !state.entries.contains_key(id) {
            let seq = state.next_seq;
            state.next_seq += 1;
            state.entries.insert(
                id.to_owned(),
                Entry {
                    seq,
                    kind,
                    title: title.to_owned(),
                    blocking: HashMap::new(),
                    backgrounded: watch::Sender::new(false),
                },
            );
        }
        let entry = state
            .entries
            .get_mut(id)
            .expect("entry was inserted or found under the same lock");
        // A guard on an already-backgrounded entry holds no blocking
        // reference: its wait resolves at once and its drop releases nothing.
        let counted = !*entry.backgrounded.borrow();
        if counted {
            *entry.blocking.entry(session_id.to_owned()).or_insert(0) += 1;
        }
        let seq = entry.seq;
        let backgrounded = entry.backgrounded.subscribe();
        drop(state);
        BlockGuard {
            jobs: Arc::clone(self),
            id: id.to_owned(),
            session_id: session_id.to_owned(),
            seq,
            counted,
            backgrounded,
        }
    }

    /// Upstream `backgroundAll`: every entry blocking `session_id` that is not
    /// yet backgrounded becomes backgrounded (its blocking map is cleared) and
    /// its waiters are woken. Returns those jobs in registration order; a
    /// second call returns nothing.
    pub fn background_all(&self, session_id: &str) -> Vec<JobInfo> {
        let mut state = self.lock();
        let mut moved: Vec<(u64, JobInfo)> = Vec::new();
        for (id, entry) in &mut state.entries {
            if *entry.backgrounded.borrow() || !entry.blocking.contains_key(session_id) {
                continue;
            }
            entry.blocking.clear();
            entry.backgrounded.send_replace(true);
            moved.push((
                entry.seq,
                JobInfo {
                    id: id.clone(),
                    kind: entry.kind,
                    title: entry.title.clone(),
                },
            ));
        }
        moved.sort_by_key(|(seq, _)| *seq);
        moved.into_iter().map(|(_, info)| info).collect()
    }

    /// Release one guard's registration. Only the entry generation the guard
    /// was made on is touched, so a stale guard never releases a newer entry
    /// that reuses the same id.
    fn release(&self, guard: &BlockGuard) {
        let mut state = self.lock();
        let Some(entry) = state.entries.get_mut(&guard.id) else {
            return;
        };
        if entry.seq != guard.seq {
            return;
        }
        if guard.counted
            && let Some(count) = entry.blocking.get_mut(&guard.session_id)
        {
            *count = count.saturating_sub(1);
            if *count == 0 {
                entry.blocking.remove(&guard.session_id);
            }
        }
        if entry.blocking.is_empty() {
            state.entries.remove(&guard.id);
        }
    }
}

fn running_snapshot(
    id: &str,
    session_id: &str,
    kind: &str,
    title: &str,
    metadata: Option<Value>,
    directory: Option<String>,
    generation: i64,
) -> JobSnapshot {
    JobSnapshot {
        id: id.to_owned(),
        session_id: session_id.to_owned(),
        kind: kind.to_owned(),
        title: title.to_owned(),
        status: JobStatus::Running,
        started: chrono_millis(),
        completed: None,
        metadata: metadata_with_directory(metadata, directory.as_deref()),
        directory,
        generation,
    }
}

fn chrono_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as i64)
}

async fn load_rows(db: &Db) -> anyhow::Result<Vec<JobSnapshot>> {
    let conn = db.acquire().await?;
    let mut running = conn
        .prepare("SELECT id, session_id, kind, title, status, started, completed, metadata, generation FROM job WHERE status = 'running' ORDER BY started")
        .await?;
    let mut loaded = decode_rows(&mut running.query(()).await?).await?;
    let mut terminal = conn
        .prepare("SELECT id, session_id, kind, title, status, started, completed, metadata, generation FROM job WHERE status <> 'running' ORDER BY started DESC LIMIT ?1")
        .await?;
    loaded.extend(
        decode_rows(&mut terminal.query((MAX_RETAINED_TERMINAL_JOBS as i64,)).await?).await?,
    );
    Ok(loaded)
}

async fn decode_rows(rows: &mut ox_db::turso::Rows) -> anyhow::Result<Vec<JobSnapshot>> {
    let mut loaded = Vec::new();
    while let Some(row) = rows.next().await? {
        let status = JobStatus::parse(&row.get::<String>(4)?).unwrap_or(JobStatus::Running);
        loaded.push(JobSnapshot {
            id: row.get(0)?,
            session_id: row.get(1)?,
            kind: row.get(2)?,
            title: row.get(3)?,
            status,
            started: row.get(5)?,
            completed: row.get(6)?,
            metadata: serde_json::from_str(&row.get::<String>(7)?)
                .unwrap_or(Value::Object(serde_json::Map::new())),
            directory: None,
            generation: row.get(8)?,
        });
    }
    Ok(loaded)
}

/// Settle a `running` row recovered by [`Jobs::load`]: the process that owned it
/// is gone, so nothing can finish it. Cancelled rather than failed — the work was
/// interrupted, and a round stopped with its subagent is settled the same way.
fn interrupted(mut job: JobSnapshot) -> JobSnapshot {
    job.status = JobStatus::Cancelled;
    job.completed = Some(chrono_millis());
    if let Some(object) = job.metadata.as_object_mut() {
        object.insert(
            "error".to_owned(),
            Value::String(INTERRUPTED_BY_RESTART.to_owned()),
        );
    }
    job
}

fn filter_snapshots(state: &State, filter: JobFilter<'_>) -> Vec<JobSnapshot> {
    let mut snapshots: Vec<JobSnapshot> = state
        .durable
        .values()
        .filter(|job| job.kind == "shell" || job.kind == "subagent")
        .filter(|job| filter.kind.is_none_or(|kind| job.kind == kind))
        .filter(|job| filter.status.is_none_or(|status| job.status == status))
        .filter(|job| {
            filter.session_id.is_none_or(|session| {
                job.session_id == session
                    || filter.descendants
                        && is_descendant(&state.session_parents, &job.session_id, session)
            })
        })
        .cloned()
        .collect();
    snapshots.sort_by_key(|job| job.started);
    snapshots
}

async fn persist_snapshot(db: &Db, snapshot: &JobSnapshot) -> anyhow::Result<()> {
    let metadata = snapshot.metadata.to_string();
    let params = (
        snapshot.id.as_str(),
        snapshot.session_id.as_str(),
        snapshot.kind.as_str(),
        snapshot.title.as_str(),
        snapshot.status.as_str(),
        snapshot.started,
        snapshot.completed,
        metadata.as_str(),
        snapshot.generation,
    );
    let conn = db.acquire_write().await?;
    conn.execute("INSERT INTO job (id, session_id, kind, title, status, started, completed, metadata, generation) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) ON CONFLICT(id) DO UPDATE SET session_id=excluded.session_id, kind=excluded.kind, title=excluded.title, status=excluded.status, started=excluded.started, completed=excluded.completed, metadata=excluded.metadata, generation=excluded.generation WHERE excluded.generation > job.generation OR (excluded.generation = job.generation AND job.status = 'running' AND excluded.status <> 'running')", params).await?;
    conn.execute(
        "DELETE FROM job WHERE status <> 'running' AND id NOT IN (SELECT id FROM job WHERE status <> 'running' ORDER BY started DESC LIMIT ?1)",
        (MAX_RETAINED_DATABASE_JOBS as i64,),
    )
    .await?;
    Ok(())
}

fn trim_durable_jobs(jobs: &mut HashMap<String, JobSnapshot>) {
    while jobs.len() > MAX_RETAINED_TERMINAL_JOBS {
        let Some(id) = jobs
            .iter()
            .filter(|(_, job)| job.status != JobStatus::Running)
            .min_by_key(|(_, job)| job.completed.unwrap_or(job.started))
            .map(|(id, _)| id.clone())
        else {
            break;
        };
        jobs.remove(&id);
    }
}

fn trim_session_parents(parents: &mut HashMap<String, String>) {
    while parents.len() > MAX_SESSION_PARENTS {
        let Some(id) = parents.keys().next().cloned() else {
            break;
        };
        parents.remove(&id);
    }
}
fn is_descendant(parents: &HashMap<String, String>, session_id: &str, ancestor: &str) -> bool {
    let (mut current, mut visited) = (session_id, HashSet::new());
    while session_id != ancestor
        && let Some(parent) = parents.get(current)
        && visited.insert(current)
    {
        if parent == ancestor {
            return true;
        }
        current = parent;
    }
    false
}

/// A session's registration as blocked on one job; dropping it releases the
/// registration.
#[must_use = "dropping the guard releases the blocking registration at once"]
pub struct BlockGuard {
    jobs: Arc<Jobs>,
    id: String,
    session_id: String,
    /// The entry generation this guard belongs to.
    seq: u64,
    /// Whether this guard holds a blocking reference on that entry.
    counted: bool,
    backgrounded: watch::Receiver<bool>,
}

impl BlockGuard {
    /// Resolves once the job is backgrounded, including when that happened
    /// before this call. Never resolves for a job that was not backgrounded.
    pub async fn backgrounded(&self) {
        let mut receiver = self.backgrounded.clone();
        // `wait_for` checks the current value before waiting, so an earlier
        // backgrounding is never missed. A closed channel resolves only if the
        // last value says backgrounded; otherwise fail closed and keep waiting.
        if receiver
            .wait_for(|backgrounded| *backgrounded)
            .await
            .is_err()
            && !*receiver.borrow()
        {
            std::future::pending::<()>().await;
        }
    }
}

impl Drop for BlockGuard {
    fn drop(&mut self) {
        self.jobs.release(self);
    }
}

#[cfg(test)]
mod tests;
