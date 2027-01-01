//! Codex app-server transport adapter.
//!
//! Codex and ACP both use newline-delimited JSON-RPC, but their method and
//! object vocabularies are intentionally different. This module keeps that
//! translation at the process boundary and presents the rest of ox with the
//! existing ACP v1 connection contract. The runner therefore owns one session
//! model and one event projection path.

use std::collections::{BTreeSet, HashMap};
use std::mem;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use agent_client_protocol as acp;
use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
  AgentCapabilities, CancelNotification, CloseSessionRequest, CloseSessionResponse, Content, ContentBlock, ContentChunk, Implementation,
  InitializeRequest, InitializeResponse, NewSessionRequest, PermissionOption, PermissionOptionKind, PromptCapabilities, PromptRequest,
  PromptResponse, RequestPermissionOutcome, RequestPermissionRequest, ResumeSessionRequest, SessionCapabilities, SessionCloseCapabilities,
  SessionConfigOption, SessionConfigOptionCategory, SessionConfigOptionValue, SessionConfigSelectOption, SessionId, SessionNotification,
  SessionResumeCapabilities, SessionSystemPromptCapabilities, SessionUpdate, SetSessionConfigOptionRequest, SetSessionConfigOptionResponse,
  StopReason, SystemPrompt, TextContent, ToolCall, ToolCallContent, ToolCallId, ToolCallLocation, ToolCallStatus, ToolCallUpdate,
  ToolCallUpdateFields, ToolKind, UsageUpdate,
};
use dashmap::DashMap;
use ox_llm::config::{AcpPermissionMode, AcpProviderConfig};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use crate::connection::{AcpConnection, AcpError, PermissionHandler};

const CODEX_BUFFER: usize = 64 * 1024;
const MAX_MODEL_LIST_PAGES: usize = 20;
const METHOD_NOT_FOUND_CODE: i32 = -32601;

struct RpcWriter {
  stdin: Mutex<Box<dyn AsyncWrite + Unpin + Send>>,
  provider: String,
}

impl RpcWriter {
  async fn write_line(&self, payload: &Value, context: &str) -> Result<(), AcpError> {
    let mut line = serde_json::to_vec(payload).map_err(|error| AcpError::Protocol {
      provider: self.provider.clone(),
      code: None,
      message: format!("Codex {context} serialization failed: {error}"),
    })?;
    line.push(b'\n');
    let mut stdin = self.stdin.lock().await;
    stdin
      .write_all(&line)
      .await
      .map_err(|error| AcpError::Process { provider: self.provider.clone(), message: format!("Codex {context} write failed: {error}") })?;
    stdin
      .flush()
      .await
      .map_err(|error| AcpError::Process { provider: self.provider.clone(), message: format!("Codex {context} flush failed: {error}") })
  }

  async fn respond(&self, id: Value, result: Value) -> Result<(), AcpError> {
    self.write_line(&json!({ "id": id, "result": result }), "response").await
  }

  async fn respond_error(&self, id: Value, code: i32, message: String) -> Result<(), AcpError> {
    self.write_line(&json!({ "id": id, "error": { "code": code, "message": message } }), "error response").await
  }
}

type ThreadRouteMap = DashMap<String, (u64, mpsc::UnboundedSender<Value>)>;

struct ThreadRouteGuard {
  thread_id: String,
  route_id: u64,
  routes: Arc<ThreadRouteMap>,
}

impl Drop for ThreadRouteGuard {
  fn drop(&mut self) {
    self.routes.remove_if(&self.thread_id, |_, (id, _)| *id == self.route_id);
  }
}

struct CodexRpc {
  writer: Arc<RpcWriter>,
  pending: Arc<DashMap<u64, oneshot::Sender<Result<Value, AcpError>>>>,
  thread_routes: Arc<ThreadRouteMap>,
  next_id: AtomicU64,
  next_route_id: AtomicU64,
  provider: String,
  closed: Arc<AtomicBool>,
  closed_rx: watch::Receiver<bool>,
  _reader: JoinHandle<()>,
}

impl Drop for CodexRpc {
  fn drop(&mut self) {
    self._reader.abort();
  }
}

impl CodexRpc {
  async fn start<W, R>(provider: String, stdin: W, stdout: R, startup_timeout: Duration) -> Result<(Arc<Self>, String), AcpError>
  where
    W: AsyncWrite + Unpin + Send + 'static,
    R: AsyncRead + Unpin + Send + 'static,
  {
    let writer = Arc::new(RpcWriter { stdin: Mutex::new(Box::new(stdin)), provider: provider.clone() });
    let pending: Arc<DashMap<u64, oneshot::Sender<Result<Value, AcpError>>>> = Arc::new(DashMap::new());
    let thread_routes: Arc<ThreadRouteMap> = Arc::new(DashMap::new());
    let closed = Arc::new(AtomicBool::new(false));
    let (closed_tx, closed_rx) = watch::channel(false);
    let (ready_tx, ready_rx) = oneshot::channel();

    let reader = tokio::spawn(run_reader_loop(ReaderContext {
      provider: provider.clone(),
      stdout,
      writer: Arc::clone(&writer),
      pending: Arc::clone(&pending),
      thread_routes: Arc::clone(&thread_routes),
      closed: Arc::clone(&closed),
      closed_tx,
      ready_tx,
    }));

    match timeout(startup_timeout, ready_rx).await {
      Ok(Ok(())) => {}
      Ok(Err(_)) => {
        reader.abort();
        return Err(AcpError::Closed(provider));
      }
      Err(_) => {
        reader.abort();
        return Err(AcpError::Timeout { provider, operation: "codex reader" });
      }
    }

    let rpc = Arc::new(Self {
      writer,
      pending,
      thread_routes,
      next_id: AtomicU64::new(1),
      next_route_id: AtomicU64::new(1),
      provider,
      closed,
      closed_rx,
      _reader: reader,
    });
    let init_result = rpc
      .request(
        "initialize",
        json!({
          "clientInfo": {
            "name": "ox",
            "title": "ox",
            "version": env!("CARGO_PKG_VERSION")
          },
          "capabilities": {}
        }),
        startup_timeout,
      )
      .await?;
    let user_agent =
      init_result.get("userAgent").and_then(Value::as_str).map(str::trim).filter(|ua| !ua.is_empty()).unwrap_or("unknown").to_owned();
    rpc.notify("initialized", json!({})).await?;
    Ok((rpc, user_agent))
  }

