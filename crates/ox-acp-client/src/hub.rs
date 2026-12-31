//! Process-level ACP provider pool ([`AcpHub`]).
//!
//! Manages stdio child processes for every `[providers.<name>]` entry with
//! `protocol = "acp"`, handles stderr log forwarding so agent logs never
//! corrupt stdout JSON-RPC frames, supports `shared` and `per_session`
//! subprocess policies, and implements [`ox_llm::model_catalog::ModelDiscovery`]
//! so `ModelCatalog` can discover models from ACP agents automatically.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use dashmap::DashMap;
use ox_llm::config::{AcpProcessMode, AcpProviderConfig};
use ox_llm::model_catalog::{ModelDiscovery, ModelDiscoveryFuture, ModelEntry};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::task::JoinHandle;

use crate::connection::{
    AcpConnection, AcpError, DiscoveredConfig, PermissionHandler, discover_from_session_options,
};

/// Backoff cap between repeated spawn failures.
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Shared handle to all configured ACP provider runtimes.
///
/// Cheap to clone; call [`Self::shutdown`] to stop and reap all managed
/// subprocesses and their stderr forwarding tasks (`kill_on_drop(true)` acts as
/// a synchronous fallback if the last clone is dropped directly).
#[derive(Clone)]
pub struct AcpHub {
    inner: Arc<HubInner>,
}

struct HubInner {
    default_cwd: PathBuf,
    configs: BTreeMap<String, AcpProviderConfig>,
    permission_handler: Option<Arc<dyn PermissionHandler>>,
    closed: AtomicBool,
    draining: AtomicBool,
    active_turns: AtomicUsize,
    turns_idle: Notify,
    shutdown_lock: AsyncMutex<()>,
    shared: DashMap<String, Arc<AsyncMutex<ProcessSlot>>>,
    per_session: DashMap<(String, String), Arc<AsyncMutex<ProcessSlot>>>,
    pending_reaps: StdMutex<Vec<JoinHandle<()>>>,
    discovered: DashMap<String, DiscoveredConfig>,
}

impl HubInner {
    fn is_unavailable(&self) -> bool {
        self.closed.load(Ordering::SeqCst) || self.draining.load(Ordering::SeqCst)
    }
}

/// RAII guard tracking an in-flight ACP turn against an [`AcpHub`].
///
/// While at least one `TurnLease` is alive, [`AcpHub::drain_and_shutdown`]
/// waits for active turns to finish before reaping managed subprocesses.
pub struct TurnLease {
    inner: Arc<HubInner>,
}

impl Drop for TurnLease {
    fn drop(&mut self) {
        if self.inner.active_turns.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.inner.turns_idle.notify_waiters();
        }
    }
}

#[derive(Default)]
struct ProcessSlot {
    live: Option<LiveProcess>,
    closed: bool,
    consecutive_failures: u32,
    next_retry_at: Option<Instant>,
}

struct LiveProcess {
    connection: AcpConnection,
    child: Child,
    stderr_task: StderrTask,
}

struct StderrTask(Option<JoinHandle<()>>);

impl StderrTask {
    fn new(handle: JoinHandle<()>) -> Self {
        Self(Some(handle))
    }

    async fn abort_and_join(mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
            let _ = handle.await;
        }
    }
}

impl Drop for StderrTask {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

impl LiveProcess {
    async fn shutdown(self) {
        let Self {
            connection,
            mut child,
            stderr_task,
        } = self;
        drop(connection);
        reap_child(&mut child).await;
        stderr_task.abort_and_join().await;
    }
}

async fn reap_child(child: &mut Child) {
    match child.try_wait() {
        Ok(Some(_)) => {}
        Ok(None) | Err(_) => {
            if let Err(error) = child.start_kill() {
                tracing::debug!(error = %error, "failed to signal ACP child process");
            }
            if let Err(error) = child.wait().await {
                tracing::debug!(error = %error, "failed to reap ACP child process");
            }
        }
    }
}

async fn shutdown_slot(slot: Arc<AsyncMutex<ProcessSlot>>) {
    let live = {
        let mut guard = slot.lock().await;
        guard.closed = true;
        guard.live.take()
    };
    if let Some(live) = live {
        live.shutdown().await;
    }
}

fn hub_closed_error(provider: &str) -> AcpError {
    AcpError::Process {
        provider: provider.to_owned(),
        message: "ACP hub is shut down".to_owned(),
    }
}

impl AcpHub {
    /// Build a new hub from the configured ACP providers. No child processes
    /// are spawned until a turn or model discovery requests one.
    #[must_use]
    pub fn new(
        default_cwd: PathBuf,
        configs: BTreeMap<String, AcpProviderConfig>,
        permission_handler: Option<Arc<dyn PermissionHandler>>,
    ) -> Self {
        Self {
            inner: Arc::new(HubInner {
                default_cwd,
                configs,
                permission_handler,
                closed: AtomicBool::new(false),
                draining: AtomicBool::new(false),
                active_turns: AtomicUsize::new(0),
                turns_idle: Notify::new(),
                shutdown_lock: AsyncMutex::new(()),
                shared: DashMap::new(),
                per_session: DashMap::new(),
                pending_reaps: StdMutex::new(Vec::new()),
                discovered: DashMap::new(),
            }),
        }
    }

