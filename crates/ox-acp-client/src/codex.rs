//! Codex app-server transport adapter.
//!
//! Codex and ACP both use newline-delimited JSON-RPC, but their method and
//! object vocabularies are intentionally different. This module keeps that
//! translation at the process boundary and presents the rest of ox with the
//! existing ACP v1 connection contract. The runner therefore owns one session
//! model and one event projection path.

use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol as acp;
use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
  AgentCapabilities, CloseSessionRequest, CloseSessionResponse, ContentBlock, ContentChunk, Implementation, InitializeRequest,
  InitializeResponse, NewSessionRequest, NewSessionResponse, PermissionOption, PermissionOptionKind, PromptCapabilities, PromptRequest,
  PromptResponse, RequestPermissionOutcome, RequestPermissionRequest, SessionCapabilities, SessionCloseCapabilities, SessionConfigOption,
  SessionConfigOptionCategory, SessionConfigSelectOption, SessionId, SessionNotification, SessionResumeCapabilities,
  SessionSystemPromptCapabilities, SessionUpdate, StopReason, SystemPrompt, TextContent, ToolCallId, ToolCallStatus, ToolCallUpdate,
  ToolCallUpdateFields, ToolKind,
};
use dashmap::DashMap;
use ox_llm::config::AcpProviderConfig;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::{Mutex, broadcast, oneshot};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use crate::connection::{AcpConnection, AcpError};

const CODEX_BUFFER: usize = 64 * 1024;

struct CodexRpc {
  stdin: Mutex<ChildStdin>,
  pending: Arc<DashMap<u64, oneshot::Sender<Result<Value, AcpError>>>>,
  notifications: broadcast::Sender<Value>,
  next_id: std::sync::atomic::AtomicU64,
  provider: String,
  _reader: JoinHandle<()>,
}