  fn register_thread_route(&self, thread_id: String) -> (mpsc::UnboundedReceiver<Value>, ThreadRouteGuard) {
    let route_id = self.next_route_id.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = mpsc::unbounded_channel();
    if !self.closed.load(Ordering::SeqCst) {
      self.thread_routes.insert(thread_id.clone(), (route_id, tx));
      if self.closed.load(Ordering::SeqCst) {
        self.thread_routes.remove_if(&thread_id, |_, (id, _)| *id == route_id);
      }
    }
    (rx, ThreadRouteGuard { thread_id, route_id, routes: Arc::clone(&self.thread_routes) })
  }

  async fn closed(&self) {
    let mut rx = self.closed_rx.clone();
    while !*rx.borrow() {
      if rx.changed().await.is_err() {
        break;
      }
    }
  }

  async fn request(&self, method: &str, params: Value, budget: Duration) -> Result<Value, AcpError> {
    let id = self.next_id.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = oneshot::channel();
    self.pending.insert(id, tx);
    if self.closed.load(Ordering::SeqCst) {
      self.pending.remove(&id);
      return Err(AcpError::Closed(self.provider.clone()));
    }
    let payload = json!({
      "id": id,
      "method": method,
      "params": params,
    });
    if let Err(error) = self.writer.write_line(&payload, "request").await {
      self.pending.remove(&id);
      return Err(error);
    }
    timeout(budget, rx)
      .await
      .map_err(|_| {
        self.pending.remove(&id);
        AcpError::Timeout { provider: self.provider.clone(), operation: "codex request" }
      })?
      .map_err(|_| AcpError::Closed(self.provider.clone()))?
  }

  async fn notify(&self, method: &str, params: Value) -> Result<(), AcpError> {
    self.writer.write_line(&json!({ "method": method, "params": params }), "notification").await
  }

  async fn respond(&self, id: Value, result: Value) -> Result<(), AcpError> {
    self.writer.respond(id, result).await
  }
}

struct ReaderContext<R> {
  provider: String,
  stdout: R,
  writer: Arc<RpcWriter>,
  pending: Arc<DashMap<u64, oneshot::Sender<Result<Value, AcpError>>>>,
  thread_routes: Arc<ThreadRouteMap>,
  closed: Arc<AtomicBool>,
  closed_tx: watch::Sender<bool>,
  ready_tx: oneshot::Sender<()>,
}

async fn run_reader_loop<R>(ctx: ReaderContext<R>)
where
  R: AsyncRead + Unpin + Send + 'static,
{
  let ReaderContext { provider, stdout, writer, pending, thread_routes, closed, closed_tx, ready_tx } = ctx;
  let mut lines = BufReader::new(stdout).lines();
  let _ = ready_tx.send(());
  while let Ok(Some(line)) = lines.next_line().await {
    let Ok(value) = serde_json::from_str::<Value>(&line) else {
      continue;
    };
    dispatch_incoming_frame(value, &provider, &writer, &pending, &thread_routes);
  }

  closed.store(true, Ordering::SeqCst);
  let ids: Vec<u64> = pending.iter().map(|entry| *entry.key()).collect();
  for id in ids {
    if let Some((_, tx)) = pending.remove(&id) {
      let _ = tx.send(Err(AcpError::Closed(provider.clone())));
    }
  }
  thread_routes.clear();
  let _ = closed_tx.send(true);
}

fn dispatch_incoming_frame(
  value: Value,
  provider: &str,
  writer: &Arc<RpcWriter>,
  pending: &DashMap<u64, oneshot::Sender<Result<Value, AcpError>>>,
  thread_routes: &ThreadRouteMap,
) {
  let method = value.get("method").and_then(Value::as_str);
  let request_id = value.get("id").filter(|id| is_valid_request_id(id));

  match (method, request_id) {
    (Some(method_str), Some(id_val)) => {
      if !is_supported_approval_method(method_str) {
        let id = id_val.clone();
        let message = format!("Method not found: {method_str}");
        let writer = Arc::clone(writer);
        tokio::spawn(async move {
          let _ = writer.respond_error(id, METHOD_NOT_FOUND_CODE, message).await;
        });
        return;
      }
      let sender = extract_thread_id(&value).and_then(|tid| thread_routes.get(tid).map(|entry| entry.value().1.clone()));
      let rejected = match sender {
        Some(tx) => tx.send(value).err().map(|err| err.0),
        None => Some(value),
      };
      if let Some(unrouted) = rejected {
        let Some(id) = unrouted.get("id").filter(|id| is_valid_request_id(id)).cloned() else {
          return;
        };
        let method_name = unrouted.get("method").and_then(Value::as_str).unwrap_or_default();
        let payload = decline_approval_payload(method_name);
        let writer = Arc::clone(writer);
        tokio::spawn(async move {
          let _ = writer.respond(id, payload).await;
        });
      }
    }
    (Some(_), None) => {
      let sender = extract_thread_id(&value).and_then(|tid| thread_routes.get(tid).map(|entry| entry.value().1.clone()));
      if let Some(tx) = sender {
        let _ = tx.send(value);
      }
    }
    (None, Some(_)) => {
      if let Some(id) = value.get("id").and_then(Value::as_u64)
        && let Some((_, tx)) = pending.remove(&id)
      {
        let result = if let Some(error) = value.get("error") {
          Err(AcpError::Protocol {
            provider: provider.to_owned(),
            code: error.get("code").and_then(Value::as_i64).and_then(|v| i32::try_from(v).ok()),
            message: error.get("message").and_then(Value::as_str).unwrap_or("Codex app-server request failed").to_owned(),
          })
        } else {
          Ok(value.get("result").cloned().unwrap_or(Value::Null))
        };
        let _ = tx.send(result);
      }
    }
    (None, None) => {}
  }
}

fn is_valid_request_id(id: &Value) -> bool {
  id.is_string() || id.is_i64() || id.is_u64()
}

fn is_supported_approval_method(method: &str) -> bool {
  matches!(method, "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" | "item/permissions/requestApproval")
}

fn extract_thread_id(value: &Value) -> Option<&str> {
  let params = value.get("params")?;
  params
    .get("threadId")
    .and_then(Value::as_str)
    .or_else(|| params.get("conversationId").and_then(Value::as_str))
    .filter(|id| !id.is_empty())
}

fn decline_approval_payload(method: &str) -> Value {
  if method == "item/permissions/requestApproval" {
    json!({ "permissions": {}, "scope": "turn" })
  } else {
    json!({ "decision": "decline" })
  }
}

