//! ACP v1 client connection over any async byte stream.
//!
//! Owns the JSON-RPC transport task, capability negotiation (`initialize`),
//! per-session notification routing, and inbound `session/request_permission`
//! dispatch. Built over generic `AsyncRead` + `AsyncWrite` so production uses
//! child-process pipes while unit tests drive the exact same code over
//! `tokio::io::duplex`.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use agent_client_protocol as acp;
use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, CancelNotification, ClientCapabilities, CloseSessionRequest, ContentBlock,
    Implementation, InitializeRequest, InitializeResponse, LoadSessionRequest, LoadSessionResponse,
    NewSessionRequest, NewSessionResponse, PermissionOptionKind, PromptRequest, PromptResponse,
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    ResumeSessionRequest, ResumeSessionResponse, SelectedPermissionOutcome, SessionConfigKind,
    SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelectOptions, SessionId,
    SessionModeId, SessionNotification, SessionUpdate, SetSessionConfigOptionRequest,
    SetSessionConfigOptionResponse, SetSessionModeRequest, SetSessionModeResponse, SystemPrompt,
    SystemPromptMode, TextContent,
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
    Protocol { provider: String, message: String },
    /// Provider name is not configured as an ACP provider.
    #[error("unknown ACP provider `{0}`")]
    UnknownProvider(String),
    /// Connection closed before a reply arrived.
    #[error("ACP connection closed for `{0}`")]
    Closed(String),
}

/// Per-session notification subscription. Dropping it unregisters the channel.
pub struct UpdateSubscription {
    session_id: String,
    subscribers: Arc<DashMap<String, mpsc::UnboundedSender<SessionUpdate>>>,
    rx: mpsc::UnboundedReceiver<SessionUpdate>,
}

impl UpdateSubscription {
    /// Receive the next `SessionUpdate` for this session.
    pub async fn recv(&mut self) -> Option<SessionUpdate> {
        self.rx.recv().await
    }
}

impl Drop for UpdateSubscription {
    fn drop(&mut self) {
        self.subscribers.remove(&self.session_id);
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
    subscribers: Arc<DashMap<String, mpsc::UnboundedSender<SessionUpdate>>>,
    alive: Arc<AtomicBool>,
    shutdown: Arc<tokio::sync::Notify>,
    _driver: JoinHandle<()>,
}

impl Drop for ConnectionInner {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        self.shutdown.notify_waiters();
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
        let subscribers: Arc<DashMap<String, mpsc::UnboundedSender<SessionUpdate>>> =
            Arc::new(DashMap::new());
        let alive = Arc::new(AtomicBool::new(true));
        let shutdown = Arc::new(tokio::sync::Notify::new());
        let (ready_tx, ready_rx) = oneshot::channel();

        let transport = acp::ByteStreams::new(writer.compat_write(), reader.compat());
        let driver_provider = provider.clone();
        let driver_subscribers = Arc::clone(&subscribers);
        let driver_alive = Arc::clone(&alive);
        let driver_shutdown = Arc::clone(&shutdown);

