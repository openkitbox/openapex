//! ACP v1 client connection over any async byte stream.
//!
//! Owns the JSON-RPC transport task, capability negotiation (`initialize`),
//! per-session notification routing, and inbound `session/request_permission`
//! dispatch. Built over generic `AsyncRead` + `AsyncWrite` so production uses
//! child-process pipes while unit tests drive the exact same code over
//! `tokio::io::duplex`.

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};
use std::time::Duration;

use agent_client_protocol as acp;
use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, CancelNotification, ClientCapabilities, CloseSessionRequest, ContentBlock,
    ForkSessionRequest, ForkSessionResponse, Implementation, InitializeRequest, InitializeResponse,
    LoadSessionRequest, LoadSessionResponse, McpServer, Meta, NewSessionRequest,
    NewSessionResponse, PermissionOptionKind, PromptCapabilities, PromptRequest, PromptResponse,
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    ResumeSessionRequest, ResumeSessionResponse, SelectedPermissionOutcome, SessionConfigKind,
    SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelectOptions, SessionId,
    SessionModeId, SessionModeState, SessionNotification, SessionUpdate,
    SetSessionConfigOptionRequest, SetSessionConfigOptionResponse, SetSessionModeRequest,
    SetSessionModeResponse, SystemPrompt, SystemPromptMode, TextContent,
};
use dashmap::DashMap;
use ox_llm::config::AcpPermissionMode;
use ox_llm::model_catalog::{ModelEntry, ReasoningLevel};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

/// Boxed future returned by [`PermissionHandler::handle`].
pub type PermissionFuture<'a> =
    Pin<Box<dyn Future<Output = RequestPermissionResponse> + Send + 'a>>;

/// Callback invoked when an ACP agent sends `session/request_permission` and
/// the provider's [`AcpPermissionMode`] is [`AcpPermissionMode::Bridge`].
pub trait PermissionHandler: Send + Sync {
    /// Decide how to respond to `request` for `provider`.
    fn handle<'a>(
        &'a self,
        provider: &'a str,
        request: RequestPermissionRequest,
    ) -> PermissionFuture<'a>;
}

/// Errors surfaced by an ACP client connection.
#[derive(Debug, thiserror::Error)]
pub enum AcpError {
    /// Failed to spawn or manage the ACP subprocess.
    #[error("ACP process error for `{provider}`: {message}")]
    Process { provider: String, message: String },
    /// Timed out waiting for a handshake or control RPC.
    #[error("ACP request timed out for `{provider}` ({operation})")]
    Timeout {
        provider: String,
        operation: &'static str,
    },
    /// Protocol or transport error from the ACP peer.
    #[error("ACP protocol error for `{provider}`: {message}")]
    Protocol {
        provider: String,
        code: Option<i32>,
        message: String,
    },
    /// Provider name is not configured as an ACP provider.
    #[error("unknown ACP provider `{0}`")]
    UnknownProvider(String),
    /// Connection closed before a reply arrived.
    #[error("ACP connection closed for `{0}`")]
    Closed(String),
}

impl AcpError {
    /// Whether the peer returned JSON-RPC `-32002` (`RESOURCE_NOT_FOUND`),
    /// indicating the remote session no longer exists.
    #[must_use]
    pub fn is_session_not_found(&self) -> bool {
        matches!(
            self,
            Self::Protocol {
                code: Some(code),
                ..
            } if *code == acp::ErrorCode::RESOURCE_NOT_FOUND.value()
        )
    }

    /// Whether this error indicates a transport/process failure or timeout
    /// rather than a peer protocol rejection.
    #[must_use]
    pub fn is_transport_or_timeout(&self) -> bool {
        matches!(
            self,
            Self::Closed(_) | Self::Timeout { .. } | Self::Process { .. }
        )
    }
}

/// Result of a single `session/prompt` turn, preserving any top-level `usage`
/// payload returned alongside the standard [`PromptResponse`] fields.
#[derive(Debug, Clone)]
pub struct PromptTurnResponse {
    /// Standard ACP `PromptResponse`.
    pub response: PromptResponse,
    /// Optional raw top-level `usage` JSON value returned by the peer.
    pub raw_usage: Option<serde_json::Value>,
}

/// Unified result of a session setup RPC (`session/new`, `session/resume`,
/// `session/load`, or `session/fork`), preserving top-level
/// `models.availableModels` entries omitted by the typed schema structs.
#[derive(Debug, Clone)]
pub struct SessionSetupResponse {
    /// Remote session identifier (`new`/`fork` return the newly created ID;
    /// `resume`/`load` echo the requested ID).
    pub session_id: SessionId,
    /// Initial mode state if advertised by the peer.
    pub modes: Option<SessionModeState>,
    /// Initial session configuration options if advertised by the peer.
    pub config_options: Option<Vec<SessionConfigOption>>,
    /// Model IDs extracted from top-level `models.availableModels[*].modelId`.
    pub available_models: Vec<String>,
    /// Optional ACP `_meta` map returned by the peer.
    pub meta: Option<Meta>,
}

#[derive(Debug, Clone, Default)]
struct AttachedSessionState {
    config: Option<DiscoveredConfig>,
    current_mode: Option<String>,
    available_commands: Vec<String>,
}

#[derive(Debug, Clone, Default)]
struct EarlySessionUpdate {
    current_mode: Option<String>,
    available_commands: Option<Vec<String>>,
}

#[derive(Debug, Default)]
struct SessionState {
    attached: HashMap<String, AttachedSessionState>,
    pending_setups: usize,
    early_updates: HashMap<String, EarlySessionUpdate>,
}