    /// An empty hub with no ACP providers configured (useful in tests and
    /// HTTP-only configurations).
    #[must_use]
    pub fn empty(default_cwd: PathBuf) -> Self {
        Self::new(default_cwd, BTreeMap::new(), None)
    }

    /// Whether `provider` is registered in this hub.
    #[must_use]
    pub fn has_provider(&self, provider: &str) -> bool {
        self.inner.configs.contains_key(provider)
    }

    /// Return the static configuration for `provider`, if registered.
    #[must_use]
    pub fn config_of(&self, provider: &str) -> Option<&AcpProviderConfig> {
        self.inner.configs.get(provider)
    }

    /// Return the most recently discovered `configOptions` metadata for `provider`.
    #[must_use]
    pub fn discovered_config(&self, provider: &str) -> Option<DiscoveredConfig> {
        self.inner
            .discovered
            .get(provider)
            .map(|entry| entry.value().clone())
    }

    /// Record discovered config options (e.g. returned from a live `session/new`
    /// or `ConfigOptionUpdate`).
    pub fn record_discovered(&self, provider: &str, discovered: DiscoveredConfig) {
        self.inner
            .discovered
            .insert(provider.to_owned(), discovered);
    }

    /// Acquire a [`TurnLease`] marking one in-flight ACP turn on this hub.
    #[must_use]
    pub fn acquire_turn_lease(&self) -> TurnLease {
        self.inner.active_turns.fetch_add(1, Ordering::SeqCst);
        TurnLease {
            inner: Arc::clone(&self.inner),
        }
    }

    /// Number of in-flight ACP turns currently holding a [`TurnLease`].
    #[must_use]
    pub fn active_turns(&self) -> usize {
        self.inner.active_turns.load(Ordering::SeqCst)
    }

    /// Mark this hub as draining so new [`Self::connect`] calls fail closed
    /// while in-flight turns finish.
    pub fn begin_drain(&self) {
        self.inner.draining.store(true, Ordering::SeqCst);
    }

    /// Reject new connections, wait until all active [`TurnLease`] guards are
    /// dropped, and then shut down and reap all managed subprocesses.
    pub async fn drain_and_shutdown(&self) {
        self.begin_drain();
        loop {
            let notified = self.inner.turns_idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.active_turns() == 0 {
                break;
            }
            notified.await;
        }
        self.shutdown().await;
    }