impl CodexRpc {
  async fn start(provider: String, stdin: ChildStdin, stdout: ChildStdout, startup_timeout: Duration) -> Result<Arc<Self>, AcpError> {
    let (notifications, _) = broadcast::channel(256);
    let (ready_tx, ready_rx) = oneshot::channel();
    let provider_for_reader = provider.clone();
    let pending: Arc<DashMap<u64, oneshot::Sender<Result<Value, AcpError>>>> = Arc::new(DashMap::new());
    let pending_for_reader = Arc::clone(&pending);
    let notifications_for_reader = notifications.clone();
    let reader = tokio::spawn(async move {
      let mut lines = BufReader::new(stdout).lines();
      let _ = ready_tx.send(());
      while let Ok(Some(line)) = lines.next_line().await {
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
          continue;
        };
        if value.get("method").is_some() {
          let _ = notifications_for_reader.send(value);
        } else if let Some(id) = value.get("id").and_then(Value::as_u64)
          && let Some((_, tx)) = pending_for_reader.remove(&id)
        {
          let result = if let Some(error) = value.get("error") {
            Err(AcpError::Protocol {
              provider: provider_for_reader.clone(),
              code: error.get("code").and_then(Value::as_i64).map(|v| v as i32),
              message: error.get("message").and_then(Value::as_str).unwrap_or("Codex app-server request failed").to_owned(),
            })
          } else {
            Ok(value.get("result").cloned().unwrap_or(Value::Null))
          };
          let _ = tx.send(result);
        }
      }
      let ids: Vec<u64> = pending_for_reader.iter().map(|entry| *entry.key()).collect();
      for id in ids {
        if let Some((_, tx)) = pending_for_reader.remove(&id) {
          let _ = tx.send(Err(AcpError::Closed(provider_for_reader.clone())));
        }
      }
    });
    timeout(startup_timeout, ready_rx)
      .await
      .map_err(|_| AcpError::Timeout { provider: provider.clone(), operation: "codex reader" })?
      .map_err(|_| AcpError::Closed(provider.clone()))?;
    let rpc = Arc::new(Self {
      stdin: Mutex::new(stdin),
      pending,
      notifications,
      next_id: std::sync::atomic::AtomicU64::new(1),
      provider,
      _reader: reader,
    });
    rpc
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
    rpc.notify("initialized", json!({})).await?;
    Ok(rpc)
  }

  async fn request(&self, method: &str, params: Value, budget: Duration) -> Result<Value, AcpError> {
    let id = self.next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let (tx, rx) = oneshot::channel();
    self.pending.insert(id, tx);
    let line = serde_json::to_vec(&json!({
        "id": id,
        "method": method,
        "params": params,
    }))
    .map_err(|error| AcpError::Protocol {
      provider: self.provider.clone(),
      code: None,
      message: format!("Codex request serialization failed: {error}"),
    })?;
    let write_result = {
      let mut stdin = self.stdin.lock().await;
      match stdin.write_all(&line).await {
        Ok(()) => stdin.write_all(b"\n").await,
        Err(error) => Err(error),
      }
    };
    if let Err(error) = write_result {
      self.pending.remove(&id);
      return Err(AcpError::Process { provider: self.provider.clone(), message: format!("Codex stdin write failed: {error}") });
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
    let line = serde_json::to_vec(&json!({ "method": method, "params": params })).map_err(|error| AcpError::Protocol {
      provider: self.provider.clone(),
      code: None,
      message: format!("Codex notification serialization failed: {error}"),
    })?;
    let mut stdin = self.stdin.lock().await;
    stdin
      .write_all(&line)
      .await
      .map_err(|error| AcpError::Process { provider: self.provider.clone(), message: format!("Codex stdin write failed: {error}") })?;
    stdin
      .write_all(b"\n")
      .await
      .map_err(|error| AcpError::Process { provider: self.provider.clone(), message: format!("Codex stdin write failed: {error}") })
  }

  async fn respond(&self, id: u64, result: Value) -> Result<(), AcpError> {
    let line = serde_json::to_vec(&json!({ "id": id, "result": result })).map_err(|error| AcpError::Protocol {
      provider: self.provider.clone(),
      code: None,
      message: format!("Codex response serialization failed: {error}"),
    })?;
    let mut stdin = self.stdin.lock().await;
    stdin.write_all(&line).await.map_err(|error| AcpError::Process {
      provider: self.provider.clone(),
      message: format!("Codex approval response failed: {error}"),
    })?;
    stdin
      .write_all(b"\n")
      .await
      .map_err(|error| AcpError::Process { provider: self.provider.clone(), message: format!("Codex approval response failed: {error}") })
  }
}

#[derive(Default)]
struct SessionState {
  model: Option<String>,
  effort: Option<String>,
  active_turn: Option<String>,
}

struct ProxyState {
  rpc: Arc<CodexRpc>,
  sessions: DashMap<String, SessionState>,
  models: Vec<String>,
  reasoning_efforts: Vec<String>,
  request_timeout: Duration,
  permission_mode: ox_llm::config::AcpPermissionMode,
}

/// Spawn a Codex app-server and expose it as the ACP v1 connection expected by
/// the existing runner. The child process remains owned by [`AcpHub`].
pub(crate) async fn spawn_connection(
  provider: String,
  stdin: ChildStdin,
  stdout: ChildStdout,
  cfg: &AcpProviderConfig,
  _permission_mode: ox_llm::config::AcpPermissionMode,
  permission_handler: Option<Arc<dyn crate::connection::PermissionHandler>>,
  startup_timeout: Duration,
) -> Result<AcpConnection, AcpError> {
  let rpc = CodexRpc::start(provider.clone(), stdin, stdout, startup_timeout).await?;
  let (models, reasoning_efforts) = discover_models(&rpc, cfg.timeout.request).await;
  let state = Arc::new(ProxyState {
    rpc,
    sessions: DashMap::new(),
    models,
    reasoning_efforts,
    request_timeout: Duration::from_millis(cfg.timeout.request),
    permission_mode: cfg.permission_mode,
  });
  let (client_side, proxy_side) = tokio::io::duplex(CODEX_BUFFER);
  let (client_read, client_write) = tokio::io::split(client_side);
  let (proxy_read, proxy_write) = tokio::io::split(proxy_side);
  tokio::spawn(run_proxy(state, proxy_read, proxy_write));
  AcpConnection::connect(provider, client_write, client_read, cfg.permission_mode, permission_handler, startup_timeout).await
}