type SubscriberEntry = (u64, mpsc::UnboundedSender<SessionUpdate>);
type SubscriberMap = DashMap<String, SubscriberEntry>;

fn lock_session_state(state: &StdMutex<SessionState>) -> MutexGuard<'_, SessionState> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct PendingSetupGuard<'a> {
    session_state: &'a StdMutex<SessionState>,
}

impl<'a> PendingSetupGuard<'a> {
    fn enter(inner: &'a ConnectionInner) -> Self {
        let mut state = lock_session_state(&inner.session_state);
        state.pending_setups = state.pending_setups.saturating_add(1);
        drop(state);
        Self {
            session_state: &inner.session_state,
        }
    }
}

impl Drop for PendingSetupGuard<'_> {
    fn drop(&mut self) {
        let mut state = lock_session_state(self.session_state);
        state.pending_setups = state.pending_setups.saturating_sub(1);
        if state.pending_setups == 0 {
            state.early_updates.clear();
        }
    }
}

enum ObservedSessionUpdate {
    Commands(Vec<String>),
    Mode(String),
}

fn observe_session_update(update: &SessionUpdate) -> Option<ObservedSessionUpdate> {
    match update {
        SessionUpdate::AvailableCommandsUpdate(avail) => {
            let commands: Vec<String> = avail
                .available_commands
                .iter()
                .map(|cmd| cmd.name.trim())
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect();
            Some(ObservedSessionUpdate::Commands(commands))
        }
        SessionUpdate::CurrentModeUpdate(mode) => {
            let mode_id = mode.current_mode_id.0.trim();
            (!mode_id.is_empty()).then(|| ObservedSessionUpdate::Mode(mode_id.to_owned()))
        }
        _ => None,
    }
}

fn apply_observed_to_attached(state: &mut AttachedSessionState, observed: ObservedSessionUpdate) {
    match observed {
        ObservedSessionUpdate::Commands(commands) => {
            state.available_commands = commands;
        }
        ObservedSessionUpdate::Mode(mode) => {
            if let Some(config) = state.config.as_mut() {
                config.current_mode = Some(mode.clone());
            }
            state.current_mode = Some(mode);
        }
    }
}

fn stash_observed(early: &mut EarlySessionUpdate, observed: ObservedSessionUpdate) {
    match observed {
        ObservedSessionUpdate::Commands(commands) => {
            early.available_commands = Some(commands);
        }
        ObservedSessionUpdate::Mode(mode) => {
            early.current_mode = Some(mode);
        }
    }
}

fn apply_early_update(state: &mut AttachedSessionState, early: EarlySessionUpdate) {
    if let Some(mode) = early.current_mode {
        if let Some(config) = state.config.as_mut() {
            config.current_mode = Some(mode.clone());
        }
        state.current_mode = Some(mode);
    }
    if let Some(commands) = early.available_commands {
        state.available_commands = commands;
    }
}

/// Per-session notification subscription. Dropping it unregisters the channel
/// only if it is still the active subscription for that session.
pub struct UpdateSubscription {
    session_id: String,
    sub_id: u64,
    subscribers: Arc<SubscriberMap>,
    rx: mpsc::UnboundedReceiver<SessionUpdate>,
}

impl UpdateSubscription {
    /// Receive the next `SessionUpdate` for this session.
    pub async fn recv(&mut self) -> Option<SessionUpdate> {
        self.rx.recv().await
    }

    /// Non-blocking drain of the next already-buffered `SessionUpdate`.
    #[must_use]
    pub fn try_recv(&mut self) -> Option<SessionUpdate> {
        self.rx.try_recv().ok()
    }
}

impl Drop for UpdateSubscription {
    fn drop(&mut self) {
        self.subscribers
            .remove_if(&self.session_id, |_, (id, _)| *id == self.sub_id);
    }
}

/// A live, initialized ACP v1 client connection.
#[derive(Clone)]
pub struct AcpConnection {
    inner: Arc<ConnectionInner>,
}

struct ConnectionInner {
    provider: String,
    connection: acp::v1::ConnectionTo<acp::Agent>,
    init: InitializeResponse,
    subscribers: Arc<SubscriberMap>,
    next_sub_id: AtomicU64,
    session_state: Arc<StdMutex<SessionState>>,
    alive: Arc<AtomicBool>,
    shutting_down: Arc<AtomicBool>,
    shutdown: Arc<tokio::sync::Notify>,
    _driver: JoinHandle<()>,
}

impl Drop for ConnectionInner {
    fn drop(&mut self) {
        self.shutting_down.store(true, Ordering::Release);
        self.alive.store(false, Ordering::SeqCst);
        self.shutdown.notify_one();
    }
}