    /// Obtain a live [`AcpConnection`] for `provider` and `session_key`.
    ///
    /// - Under [`AcpProcessMode::Shared`], all sessions share one resident
    ///   subprocess per provider.
    /// - Under [`AcpProcessMode::PerSession`], each `session_key` owns its
    ///   own subprocess.
    pub async fn connect(
        &self,
        provider: &str,
        session_key: &str,
    ) -> Result<AcpConnection, AcpError> {
        if self.inner.is_unavailable() {
            return Err(hub_closed_error(provider));
        }

        let cfg = self
            .inner
            .configs
            .get(provider)
            .ok_or_else(|| AcpError::UnknownProvider(provider.to_owned()))?
            .clone();

        let slot = match cfg.process_mode {
            AcpProcessMode::Shared => self
                .inner
                .shared
                .entry(provider.to_owned())
                .or_insert_with(|| Arc::new(AsyncMutex::new(ProcessSlot::default())))
                .clone(),
            AcpProcessMode::PerSession => self
                .inner
                .per_session
                .entry((provider.to_owned(), session_key.to_owned()))
                .or_insert_with(|| Arc::new(AsyncMutex::new(ProcessSlot::default())))
                .clone(),
        };

        if self.inner.closed.load(Ordering::SeqCst) {
            match cfg.process_mode {
                AcpProcessMode::Shared => {
                    let _ = self.inner.shared.remove(provider);
                }
                AcpProcessMode::PerSession => {
                    let _ = self
                        .inner
                        .per_session
                        .remove(&(provider.to_owned(), session_key.to_owned()));
                }
            }
            shutdown_slot(slot).await;
            return Err(hub_closed_error(provider));
        }
        if self.inner.draining.load(Ordering::SeqCst) {
            return Err(hub_closed_error(provider));
        }

        let mut guard = loop {
            let mut guard = slot.lock().await;
            if guard.closed || self.inner.closed.load(Ordering::SeqCst) {
                guard.closed = true;
                let live = guard.live.take();
                drop(guard);
                if let Some(live) = live {
                    live.shutdown().await;
                }
                return Err(hub_closed_error(provider));
            }
            if self.inner.draining.load(Ordering::SeqCst) {
                drop(guard);
                return Err(hub_closed_error(provider));
            }
            if let Some(live) = &guard.live {
                if live.connection.is_alive() {
                    return Ok(live.connection.clone());
                }
                let dead = guard.live.take();
                drop(guard);
                if let Some(dead) = dead {
                    dead.shutdown().await;
                }
                continue;
            }
            break guard;
        };

        if let Some(retry_at) = guard.next_retry_at {
            let now = Instant::now();
            if now < retry_at {
                return Err(AcpError::Process {
                    provider: provider.to_owned(),
                    message: format!(
                        "backing off after {} consecutive startup failures (retry in {}s)",
                        guard.consecutive_failures,
                        (retry_at - now).as_secs().max(1),
                    ),
                });
            }
        }

        match spawn_and_handshake(
            provider,
            &cfg,
            &self.inner.default_cwd,
            self.inner.permission_handler.clone(),
        )
        .await
        {
            Ok(live) => {
                if guard.closed || self.inner.is_unavailable() {
                    if self.inner.closed.load(Ordering::SeqCst) {
                        guard.closed = true;
                    }
                    drop(guard);
                    live.shutdown().await;
                    return Err(hub_closed_error(provider));
                }
                let conn = live.connection.clone();
                guard.live = Some(live);
                guard.consecutive_failures = 0;
                guard.next_retry_at = None;
                Ok(conn)
            }
            Err(error) => {
                guard.consecutive_failures = guard.consecutive_failures.saturating_add(1);
                let delay = backoff_delay(guard.consecutive_failures);
                guard.next_retry_at = Some(Instant::now() + delay);
                Err(error)
            }
        }
    }

    /// Release any `per_session` process associated with `(provider, session_key)`.
    pub fn release_session_process(&self, provider: &str, session_key: &str) {
        if let Some((_, slot)) = self
            .inner
            .per_session
            .remove(&(provider.to_owned(), session_key.to_owned()))
        {
            self.spawn_slot_reap(slot);
        }
    }

    /// Release all `per_session` processes associated with `session_key` across
    /// every configured provider.
    pub fn release_all_session_processes(&self, session_key: &str) {
        let matching_keys: Vec<(String, String)> = self
            .inner
            .per_session
            .iter()
            .filter(|entry| entry.key().1 == session_key)
            .map(|entry| entry.key().clone())
            .collect();
        for key in matching_keys {
            if let Some((_, slot)) = self.inner.per_session.remove(&key) {
                self.spawn_slot_reap(slot);
            }
        }
    }

    fn spawn_slot_reap(&self, slot: Arc<AsyncMutex<ProcessSlot>>) {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let task = handle.spawn(shutdown_slot(slot));
            let mut pending = self
                .inner
                .pending_reaps
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.retain(|existing| !existing.is_finished());
            pending.push(task);
        }
    }

    async fn shutdown_session_process(&self, provider: &str, session_key: &str) {
        if let Some((_, slot)) = self
            .inner
            .per_session
            .remove(&(provider.to_owned(), session_key.to_owned()))
        {
            shutdown_slot(slot).await;
        }
    }

    /// Probe an ACP provider's models by running `session/new` (reading
    /// `configOptions`) followed by `session/close` when supported.
    pub async fn probe_provider_models(&self, provider: &str) -> Result<Vec<ModelEntry>, AcpError> {
        let cfg = self
            .inner
            .configs
            .get(provider)
            .ok_or_else(|| AcpError::UnknownProvider(provider.to_owned()))?
            .clone();
        let conn = self.connect(provider, "__probe__").await?;
        let req_timeout = Duration::from_millis(cfg.timeout.request);
        let probe_cwd = cfg
            .cwd
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| self.inner.default_cwd.clone());
        let response = conn
            .new_session(probe_cwd, None, Vec::new(), req_timeout)
            .await?;
        let discovered = response
            .config_options
            .as_deref()
            .map(|opts| {
                discover_from_session_options(
                    provider,
                    opts,
                    &response.available_models,
                    Some(&conn.capabilities().prompt_capabilities),
                )
            })
            .unwrap_or_default();