async fn discover_models(rpc: &Arc<CodexRpc>, request_ms: u64) -> (Vec<String>, Vec<String>) {
  let result = rpc.request("model/list", json!({ "includeHidden": false }), Duration::from_millis(request_ms.max(1))).await;
  result.ok().map_or_else(|| (Vec::new(), Vec::new()), model_options_from_response)
}

fn model_options_from_response(value: Value) -> (Vec<String>, Vec<String>) {
  let items = value
    .get("data")
    .and_then(Value::as_array)
    .or_else(|| value.get("data").and_then(|data| data.get("items")).and_then(Value::as_array))
    .cloned()
    .unwrap_or_default();
  let mut models = Vec::new();
  let mut efforts = Vec::new();
  for model in items {
    if let Some(id) = model.get("model").and_then(Value::as_str).or_else(|| model.get("id").and_then(Value::as_str)) {
      models.push(id.to_owned());
    }
    if let Some(values) = model.get("supportedReasoningEfforts").and_then(Value::as_array) {
      for value in values {
        if let Some(effort) = value
          .get("reasoningEffort")
          .and_then(Value::as_str)
          .or_else(|| value.get("effort").and_then(Value::as_str))
          .filter(|effort| !effort.is_empty())
        {
          if !efforts.iter().any(|existing| existing == effort) {
            efforts.push(effort.to_owned());
          }
        }
      }
    }
  }
  (models, efforts)
}