impl AcpConnection {
    /// Connect over an async stream pair (`writer` -> peer stdin, `reader` <- peer stdout)
    /// and complete the ACP v1 `initialize` handshake.
    pub async fn connect<W, R>(
        provider: String,
        writer: W,
        reader: R,
        permission_mode: AcpPermissionMode,
        permission_handler: Option<Arc<dyn PermissionHandler>>,
        startup_timeout: Duration,
    ) -> Result<Self, AcpError>
    where
        W: AsyncWrite + Unpin + Send + 'static,
        R: AsyncRead + Unpin + Send + 'static,
    {
        let subscribers: Arc<SubscriberMap> = Arc::new(DashMap::new());
        let session_state = Arc::new(StdMutex::new(SessionState::default()));
        let alive = Arc::new(AtomicBool::new(true));
        let shutting_down = Arc::new(AtomicBool::new(false));
        let shutdown = Arc::new(tokio::sync::Notify::new());
        let (ready_tx, ready_rx) = oneshot::channel();

        let transport = acp::ByteStreams::new(writer.compat_write(), reader.compat());
        let driver_provider = provider.clone();
        let driver_subscribers = Arc::clone(&subscribers);
        let driver_session_state = Arc::clone(&session_state);
        let driver_alive = Arc::clone(&alive);
        let driver_shutting_down = Arc::clone(&shutting_down);
        let driver_shutdown = Arc::clone(&shutdown);

        let driver = tokio::spawn(async move {
            let notif_subscribers = Arc::clone(&driver_subscribers);
            let notif_session_state = Arc::clone(&driver_session_state);
            let notif_alive = Arc::clone(&driver_alive);
            let perm_provider = driver_provider.clone();
            let perm_handler = permission_handler.clone();

            let result = acp::Client
                .v1()
                .name("ox")
                .on_receive_notification(
                    move |notification: SessionNotification,
                          _cx: acp::v1::ConnectionTo<acp::Agent>| {
                        let subscribers = Arc::clone(&notif_subscribers);
                        let session_state = Arc::clone(&notif_session_state);
                        let alive = Arc::clone(&notif_alive);
                        async move {
                            let session_key = notification.session_id.0.as_ref();
                            if let Some(observed) = observe_session_update(&notification.update)
                                && alive.load(Ordering::SeqCst)
                            {
                                let mut state = lock_session_state(&session_state);
                                if alive.load(Ordering::SeqCst) {
                                    if let Some(entry) = state.attached.get_mut(session_key) {
                                        apply_observed_to_attached(entry, observed);
                                    } else if state.pending_setups > 0 {
                                        let early = state
                                            .early_updates
                                            .entry(session_key.to_owned())
                                            .or_default();
                                        stash_observed(early, observed);
                                    }
                                }
                            }
                            let stale_sub_id = subscribers.get(session_key).and_then(|entry| {
                                let (sub_id, tx) = entry.value();
                                tx.send(notification.update).is_err().then_some(*sub_id)
                            });
                            if let Some(sub_id) = stale_sub_id {
                                subscribers.remove_if(session_key, |_, (id, _)| *id == sub_id);
                            }
                            Ok(())
                        }
                    },
                    acp::on_receive_notification!(),
                )
                .on_receive_request(
                    move |request: RequestPermissionRequest,
                          responder: acp::v1::Responder<RequestPermissionResponse>,
                          cx: acp::v1::ConnectionTo<acp::Agent>| {
                        let provider = perm_provider.clone();
                        let handler = perm_handler.clone();
                        async move {
                            // Never block the JSON-RPC dispatch loop while awaiting
                            // user permission approval: spawn onto the connection's
                            // background pool and settle the responder when done.
                            let task_provider = provider.clone();
                            let spawn_result = cx.spawn(async move {
                                let response = resolve_permission(
                                    &task_provider,
                                    permission_mode,
                                    handler.as_deref(),
                                    request,
                                )
                                .await;
                                let _ = responder.respond(response);
                                Ok(())
                            });
                            if let Err(error) = spawn_result {
                                tracing::warn!(
                                    provider = %provider,
                                    error = %error,
                                    "failed to spawn ACP permission handler"
                                );
                            }
                            Ok(())
                        }
                    },
                    acp::on_receive_request!(),
                )
                .connect_with(transport, async move |cx| {
                    let _ = ready_tx.send(cx.clone());
                    tokio::select! {
                        () = driver_shutdown.notified() => {}
                        () = cx.incoming_closed() => {}
                    }
                    Ok(())
                })
                .await;

            driver_alive.store(false, Ordering::SeqCst);
            driver_subscribers.clear();
            {
                let mut state = lock_session_state(&driver_session_state);
                state.attached.clear();
                state.early_updates.clear();
            }
            let expected_shutdown = driver_shutting_down.load(Ordering::Acquire);
            match result {
                Err(error) => {
                    tracing::warn!(
                        provider = %driver_provider,
                        error = %error,
                        "ACP client connection loop exited with error"
                    );
                }
                Ok(()) if !expected_shutdown => {
                    tracing::warn!(
                        provider = %driver_provider,
                        "ACP client connection loop exited unexpectedly"
                    );
                }
                Ok(()) => {
                    tracing::debug!(
                        provider = %driver_provider,
                        "ACP client connection loop shut down"
                    );
                }
            }
        });

        let stop_driver = || {
            shutting_down.store(true, Ordering::Release);
            alive.store(false, Ordering::SeqCst);
            shutdown.notify_one();
        };

        let connection = match tokio::time::timeout(startup_timeout, ready_rx).await {
            Ok(Ok(conn)) => conn,
            Ok(Err(_)) => {
                stop_driver();
                return Err(AcpError::Closed(provider));
            }
            Err(_) => {
                stop_driver();
                return Err(AcpError::Timeout {
                    provider,
                    operation: "connect",
                });
            }
        };

        let init_req = InitializeRequest::new(ProtocolVersion::V1)
            .client_capabilities(ClientCapabilities::new())
            .client_info(Implementation::new("ox", env!("CARGO_PKG_VERSION")));

        let init = match tokio::time::timeout(
            startup_timeout,
            connection.send_request(init_req).block_task(),
        )
        .await
        {
            Ok(Ok(resp)) => resp,
            Ok(Err(error)) => {
                stop_driver();
                return Err(AcpError::Protocol {
                    provider,
                    code: Some(error.code.value()),
                    message: format!("initialize failed: {error}"),
                });
            }
            Err(_) => {
                stop_driver();
                return Err(AcpError::Timeout {
                    provider,
                    operation: "initialize",
                });
            }
        };

        Ok(Self {
            inner: Arc::new(ConnectionInner {
                provider,
                connection,
                init,
                subscribers,
                next_sub_id: AtomicU64::new(1),
                session_state,
                alive,
                shutting_down,
                shutdown,
                _driver: driver,
            }),
        })
    }