#[derive(Debug, Clone)]
struct CodexModelInfo {
  id: String,
  display_name: String,
  is_default: bool,
  default_effort: Option<String>,
  supported_efforts: Vec<String>,
}

#[derive(Default)]
struct SessionState {
  model: Option<String>,
  effort: Option<String>,
  starting_turn: bool,
  active_turn: Option<String>,
  active_turn_token: Option<u64>,
  cancel_requested: bool,
}

struct TurnLifecycleGuard {
  session_id: String,
  turn_token: u64,
  state: Arc<ProxyState>,
}

impl Drop for TurnLifecycleGuard {
  fn drop(&mut self) {
    if let Some(mut session) = self.state.sessions.get_mut(&self.session_id)
      && session.active_turn_token == Some(self.turn_token)
    {
      session.starting_turn = false;
      session.active_turn = None;
      session.active_turn_token = None;
      session.cancel_requested = false;
    }
  }
}

struct ProxyState {
  rpc: Arc<CodexRpc>,
  sessions: DashMap<String, SessionState>,
  next_turn_token: AtomicU64,
  models: Vec<CodexModelInfo>,
  server_version: String,
  request_timeout: Duration,
  permission_mode: AcpPermissionMode,
}

impl ProxyState {
  fn default_model(&self) -> Option<&CodexModelInfo> {
    self.models.iter().find(|model| model.is_default).or_else(|| self.models.first())
  }

  fn find_model(&self, id: &str) -> Option<&CodexModelInfo> {
    self.models.iter().find(|model| model.id == id)
  }

  fn default_effort_for(&self, model_id: &str) -> Option<String> {
    let info = self.find_model(model_id)?;
    info.default_effort.clone().or_else(|| info.supported_efforts.first().cloned())
  }

  fn build_config_options(&self, active_model: Option<&str>, active_effort: Option<&str>) -> Vec<SessionConfigOption> {
    if self.models.is_empty() {
      return Vec::new();
    }
    let Some(current_model) = active_model.filter(|m| !m.is_empty()).or_else(|| self.default_model().map(|m| m.id.as_str())) else {
      return Vec::new();
    };
    let choices: Vec<SessionConfigSelectOption> =
      self.models.iter().map(|model| SessionConfigSelectOption::new(model.id.clone(), model.display_name.clone())).collect();
    let mut options =
      vec![SessionConfigOption::select("model", "Model", current_model.to_owned(), choices).category(SessionConfigOptionCategory::Model)];

    if let Some(info) = self.find_model(current_model)
      && let Some(first_effort) = info.supported_efforts.first().map(String::as_str)
    {
      let current_effort = active_effort
        .filter(|effort| info.supported_efforts.iter().any(|supported| supported == effort))
        .or_else(|| info.default_effort.as_deref().filter(|effort| info.supported_efforts.iter().any(|supported| supported == effort)))
        .unwrap_or(first_effort);
      let effort_choices: Vec<SessionConfigSelectOption> =
        info.supported_efforts.iter().map(|effort| SessionConfigSelectOption::new(effort.clone(), effort.clone())).collect();
      options.push(
        SessionConfigOption::select("effort", "Reasoning effort", current_effort.to_owned(), effort_choices)
          .category(SessionConfigOptionCategory::ThoughtLevel),
      );
    }

    options
  }

  fn build_available_models(&self) -> Value {
    let mut entries = Vec::new();
    for model in &self.models {
      if model.supported_efforts.is_empty() {
        entries.push(json!({ "modelId": model.id }));
      } else {
        for effort in &model.supported_efforts {
          entries.push(json!({ "modelId": format!("{}-{effort}", model.id) }));
        }
      }
    }
    json!({ "availableModels": entries })
  }
}

/// Spawn a Codex app-server and expose it as the ACP v1 connection expected by
/// the existing runner. The child process remains owned by [`AcpHub`].
pub(crate) async fn spawn_connection(
  provider: String,
  stdin: ChildStdin,
  stdout: ChildStdout,
  cfg: &AcpProviderConfig,
  permission_handler: Option<Arc<dyn PermissionHandler>>,
  startup_timeout: Duration,
) -> Result<AcpConnection, AcpError> {
  spawn_connection_io(provider, stdin, stdout, cfg, permission_handler, startup_timeout).await
}

async fn spawn_connection_io<W, R>(
  provider: String,
  stdin: W,
  stdout: R,
  cfg: &AcpProviderConfig,
  permission_handler: Option<Arc<dyn PermissionHandler>>,
  startup_timeout: Duration,
) -> Result<AcpConnection, AcpError>
where
  W: AsyncWrite + Unpin + Send + 'static,
  R: AsyncRead + Unpin + Send + 'static,
{
  let (rpc, server_version) = CodexRpc::start(provider.clone(), stdin, stdout, startup_timeout).await?;
  let models = discover_models(&rpc, cfg.timeout.request).await;
  let state = Arc::new(ProxyState {
    rpc,
    sessions: DashMap::new(),
    next_turn_token: AtomicU64::new(1),
    models,
    server_version,
    request_timeout: Duration::from_millis(cfg.timeout.request),
    permission_mode: cfg.permission_mode,
  });
  let (client_side, proxy_side) = tokio::io::duplex(CODEX_BUFFER);
  let (client_read, client_write) = tokio::io::split(client_side);
  let (proxy_read, proxy_write) = tokio::io::split(proxy_side);
  tokio::spawn(run_proxy(state, proxy_read, proxy_write));
  AcpConnection::connect(provider, client_write, client_read, cfg.permission_mode, permission_handler, startup_timeout).await
}

async fn discover_models(rpc: &Arc<CodexRpc>, request_ms: u64) -> Vec<CodexModelInfo> {
  let mut models: Vec<CodexModelInfo> = Vec::new();
  let mut cursor: Option<String> = None;
  let mut seen_cursors: BTreeSet<String> = BTreeSet::new();
  let budget = Duration::from_millis(request_ms.max(1));

  for _ in 0..MAX_MODEL_LIST_PAGES {
    let mut params = json!({ "includeHidden": false });
    if let Some(ref current_cursor) = cursor {
      params["cursor"] = Value::String(current_cursor.clone());
    }
    let Ok(value) = rpc.request("model/list", params, budget).await else {
      break;
    };
    let (page_models, next_cursor) = parse_model_list_page(&value);
    for model in page_models {
      if !models.iter().any(|existing| existing.id == model.id) {
        models.push(model);
      }
    }
    match next_cursor {
      Some(next) if !next.is_empty() && seen_cursors.insert(next.clone()) => {
        cursor = Some(next);
      }
      _ => break,
    }
  }

  models
}