        let driver = tokio::spawn(async move {
            let notif_subscribers = Arc::clone(&driver_subscribers);
            let perm_provider = driver_provider.clone();
            let perm_handler = permission_handler.clone();

            let result = acp::Client
                .v1()
                .name("ox")
                .on_receive_notification(
                    move |notification: SessionNotification,
                          _cx: acp::v1::ConnectionTo<acp::Agent>| {
                        let subscribers = Arc::clone(&notif_subscribers);
                        async move {
                            let session_key = notification.session_id.0.as_ref();
                            if let Some(tx) = subscribers.get(session_key)
                                && tx.send(notification.update).is_err()
                            {
                                drop(tx);
                                subscribers.remove(session_key);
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
                    let _ = ready_tx.send(cx);
                    driver_shutdown.notified().await;
                    Ok(())
                })
                .await;

            driver_alive.store(false, Ordering::Release);
            driver_subscribers.clear();
            if let Err(error) = result {
                tracing::debug!(
                    provider = %driver_provider,
                    error = %error,
                    "ACP client connection loop exited with error"
                );
            }
        });

        let connection = tokio::time::timeout(startup_timeout, ready_rx)
            .await
            .map_err(|_| AcpError::Timeout {
                provider: provider.clone(),
                operation: "connect",
            })?
            .map_err(|_| AcpError::Closed(provider.clone()))?;

        let init_req = InitializeRequest::new(ProtocolVersion::V1)
            .client_capabilities(ClientCapabilities::new())
            .client_info(Implementation::new("ox", env!("CARGO_PKG_VERSION")));

        let init = tokio::time::timeout(
            startup_timeout,
            connection.send_request(init_req).block_task(),
        )
        .await
        .map_err(|_| AcpError::Timeout {
            provider: provider.clone(),
            operation: "initialize",
        })?
        .map_err(|error| AcpError::Protocol {
            provider: provider.clone(),
            message: format!("initialize failed: {error}"),
        })?;

        Ok(Self {
            inner: Arc::new(ConnectionInner {
                provider,
                connection,
                init,
                subscribers,
                alive,
                shutdown,
                _driver: driver,
            }),
        })
    }

    /// Whether the underlying JSON-RPC connection task is still alive.
    #[must_use]
    pub fn is_alive(&self) -> bool {
        self.inner.alive.load(Ordering::Acquire)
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
        let (tx, rx) = mpsc::unbounded_channel();
        self.inner.subscribers.insert(session_id.to_owned(), tx);
        UpdateSubscription {
            session_id: session_id.to_owned(),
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
    /// system-level instructions when supported by the peer.
    pub async fn new_session(
        &self,
        cwd: PathBuf,
        system_prompt: Option<String>,
        timeout: Duration,
    ) -> Result<NewSessionResponse, AcpError> {
        let mut req = NewSessionRequest::new(cwd);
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
        self.send_timed("session/new", req, timeout).await
    }

    /// Resume an existing remote ACP session without replaying history.
    pub async fn resume_session(
        &self,
        session_id: String,
        cwd: PathBuf,
        timeout: Duration,
    ) -> Result<ResumeSessionResponse, AcpError> {
        let req = ResumeSessionRequest::new(SessionId::new(session_id), cwd);
        self.send_timed("session/resume", req, timeout).await
    }

    /// Load an existing remote ACP session (history replay notifications are
    /// dropped unless a subscriber is explicitly registered beforehand).
    pub async fn load_session(
        &self,
        session_id: String,
        cwd: PathBuf,
        timeout: Duration,
    ) -> Result<LoadSessionResponse, AcpError> {
        let req = LoadSessionRequest::new(SessionId::new(session_id), cwd);
        self.send_timed("session/load", req, timeout).await
    }

    /// Close a remote ACP session.
    pub async fn close_session(
        &self,
        session_id: String,
        timeout: Duration,
    ) -> Result<(), AcpError> {
        let req = CloseSessionRequest::new(SessionId::new(session_id));
        let _ = self.send_timed("session/close", req, timeout).await?;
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
            SessionId::new(session_id),
            config_id,
            value.as_str(),
        );
        self.send_timed("session/set_config_option", req, timeout)
            .await
    }

    /// Switch the remote session mode.
    pub async fn set_mode(
        &self,
        session_id: String,
        mode_id: String,
        timeout: Duration,
    ) -> Result<SetSessionModeResponse, AcpError> {
        let req =
            SetSessionModeRequest::new(SessionId::new(session_id), SessionModeId::new(mode_id));
        self.send_timed("session/set_mode", req, timeout).await
    }

    /// Execute one prompt turn against `session_id`.
    ///
    /// Call [`Self::subscribe`] **before** calling `prompt` so no early
    /// `session/update` notifications are missed.
    pub async fn prompt(
        &self,
        session_id: String,
        content: Vec<ContentBlock>,
    ) -> Result<PromptResponse, AcpError> {
        if !self.is_alive() {
            return Err(AcpError::Closed(self.inner.provider.clone()));
        }
        let req = PromptRequest::new(SessionId::new(session_id), content);
        self.inner
            .connection
            .send_request(req)
            .block_task()
            .await
            .map_err(|error| AcpError::Protocol {
                provider: self.inner.provider.clone(),
                message: format!("session/prompt failed: {error}"),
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
                message: format!("session/cancel failed: {error}"),
            })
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
    /// Config option id that selects reasoning effort / thought level.
    pub effort_option_id: Option<String>,
    /// Available reasoning effort values.
    pub effort_values: Vec<String>,
    /// Catalog entries projected from the model selector options.
    pub models: Vec<ModelEntry>,
}

/// Extract model catalog entries and option IDs from ACP `configOptions`.
#[must_use]
pub fn discover_from_config_options(
    provider: &str,
    options: &[SessionConfigOption],
) -> DiscoveredConfig {
    let mut out = DiscoveredConfig::default();

    // First collect thought/reasoning levels if advertised.
    for opt in options {
        let is_effort = matches!(
            opt.category,
            Some(SessionConfigOptionCategory::ThoughtLevel)
        ) || opt.id.0.eq_ignore_ascii_case("effort")
            || opt.id.0.eq_ignore_ascii_case("reasoning_effort")
            || opt.id.0.eq_ignore_ascii_case("thought_level");
        if is_effort && let SessionConfigKind::Select(select) = &opt.kind {
            out.effort_option_id = Some(opt.id.0.to_string());
            out.effort_values = flatten_select_options(&select.options)
                .into_iter()
                .map(|(value, _)| value)
                .collect();
            break;
        }
    }

    let reasoning_levels: Vec<ReasoningLevel> = out
        .effort_values
        .iter()
        .filter(|value| !value.eq_ignore_ascii_case("default"))
        .map(|effort| ReasoningLevel {
            effort: effort.clone(),
        })
        .collect();
    let has_reasoning = !reasoning_levels.is_empty();

    for opt in options {
        let is_model = matches!(opt.category, Some(SessionConfigOptionCategory::Model))
            || opt.id.0.eq_ignore_ascii_case("model");
        if is_model && let SessionConfigKind::Select(select) = &opt.kind {
            out.model_option_id = Some(opt.id.0.to_string());
            out.current_model = Some(select.current_value.0.to_string());
            for (value, label) in flatten_select_options(&select.options) {
                if value.trim().is_empty() {
                    continue;
                }
                out.models.push(ModelEntry {
                    provider: provider.to_owned(),
                    id: value,
                    name: Some(label),
                    model_type: Some("chat".to_owned()),
                    context: None,
                    input: None,
                    output: None,
                    input_modalities: vec!["text".to_owned(), "image".to_owned()],
                    output_modalities: vec!["text".to_owned()],
                    temperature: Some(false),
                    reasoning: has_reasoning,
                    supported_reasoning_levels: reasoning_levels.clone(),
                });
            }
            break;
        }
    }

    out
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