    /// Whether the underlying JSON-RPC connection task is still alive and its
    /// incoming stream has not reached EOF.
    #[must_use]
    pub fn is_alive(&self) -> bool {
        self.inner.alive.load(Ordering::SeqCst) && !self.inner.connection.is_incoming_closed()
    }

    /// Whether `session_id` is currently attached on this live connection.
    #[must_use]
    pub fn is_session_attached(&self, session_id: &str) -> bool {
        self.is_alive()
            && lock_session_state(&self.inner.session_state)
                .attached
                .contains_key(session_id)
    }

    /// Return the connection-local [`DiscoveredConfig`] recorded for an
    /// attached `session_id`, if any.
    #[must_use]
    pub fn attached_session_config(&self, session_id: &str) -> Option<DiscoveredConfig> {
        if !self.is_alive() {
            return None;
        }
        lock_session_state(&self.inner.session_state)
            .attached
            .get(session_id)
            .and_then(|entry| entry.config.clone())
    }

    /// Update the connection-local [`DiscoveredConfig`] for an already-attached
    /// `session_id`. Detached sessions are not implicitly attached.
    pub fn update_session_config(&self, session_id: &str, config: DiscoveredConfig) {
        if !self.is_alive() {
            return;
        }
        let mut state = lock_session_state(&self.inner.session_state);
        if !self.is_alive() {
            state.attached.remove(session_id);
            return;
        }
        if let Some(entry) = state.attached.get_mut(session_id) {
            if let Some(mode) = config.current_mode.clone() {
                entry.current_mode = Some(mode);
            }
            entry.config = Some(config);
        }
    }

    /// Return the connection-local current mode recorded for an attached
    /// `session_id`, if any.
    #[must_use]
    pub fn attached_session_mode(&self, session_id: &str) -> Option<String> {
        if !self.is_alive() {
            return None;
        }
        lock_session_state(&self.inner.session_state)
            .attached
            .get(session_id)
            .and_then(|entry| entry.current_mode.clone())
    }

    /// Update the connection-local current mode for an already-attached
    /// `session_id`. Detached sessions are not implicitly attached.
    pub fn update_session_mode(&self, session_id: &str, mode: String) {
        if !self.is_alive() {
            return;
        }
        let mut state = lock_session_state(&self.inner.session_state);
        if !self.is_alive() {
            state.attached.remove(session_id);
            return;
        }
        if let Some(entry) = state.attached.get_mut(session_id) {
            if let Some(config) = entry.config.as_mut() {
                config.current_mode = Some(mode.clone());
            }
            entry.current_mode = Some(mode);
        }
    }

    /// Return the connection-local slash commands advertised for an attached
    /// `session_id`.
    #[must_use]
    pub fn attached_session_commands(&self, session_id: &str) -> Vec<String> {
        if !self.is_alive() {
            return Vec::new();
        }
        lock_session_state(&self.inner.session_state)
            .attached
            .get(session_id)
            .map(|entry| entry.available_commands.clone())
            .unwrap_or_default()
    }

    /// Update the connection-local advertised slash commands for an
    /// already-attached `session_id`. Detached sessions are not implicitly
    /// attached.
    pub fn update_session_commands(&self, session_id: &str, commands: Vec<String>) {
        if !self.is_alive() {
            return;
        }
        let mut state = lock_session_state(&self.inner.session_state);
        if !self.is_alive() {
            state.attached.remove(session_id);
            return;
        }
        if let Some(entry) = state.attached.get_mut(session_id) {
            entry.available_commands = commands;
        }
    }

    /// Mark `session_id` as no longer attached on this connection so the next
    /// turn explicitly re-attaches via `session/resume` or `session/load`.
    pub fn mark_session_detached(&self, session_id: &str) {
        let mut state = lock_session_state(&self.inner.session_state);
        state.attached.remove(session_id);
        state.early_updates.remove(session_id);
    }

    fn record_attached_session(&self, setup: &SessionSetupResponse) {
        if !self.is_alive() {
            return;
        }
        let discovered = setup
            .config_options
            .as_deref()
            .filter(|opts| !opts.is_empty())
            .map(|opts| {
                discover_from_session_options(
                    &self.inner.provider,
                    opts,
                    &setup.available_models,
                    Some(&self.inner.init.agent_capabilities.prompt_capabilities),
                )
            });
        let current_mode = setup
            .modes
            .as_ref()
            .map(|modes| modes.current_mode_id.0.trim().to_owned())
            .filter(|mode| !mode.is_empty())
            .or_else(|| discovered.as_ref().and_then(|cfg| cfg.current_mode.clone()));
        let session_id = setup.session_id.0.as_ref();
        let mut attached = AttachedSessionState {
            config: discovered,
            current_mode,
            available_commands: Vec::new(),
        };
        let mut state = lock_session_state(&self.inner.session_state);
        if !self.is_alive() {
            state.attached.remove(session_id);
            state.early_updates.remove(session_id);
            return;
        }
        if let Some(early) = state.early_updates.remove(session_id) {
            apply_early_update(&mut attached, early);
        }
        state.attached.insert(session_id.to_owned(), attached);
    }