async fn run_proxy<R, W>(state: Arc<ProxyState>, read: R, write: W)
where
  R: tokio::io::AsyncRead + Unpin + Send + 'static,
  W: AsyncWrite + Unpin + Send + 'static,
{
  let transport = acp::ByteStreams::new(write.compat_write(), read.compat());
  let new_state = Arc::clone(&state);
  let prompt_state = Arc::clone(&state);
  let resume_state = Arc::clone(&state);
  let load_state = Arc::clone(&state);
  let set_state = Arc::clone(&state);
  let cancel_state = Arc::clone(&state);
  let close_state = Arc::clone(&state);
  let _ = acp::Agent
        .v1()
        .name("codex-app-server")
        .on_receive_request(
            move |_request: InitializeRequest,
                  responder: acp::v1::Responder<InitializeResponse>,
                  _cx: acp::v1::ConnectionTo<acp::Client>| {
                async move {
                    let session_caps = SessionCapabilities::new()
                        .system_prompt(SessionSystemPromptCapabilities::new())
                        .resume(SessionResumeCapabilities::new())
                        .close(SessionCloseCapabilities::new());
                    let response = InitializeResponse::new(ProtocolVersion::V1)
                        .agent_info(Implementation::new("codex-app-server", "0.180.0"))
                        .agent_capabilities(
                            AgentCapabilities::new()
                                .load_session(true)
                                .prompt_capabilities(PromptCapabilities::new().image(false))
                                .session_capabilities(session_caps),
                        );
                    responder.respond(response)
                }
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            move |request: NewSessionRequest,
                  responder: acp::v1::Responder<NewSessionResponse>,
                  _cx: acp::v1::ConnectionTo<acp::Client>| {
                let state = Arc::clone(&new_state);
                async move {
                    let prompt = request.system_prompt.and_then(system_prompt_text);
                    let mut params = json!({ "cwd": request.cwd.to_string_lossy() });
                    if let Some(model) = state.models.first() {
                        params["model"] = Value::String(model.clone());
                    }
                    if let Some(prompt) = prompt {
                        params["developerInstructions"] = Value::String(prompt);
                    }
                    let response = state.rpc.request("thread/start", params, state.request_timeout).await;
                    match response {
                        Ok(value) => {
                            let thread_id = value
                                .get("thread")
                                .and_then(|thread| thread.get("id"))
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            if thread_id.is_empty() {
                                return responder.respond_with_error(acp::Error::internal_error()
                                    .data("Codex thread/start returned no thread id"));
                            }
                            state.sessions.insert(thread_id.clone(), SessionState::default());
                            let mut options = if state.models.is_empty() {
                                Vec::new()
                            } else {
                                let current = state.models[0].clone();
                                let choices: Vec<SessionConfigSelectOption> = state
                                    .models
                                    .iter()
                                    .map(|model| {
                                        SessionConfigSelectOption::new(model.clone(), model.clone())
                                    })
                                    .collect();
                                vec![SessionConfigOption::select(
                                    "model",
                                    "Model",
                                    current,
                                    choices,
                                )
                                .category(SessionConfigOptionCategory::Model)]
                            };
                            if !state.reasoning_efforts.is_empty() {
                                let current = state.reasoning_efforts[0].clone();
                                let choices: Vec<SessionConfigSelectOption> = state
                                    .reasoning_efforts
                                    .iter()
                                    .map(|effort| {
                                        SessionConfigSelectOption::new(effort.clone(), effort.clone())
                                    })
                                    .collect();
                                options.push(
                                    SessionConfigOption::select(
                                        "effort",
                                        "Reasoning effort",
                                        current,
                                        choices,
                                    )
                                    .category(SessionConfigOptionCategory::ThoughtLevel),
                                );
                            }
                            responder.respond(
                                NewSessionResponse::new(SessionId::new(thread_id))
                                    .config_options(options),
                            )
                        }
                        Err(error) => responder.respond_with_error(to_acp_error(error)),
                    }
                }
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            move |request: acp::v1::schema::ResumeSessionRequest,
                  responder: acp::v1::Responder<acp::v1::schema::ResumeSessionResponse>,
                  _cx: acp::v1::ConnectionTo<acp::Client>| {
                let state = Arc::clone(&resume_state);
                async move {
                    let id = request.session_id.0.to_string();
                    let result = state
                        .rpc
                        .request(
                            "thread/resume",
                            json!({ "threadId": id, "cwd": request.cwd.to_string_lossy() }),
                            state.request_timeout,
                        )
                        .await;
                    match result {
                        Ok(_) => {
                            state.sessions.entry(id.clone()).or_default();
                            responder.respond(acp::v1::schema::ResumeSessionResponse::new())
                        }
                        Err(error) => responder.respond_with_error(to_acp_error(error)),
                    }
                }
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            move |request: acp::v1::schema::LoadSessionRequest,
                  responder: acp::v1::Responder<acp::v1::schema::LoadSessionResponse>,
                  _cx: acp::v1::ConnectionTo<acp::Client>| {
                let state = Arc::clone(&load_state);
                async move {
                    let id = request.session_id.0.to_string();
                    let result = state
                        .rpc
                        .request(
                            "thread/resume",
                            json!({ "threadId": id, "cwd": request.cwd.to_string_lossy() }),
                            state.request_timeout,
                        )
                        .await;
                    match result {
                        Ok(_) => {
                            state.sessions.entry(id.clone()).or_default();
                            responder.respond(acp::v1::schema::LoadSessionResponse::new())
                        }
                        Err(error) => responder.respond_with_error(to_acp_error(error)),
                    }
                }
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            move |request: acp::v1::schema::SetSessionConfigOptionRequest,
                  responder: acp::v1::Responder<acp::v1::schema::SetSessionConfigOptionResponse>,
                  _cx: acp::v1::ConnectionTo<acp::Client>| {
                let state = Arc::clone(&set_state);
                async move {
                    let id = request.session_id.0.to_string();
                    if let Some(mut entry) = state.sessions.get_mut(&id) {
                        let value = match request.value {
                            acp::v1::schema::SessionConfigOptionValue::ValueId { value } => {
                                value.0.to_string()
                            }
                            acp::v1::schema::SessionConfigOptionValue::Boolean { value } => {
                                value.to_string()
                            }
                            _ => String::new(),
                        };
                        match request.config_id.0.as_ref() {
                            "model" => entry.model = Some(value),
                            "effort" | "reasoning_effort" => {
                                entry.effort = Some(value)
                            }
                            _ => {}
                        }
                    }
                    responder.respond(acp::v1::schema::SetSessionConfigOptionResponse::new(
                        Vec::new(),
                    ))
                }
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            move |request: CloseSessionRequest,
                  responder: acp::v1::Responder<CloseSessionResponse>,
                  _cx: acp::v1::ConnectionTo<acp::Client>| {
                let state = Arc::clone(&close_state);
                async move {
                    state.sessions.remove(request.session_id.0.as_ref());
                    responder.respond(CloseSessionResponse::new())
                }
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            move |request: PromptRequest,
                  responder: acp::v1::Responder<PromptResponse>,
                  cx: acp::v1::ConnectionTo<acp::Client>| {
                let state = Arc::clone(&prompt_state);
                async move {
                    let task_cx = cx.clone();
                    let _ = cx.spawn(async move {
                        let sid = request.session_id.0.to_string();
                        let text = request
                            .prompt
                            .into_iter()
                            .filter_map(|block| match block {
                                ContentBlock::Text(text) => Some(text.text),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        let session = state.sessions.entry(sid.clone()).or_default();
                        let model = session.model.clone();
                        let effort = session.effort.clone();
                        drop(session);
                        let mut params = json!({
                            "threadId": sid,
                            "input": [{ "type": "text", "text": text }]
                        });
                        if let Some(model) = model { params["model"] = Value::String(model); }
                        if let Some(effort) = effort { params["effort"] = Value::String(effort); }
                        let mut updates = state.rpc.notifications.subscribe();
                        let result = state.rpc.request("turn/start", params, state.request_timeout).await;
                        let response = match result {
                            Ok(value) => {
                                let turn_id = value
                                    .get("turn")
                                    .and_then(|turn| turn.get("id"))
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_owned();
                                if let Some(mut session) = state.sessions.get_mut(&sid) {
                                    session.active_turn = Some(turn_id);
                                }
                                loop {
                                    match updates.recv().await {
                                        Ok(notification)
                                            if notification_matches(&notification, "turn/completed", &sid) =>
                                        {
                                            if let Some(mut session) = state.sessions.get_mut(&sid) {
                                                session.active_turn = None;
                                            }
                                            let completed = notification
                                                .get("params")
                                                .and_then(|params| params.get("turn"))
                                                .and_then(|turn| turn.get("status"))
                                                .and_then(Value::as_str)
                                                == Some("completed");
                                            break PromptResponse::new(if completed {
                                                StopReason::EndTurn
                                            } else {
                                                StopReason::Refusal
                                            });
                                        }
                                        Ok(notification) if notification_matches(&notification, "turn/failed", &sid) => {
                                            if let Some(mut session) = state.sessions.get_mut(&sid) {
                                                session.active_turn = None;
                                            }
                                            break PromptResponse::new(StopReason::Refusal);
                                        }
                                        Ok(notification) => {
                                            if let Some(id) = notification.get("id").and_then(Value::as_u64)
                                                && let Some(method) = notification.get("method").and_then(Value::as_str)
                                                && method.contains("requestApproval")
                                            {
                                                let decision = match state.permission_mode {
                                                    ox_llm::config::AcpPermissionMode::AutoAllow => "accept",
                                                    ox_llm::config::AcpPermissionMode::Deny => "decline",
                                                    ox_llm::config::AcpPermissionMode::Bridge => {
                                                        permission_decision(&task_cx, &sid, &notification)
                                                            .await
                                                    }
                                                };
                                                let response = if method.contains("permissions/requestApproval") {
                                                    let granted = matches!(decision, "accept" | "acceptForSession");
                                                    json!({ "permissions": if decision == "accept" {
                                                        notification.get("params")
                                                            .and_then(|params| params.get("permissions"))
                                                            .cloned()
                                                            .unwrap_or_else(|| json!([]))
                                                    } else if granted {
                                                        notification.get("params")
                                                            .and_then(|params| params.get("permissions"))
                                                            .cloned()
                                                            .unwrap_or_else(|| json!([]))
                                                    } else { json!([]) }, "scope": if decision == "acceptForSession" { "session" } else { "turn" } })
                                                } else {
                                                    json!({ "decision": decision })
                                                };
                                                let _ = state.rpc.respond(id, response).await;
                                                continue;
                                            }
                                            let _ = forward_notification(&task_cx, &sid, &notification).await;
                                        }
                                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                                        Err(_) => break PromptResponse::new(StopReason::Refusal),
                                    }
                                }
                            }
                            Err(error) => return Err(to_acp_error(error)),
                        };
                        responder.respond(response)
                    });
                    Ok(())
                }
            },
            acp::on_receive_request!(),
        )
        .on_receive_notification(
            move |request: acp::v1::schema::CancelNotification,
                  _cx: acp::v1::ConnectionTo<acp::Client>| {
                let state = Arc::clone(&cancel_state);
                async move {
                    let thread_id = request.session_id.0.to_string();
                    let turn_id = state
                        .sessions
                        .get(&thread_id)
                        .and_then(|session| session.active_turn.clone())
                        .unwrap_or_default();
                    let _ = state
                        .rpc
                        .request(
                            "turn/interrupt",
                            json!({ "threadId": thread_id, "turnId": turn_id }),
                            state.request_timeout,
                        )
                        .await;
                    Ok(())
                }
            },
            acp::on_receive_notification!(),
        )
        .connect_with(transport, async move |cx| {
            tokio::select! {
                () = cx.incoming_closed() => {}
            }
            Ok(())
        })
        .await;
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

fn notification_matches(value: &Value, method: &str, thread_id: &str) -> bool {
  value.get("method").and_then(Value::as_str) == Some(method)
    && value.get("params").and_then(|params| params.get("threadId")).and_then(Value::as_str) == Some(thread_id)
}

async fn forward_notification(cx: &acp::v1::ConnectionTo<acp::Client>, session_id: &str, value: &Value) -> Result<(), acp::Error> {
  let method = value.get("method").and_then(Value::as_str).unwrap_or_default();
  let params = value.get("params").cloned().unwrap_or(Value::Null);
  let update = match method {
    "item/agentMessage/delta" => params
      .get("delta")
      .and_then(Value::as_str)
      .map(|delta| SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(delta))))),
    "item/agentReasoning/delta" => params
      .get("delta")
      .and_then(Value::as_str)
      .map(|delta| SessionUpdate::AgentThoughtChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(delta))))),
    "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => params
      .get("delta")
      .and_then(Value::as_str)
      .map(|delta| SessionUpdate::AgentThoughtChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(delta))))),
    "item/commandExecution/outputDelta" => params.get("itemId").or_else(|| params.get("id")).and_then(Value::as_str).map(|id| {
      let delta = params.get("delta").and_then(Value::as_str).unwrap_or_default();
      SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
        ToolCallId::new(id),
        ToolCallUpdateFields::new().status(ToolCallStatus::InProgress).content(vec![acp::v1::schema::ToolCallContent::Content(
          acp::v1::schema::Content::new(ContentBlock::Text(TextContent::new(delta))),
        )]),
      ))
    }),
    "item/started" => params.get("item").and_then(tool_call_from_item).map(SessionUpdate::ToolCall),
    "item/completed" => params.get("item").and_then(tool_update_from_item).map(SessionUpdate::ToolCallUpdate),
    _ => None,
  };
  if let Some(update) = update {
    cx.send_notification(SessionNotification::new(SessionId::new(session_id), update))
      .map_err(|error| acp::Error::internal_error().data(error.to_string()))?;
  }
  Ok(())
}