        // Best-effort cleanup of the ephemeral probe session.
        if conn.capabilities().session_capabilities.close.is_some()
            && let Err(error) = conn
                .close_session(response.session_id.0.to_string(), req_timeout)
                .await
        {
            tracing::debug!(
                provider,
                error = %error,
                "failed to close ACP probe session"
            );
        }
        conn.mark_session_detached(response.session_id.0.as_ref());
        if cfg.process_mode == AcpProcessMode::PerSession {
            self.shutdown_session_process(provider, "__probe__").await;
        }

        let models = discovered.models.clone();
        self.record_discovered(provider, discovered);
        Ok(models)
    }

    /// Gracefully shut down all running ACP subprocesses, reaping every child
    /// process and stopping its stderr forwarding task.
    pub async fn shutdown(&self) {
        self.inner.closed.store(true, Ordering::SeqCst);
        let _shutdown_guard = self.inner.shutdown_lock.lock().await;

        let shared_keys: Vec<String> = self
            .inner
            .shared
            .iter()
            .map(|entry| entry.key().clone())
            .collect();
        let mut slots = Vec::with_capacity(shared_keys.len());
        for key in shared_keys {
            if let Some((_, slot)) = self.inner.shared.remove(&key) {
                slots.push(slot);
            }
        }

        let session_keys: Vec<(String, String)> = self
            .inner
            .per_session
            .iter()
            .map(|entry| entry.key().clone())
            .collect();
        slots.reserve(session_keys.len());
        for key in session_keys {
            if let Some((_, slot)) = self.inner.per_session.remove(&key) {
                slots.push(slot);
            }
        }

        for slot in slots {
            shutdown_slot(slot).await;
        }

        let pending = {
            let mut guard = self
                .inner
                .pending_reaps
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        for task in pending {
            let _ = task.await;
        }
    }
}

impl ModelDiscovery for AcpHub {
    fn discover<'a>(&'a self, provider: &'a str) -> ModelDiscoveryFuture<'a> {
        let hub = self.clone();
        let provider = provider.to_owned();
        Box::pin(async move {
            hub.probe_provider_models(&provider)
                .await
                .map_err(|error| anyhow::anyhow!("{error}"))
        })
    }
}

async fn spawn_and_handshake(
    provider: &str,
    cfg: &AcpProviderConfig,
    default_cwd: &Path,
    permission_handler: Option<Arc<dyn PermissionHandler>>,
) -> Result<LiveProcess, AcpError> {
    let Some((program, args)) = cfg.command.split_first() else {
        return Err(AcpError::Process {
            provider: provider.to_owned(),
            message: "empty ACP command".to_owned(),
        });
    };

    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let spawn_cwd = cfg.cwd.as_deref().map(Path::new).unwrap_or(default_cwd);
    if spawn_cwd.exists() {
        command.current_dir(spawn_cwd);
    }
    for (key, value) in &cfg.environment {
        command.env(key, value);
    }

    let mut child = command.spawn().map_err(|error| AcpError::Process {
        provider: provider.to_owned(),
        message: format!("failed to spawn `{program}`: {error}"),
    })?;

    let stdin = child.stdin.take().ok_or_else(|| AcpError::Process {
        provider: provider.to_owned(),
        message: "child stdin pipe unavailable".to_owned(),
    })?;
    let stdout = child.stdout.take().ok_or_else(|| AcpError::Process {
        provider: provider.to_owned(),
        message: "child stdout pipe unavailable".to_owned(),
    })?;
    let stderr = child.stderr.take().ok_or_else(|| AcpError::Process {
        provider: provider.to_owned(),
        message: "child stderr pipe unavailable".to_owned(),
    })?;

    let log_provider = provider.to_owned();
    let stderr_task = StderrTask::new(tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if !line.trim().is_empty() {
                tracing::warn!(provider = %log_provider, line = %line, "acp stderr");
            }
        }
    }));

    let startup_timeout = Duration::from_millis(cfg.timeout.startup);
    let connection = match AcpConnection::connect(
        provider.to_owned(),
        stdin,
        stdout,
        cfg.permission_mode,
        permission_handler,
        startup_timeout,
    )
    .await
    {
        Ok(connection) => connection,
        Err(error) => {
            reap_child(&mut child).await;
            stderr_task.abort_and_join().await;
            return Err(error);
        }
    };

    tracing::info!(
        provider,
        agent = ?connection.initialize_response().agent_info.as_ref().map(|info| &info.name),
        "ACP provider initialized"
    );

    Ok(LiveProcess {
        connection,
        child,
        stderr_task,
    })
}

fn backoff_delay(failures: u32) -> Duration {
    let shift = failures.saturating_sub(1).min(5);
    let secs = 1u64.checked_shl(shift).unwrap_or(30);
    Duration::from_secs(secs).min(MAX_BACKOFF)
}