    /// Negotiated agent capabilities from `initialize`.
    #[must_use]
    pub fn capabilities(&self) -> &AgentCapabilities {
        &self.inner.init.agent_capabilities
    }

    /// Raw `initialize` response.
    #[must_use]
    pub fn initialize_response(&self) -> &InitializeResponse {
        &self.inner.init
    }

    /// Subscribe to streaming `SessionUpdate` notifications for `session_id`.
    #[must_use]
    pub fn subscribe(&self, session_id: &str) -> UpdateSubscription {
        let sub_id = self.inner.next_sub_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::unbounded_channel();
        if self.is_alive() {
            self.inner
                .subscribers
                .insert(session_id.to_owned(), (sub_id, tx));
            if !self.is_alive() {
                self.inner
                    .subscribers
                    .remove_if(session_id, |_, (id, _)| *id == sub_id);
            }
        }
        UpdateSubscription {
            session_id: session_id.to_owned(),
            sub_id,
            subscribers: Arc::clone(&self.inner.subscribers),
            rx,
        }
    }

    /// Whether the peer advertised support for appending system-level
    /// instructions on `session/new` (either standard ACP
    /// `sessionCapabilities.systemPrompt` or Antigravity's
    /// `_meta.antigravity.systemPrompt.append`).
    #[must_use]
    pub fn supports_system_prompt_append(&self) -> bool {
        let caps = &self.inner.init.agent_capabilities;
        if caps.session_capabilities.system_prompt.is_some() {
            return true;
        }
        caps.meta
            .as_ref()
            .and_then(|meta| meta.get("antigravity"))
            .and_then(|ag| ag.get("systemPrompt"))
            .and_then(|sp| sp.get("append"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    }

    /// Create a new remote ACP session rooted at `cwd`, optionally appending
    /// system-level instructions when supported by the peer and forwarding
    /// `mcp_servers`.
    pub async fn new_session(
        &self,
        cwd: PathBuf,
        system_prompt: Option<String>,
        mcp_servers: Vec<McpServer>,
        timeout: Duration,
    ) -> Result<SessionSetupResponse, AcpError> {
        let mut req = NewSessionRequest::new(cwd).mcp_servers(mcp_servers);
        if let Some(prompt) = system_prompt.filter(|text| !text.trim().is_empty()) {
            let caps = &self.inner.init.agent_capabilities;
            if caps.session_capabilities.system_prompt.is_some() {
                req = req.system_prompt(
                    SystemPrompt::new(vec![ContentBlock::Text(TextContent::new(prompt))])
                        .mode(SystemPromptMode::Append),
                );
            } else if self.supports_system_prompt_append() {
                let mut meta = serde_json::Map::new();
                meta.insert(
                    "antigravity".to_owned(),
                    serde_json::json!({
                        "systemPrompt": { "append": prompt }
                    }),
                );
                req = req.meta(meta);
            }
        }
        let _setup_guard = PendingSetupGuard::enter(&self.inner);
        let (resp, available_models): (NewSessionResponse, Vec<String>) =
            self.send_session_rpc("session/new", &req, timeout).await?;
        let setup = SessionSetupResponse {
            session_id: resp.session_id,
            modes: resp.modes,
            config_options: resp.config_options,
            available_models,
            meta: resp.meta,
        };
        self.record_attached_session(&setup);
        Ok(setup)
    }

    /// Resume an existing remote ACP session without replaying history.
    pub async fn resume_session(
        &self,
        session_id: String,
        cwd: PathBuf,
        mcp_servers: Vec<McpServer>,
        timeout: Duration,
    ) -> Result<SessionSetupResponse, AcpError> {
        let sid = SessionId::new(session_id.as_str());
        let req = ResumeSessionRequest::new(sid.clone(), cwd).mcp_servers(mcp_servers);
        let _setup_guard = PendingSetupGuard::enter(&self.inner);
        let (resp, available_models): (ResumeSessionResponse, Vec<String>) = self
            .send_session_rpc("session/resume", &req, timeout)
            .await?;
        let setup = SessionSetupResponse {
            session_id: sid,
            modes: resp.modes,
            config_options: resp.config_options,
            available_models,
            meta: resp.meta,
        };
        self.record_attached_session(&setup);
        Ok(setup)
    }

    /// Load an existing remote ACP session (history replay notifications are
    /// dropped unless a subscriber is explicitly registered beforehand).
    pub async fn load_session(
        &self,
        session_id: String,
        cwd: PathBuf,
        mcp_servers: Vec<McpServer>,
        timeout: Duration,
    ) -> Result<SessionSetupResponse, AcpError> {
        let sid = SessionId::new(session_id.as_str());
        let req = LoadSessionRequest::new(sid.clone(), cwd).mcp_servers(mcp_servers);
        let _setup_guard = PendingSetupGuard::enter(&self.inner);
        let (resp, available_models): (LoadSessionResponse, Vec<String>) =
            self.send_session_rpc("session/load", &req, timeout).await?;
        let setup = SessionSetupResponse {
            session_id: sid,
            modes: resp.modes,
            config_options: resp.config_options,
            available_models,
            meta: resp.meta,
        };
        self.record_attached_session(&setup);
        Ok(setup)
    }

    /// Fork an existing remote ACP session into a new remote session.
    pub async fn fork_session(
        &self,
        session_id: String,
        cwd: PathBuf,
        mcp_servers: Vec<McpServer>,
        timeout: Duration,
    ) -> Result<SessionSetupResponse, AcpError> {
        let req = ForkSessionRequest::new(SessionId::new(session_id.as_str()), cwd)
            .mcp_servers(mcp_servers);
        let _setup_guard = PendingSetupGuard::enter(&self.inner);
        let (resp, available_models): (ForkSessionResponse, Vec<String>) =
            self.send_session_rpc("session/fork", &req, timeout).await?;
        let setup = SessionSetupResponse {
            session_id: resp.session_id,
            modes: resp.modes,
            config_options: resp.config_options,
            available_models,
            meta: resp.meta,
        };
        self.record_attached_session(&setup);
        Ok(setup)
    }

    /// Close a remote ACP session.
    pub async fn close_session(
        &self,
        session_id: String,
        timeout: Duration,
    ) -> Result<(), AcpError> {
        let req = CloseSessionRequest::new(SessionId::new(session_id.as_str()));
        let _ = self.send_timed("session/close", req, timeout).await?;
        let mut state = lock_session_state(&self.inner.session_state);
        state.attached.remove(&session_id);
        state.early_updates.remove(&session_id);
        Ok(())
    }

    /// Update a session configuration option (model, reasoning effort, etc.).
    pub async fn set_config_option(
        &self,
        session_id: String,
        config_id: String,
        value: String,
        timeout: Duration,
    ) -> Result<SetSessionConfigOptionResponse, AcpError> {
        let req = SetSessionConfigOptionRequest::new(
            SessionId::new(session_id.as_str()),
            config_id,
            value.as_str(),
        );
        let resp: SetSessionConfigOptionResponse = self
            .send_timed("session/set_config_option", req, timeout)
            .await?;
        if !resp.config_options.is_empty() {
            let discovered = discover_from_session_options(
                &self.inner.provider,
                &resp.config_options,
                &[],
                Some(&self.inner.init.agent_capabilities.prompt_capabilities),
            );
            self.update_session_config(&session_id, discovered);
        }
        Ok(resp)
    }

    /// Switch the remote session mode.
    pub async fn set_mode(
        &self,
        session_id: String,
        mode_id: String,
        timeout: Duration,
    ) -> Result<SetSessionModeResponse, AcpError> {
        let req = SetSessionModeRequest::new(
            SessionId::new(session_id.as_str()),
            SessionModeId::new(mode_id.as_str()),
        );
        let resp: SetSessionModeResponse =
            self.send_timed("session/set_mode", req, timeout).await?;
        self.update_session_mode(&session_id, mode_id);
        Ok(resp)
    }

    /// Execute one prompt turn against `session_id`.
    ///
    /// Call [`Self::subscribe`] **before** calling `prompt` so no early
    /// `session/update` notifications are missed.
    pub async fn prompt(
        &self,
        session_id: String,
        content: Vec<ContentBlock>,
    ) -> Result<PromptTurnResponse, AcpError> {
        if !self.is_alive() {
            return Err(AcpError::Closed(self.inner.provider.clone()));
        }
        let req = PromptRequest::new(SessionId::new(session_id), content);
        let untyped = acp::UntypedMessage::new("session/prompt", &req).map_err(|error| {
            AcpError::Protocol {
                provider: self.inner.provider.clone(),
                code: Some(error.code.value()),
                message: format!("session/prompt serialization failed: {error}"),
            }
        })?;
        let mut value = self
            .inner
            .connection
            .send_request(untyped)
            .block_task()
            .await
            .map_err(|error| AcpError::Protocol {
                provider: self.inner.provider.clone(),
                code: Some(error.code.value()),
                message: format!("session/prompt failed: {error}"),
            })?;
        let raw_usage = value.as_object_mut().and_then(|map| map.remove("usage"));
        let response: PromptResponse =
            serde_json::from_value(value).map_err(|error| AcpError::Protocol {
                provider: self.inner.provider.clone(),
                code: None,
                message: format!("session/prompt response decode failed: {error}"),
            })?;
        Ok(PromptTurnResponse {
            response,
            raw_usage,
        })
    }

    /// Send a `session/cancel` notification for an in-flight prompt turn.
    pub fn cancel(&self, session_id: String) -> Result<(), AcpError> {
        let notification = CancelNotification::new(SessionId::new(session_id));
        self.inner
            .connection
            .send_notification(notification)
            .map_err(|error| AcpError::Protocol {
                provider: self.inner.provider.clone(),
                code: Some(error.code.value()),
                message: format!("session/cancel failed: {error}"),
            })
    }

    async fn send_session_rpc<Req, Resp>(
        &self,
        operation: &'static str,
        request: &Req,
        timeout: Duration,
    ) -> Result<(Resp, Vec<String>), AcpError>
    where
        Req: acp::JsonRpcRequest<Response = Resp>,
        Resp: acp::JsonRpcResponse,
    {
        if !self.is_alive() {
            return Err(AcpError::Closed(self.inner.provider.clone()));
        }
        let untyped = acp::JsonRpcMessage::to_untyped_message(request).map_err(|error| {
            AcpError::Protocol {
                provider: self.inner.provider.clone(),
                code: Some(error.code.value()),
                message: format!("{operation} serialization failed: {error}"),
            }
        })?;
        let value = tokio::time::timeout(
            timeout,
            self.inner.connection.send_request(untyped).block_task(),
        )
        .await
        .map_err(|_| AcpError::Timeout {
            provider: self.inner.provider.clone(),
            operation,
        })?
        .map_err(|error| AcpError::Protocol {
            provider: self.inner.provider.clone(),
            code: Some(error.code.value()),
            message: format!("{operation} failed: {error}"),
        })?;
        let available_models = extract_available_models(&value);
        let response = Resp::from_json(operation, value).map_err(|error| AcpError::Protocol {
            provider: self.inner.provider.clone(),
            code: None,
            message: format!("{operation} response decode failed: {error}"),
        })?;
        Ok((response, available_models))
    }

    async fn send_timed<Req, Resp>(
        &self,
        operation: &'static str,
        request: Req,
        timeout: Duration,
    ) -> Result<Resp, AcpError>
    where
        Req: acp::JsonRpcRequest<Response = Resp> + Send + 'static,
        Resp: acp::JsonRpcResponse + Send + 'static,
    {
        if !self.is_alive() {
            return Err(AcpError::Closed(self.inner.provider.clone()));
        }
        tokio::time::timeout(
            timeout,
            self.inner.connection.send_request(request).block_task(),
        )
        .await
        .map_err(|_| AcpError::Timeout {
            provider: self.inner.provider.clone(),
            operation,
        })?
        .map_err(|error| AcpError::Protocol {
            provider: self.inner.provider.clone(),
            code: Some(error.code.value()),
            message: format!("{operation} failed: {error}"),
        })
    }
}

/// Resolve an incoming `session/request_permission` according to the provider's
/// configured [`AcpPermissionMode`].
pub(crate) async fn resolve_permission(
    provider: &str,
    mode: AcpPermissionMode,
    handler: Option<&dyn PermissionHandler>,
    request: RequestPermissionRequest,
) -> RequestPermissionResponse {
    match mode {
        AcpPermissionMode::AutoAllow => select_by_kind(
            &request,
            &[
                PermissionOptionKind::AllowOnce,
                PermissionOptionKind::AllowAlways,
            ],
        ),
        AcpPermissionMode::Deny => select_by_kind(
            &request,
            &[
                PermissionOptionKind::RejectOnce,
                PermissionOptionKind::RejectAlways,
            ],
        ),
        AcpPermissionMode::Bridge => {
            if let Some(handler) = handler {
                handler.handle(provider, request).await
            } else {
                tracing::warn!(
                    provider,
                    "ACP permission_mode = bridge configured without a PermissionHandler; rejecting"
                );
                select_by_kind(
                    &request,
                    &[
                        PermissionOptionKind::RejectOnce,
                        PermissionOptionKind::RejectAlways,
                    ],
                )
            }
        }
    }
}

/// Pick the first option matching any preferred [`PermissionOptionKind`].
#[must_use]
pub fn select_by_kind(
    request: &RequestPermissionRequest,
    preferred: &[PermissionOptionKind],
) -> RequestPermissionResponse {
    for kind in preferred {
        if let Some(option) = request.options.iter().find(|opt| opt.kind == *kind) {
            return RequestPermissionResponse::new(RequestPermissionOutcome::Selected(
                SelectedPermissionOutcome::new(option.option_id.clone()),
            ));
        }
    }
    RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled)
}

/// Information extracted from a session's `configOptions` for catalog and
/// per-turn configuration syncing.
#[derive(Debug, Clone, Default)]
pub struct DiscoveredConfig {
    /// Config option id that selects the model (e.g. `"model"`).
    pub model_option_id: Option<String>,
    /// Currently selected model value, if any.
    pub current_model: Option<String>,
    /// Currently selected session mode value, if any.
    pub current_mode: Option<String>,
    /// Config option id that selects reasoning effort / thought level.
    pub effort_option_id: Option<String>,
    /// Currently selected reasoning effort / thought level value, if any.
    pub current_effort: Option<String>,
    /// Available reasoning effort values.
    pub effort_values: Vec<String>,
    /// Whether per-model reasoning levels were resolved across all models
    /// (e.g. from `models.availableModels`) rather than only the active model.
    pub per_model_reasoning_known: bool,
    /// Catalog entries projected from the model selector options.
    pub models: Vec<ModelEntry>,
}

/// Extract model catalog entries and option IDs from ACP `configOptions`.
#[must_use]
pub fn discover_from_config_options(
    provider: &str,
    options: &[SessionConfigOption],
) -> DiscoveredConfig {
    discover_from_session_options(provider, options, &[], None)
}

/// Extract model catalog entries, option IDs, per-model reasoning levels, and
/// input modalities from a session's `configOptions`, top-level
/// `available_models`, and negotiated `prompt_caps`.
#[must_use]
pub fn discover_from_session_options(
    provider: &str,
    options: &[SessionConfigOption],
    available_models: &[String],
    prompt_caps: Option<&PromptCapabilities>,
) -> DiscoveredConfig {
    let mut out = DiscoveredConfig::default();

    for opt in options {
        let is_mode = matches!(opt.category, Some(SessionConfigOptionCategory::Mode))
            || opt.id.0.eq_ignore_ascii_case("mode");
        if is_mode && let SessionConfigKind::Select(select) = &opt.kind {
            let value = select.current_value.0.as_ref();
            if !value.trim().is_empty() {
                out.current_mode = Some(value.to_owned());
            }
            break;
        }
    }

    for opt in options {
        let is_effort = matches!(
            opt.category,
            Some(SessionConfigOptionCategory::ThoughtLevel)
        ) || opt.id.0.eq_ignore_ascii_case("effort")
            || opt.id.0.eq_ignore_ascii_case("reasoning_effort")
            || opt.id.0.eq_ignore_ascii_case("thought_level");
        if is_effort && let SessionConfigKind::Select(select) = &opt.kind {
            out.effort_option_id = Some(opt.id.0.to_string());
            out.current_effort = Some(select.current_value.0.to_string());
            out.effort_values = flatten_select_options(&select.options)
                .into_iter()
                .map(|(value, _)| value)
                .collect();
            break;
        }
    }

    let active_reasoning_levels =
        sort_and_dedup_efforts(out.effort_values.iter().map(String::as_str));
    let input_modalities = build_input_modalities(prompt_caps);

    for opt in options {
        let is_model = matches!(opt.category, Some(SessionConfigOptionCategory::Model))
            || opt.id.0.eq_ignore_ascii_case("model");
        if is_model && let SessionConfigKind::Select(select) = &opt.kind {
            out.model_option_id = Some(opt.id.0.to_string());
            out.current_model = Some(select.current_value.0.to_string());

            let base_models: Vec<(String, String)> = flatten_select_options(&select.options)
                .into_iter()
                .filter(|(value, _)| !value.trim().is_empty())
                .collect();
            let base_ids: BTreeSet<&str> = base_models
                .iter()
                .map(|(value, _)| value.as_str())
                .collect();
            let has_available_models = !available_models.is_empty();
            out.per_model_reasoning_known = has_available_models && !base_models.is_empty();

            for (value, label) in &base_models {
                let is_active = out.current_model.as_deref() == Some(value.as_str());
                let levels = if has_available_models {
                    let derived = derive_model_reasoning_levels(value, &base_ids, available_models);
                    if derived.is_empty() && is_active && !active_reasoning_levels.is_empty() {
                        active_reasoning_levels.clone()
                    } else {
                        derived
                    }
                } else if is_active {
                    active_reasoning_levels.clone()
                } else {
                    Vec::new()
                };

                out.models.push(ModelEntry {
                    provider: provider.to_owned(),
                    id: value.clone(),
                    name: Some(label.clone()),
                    model_type: Some("chat".to_owned()),
                    context: None,
                    input: None,
                    output: None,
                    input_modalities: input_modalities.clone(),
                    output_modalities: vec!["text".to_owned()],
                    temperature: Some(false),
                    reasoning: !levels.is_empty(),
                    supported_reasoning_levels: levels,
                });
            }
            break;
        }
    }

    out
}

fn extract_available_models(value: &serde_json::Value) -> Vec<String> {
    let Some(items) = value
        .get("models")
        .and_then(|models| models.get("availableModels"))
        .and_then(serde_json::Value::as_array)
    else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if let Some(model_id) = item
            .get("modelId")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            out.push(model_id.to_owned());
        }
    }
    out
}