fn tool_call_from_item(item: &Value) -> Option<acp::v1::schema::ToolCall> {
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
  let mut call =
    acp::v1::schema::ToolCall::new(ToolCallId::new(id), title).name(name.to_owned()).kind(kind).status(ToolCallStatus::InProgress);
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
    Some("completed") => ToolCallStatus::Completed,
    Some("failed" | "declined") => ToolCallStatus::Failed,
    Some("inProgress") => ToolCallStatus::InProgress,
    _ => match item_type {
      "fileChange" => match item.get("status").and_then(Value::as_str) {
        Some("applied") => ToolCallStatus::Completed,
        Some("failed" | "rejected") => ToolCallStatus::Failed,
        _ => ToolCallStatus::InProgress,
      },
      _ => ToolCallStatus::Completed,
    },
  };
  let mut fields = ToolCallUpdateFields::new().status(status);
  match item_type {
    "commandExecution" => {
      if let Some(output) = item.get("aggregatedOutput") {
        fields = fields.raw_output(output.clone()).content(vec![acp::v1::schema::ToolCallContent::Content(acp::v1::schema::Content::new(
          ContentBlock::Text(TextContent::new(output.as_str().unwrap_or_default().to_owned())),
        ))]);
      }
    }
    "fileChange" => {
      if let Some(changes) = item.get("changes").and_then(Value::as_array) {
        let locations = changes
          .iter()
          .filter_map(|change| change.get("path").and_then(Value::as_str))
          .map(acp::v1::schema::ToolCallLocation::new)
          .collect::<Vec<_>>();
        if !locations.is_empty() {
          fields = fields.locations(locations);
        }
      }
      fields = fields.raw_output(item.get("changes").cloned());
    }
    _ => {}
  }
  Some(ToolCallUpdate::new(ToolCallId::new(id), fields))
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
  let title =
    item.get("command").and_then(Value::as_str).or_else(|| params.get("reason").and_then(Value::as_str)).unwrap_or("Codex tool approval");
  let kind = notification
    .get("method")
    .and_then(Value::as_str)
    .filter(|method| method.contains("fileChange"))
    .map_or(ToolKind::Execute, |_| ToolKind::Edit);
  let request = RequestPermissionRequest::new(
    SessionId::new(session_id),
    ToolCallUpdate::new(
      ToolCallId::new(tool_id),
      ToolCallUpdateFields::new().title(title.to_owned()).kind(kind).status(ToolCallStatus::Pending).raw_input(params),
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

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn command_items_project_to_acp_tool_lifecycle() {
    let item = json!({
        "type": "commandExecution",
        "id": "cmd-1",
        "command": "git status",
        "cwd": "/tmp",
        "status": "inProgress"
    });
    let call = tool_call_from_item(&item).expect("command tool call");
    assert_eq!(call.tool_call_id.0.as_ref(), "cmd-1");
    assert_eq!(call.kind, ToolKind::Execute);
    assert_eq!(call.status, ToolCallStatus::InProgress);
    assert_eq!(call.raw_input.as_ref().and_then(|v| v.get("command")), Some(&json!("git status")));

    let completed = json!({
        "type": "commandExecution",
        "id": "cmd-1",
        "status": "completed",
        "aggregatedOutput": "clean"
    });
    let update = tool_update_from_item(&completed).expect("command tool update");
    assert_eq!(update.tool_call_id.0.as_ref(), "cmd-1");
    assert_eq!(update.fields.status, Some(ToolCallStatus::Completed));
    assert_eq!(update.fields.raw_output, Some(json!("clean")));
  }

  #[test]
  fn unknown_items_are_left_to_future_codex_adapters() {
    assert!(tool_call_from_item(&json!({ "type": "plan", "id": "plan-1" })).is_none());
    assert!(tool_update_from_item(&json!({ "type": "plan", "id": "plan-1" })).is_none());
  }

  #[test]
  fn model_list_accepts_codex_v2_data_array() {
    let (models, efforts) = model_options_from_response(json!({
        "data": [
            {
                "id": "gpt-5",
                "model": "gpt-5-codex",
                "supportedReasoningEfforts": [{ "reasoningEffort": "high" }]
            },
            { "id": "fallback", "supportedReasoningEfforts": [{ "effort": "low" }] }
        ]
    }));
    assert_eq!(models, vec!["gpt-5-codex", "fallback"]);
    assert_eq!(efforts, vec!["high", "low"]);
  }
}
