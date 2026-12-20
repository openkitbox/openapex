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
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use ox_llm::config::{AcpProcessMode, AcpProviderConfig};
use ox_llm::model_catalog::{ModelDiscovery, ModelDiscoveryFuture, ModelEntry};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinHandle;

use crate::connection::{
    AcpConnection, AcpError, DiscoveredConfig, PermissionHandler, discover_from_config_options,
};

/// Backoff cap between repeated spawn failures.
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Shared handle to all configured ACP provider runtimes.
///
/// Cheap to clone; dropping the last clone cleanly shuts down all managed
/// subprocesses via `kill_on_drop(true)`.
#[derive(Clone)]
pub struct AcpHub {
    inner: Arc<HubInner>,
}

struct HubInner {
    default_cwd: PathBuf,
    configs: BTreeMap<String, AcpProviderConfig>,
    permission_handler: Option<Arc<dyn PermissionHandler>>,
    shared: DashMap<String, Arc<AsyncMutex<ProcessSlot>>>,
    per_session: DashMap<(String, String), Arc<AsyncMutex<ProcessSlot>>>,
    discovered: DashMap<String, DiscoveredConfig>,
}

#[derive(Default)]
struct ProcessSlot {
    live: Option<LiveProcess>,
    consecutive_failures: u32,
    next_retry_at: Option<Instant>,
}

struct LiveProcess {
    connection: AcpConnection,
    _child: Child,
    _stderr_task: JoinHandle<()>,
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
                shared: DashMap::new(),
                per_session: DashMap::new(),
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

        let mut guard = slot.lock().await;
        if let Some(live) = &guard.live
            && live.connection.is_alive()
        {
            return Ok(live.connection.clone());
        }
        guard.live = None;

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
        self.inner
            .per_session
            .remove(&(provider.to_owned(), session_key.to_owned()));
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
        let response = conn.new_session(probe_cwd, None, req_timeout).await?;
        let discovered = response
            .config_options
            .as_deref()
            .map(|opts| discover_from_config_options(provider, opts))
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
        if cfg.process_mode == AcpProcessMode::PerSession {
            self.release_session_process(provider, "__probe__");
        }

        let models = discovered.models.clone();
        self.record_discovered(provider, discovered);
        Ok(models)
    }

    /// Gracefully shut down all running ACP subprocesses.
    pub async fn shutdown(&self) {
        let shared_slots: Vec<_> = self
            .inner
            .shared
            .iter()
            .map(|entry| Arc::clone(entry.value()))
            .collect();
        for slot in shared_slots {
            let mut guard = slot.lock().await;
            guard.live = None;
        }
        self.inner.shared.clear();

        let session_slots: Vec<_> = self
            .inner
            .per_session
            .iter()
            .map(|entry| Arc::clone(entry.value()))
            .collect();
        for slot in session_slots {
            let mut guard = slot.lock().await;
            guard.live = None;
        }
        self.inner.per_session.clear();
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
    let stderr_task = tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if !line.trim().is_empty() {
                tracing::debug!(provider = %log_provider, line = %line, "acp stderr");
            }
        }
    });

    let startup_timeout = Duration::from_millis(cfg.timeout.startup);
    let connection = AcpConnection::connect(
        provider.to_owned(),
        stdin,
        stdout,
        cfg.permission_mode,
        permission_handler,
        startup_timeout,
    )
    .await?;

    tracing::info!(
        provider,
        agent = ?connection.initialize_response().agent_info.as_ref().map(|info| &info.name),
        "ACP provider initialized"
    );

    Ok(LiveProcess {
        connection,
        _child: child,
        _stderr_task: stderr_task,
    })
}

fn backoff_delay(failures: u32) -> Duration {
    let shift = failures.saturating_sub(1).min(5);
    let secs = 1u64.checked_shl(shift).unwrap_or(30);
    Duration::from_secs(secs).min(MAX_BACKOFF)
}