fn build_input_modalities(prompt_caps: Option<&PromptCapabilities>) -> Vec<String> {
    let Some(caps) = prompt_caps else {
        return vec!["text".to_owned(), "image".to_owned()];
    };
    let mut modalities = vec!["text".to_owned()];
    if caps.image {
        modalities.push("image".to_owned());
    }
    if caps.audio {
        modalities.push("audio".to_owned());
    }
    modalities
}

fn derive_model_reasoning_levels(
    base_model: &str,
    base_ids: &BTreeSet<&str>,
    available_models: &[String],
) -> Vec<ReasoningLevel> {
    let mut raw_efforts: Vec<&str> = Vec::new();
    for candidate in available_models {
        if base_ids.contains(candidate.as_str()) {
            continue;
        }
        let Some(effort) = candidate
            .strip_prefix(base_model)
            .and_then(|rest| rest.strip_prefix('-'))
            .filter(|suffix| !suffix.is_empty())
        else {
            continue;
        };
        let owned_by_longer_base = base_ids.iter().any(|other| {
            other.len() > base_model.len()
                && candidate
                    .strip_prefix(*other)
                    .and_then(|rest| rest.strip_prefix('-'))
                    .is_some_and(|suffix| !suffix.is_empty())
        });
        if owned_by_longer_base {
            continue;
        }
        raw_efforts.push(effort);
    }
    sort_and_dedup_efforts(raw_efforts)
}