fn parse_model_list_page(value: &Value) -> (Vec<CodexModelInfo>, Option<String>) {
  let items =
    value.get("data").and_then(Value::as_array).or_else(|| value.get("data").and_then(|data| data.get("items")).and_then(Value::as_array));

  let mut models = Vec::new();
  if let Some(items) = items {
    for model in items {
      let Some(id) = model
        .get("model")
        .and_then(Value::as_str)
        .or_else(|| model.get("id").and_then(Value::as_str))
        .map(str::trim)
        .filter(|id| !id.is_empty())
      else {
        continue;
      };
      let display_name =
        model.get("displayName").and_then(Value::as_str).map(str::trim).filter(|name| !name.is_empty()).unwrap_or(id).to_owned();
      let is_default = model.get("isDefault").and_then(Value::as_bool).unwrap_or(false);
      let default_effort =
        model.get("defaultReasoningEffort").and_then(Value::as_str).map(str::trim).filter(|effort| !effort.is_empty()).map(str::to_owned);
      let mut supported_efforts: Vec<String> = Vec::new();
      if let Some(values) = model.get("supportedReasoningEfforts").and_then(Value::as_array) {
        for entry in values {
          let effort = entry
            .get("reasoningEffort")
            .and_then(Value::as_str)
            .or_else(|| entry.get("effort").and_then(Value::as_str))
            .or_else(|| entry.as_str())
            .map(str::trim)
            .filter(|effort| !effort.is_empty());
          if let Some(effort) = effort
            && !supported_efforts.iter().any(|existing| existing == effort)
          {
            supported_efforts.push(effort.to_owned());
          }
        }
      }
      models.push(CodexModelInfo { id: id.to_owned(), display_name, is_default, default_effort, supported_efforts });
    }
  }

  let next_cursor = value
    .get("nextCursor")
    .and_then(Value::as_str)
    .or_else(|| value.get("data").and_then(|data| data.get("nextCursor")).and_then(Value::as_str))
    .map(str::trim)
    .filter(|cursor| !cursor.is_empty())
    .map(str::to_owned);

  (models, next_cursor)
}

async fn run_proxy<R, W>(state: Arc<ProxyState>, read: R, write: W)
where
  R: AsyncRead + Unpin + Send + 'static,
  W: AsyncWrite + Unpin + Send + 'static,
{
  let transport = acp::ByteStreams::new(write.compat_write(), read.compat());
  let init_state = Arc::clone(&state);
  let set_state = Arc::clone(&state);
  let close_state = Arc::clone(&state);
  let untyped_state = Arc::clone(&state);
  let cancel_state = Arc::clone(&state);

  let _ = acp::Agent
    .v1()
    .name("codex-app-server")
    .on_receive_request(
      move |_request: InitializeRequest, responder: acp::v1::Responder<InitializeResponse>, _cx: acp::v1::ConnectionTo<acp::Client>| {
        let version = init_state.server_version.clone();
        async move {
          let session_caps = SessionCapabilities::new()
            .system_prompt(SessionSystemPromptCapabilities::new())
            .resume(SessionResumeCapabilities::new())
            .close(SessionCloseCapabilities::new());
          let response =
            InitializeResponse::new(ProtocolVersion::V1).agent_info(Implementation::new("codex-app-server", version)).agent_capabilities(
              AgentCapabilities::new()
                .load_session(false)
                .prompt_capabilities(PromptCapabilities::new().image(false))
                .session_capabilities(session_caps),
            );
          responder.respond(response)
        }
      },
      acp::on_receive_request!(),
    )
    .on_receive_request(
      move |request: SetSessionConfigOptionRequest,
            responder: acp::v1::Responder<SetSessionConfigOptionResponse>,
            _cx: acp::v1::ConnectionTo<acp::Client>| {
        let state = Arc::clone(&set_state);
        async move { handle_set_config_option(&state, request, responder) }
      },
      acp::on_receive_request!(),
    )
    .on_receive_request(
      move |request: CloseSessionRequest, responder: acp::v1::Responder<CloseSessionResponse>, cx: acp::v1::ConnectionTo<acp::Client>| {
        let state = Arc::clone(&close_state);
        async move { handle_close_session(state, request, responder, cx) }
      },
      acp::on_receive_request!(),
    )
    .on_receive_request(
      move |request: acp::UntypedMessage, responder: acp::v1::Responder<Value>, cx: acp::v1::ConnectionTo<acp::Client>| {
        let state = Arc::clone(&untyped_state);
        async move {
          match request.method() {
            "session/new" => handle_new_session(state, request, responder, cx),
            "session/resume" => handle_resume_session(state, request, responder, cx),
            "session/prompt" => handle_prompt(state, request, responder, cx),
            _ => responder.respond_with_error(acp::Error::method_not_found()),
          }
        }
      },
      acp::on_receive_request!(),
    )
    .on_receive_notification(
      move |request: CancelNotification, cx: acp::v1::ConnectionTo<acp::Client>| {
        let state = Arc::clone(&cancel_state);
        async move { handle_cancel_notification(state, request, cx) }
      },
      acp::on_receive_notification!(),
    )
    .connect_with(transport, async move |cx| {
      tokio::select! {
        () = cx.incoming_closed() => {}
        () = state.rpc.closed() => {}
      }
      Ok(())
    })
    .await;
}

fn handle_set_config_option(
  state: &ProxyState,
  request: SetSessionConfigOptionRequest,
  responder: acp::v1::Responder<SetSessionConfigOptionResponse>,
) -> Result<(), acp::Error> {
  let id = request.session_id.0.to_string();
  let value = match request.value {
    SessionConfigOptionValue::ValueId { value } => value.0.to_string(),
    SessionConfigOptionValue::Boolean { value } => value.to_string(),
    _ => String::new(),
  };
  let (active_model, active_effort) = {
    let mut entry = state.sessions.entry(id).or_default();
    match request.config_id.0.as_ref() {
      "model" => {
        entry.model = Some(value.clone());
        if let Some(info) = state.find_model(&value) {
          let still_supported =
            entry.effort.as_deref().is_some_and(|effort| info.supported_efforts.iter().any(|supported| supported == effort));
          if !still_supported {
            entry.effort = info.default_effort.clone().or_else(|| info.supported_efforts.first().cloned());
          }
        }
      }
      "effort" | "reasoning_effort" | "thought_level" => {
        entry.effort = Some(value);
      }
      _ => {}
    }
    (entry.model.clone(), entry.effort.clone())
  };
  let options = state.build_config_options(active_model.as_deref(), active_effort.as_deref());
  responder.respond(SetSessionConfigOptionResponse::new(options))
}