fn sort_and_dedup_efforts<'a>(efforts: impl IntoIterator<Item = &'a str>) -> Vec<ReasoningLevel> {
    const CANONICAL: [&str; 4] = ["low", "medium", "high", "xhigh"];
    let mut deduped: Vec<&'a str> = Vec::new();
    for effort in efforts {
        let trimmed = effort.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("default")
            || deduped
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(trimmed))
        {
            continue;
        }
        deduped.push(trimmed);
    }

    let mut ordered: Vec<ReasoningLevel> = Vec::with_capacity(deduped.len());
    for canonical in CANONICAL {
        if let Some(pos) = deduped
            .iter()
            .position(|effort| effort.eq_ignore_ascii_case(canonical))
        {
            let effort = deduped.remove(pos);
            ordered.push(ReasoningLevel {
                effort: effort.to_owned(),
            });
        }
    }
    for effort in deduped {
        ordered.push(ReasoningLevel {
            effort: effort.to_owned(),
        });
    }
    ordered
}

fn flatten_select_options(options: &SessionConfigSelectOptions) -> Vec<(String, String)> {
    match options {
        SessionConfigSelectOptions::Ungrouped(items) => items
            .iter()
            .map(|item| (item.value.0.to_string(), item.name.clone()))
            .collect(),
        SessionConfigSelectOptions::Grouped(groups) => groups
            .iter()
            .flat_map(|group| {
                group
                    .options
                    .iter()
                    .map(|item| (item.value.0.to_string(), item.name.clone()))
            })
            .collect(),
        _ => Vec::new(),
    }
}