fn handle_close_session(
  state: Arc<ProxyState>,
  request: CloseSessionRequest,
  responder: acp::v1::Responder<CloseSessionResponse>,
  cx: acp::v1::ConnectionTo<acp::Client>,
) -> Result<(), acp::Error> {
  cx.spawn(async move {
    let id = request.session_id.0.to_string();
    let _ = state.rpc.request("thread/unsubscribe", json!({ "threadId": id }), state.request_timeout).await;
    state.sessions.remove(&id);
    let _ = responder.respond(CloseSessionResponse::new());
    Ok(())
  })
}

fn handle_new_session(
  state: Arc<ProxyState>,
  request: acp::UntypedMessage,
  responder: acp::v1::Responder<Value>,
  cx: acp::v1::ConnectionTo<acp::Client>,
) -> Result<(), acp::Error> {
  let parsed: NewSessionRequest = match serde_json::from_value(request.params().clone()) {
    Ok(req) => req,
    Err(error) => return responder.respond_with_error(acp::Error::invalid_params().data(error.to_string())),
  };
  cx.spawn(async move {
    let _ = match execute_new_session(&state, parsed).await {
      Ok(response) => responder.respond(response),
      Err(error) => responder.respond_with_error(error),
    };
    Ok(())
  })
}

async fn execute_new_session(state: &ProxyState, request: NewSessionRequest) -> Result<Value, acp::Error> {
  let prompt = request.system_prompt.and_then(system_prompt_text);
  let default_model = state.default_model();
  let mut params = json!({ "cwd": request.cwd.to_string_lossy() });
  if let Some(model) = default_model {
    params["model"] = Value::String(model.id.clone());
  }
  if let Some(prompt) = prompt {
    params["developerInstructions"] = Value::String(prompt);
  }
  let value = state.rpc.request("thread/start", params, state.request_timeout).await.map_err(to_acp_error)?;
  let thread_id = value.get("thread").and_then(|thread| thread.get("id")).and_then(Value::as_str).unwrap_or_default().to_owned();
  if thread_id.is_empty() {
    return Err(acp::Error::internal_error().data("Codex thread/start returned no thread id"));
  }
  let actual_model = extract_response_str(&value, "model").or_else(|| default_model.map(|model| model.id.clone()));
  let actual_effort =
    extract_response_str(&value, "reasoningEffort").or_else(|| actual_model.as_deref().and_then(|id| state.default_effort_for(id)));
  state
    .sessions
    .insert(thread_id.clone(), SessionState { model: actual_model.clone(), effort: actual_effort.clone(), ..SessionState::default() });
  let config_options = state.build_config_options(actual_model.as_deref(), actual_effort.as_deref());
  let mut response = json!({
    "sessionId": thread_id,
    "configOptions": config_options,
  });
  if !state.models.is_empty() {
    response["models"] = state.build_available_models();
  }
  Ok(response)
}

fn handle_resume_session(
  state: Arc<ProxyState>,
  request: acp::UntypedMessage,
  responder: acp::v1::Responder<Value>,
  cx: acp::v1::ConnectionTo<acp::Client>,
) -> Result<(), acp::Error> {
  let parsed: ResumeSessionRequest = match serde_json::from_value(request.params().clone()) {
    Ok(req) => req,
    Err(error) => return responder.respond_with_error(acp::Error::invalid_params().data(error.to_string())),
  };
  cx.spawn(async move {
    let _ = match execute_resume_session(&state, parsed).await {
      Ok(response) => responder.respond(response),
      Err(error) => responder.respond_with_error(error),
    };
    Ok(())
  })
}

async fn execute_resume_session(state: &ProxyState, request: ResumeSessionRequest) -> Result<Value, acp::Error> {
  let id = request.session_id.0.to_string();
  let value = state
    .rpc
    .request("thread/resume", json!({ "threadId": id, "cwd": request.cwd.to_string_lossy(), "excludeTurns": true }), state.request_timeout)
    .await
    .map_err(to_session_resume_error)?;

  let actual_model = extract_response_str(&value, "model");
  let actual_effort = extract_response_str(&value, "reasoningEffort");
  let (resolved_model, resolved_effort) = {
    let mut entry = state.sessions.entry(id).or_default();
    if let Some(model) = actual_model {
      entry.model = Some(model);
    } else if entry.model.is_none() {
      entry.model = state.default_model().map(|model| model.id.clone());
    }
    if let Some(effort) = actual_effort {
      entry.effort = Some(effort);
    } else if entry.effort.is_none() {
      entry.effort = entry.model.as_deref().and_then(|model_id| state.default_effort_for(model_id));
    }
    (entry.model.clone(), entry.effort.clone())
  };

  let config_options = state.build_config_options(resolved_model.as_deref(), resolved_effort.as_deref());
  let mut response = json!({
    "configOptions": config_options,
  });
  if !state.models.is_empty() {
    response["models"] = state.build_available_models();
  }
  Ok(response)
}

fn handle_cancel_notification(
  state: Arc<ProxyState>,
  request: CancelNotification,
  cx: acp::v1::ConnectionTo<acp::Client>,
) -> Result<(), acp::Error> {
  let thread_id = request.session_id.0.to_string();
  let turn_to_interrupt = if let Some(mut session) = state.sessions.get_mut(&thread_id) {
    if let Some(turn_id) = session.active_turn.clone() {
      Some(turn_id)
    } else if session.starting_turn {
      session.cancel_requested = true;
      None
    } else {
      None
    }
  } else {
    None
  };
  if let Some(turn_id) = turn_to_interrupt {
    let _ = cx.spawn(async move {
      let _ = state.rpc.request("turn/interrupt", json!({ "threadId": thread_id, "turnId": turn_id }), state.request_timeout).await;
      Ok(())
    });
  }
  Ok(())
}

fn handle_prompt(
  state: Arc<ProxyState>,
  request: acp::UntypedMessage,
  responder: acp::v1::Responder<Value>,
  cx: acp::v1::ConnectionTo<acp::Client>,
) -> Result<(), acp::Error> {
  let parsed: PromptRequest = match serde_json::from_value(request.params().clone()) {
    Ok(req) => req,
    Err(error) => return responder.respond_with_error(acp::Error::invalid_params().data(error.to_string())),
  };

  let sid = parsed.session_id.0.to_string();
  let text = parsed
    .prompt
    .into_iter()
    .filter_map(|block| match block {
      ContentBlock::Text(text) => Some(text.text),
      _ => None,
    })
    .collect::<Vec<_>>()
    .join("\n");

  // Claim the session turn slot synchronously BEFORE registering a thread route
  // or spawning so overlapping prompts on the same threadId fail cleanly without
  // clobbering the active turn's route/state, and any subsequent `session/cancel`
  // on the ACP stream observes `starting_turn`.
  let turn_token = state.next_turn_token.fetch_add(1, Ordering::Relaxed);
  let (model, effort) = {
    let mut session = state.sessions.entry(sid.clone()).or_default();
    if session.active_turn_token.is_some() {
      return responder.respond_with_error(acp::Error::invalid_request().data("Codex turn already active for session"));
    }
    session.starting_turn = true;
    session.active_turn = None;
    session.active_turn_token = Some(turn_token);
    session.cancel_requested = false;
    (session.model.clone(), session.effort.clone())
  };
  let (updates, route_guard) = state.rpc.register_thread_route(sid.clone());
  let turn_guard = TurnLifecycleGuard { session_id: sid.clone(), turn_token, state: Arc::clone(&state) };

  let turn =
    PromptTurn { session_id: sid.clone(), turn_token, text, model, effort, updates, _route_guard: route_guard, _turn_guard: turn_guard };

  let task_cx = cx.clone();
  cx.spawn(async move {
    let result = execute_prompt(&state, &task_cx, turn).await;
    let _ = match result {
      Ok(response) => responder.respond(response),
      Err(error) => responder.respond_with_error(error),
    };
    Ok(())
  })
}

struct PromptTurn {
  session_id: String,
  turn_token: u64,
  text: String,
  model: Option<String>,
  effort: Option<String>,
  updates: mpsc::UnboundedReceiver<Value>,
  _route_guard: ThreadRouteGuard,
  _turn_guard: TurnLifecycleGuard,
}

#[derive(Default)]
struct TurnProjectionState {
  command_outputs: HashMap<String, String>,
  seen_reasoning_summary: bool,
  last_usage: Option<Value>,
}

async fn execute_prompt(
  state: &Arc<ProxyState>,
  task_cx: &acp::v1::ConnectionTo<acp::Client>,
  mut turn: PromptTurn,
) -> Result<Value, acp::Error> {
  let sid = turn.session_id;
  let mut params = json!({
    "threadId": sid,
    "input": [{ "type": "text", "text": turn.text }]
  });
  if let Some(model) = turn.model {
    params["model"] = Value::String(model);
  }
  if let Some(effort) = turn.effort {
    params["effort"] = Value::String(effort);
  }

  let start_value = state.rpc.request("turn/start", params, state.request_timeout).await.map_err(to_acp_error)?;
  let turn_id = start_value.get("turn").and_then(|turn| turn.get("id")).and_then(Value::as_str).unwrap_or_default().to_owned();
  let should_interrupt = if let Some(mut session) = state.sessions.get_mut(&sid)
    && session.active_turn_token == Some(turn.turn_token)
  {
    session.starting_turn = false;
    if !turn_id.is_empty() {
      session.active_turn = Some(turn_id.clone());
    }
    mem::take(&mut session.cancel_requested)
  } else {
    false
  };

  if should_interrupt && !turn_id.is_empty() {
    let interrupt_state = Arc::clone(state);
    let interrupt_sid = sid.clone();
    let _ = task_cx.spawn(async move {
      let _ = interrupt_state
        .rpc
        .request("turn/interrupt", json!({ "threadId": interrupt_sid, "turnId": turn_id }), interrupt_state.request_timeout)
        .await;
      Ok(())
    });
  }

  let mut projection = TurnProjectionState::default();
  while let Some(message) = turn.updates.recv().await {
    let method = message.get("method").and_then(Value::as_str).unwrap_or_default();
    if method == "turn/completed" {
      let status = message.get("params").and_then(|p| p.get("turn")).and_then(|t| t.get("status")).and_then(Value::as_str);
      return match status {
        Some("completed") => Ok(prompt_response_json(StopReason::EndTurn, projection.last_usage)),
        Some("interrupted") => Ok(prompt_response_json(StopReason::Cancelled, projection.last_usage)),
        Some("failed") => Err(acp::Error::internal_error().data(extract_turn_error_message(&message))),
        other => Err(acp::Error::internal_error().data(format!("Codex turn ended with unexpected status: {}", other.unwrap_or("unknown")))),
      };
    }
    if method == "turn/failed" {
      return Err(acp::Error::internal_error().data(extract_turn_error_message(&message)));
    }
    if let Some(id) = message.get("id").filter(|id| is_valid_request_id(id))
      && is_supported_approval_method(method)
    {
      let decision = match state.permission_mode {
        AcpPermissionMode::AutoAllow => "accept",
        AcpPermissionMode::Deny => "decline",
        AcpPermissionMode::Bridge => permission_decision(task_cx, &sid, &message).await,
      };
      let response = approval_response_payload(method, message.get("params"), decision);
      let _ = state.rpc.respond(id.clone(), response).await;
      continue;
    }
    let _ = forward_notification(task_cx, &sid, &message, &mut projection).await;
  }

  Err(to_acp_error(AcpError::Closed(state.rpc.provider.clone())))
}

fn prompt_response_json(stop_reason: StopReason, usage: Option<Value>) -> Value {
  let mut value = serde_json::to_value(PromptResponse::new(stop_reason)).unwrap_or_else(|_| json!({ "stopReason": "end_turn" }));
  if let Some(usage) = usage
    && let Some(map) = value.as_object_mut()
  {
    map.insert("usage".to_owned(), usage);
  }
  value
}

fn extract_response_str(value: &Value, key: &str) -> Option<String> {
  value
    .get(key)
    .and_then(Value::as_str)
    .or_else(|| value.get("thread").and_then(|thread| thread.get(key)).and_then(Value::as_str))
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .map(str::to_owned)
}

fn extract_turn_error_message(message: &Value) -> String {
  let params = message.get("params");
  let err = params.and_then(|p| p.get("turn")).and_then(|t| t.get("error")).or_else(|| params.and_then(|p| p.get("error")));
  let base = err.and_then(|e| e.get("message").and_then(Value::as_str).or_else(|| e.as_str())).map(str::trim).filter(|s| !s.is_empty());
  let details = err.and_then(|e| e.get("additionalDetails").and_then(Value::as_str)).map(str::trim).filter(|s| !s.is_empty());
  match (base, details) {
    (Some(msg), Some(det)) if msg != det => format!("{msg}: {det}"),
    (Some(msg), _) => msg.to_owned(),
    (None, Some(det)) => det.to_owned(),
    (None, None) => "Codex turn failed".to_owned(),
  }
}

fn approval_response_payload(method: &str, params: Option<&Value>, decision: &str) -> Value {
  if method == "item/permissions/requestApproval" {
    let granted = matches!(decision, "accept" | "acceptForSession");
    let permissions = if granted {
      params.and_then(|p| p.get("permissions")).filter(|p| p.is_object()).cloned().unwrap_or_else(|| json!({}))
    } else {
      json!({})
    };
    let scope = if decision == "acceptForSession" { "session" } else { "turn" };
    json!({ "permissions": permissions, "scope": scope })
  } else {
    json!({ "decision": decision })
  }
}

fn system_prompt_text(prompt: SystemPrompt) -> Option<String> {
  let text = prompt
    .content
    .into_iter()
    .filter_map(|block| match block {
      ContentBlock::Text(text) => Some(text.text),
      _ => None,
    })
    .collect::<Vec<_>>()
    .join("\n");
  (!text.trim().is_empty()).then_some(text)
}

async fn forward_notification(
  cx: &acp::v1::ConnectionTo<acp::Client>,
  session_id: &str,
  value: &Value,
  projection: &mut TurnProjectionState,
) -> Result<(), acp::Error> {
  let method = value.get("method").and_then(Value::as_str).unwrap_or_default();
  let params = value.get("params");
  let update = match method {
    "item/agentMessage/delta" => params
      .and_then(|p| p.get("delta"))
      .and_then(Value::as_str)
      .map(|delta| SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(delta))))),
    "item/agentReasoning/delta" | "item/reasoning/textDelta" => params
      .and_then(|p| p.get("delta"))
      .and_then(Value::as_str)
      .map(|delta| SessionUpdate::AgentThoughtChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(delta))))),
    "item/reasoning/summaryTextDelta" => params.and_then(|p| p.get("delta")).and_then(Value::as_str).map(|delta| {
      if !delta.is_empty() {
        projection.seen_reasoning_summary = true;
      }
      SessionUpdate::AgentThoughtChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(delta))))
    }),
    "item/reasoning/summaryPartAdded" => {
      if projection.seen_reasoning_summary {
        projection.seen_reasoning_summary = false;
        Some(SessionUpdate::AgentThoughtChunk(ContentChunk::new(ContentBlock::Text(TextContent::new("\n\n")))))
      } else {
        None
      }
    }
    "item/commandExecution/outputDelta" => params.and_then(|p| p.get("itemId").or_else(|| p.get("id"))).and_then(Value::as_str).map(|id| {
      let delta = params.and_then(|p| p.get("delta")).and_then(Value::as_str).unwrap_or_default();
      let accumulated = if let Some(buffer) = projection.command_outputs.get_mut(id) {
        buffer.push_str(delta);
        buffer.clone()
      } else {
        projection.command_outputs.insert(id.to_owned(), delta.to_owned());
        delta.to_owned()
      };
      SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
        ToolCallId::new(id),
        ToolCallUpdateFields::new()
          .status(ToolCallStatus::InProgress)
          .content(vec![ToolCallContent::Content(Content::new(ContentBlock::Text(TextContent::new(accumulated))))]),
      ))
    }),
    "item/started" => params.and_then(|p| p.get("item")).and_then(tool_call_from_item).map(SessionUpdate::ToolCall),
    "item/completed" => params.and_then(|p| p.get("item")).and_then(|item| {
      if let Some(id) = item.get("id").and_then(Value::as_str) {
        projection.command_outputs.remove(id);
      }
      tool_update_from_item(item).map(SessionUpdate::ToolCallUpdate)
    }),
    "thread/tokenUsage/updated" => params.and_then(parse_token_usage_update).map(|(usage_update, usage_json)| {
      projection.last_usage = Some(usage_json);
      SessionUpdate::UsageUpdate(usage_update)
    }),
    _ => None,
  };
  if let Some(update) = update {
    cx.send_notification(SessionNotification::new(SessionId::new(session_id), update))
      .map_err(|error| acp::Error::internal_error().data(error.to_string()))?;
  }
  Ok(())
}

fn parse_token_usage_update(params: &Value) -> Option<(UsageUpdate, Value)> {
  let token_usage = params.get("tokenUsage")?;
  let last = token_usage.get("last")?;
  let input = last.get("inputTokens").and_then(Value::as_u64).unwrap_or(0);
  let cached_read = last.get("cachedInputTokens").and_then(Value::as_u64).unwrap_or(0);
  let cached_write = last.get("cacheWriteInputTokens").and_then(Value::as_u64).unwrap_or(0);
  let output = last.get("outputTokens").and_then(Value::as_u64).unwrap_or(0);
  let reasoning = last.get("reasoningOutputTokens").and_then(Value::as_u64).unwrap_or(0);
  let total = last.get("totalTokens").and_then(Value::as_u64).unwrap_or_else(|| input.saturating_add(output));
  let used = if total > 0 { total } else { input.saturating_add(output) };
  let size = token_usage.get("modelContextWindow").and_then(Value::as_u64).unwrap_or(0);

  let net_input = if input.saturating_add(output) == total && cached_read <= input { input - cached_read } else { input };
  let usage_json = json!({
    "inputTokens": net_input,
    "cachedReadTokens": cached_read,
    "cachedWriteTokens": cached_write,
    "outputTokens": output,
    "reasoningTokens": reasoning,
    "totalTokens": total,
  });
  Some((UsageUpdate::new(used, size), usage_json))
}

fn tool_call_from_item(item: &Value) -> Option<ToolCall> {
  let item_type = item.get("type").and_then(Value::as_str)?;
  let id = item.get("id").and_then(Value::as_str)?;
  let (name, title, kind, input) = match item_type {
    "commandExecution" => {
      let command = item.get("command").and_then(Value::as_str).unwrap_or("command");
      (
        "command",
        command.to_owned(),
        ToolKind::Execute,
        Some(json!({
          "command": command,
          "cwd": item.get("cwd").cloned().unwrap_or(Value::Null),
        })),
      )
    }
    "fileChange" => {
      ("fileChange", "Apply file changes".to_owned(), ToolKind::Edit, Some(item.get("changes").cloned().unwrap_or(Value::Null)))
    }
    "mcpToolCall" | "dynamicToolCall" | "collabAgentToolCall" => {
      let name = item.get("tool").and_then(Value::as_str).unwrap_or(item_type);
      (name, name.to_owned(), ToolKind::Other, item.get("arguments").cloned())
    }
    "webSearch" => (
      "webSearch",
      item.get("query").and_then(Value::as_str).map(|query| format!("Search {query}")).unwrap_or_else(|| "Web search".to_owned()),
      ToolKind::Fetch,
      item.get("query").cloned(),
    ),
    _ => return None,
  };
  let mut call = ToolCall::new(ToolCallId::new(id), title).name(name.to_owned()).kind(kind).status(ToolCallStatus::InProgress);
  if let Some(input) = input {
    call = call.raw_input(input);
  }
  Some(call)
}

fn tool_update_from_item(item: &Value) -> Option<ToolCallUpdate> {
  let item_type = item.get("type").and_then(Value::as_str)?;
  let id = item.get("id").and_then(Value::as_str)?;
  if !matches!(item_type, "commandExecution" | "fileChange" | "mcpToolCall" | "dynamicToolCall" | "collabAgentToolCall" | "webSearch") {
    return None;
  }
  let status = match item.get("status").and_then(Value::as_str) {
    Some("completed" | "applied") => ToolCallStatus::Completed,
    Some("failed" | "declined" | "rejected") => ToolCallStatus::Failed,
    Some("inProgress") => ToolCallStatus::InProgress,
    _ => ToolCallStatus::Completed,
  };
  let mut fields = ToolCallUpdateFields::new().status(status);
  match item_type {
    "commandExecution" => {
      if let Some(output) = item.get("aggregatedOutput").filter(|v| !v.is_null()) {
        fields = fields.raw_output(output.clone()).content(vec![ToolCallContent::Content(Content::new(ContentBlock::Text(
          TextContent::new(output.as_str().unwrap_or_default().to_owned()),
        )))]);
      }
    }
    "fileChange" => {
      if let Some(changes) = item.get("changes").and_then(Value::as_array) {
        let locations: Vec<ToolCallLocation> =
          changes.iter().filter_map(|change| change.get("path").and_then(Value::as_str)).map(ToolCallLocation::new).collect();
        if !locations.is_empty() {
          fields = fields.locations(locations);
        }
      }
      fields = fields.raw_output(item.get("changes").cloned());
    }
    "mcpToolCall" => {
      if let Some(output) = item.get("result").filter(|v| !v.is_null()).or_else(|| item.get("error").filter(|v| !v.is_null())) {
        fields = fields.raw_output(output.clone());
      }
    }
    "dynamicToolCall" => {
      if let Some(output) = item.get("contentItems").filter(|v| !v.is_null()) {
        fields = fields.raw_output(output.clone());
      }
    }
    "collabAgentToolCall" => {
      if let Some(output) = item.get("agentsStates").filter(|v| !v.is_null()) {
        fields = fields.raw_output(output.clone());
      }
    }
    "webSearch" => {
      if let Some(output) = item.get("results").filter(|v| !v.is_null()).or_else(|| item.get("action").filter(|v| !v.is_null())) {
        fields = fields.raw_output(output.clone());
      }
    }
    _ => {}
  }
  Some(ToolCallUpdate::new(ToolCallId::new(id), fields))
}

fn approval_title(params: &Value, item: &Value) -> String {
  if let Some(network) = params.get("networkApprovalContext") {
    let protocol = network.get("protocol").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let host = network.get("host").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    match (protocol, host) {
      (Some(protocol), Some(host)) => return format!("Allow network access to {protocol}://{host}"),
      (None, Some(host)) => return format!("Allow network access to {host}"),
      _ => {}
    }
  }
  item
    .get("command")
    .and_then(Value::as_str)
    .filter(|s| !s.trim().is_empty())
    .or_else(|| params.get("reason").and_then(Value::as_str).filter(|s| !s.trim().is_empty()))
    .unwrap_or("Codex tool approval")
    .to_owned()
}

async fn permission_decision(cx: &acp::v1::ConnectionTo<acp::Client>, session_id: &str, notification: &Value) -> &'static str {
  let params = notification.get("params").cloned().unwrap_or(Value::Null);
  let item = params.get("item").unwrap_or(&params);
  let tool_id = item
    .get("id")
    .or_else(|| params.get("itemId"))
    .or_else(|| params.get("approvalId"))
    .and_then(Value::as_str)
    .unwrap_or("codex-approval");
  let title = approval_title(&params, item);
  let kind = notification
    .get("method")
    .and_then(Value::as_str)
    .filter(|method| method.contains("fileChange"))
    .map_or(ToolKind::Execute, |_| ToolKind::Edit);
  let request = RequestPermissionRequest::new(
    SessionId::new(session_id),
    ToolCallUpdate::new(
      ToolCallId::new(tool_id),
      ToolCallUpdateFields::new().title(title).kind(kind).status(ToolCallStatus::Pending).raw_input(params),
    ),
    vec![
      PermissionOption::new("allow-once", "Allow once", PermissionOptionKind::AllowOnce),
      PermissionOption::new("allow-session", "Allow for this session", PermissionOptionKind::AllowAlways),
      PermissionOption::new("reject-once", "Reject", PermissionOptionKind::RejectOnce),
    ],
  );
  let Ok(response) = cx.send_request(request).block_task().await else {
    return "decline";
  };
  match response.outcome {
    RequestPermissionOutcome::Selected(selected) if selected.option_id.0.as_ref() == "allow-session" => "acceptForSession",
    RequestPermissionOutcome::Selected(selected) if selected.option_id.0.as_ref().starts_with("allow") => "accept",
    _ => "decline",
  }
}

fn to_acp_error(error: AcpError) -> acp::Error {
  acp::Error::internal_error().data(error.to_string())
}

fn to_session_resume_error(error: AcpError) -> acp::Error {
  if is_thread_not_found_error(&error) {
    return acp::Error::new(acp::ErrorCode::RESOURCE_NOT_FOUND.value(), error.to_string());
  }
  to_acp_error(error)
}

fn is_thread_not_found_error(error: &AcpError) -> bool {
  let AcpError::Protocol { code, message, .. } = error else {
    return false;
  };
  if *code == Some(acp::ErrorCode::RESOURCE_NOT_FOUND.value()) {
    return true;
  }
  let lower = message.to_ascii_lowercase();
  lower.contains("not found") || lower.contains("no rollout found") || lower.contains("does not exist")
}

#[cfg(test)]
mod tests;
