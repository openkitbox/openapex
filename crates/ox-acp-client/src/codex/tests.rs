use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::v1::schema::{
  ContentBlock, PermissionOptionKind, RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
  SelectedPermissionOutcome, SessionConfigKind, SessionUpdate, StopReason, TextContent, ToolCallContent, ToolCallStatus, ToolKind,
};
use ox_llm::config::{AcpInstructionMode, AcpPermissionMode, AcpProcessMode, AcpProviderConfig, AcpTimeoutConfig};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::sync::{Mutex, Notify, oneshot};

use super::*;
use crate::connection::{PermissionFuture, PermissionHandler, discover_from_session_options};

fn test_cfg(permission_mode: AcpPermissionMode) -> AcpProviderConfig {
  AcpProviderConfig {
    command: Vec::new(),
    cwd: None,
    environment: BTreeMap::new(),
    process_mode: AcpProcessMode::Shared,
    permission_mode,
    probe_models: true,
    forward_mcp: false,
    inject_instructions: AcpInstructionMode::None,
    system_prompt: None,
    instruction_files: Vec::new(),
    timeout: AcpTimeoutConfig { startup: 5_000, request: 5_000 },
    models: Vec::new(),
  }
}

struct FakeCodex {
  lines: tokio::io::Lines<BufReader<DuplexStream>>,
  writer: DuplexStream,
}

impl FakeCodex {
  fn pair() -> (DuplexStream, DuplexStream, Self) {
    let (adapter_write, codex_read) = tokio::io::duplex(256 * 1024);
    let (codex_write, adapter_read) = tokio::io::duplex(256 * 1024);
    (adapter_write, adapter_read, Self { lines: BufReader::new(codex_read).lines(), writer: codex_write })
  }

  async fn recv(&mut self) -> Option<Value> {
    let line = self.lines.next_line().await.ok()??;
    serde_json::from_str(&line).ok()
  }

  async fn recv_timed(&mut self) -> Value {
    tokio::time::timeout(Duration::from_secs(3), self.recv())
      .await
      .expect("timed out waiting for frame from codex adapter")
      .expect("adapter closed stdin unexpectedly")
  }

  async fn send(&mut self, value: &Value) {
    let mut raw = serde_json::to_vec(value).expect("serialize fake codex frame");
    raw.push(b'\n');
    self.writer.write_all(&raw).await.expect("write fake codex frame");
    self.writer.flush().await.expect("flush fake codex frame");
  }

  async fn reply_ok(&mut self, id: &Value, result: Value) {
    self.send(&json!({ "id": id, "result": result })).await;
  }

  async fn reply_err(&mut self, id: &Value, code: i32, message: &str) {
    self.send(&json!({ "id": id, "error": { "code": code, "message": message } })).await;
  }

  async fn handshake(&mut self, user_agent: &str, models_pages: &[Value]) {
    let init = self.recv_timed().await;
    assert_eq!(init.get("method").and_then(Value::as_str), Some("initialize"));
    self.reply_ok(&init["id"], json!({ "userAgent": user_agent })).await;

    let initialized = self.recv_timed().await;
    assert_eq!(initialized.get("method").and_then(Value::as_str), Some("initialized"));

    for (idx, page) in models_pages.iter().enumerate() {
      let req = self.recv_timed().await;
      assert_eq!(req.get("method").and_then(Value::as_str), Some("model/list"));
      if idx > 0 {
        let prev_cursor = models_pages[idx - 1].get("nextCursor").and_then(Value::as_str);
        assert_eq!(req["params"].get("cursor").and_then(Value::as_str), prev_cursor);
      }
      self.reply_ok(&req["id"], page.clone()).await;
    }
  }
}

struct RecordedApproval {
  session_id: String,
  title: Option<String>,
  kind: Option<ToolKind>,
}

struct ScriptedPermissionHandler {
  recorded: Arc<Mutex<Vec<RecordedApproval>>>,
  pick_kind: PermissionOptionKind,
}

impl ScriptedPermissionHandler {
  fn new(pick_kind: PermissionOptionKind) -> (Self, Arc<Mutex<Vec<RecordedApproval>>>) {
    let recorded = Arc::new(Mutex::new(Vec::new()));
    (Self { recorded: Arc::clone(&recorded), pick_kind }, recorded)
  }
}

impl PermissionHandler for ScriptedPermissionHandler {
  fn handle<'a>(&'a self, _provider: &'a str, request: RequestPermissionRequest) -> PermissionFuture<'a> {
    let recorded = Arc::clone(&self.recorded);
    let pick_kind = self.pick_kind;
    Box::pin(async move {
      recorded.lock().await.push(RecordedApproval {
        session_id: request.session_id.0.to_string(),
        title: request.tool_call.fields.title.clone(),
        kind: request.tool_call.fields.kind,
      });
      let option =
        request.options.iter().find(|opt| opt.kind == pick_kind).map(|opt| opt.option_id.clone()).expect("matching permission option");
      RequestPermissionResponse::new(RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(option)))
    })
  }
}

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
  let (models, next_cursor) = parse_model_list_page(&json!({
      "data": [
          {
              "id": "gpt-5",
              "model": "gpt-5-codex",
              "supportedReasoningEfforts": [{ "reasoningEffort": "high" }]
          },
          { "id": "fallback", "supportedReasoningEfforts": [{ "effort": "low" }] }
      ]
  }));
  let model_ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
  assert_eq!(model_ids, vec!["gpt-5-codex", "fallback"]);
  assert_eq!(models[0].supported_efforts, vec!["high"]);
  assert_eq!(models[1].supported_efforts, vec!["low"]);
  assert!(next_cursor.is_none());
}

#[tokio::test]
async fn concurrent_sessions_isolate_streams_and_approvals_by_thread_id() {
  let (adapter_write, adapter_read, mut codex) = FakeCodex::pair();
  let (handler, recorded_approvals) = ScriptedPermissionHandler::new(PermissionOptionKind::AllowOnce);
  let approval_replies = Arc::new(Mutex::new(Vec::<Value>::new()));
  let approval_replies_server = Arc::clone(&approval_replies);
  let (done_tx, done_rx) = oneshot::channel::<()>();

  let server = tokio::spawn(async move {
    codex
      .handshake(
        "codex-cli/0.180.0",
        &[json!({ "data": [{ "id": "gpt-5.4", "model": "gpt-5.4", "isDefault": true, "supportedReasoningEfforts": [{ "reasoningEffort": "medium" }] }] })],
      )
      .await;

    // Two thread/start calls
    for thread_id in ["thread-a", "thread-b"] {
      let req = codex.recv_timed().await;
      assert_eq!(req["method"], "thread/start");
      codex.reply_ok(&req["id"], json!({ "thread": { "id": thread_id }, "model": "gpt-5.4", "reasoningEffort": "medium" })).await;
    }

    // Two concurrent turn/start calls
    let mut started = Vec::new();
    for _ in 0..2 {
      let req = codex.recv_timed().await;
      assert_eq!(req["method"], "turn/start");
      let tid = req["params"]["threadId"].as_str().expect("threadId").to_owned();
      let turn_id = format!("turn-{tid}");
      codex.reply_ok(&req["id"], json!({ "turn": { "id": turn_id } })).await;
      started.push(tid);
    }
    started.sort();
    assert_eq!(started, vec!["thread-a", "thread-b"]);

    // Interleave deltas, tool calls, and one approval per thread (with string & integer RequestIds)
    codex.send(&json!({ "method": "item/agentMessage/delta", "params": { "threadId": "thread-a", "delta": "alpha-1 " } })).await;
    codex.send(&json!({ "method": "item/agentMessage/delta", "params": { "threadId": "thread-b", "delta": "beta-1 " } })).await;
    codex
      .send(&json!({
        "method": "item/started",
        "params": { "threadId": "thread-a", "item": { "type": "commandExecution", "id": "tool-a", "command": "echo a" } }
      }))
      .await;
    codex
      .send(&json!({
        "method": "item/started",
        "params": { "threadId": "thread-b", "item": { "type": "fileChange", "id": "tool-b", "changes": [] } }
      }))
      .await;
    codex
      .send(&json!({
        "id": "appr-a",
        "method": "item/commandExecution/requestApproval",
        "params": { "threadId": "thread-a", "itemId": "tool-a", "command": "echo a" }
      }))
      .await;
    codex
      .send(&json!({
        "id": 42,
        "method": "item/fileChange/requestApproval",
        "params": { "threadId": "thread-b", "itemId": "tool-b", "reason": "Edit file b" }
      }))
      .await;

    // Collect the two approval responses; wait briefly to ensure NO duplicate third response arrives
    let r1 = codex.recv_timed().await;
    let r2 = codex.recv_timed().await;
    approval_replies_server.lock().await.push(r1);
    approval_replies_server.lock().await.push(r2);

    let extra = tokio::time::timeout(Duration::from_millis(120), codex.recv()).await;
    assert!(extra.is_err(), "expected exactly 2 approval replies, got unexpected duplicate: {extra:?}");

    codex.send(&json!({ "method": "item/agentMessage/delta", "params": { "threadId": "thread-a", "delta": "alpha-2" } })).await;
    codex.send(&json!({ "method": "item/agentMessage/delta", "params": { "threadId": "thread-b", "delta": "beta-2" } })).await;
    codex.send(&json!({ "method": "turn/completed", "params": { "threadId": "thread-a", "turn": { "id": "turn-thread-a", "status": "completed" } } })).await;
    codex.send(&json!({ "method": "turn/completed", "params": { "threadId": "thread-b", "turn": { "id": "turn-thread-b", "status": "completed" } } })).await;
    let _ = done_rx.await;
  });

  let conn = spawn_connection_io(
    "codex".to_owned(),
    adapter_write,
    adapter_read,
    &test_cfg(AcpPermissionMode::Bridge),
    Some(Arc::new(handler)),
    Duration::from_secs(5),
  )
  .await
  .expect("connect codex");

  let s_a = conn.new_session(PathBuf::from("/tmp"), None, Vec::new(), Duration::from_secs(5)).await.expect("session a");
  let s_b = conn.new_session(PathBuf::from("/tmp"), None, Vec::new(), Duration::from_secs(5)).await.expect("session b");
  assert_eq!(s_a.session_id.0.as_ref(), "thread-a");
  assert_eq!(s_b.session_id.0.as_ref(), "thread-b");

  let mut sub_a = conn.subscribe("thread-a");
  let mut sub_b = conn.subscribe("thread-b");

  let (res_a, res_b) = tokio::join!(
    conn.prompt("thread-a".to_owned(), vec![ContentBlock::Text(TextContent::new("hi a"))]),
    conn.prompt("thread-b".to_owned(), vec![ContentBlock::Text(TextContent::new("hi b"))]),
  );
  assert_eq!(res_a.expect("turn a ok").response.stop_reason, StopReason::EndTurn);
  assert_eq!(res_b.expect("turn b ok").response.stop_reason, StopReason::EndTurn);
  let _ = done_tx.send(());
  server.await.expect("server join");

  let mut text_a = String::new();
  let mut tools_a = Vec::new();
  while let Ok(Some(update)) = tokio::time::timeout(Duration::from_millis(80), sub_a.recv()).await {
    match update {
      SessionUpdate::AgentMessageChunk(chunk) => {
        if let ContentBlock::Text(t) = chunk.content {
          text_a.push_str(&t.text);
        }
      }
      SessionUpdate::ToolCall(tc) => tools_a.push(tc.tool_call_id.0.to_string()),
      _ => {}
    }
  }
  let mut text_b = String::new();
  let mut tools_b = Vec::new();
  while let Ok(Some(update)) = tokio::time::timeout(Duration::from_millis(80), sub_b.recv()).await {
    match update {
      SessionUpdate::AgentMessageChunk(chunk) => {
        if let ContentBlock::Text(t) = chunk.content {
          text_b.push_str(&t.text);
        }
      }
      SessionUpdate::ToolCall(tc) => tools_b.push(tc.tool_call_id.0.to_string()),
      _ => {}
    }
  }

  assert_eq!(text_a, "alpha-1 alpha-2");
  assert_eq!(tools_a, vec!["tool-a"]);
  assert_eq!(text_b, "beta-1 beta-2");
  assert_eq!(tools_b, vec!["tool-b"]);

  let replies = approval_replies.lock().await;
  assert_eq!(replies.len(), 2);
  let reply_a = replies.iter().find(|r| r["id"] == json!("appr-a")).expect("string id approval reply");
  assert_eq!(reply_a["result"], json!({ "decision": "accept" }));
  let reply_b = replies.iter().find(|r| r["id"] == json!(42)).expect("integer id approval reply");
  assert_eq!(reply_b["result"], json!({ "decision": "accept" }));

  let approvals = recorded_approvals.lock().await;
  assert_eq!(approvals.len(), 2);
  let mut approved_sessions: Vec<&str> = approvals.iter().map(|a| a.session_id.as_str()).collect();
  approved_sessions.sort_unstable();
  assert_eq!(approved_sessions, vec!["thread-a", "thread-b"]);
}

#[tokio::test]
async fn concurrent_sessions_rejects_overlapping_turn_without_disrupting_active_turn() {
  let (adapter_write, adapter_read, mut codex) = FakeCodex::pair();
  let (handler, recorded_approvals) = ScriptedPermissionHandler::new(PermissionOptionKind::AllowOnce);
  let first_turn_started = Arc::new(Notify::new());
  let first_turn_started_srv = Arc::clone(&first_turn_started);
  let duplicate_rejected = Arc::new(Notify::new());
  let duplicate_rejected_srv = Arc::clone(&duplicate_rejected);
  let (done_tx, done_rx) = oneshot::channel::<()>();

  let server = tokio::spawn(async move {
    codex.handshake("codex-cli/0.180.0", &[json!({ "data": [] })]).await;

    let req = codex.recv_timed().await;
    assert_eq!(req["method"], "thread/start");
    codex.reply_ok(&req["id"], json!({ "thread": { "id": "thread-dup" } })).await;

    // First turn starts
    let turn_req = codex.recv_timed().await;
    assert_eq!(turn_req["method"], "turn/start");
    assert_eq!(turn_req["params"]["threadId"], json!("thread-dup"));
    codex.reply_ok(&turn_req["id"], json!({ "turn": { "id": "turn-1" } })).await;
    first_turn_started_srv.notify_one();

    // Wait until the duplicate prompt has been rejected by the adapter.
    duplicate_rejected_srv.notified().await;

    // Now emit delta + approval + turn/completed for the original active turn.
    // If the duplicate prompt clobbered `thread_routes`, these would be dropped or declined.
    codex.send(&json!({ "method": "item/agentMessage/delta", "params": { "threadId": "thread-dup", "delta": "still-alive" } })).await;
    codex
      .send(&json!({
        "id": "dup-appr-1",
        "method": "item/commandExecution/requestApproval",
        "params": { "threadId": "thread-dup", "itemId": "cmd-dup", "command": "echo ok" }
      }))
      .await;
    let appr_reply = codex.recv_timed().await;
    assert_eq!(appr_reply["id"], json!("dup-appr-1"));
    assert_eq!(appr_reply["result"], json!({ "decision": "accept" }));

    codex
      .send(&json!({
        "method": "turn/completed",
        "params": { "threadId": "thread-dup", "turn": { "id": "turn-1", "status": "completed" } }
      }))
      .await;
    let _ = done_rx.await;
  });

  let conn = spawn_connection_io(
    "codex".to_owned(),
    adapter_write,
    adapter_read,
    &test_cfg(AcpPermissionMode::Bridge),
    Some(Arc::new(handler)),
    Duration::from_secs(5),
  )
  .await
  .expect("connect codex");

  let _ = conn.new_session(PathBuf::from("/tmp"), None, Vec::new(), Duration::from_secs(5)).await.expect("new session");
  let mut sub = conn.subscribe("thread-dup");

  let conn_first = conn.clone();
  let first_handle =
    tokio::spawn(async move { conn_first.prompt("thread-dup".to_owned(), vec![ContentBlock::Text(TextContent::new("first"))]).await });

  first_turn_started.notified().await;

  // Issue overlapping second prompt on the same threadId -> must fail immediately
  let dup_err = tokio::time::timeout(
    Duration::from_secs(2),
    conn.prompt("thread-dup".to_owned(), vec![ContentBlock::Text(TextContent::new("duplicate"))]),
  )
  .await
  .expect("overlapping prompt must fail promptly")
  .expect_err("overlapping prompt on active thread must be rejected");
  assert!(dup_err.to_string().contains("already active"), "unexpected duplicate prompt error: {dup_err}");

  duplicate_rejected.notify_one();

  // Original active turn must still receive its delta, approval, and complete normally.
  let first_res = tokio::time::timeout(Duration::from_secs(3), first_handle)
    .await
    .expect("first turn must complete promptly")
    .expect("first turn task join")
    .expect("first turn must succeed");
  assert_eq!(first_res.response.stop_reason, StopReason::EndTurn);

  let _ = done_tx.send(());
  server.await.expect("server join");

  let mut text = String::new();
  while let Ok(Some(update)) = tokio::time::timeout(Duration::from_millis(80), sub.recv()).await {
    if let SessionUpdate::AgentMessageChunk(chunk) = update
      && let ContentBlock::Text(t) = chunk.content
    {
      text.push_str(&t.text);
    }
  }
  assert_eq!(text, "still-alive");
  assert_eq!(recorded_approvals.lock().await.len(), 1);
}

#[tokio::test]
async fn concurrent_sessions_rejects_overlapping_turn_when_turn_id_empty() {
  let (adapter_write, adapter_read, mut codex) = FakeCodex::pair();
  let duplicate_rejected = Arc::new(Notify::new());
  let duplicate_rejected_srv = Arc::clone(&duplicate_rejected);
  let (done_tx, done_rx) = oneshot::channel::<()>();

  let server = tokio::spawn(async move {
    codex.handshake("codex-cli/0.180.0", &[json!({ "data": [] })]).await;

    let req = codex.recv_timed().await;
    assert_eq!(req["method"], "thread/start");
    codex.reply_ok(&req["id"], json!({ "thread": { "id": "thread-empty-id" } })).await;

    // Reply to turn/start with an empty turn.id so `starting_turn` clears while `active_turn` remains None.
    let turn_req = codex.recv_timed().await;
    assert_eq!(turn_req["method"], "turn/start");
    codex.reply_ok(&turn_req["id"], json!({ "turn": { "id": "" } })).await;

    // Emit a delta so the client deterministically knows `turn/start` has returned and entered the event loop.
    codex.send(&json!({ "method": "item/agentMessage/delta", "params": { "threadId": "thread-empty-id", "delta": "part-1 " } })).await;

    duplicate_rejected_srv.notified().await;

    codex.send(&json!({ "method": "item/agentMessage/delta", "params": { "threadId": "thread-empty-id", "delta": "part-2" } })).await;
    codex
      .send(&json!({
        "method": "turn/completed",
        "params": { "threadId": "thread-empty-id", "turn": { "id": "", "status": "completed" } }
      }))
      .await;
    let _ = done_rx.await;
  });

  let conn = spawn_connection_io(
    "codex".to_owned(),
    adapter_write,
    adapter_read,
    &test_cfg(AcpPermissionMode::AutoAllow),
    None,
    Duration::from_secs(5),
  )
  .await
  .expect("connect codex");

  let _ = conn.new_session(PathBuf::from("/tmp"), None, Vec::new(), Duration::from_secs(5)).await.expect("new session");
  let mut sub = conn.subscribe("thread-empty-id");

  let conn_first = conn.clone();
  let first_handle =
    tokio::spawn(async move { conn_first.prompt("thread-empty-id".to_owned(), vec![ContentBlock::Text(TextContent::new("first"))]).await });

  // Wait for first delta -> proves turn/start has already returned (starting_turn == false, active_turn == None).
  let first_update =
    tokio::time::timeout(Duration::from_secs(2), sub.recv()).await.expect("first delta arrives").expect("subscription open");
  let mut text = String::new();
  if let SessionUpdate::AgentMessageChunk(chunk) = first_update
    && let ContentBlock::Text(t) = chunk.content
  {
    text.push_str(&t.text);
  }
  assert_eq!(text, "part-1 ");

  // Overlapping prompt MUST still be rejected because `active_turn_token` is held.
  let dup_err = tokio::time::timeout(
    Duration::from_secs(2),
    conn.prompt("thread-empty-id".to_owned(), vec![ContentBlock::Text(TextContent::new("duplicate"))]),
  )
  .await
  .expect("overlapping prompt with empty turn id must fail promptly")
  .expect_err("overlapping prompt with empty turn id must be rejected");
  assert!(dup_err.to_string().contains("already active"), "unexpected duplicate error: {dup_err}");

  duplicate_rejected.notify_one();

  let first_res = tokio::time::timeout(Duration::from_secs(3), first_handle)
    .await
    .expect("first turn completes")
    .expect("first turn join")
    .expect("first turn succeeds");
  assert_eq!(first_res.response.stop_reason, StopReason::EndTurn);

  let _ = done_tx.send(());
  server.await.expect("server join");

  while let Ok(Some(update)) = tokio::time::timeout(Duration::from_millis(80), sub.recv()).await {
    if let SessionUpdate::AgentMessageChunk(chunk) = update
      && let ContentBlock::Text(t) = chunk.content
    {
      text.push_str(&t.text);
    }
  }
  assert_eq!(text, "part-1 part-2");
}

#[tokio::test]
async fn approval_and_server_requests_handle_ids_network_permissions_and_unknown_methods() {
  let (adapter_write, adapter_read, mut codex) = FakeCodex::pair();
  let recorded = Arc::new(Mutex::new(Vec::<RecordedApproval>::new()));
  let recorded_for_handler = Arc::clone(&recorded);

  struct DynamicHandler {
    recorded: Arc<Mutex<Vec<RecordedApproval>>>,
  }
  impl PermissionHandler for DynamicHandler {
    fn handle<'a>(&'a self, _provider: &'a str, request: RequestPermissionRequest) -> PermissionFuture<'a> {
      let recorded = Arc::clone(&self.recorded);
      Box::pin(async move {
        let title = request.tool_call.fields.title.clone();
        recorded.lock().await.push(RecordedApproval {
          session_id: request.session_id.0.to_string(),
          title: title.clone(),
          kind: request.tool_call.fields.kind,
        });
        let pick_kind = if title.as_deref() == Some("deny-perms") {
          PermissionOptionKind::RejectOnce
        } else if title.as_deref() == Some("grant-session-perms") {
          PermissionOptionKind::AllowAlways
        } else {
          PermissionOptionKind::AllowOnce
        };
        let option = request.options.iter().find(|opt| opt.kind == pick_kind).expect("option").option_id.clone();
        RequestPermissionResponse::new(RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(option)))
      })
    }
  }

  let (idle_done_tx, idle_done_rx) = oneshot::channel::<()>();
  let (done_tx, done_rx) = oneshot::channel::<()>();

  let server = tokio::spawn(async move {
    codex.handshake("codex-cli/0.180.0", &[json!({ "data": [] })]).await;

    let req = codex.recv_timed().await;
    assert_eq!(req["method"], "thread/start");
    codex.reply_ok(&req["id"], json!({ "thread": { "id": "t-1" } })).await;

    // 1. Unsupported server request BEFORE any active turn -> immediate -32601
    codex.send(&json!({ "id": "ui-1", "method": "item/tool/requestUserInput", "params": { "threadId": "t-1" } })).await;
    let err_ui = codex.recv_timed().await;
    assert_eq!(err_ui["id"], json!("ui-1"));
    assert_eq!(err_ui["error"]["code"], json!(-32601));

    // 2. Supported approval for thread WITHOUT active turn -> immediate fail-closed decline
    codex
      .send(&json!({
        "id": "idle-cmd",
        "method": "item/commandExecution/requestApproval",
        "params": { "threadId": "t-1", "command": "rm -rf /" }
      }))
      .await;
    let idle_cmd_reply = codex.recv_timed().await;
    assert_eq!(idle_cmd_reply["id"], json!("idle-cmd"));
    assert_eq!(idle_cmd_reply["result"], json!({ "decision": "decline" }));

    codex
      .send(&json!({
        "id": 101,
        "method": "item/permissions/requestApproval",
        "params": { "threadId": "t-1", "permissions": { "network": { "enabled": true } } }
      }))
      .await;
    let idle_perm_reply = codex.recv_timed().await;
    assert_eq!(idle_perm_reply["id"], json!(101));
    assert_eq!(idle_perm_reply["result"], json!({ "permissions": {}, "scope": "turn" }));

    // Release client to start the active turn now that idle checks have completed.
    let _ = idle_done_tx.send(());

    // 3. Start an active turn
    let turn_start = codex.recv_timed().await;
    assert_eq!(turn_start["method"], "turn/start");
    codex.reply_ok(&turn_start["id"], json!({ "turn": { "id": "turn-1" } })).await;

    // 3a. Unsupported server request DURING active turn -> immediate -32601
    codex.send(&json!({ "id": 77, "method": "mcpServer/elicitation/request", "params": { "threadId": "t-1" } })).await;
    let err_mcp = codex.recv_timed().await;
    assert_eq!(err_mcp["id"], json!(77));
    assert_eq!(err_mcp["error"]["code"], json!(-32601));

    // 3b. Network approval with string RequestId
    codex
      .send(&json!({
        "id": "net-1",
        "method": "item/commandExecution/requestApproval",
        "params": {
          "threadId": "t-1",
          "itemId": "net-item",
          "networkApprovalContext": { "protocol": "https", "host": "api.example.com" }
        }
      }))
      .await;
    let net_reply = codex.recv_timed().await;
    assert_eq!(net_reply["id"], json!("net-1"));
    assert_eq!(net_reply["result"], json!({ "decision": "accept" }));

    // 3c. Permissions approval granted for session
    codex
      .send(&json!({
        "id": "perm-grant",
        "method": "item/permissions/requestApproval",
        "params": {
          "threadId": "t-1",
          "reason": "grant-session-perms",
          "permissions": { "fileSystem": { "write": ["/tmp"] } }
        }
      }))
      .await;
    let grant_reply = codex.recv_timed().await;
    assert_eq!(grant_reply["id"], json!("perm-grant"));
    assert_eq!(grant_reply["result"], json!({ "permissions": { "fileSystem": { "write": ["/tmp"] } }, "scope": "session" }));

    // 3d. Permissions approval denied -> must return empty JSON OBJECT `{}`, NOT `[]`
    codex
      .send(&json!({
        "id": 202,
        "method": "item/permissions/requestApproval",
        "params": {
          "threadId": "t-1",
          "reason": "deny-perms",
          "permissions": { "fileSystem": { "write": ["/etc"] } }
        }
      }))
      .await;
    let deny_reply = codex.recv_timed().await;
    assert_eq!(deny_reply["id"], json!(202));
    assert!(deny_reply["result"]["permissions"].is_object(), "declined permissions must be an object, got: {}", deny_reply["result"]);
    assert_eq!(deny_reply["result"], json!({ "permissions": {}, "scope": "turn" }));

    codex
      .send(&json!({ "method": "turn/completed", "params": { "threadId": "t-1", "turn": { "id": "turn-1", "status": "completed" } } }))
      .await;
    let _ = done_rx.await;
  });

  let conn = spawn_connection_io(
    "codex".to_owned(),
    adapter_write,
    adapter_read,
    &test_cfg(AcpPermissionMode::Bridge),
    Some(Arc::new(DynamicHandler { recorded: recorded_for_handler })),
    Duration::from_secs(5),
  )
  .await
  .expect("connect codex");

  let sess = conn.new_session(PathBuf::from("/tmp"), None, Vec::new(), Duration::from_secs(5)).await.expect("new session");
  assert_eq!(sess.session_id.0.as_ref(), "t-1");
  idle_done_rx.await.expect("idle checks completed");

  let res = conn.prompt("t-1".to_owned(), vec![ContentBlock::Text(TextContent::new("go"))]).await.expect("turn ok");
  assert_eq!(res.response.stop_reason, StopReason::EndTurn);
  let _ = done_tx.send(());
  server.await.expect("server join");

  let approvals = recorded.lock().await;
  // Idle approvals must NOT reach the user handler; only the 3 in-turn approvals do.
  assert_eq!(approvals.len(), 3);
  assert_eq!(approvals[0].title.as_deref(), Some("Allow network access to https://api.example.com"));
  assert_eq!(approvals[0].kind, Some(ToolKind::Execute));
}

#[tokio::test]
async fn lifecycle_and_turn_edges_eof_marks_dead_and_fails_active_turn() {
  let (adapter_write, adapter_read, mut codex) = FakeCodex::pair();
  let (turn_started_tx, turn_started_rx) = oneshot::channel::<()>();

  let server = tokio::spawn(async move {
    codex.handshake("codex-cli/0.180.0", &[json!({ "data": [] })]).await;
    let req = codex.recv_timed().await;
    codex.reply_ok(&req["id"], json!({ "thread": { "id": "t-eof" } })).await;

    let turn_req = codex.recv_timed().await;
    assert_eq!(turn_req["method"], "turn/start");
    codex.reply_ok(&turn_req["id"], json!({ "turn": { "id": "turn-eof" } })).await;
    let _ = turn_started_tx.send(());

    // Simulate abrupt Codex subprocess crash (EOF on stdout) mid-turn
    drop(codex);
  });

  let conn = spawn_connection_io(
    "codex".to_owned(),
    adapter_write,
    adapter_read,
    &test_cfg(AcpPermissionMode::AutoAllow),
    None,
    Duration::from_secs(5),
  )
  .await
  .expect("connect codex");

  let _ = conn.new_session(PathBuf::from("/tmp"), None, Vec::new(), Duration::from_secs(5)).await.expect("new session");
  assert!(conn.is_alive());

  let prompt_fut = conn.prompt("t-eof".to_owned(), vec![ContentBlock::Text(TextContent::new("crash mid-turn"))]);
  let result = tokio::time::timeout(Duration::from_secs(3), prompt_fut).await.expect("prompt must not hang on EOF");
  assert!(result.is_err(), "prompt must fail when Codex subprocess exits mid-turn");
  let _ = turn_started_rx.await;
  server.await.expect("server join");

  let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
  while conn.is_alive() && tokio::time::Instant::now() < deadline {
    tokio::time::sleep(Duration::from_millis(10)).await;
  }
  assert!(!conn.is_alive(), "AcpConnection::is_alive() must become false promptly after Codex EOF");
}

#[tokio::test]
async fn lifecycle_and_turn_edges_turn_start_error_returns_prompt_error() {
  let (adapter_write, adapter_read, mut codex) = FakeCodex::pair();
  let (done_tx, done_rx) = oneshot::channel::<()>();

  let server = tokio::spawn(async move {
    codex.handshake("codex-cli/0.180.0", &[json!({ "data": [] })]).await;
    let req = codex.recv_timed().await;
    codex.reply_ok(&req["id"], json!({ "thread": { "id": "t-err" } })).await;

    let turn_req = codex.recv_timed().await;
    assert_eq!(turn_req["method"], "turn/start");
    codex.reply_err(&turn_req["id"], -32000, "model overloaded").await;
    let _ = done_rx.await;
  });

  let conn = spawn_connection_io(
    "codex".to_owned(),
    adapter_write,
    adapter_read,
    &test_cfg(AcpPermissionMode::AutoAllow),
    None,
    Duration::from_secs(5),
  )
  .await
  .expect("connect codex");

  let _ = conn.new_session(PathBuf::from("/tmp"), None, Vec::new(), Duration::from_secs(5)).await.expect("new session");
  let err =
    tokio::time::timeout(Duration::from_secs(3), conn.prompt("t-err".to_owned(), vec![ContentBlock::Text(TextContent::new("hello"))]))
      .await
      .expect("turn/start error must settle responder promptly")
      .expect_err("turn/start error must fail prompt");
  assert!(err.to_string().contains("model overloaded"), "unexpected error: {err}");
  let _ = done_tx.send(());
  server.await.expect("server join");
}

#[tokio::test]
async fn lifecycle_and_turn_edges_cancel_race_interrupts_once_turn_id_arrives() {
  let (adapter_write, adapter_read, mut codex) = FakeCodex::pair();
  let turn_start_received = Arc::new(Notify::new());
  let turn_start_received_srv = Arc::clone(&turn_start_received);
  let release_turn_start = Arc::new(Notify::new());
  let release_turn_start_srv = Arc::clone(&release_turn_start);
  let (done_tx, done_rx) = oneshot::channel::<()>();

  let server = tokio::spawn(async move {
    codex.handshake("codex-cli/0.180.0", &[json!({ "data": [] })]).await;
    let req = codex.recv_timed().await;
    codex.reply_ok(&req["id"], json!({ "thread": { "id": "t-cancel" } })).await;

    // Receive turn/start and hold reply until client sends CancelNotification
    let turn_req = codex.recv_timed().await;
    assert_eq!(turn_req["method"], "turn/start");
    turn_start_received_srv.notify_one();
    release_turn_start_srv.notified().await;

    codex.reply_ok(&turn_req["id"], json!({ "turn": { "id": "turn-raced-99" } })).await;

    // Adapter MUST send turn/interrupt with the real turnId (never empty "")
    let interrupt_req = codex.recv_timed().await;
    assert_eq!(interrupt_req["method"], "turn/interrupt");
    assert_eq!(interrupt_req["params"], json!({ "threadId": "t-cancel", "turnId": "turn-raced-99" }));
    codex.reply_ok(&interrupt_req["id"], json!({})).await;

    codex
      .send(&json!({
        "method": "turn/completed",
        "params": { "threadId": "t-cancel", "turn": { "id": "turn-raced-99", "status": "interrupted" } }
      }))
      .await;
    let _ = done_rx.await;
  });

  let conn = spawn_connection_io(
    "codex".to_owned(),
    adapter_write,
    adapter_read,
    &test_cfg(AcpPermissionMode::AutoAllow),
    None,
    Duration::from_secs(5),
  )
  .await
  .expect("connect codex");

  let _ = conn.new_session(PathBuf::from("/tmp"), None, Vec::new(), Duration::from_secs(5)).await.expect("new session");

  let conn_for_cancel = conn.clone();
  let cancel_driver = tokio::spawn(async move {
    turn_start_received.notified().await;
    conn_for_cancel.cancel("t-cancel".to_owned()).expect("send cancel");
    // Round-trip a config option request on the same FIFO ACP stream as a
    // deterministic barrier proving CancelNotification has already been
    // processed (and that turn/start does not block the proxy dispatch loop).
    conn_for_cancel
      .set_config_option("t-cancel".to_owned(), "noop".to_owned(), "x".to_owned(), Duration::from_secs(2))
      .await
      .expect("set_config_option barrier must not be blocked by turn/start");
    release_turn_start.notify_one();
  });

  let res = tokio::time::timeout(
    Duration::from_secs(3),
    conn.prompt("t-cancel".to_owned(), vec![ContentBlock::Text(TextContent::new("cancel me"))]),
  )
  .await
  .expect("cancelled turn must complete promptly")
  .expect("interrupted turn returns StopReason::Cancelled");
  assert_eq!(res.response.stop_reason, StopReason::Cancelled);

  cancel_driver.await.expect("cancel driver");
  let _ = done_tx.send(());
  server.await.expect("server join");
}

#[tokio::test]
async fn lifecycle_and_turn_edges_turn_failed_status_returns_error_message() {
  let (adapter_write, adapter_read, mut codex) = FakeCodex::pair();
  let (done_tx, done_rx) = oneshot::channel::<()>();

  let server = tokio::spawn(async move {
    codex.handshake("codex-cli/0.180.0", &[json!({ "data": [] })]).await;
    let req = codex.recv_timed().await;
    codex.reply_ok(&req["id"], json!({ "thread": { "id": "t-fail" } })).await;

    // Turn 1: turn/completed with status == "failed"
    let t1 = codex.recv_timed().await;
    codex.reply_ok(&t1["id"], json!({ "turn": { "id": "turn-1" } })).await;
    codex
      .send(&json!({
        "method": "turn/completed",
        "params": {
          "threadId": "t-fail",
          "turn": {
            "id": "turn-1",
            "status": "failed",
            "error": { "message": "rate limit exceeded", "additionalDetails": "retry after 30s" }
          }
        }
      }))
      .await;

    // Turn 2: turn/failed notification
    let t2 = codex.recv_timed().await;
    codex.reply_ok(&t2["id"], json!({ "turn": { "id": "turn-2" } })).await;
    codex
      .send(&json!({
        "method": "turn/failed",
        "params": {
          "threadId": "t-fail",
          "error": { "message": "context window exhausted" }
        }
      }))
      .await;
    let _ = done_rx.await;
  });

  let conn = spawn_connection_io(
    "codex".to_owned(),
    adapter_write,
    adapter_read,
    &test_cfg(AcpPermissionMode::AutoAllow),
    None,
    Duration::from_secs(5),
  )
  .await
  .expect("connect codex");

  let _ = conn.new_session(PathBuf::from("/tmp"), None, Vec::new(), Duration::from_secs(5)).await.expect("new session");

  let err1 =
    conn.prompt("t-fail".to_owned(), vec![ContentBlock::Text(TextContent::new("first"))]).await.expect_err("failed turn must return error");
  assert!(err1.to_string().contains("rate limit exceeded"), "missing message: {err1}");
  assert!(err1.to_string().contains("retry after 30s"), "missing additionalDetails: {err1}");

  let err2 = conn
    .prompt("t-fail".to_owned(), vec![ContentBlock::Text(TextContent::new("second"))])
    .await
    .expect_err("turn/failed must return error");
  assert!(err2.to_string().contains("context window exhausted"), "missing turn/failed message: {err2}");

  let _ = done_tx.send(());
  server.await.expect("server join");
}

#[tokio::test]
async fn lifecycle_and_turn_edges_high_volume_notifications_do_not_drop_turn_completed() {
  let (adapter_write, adapter_read, mut codex) = FakeCodex::pair();
  let total_deltas: usize = 400;
  let (done_tx, done_rx) = oneshot::channel::<()>();

  let server = tokio::spawn(async move {
    codex.handshake("codex-cli/0.180.0", &[json!({ "data": [] })]).await;
    let req = codex.recv_timed().await;
    codex.reply_ok(&req["id"], json!({ "thread": { "id": "t-burst" } })).await;

    let turn_req = codex.recv_timed().await;
    codex.reply_ok(&turn_req["id"], json!({ "turn": { "id": "turn-burst" } })).await;

    // Blast 400 notifications + turn/completed in one unbroken burst (exceeds old broadcast(256) capacity)
    let mut batch = Vec::new();
    for i in 0..total_deltas {
      let line = serde_json::to_vec(&json!({
        "method": "item/agentMessage/delta",
        "params": { "threadId": "t-burst", "delta": format!("{i},") }
      }))
      .expect("serialize delta");
      batch.extend_from_slice(&line);
      batch.push(b'\n');
    }
    let done = serde_json::to_vec(&json!({
      "method": "turn/completed",
      "params": { "threadId": "t-burst", "turn": { "id": "turn-burst", "status": "completed" } }
    }))
    .expect("serialize completed");
    batch.extend_from_slice(&done);
    batch.push(b'\n');
    codex.writer.write_all(&batch).await.expect("write burst");
    codex.writer.flush().await.expect("flush burst");
    let _ = done_rx.await;
  });

  let conn = spawn_connection_io(
    "codex".to_owned(),
    adapter_write,
    adapter_read,
    &test_cfg(AcpPermissionMode::AutoAllow),
    None,
    Duration::from_secs(5),
  )
  .await
  .expect("connect codex");

  let _ = conn.new_session(PathBuf::from("/tmp"), None, Vec::new(), Duration::from_secs(5)).await.expect("new session");
  let mut sub = conn.subscribe("t-burst");

  let res =
    tokio::time::timeout(Duration::from_secs(5), conn.prompt("t-burst".to_owned(), vec![ContentBlock::Text(TextContent::new("burst"))]))
      .await
      .expect("high-volume burst must not drop turn/completed")
      .expect("burst turn ok");
  assert_eq!(res.response.stop_reason, StopReason::EndTurn);
  let _ = done_tx.send(());
  server.await.expect("server join");

  let mut count = 0usize;
  while let Ok(Some(update)) = tokio::time::timeout(Duration::from_millis(100), sub.recv()).await {
    if matches!(update, SessionUpdate::AgentMessageChunk(_)) {
      count += 1;
    }
  }
  assert_eq!(count, total_deltas, "every single delta must be delivered without broadcast lag");
}

#[tokio::test]
async fn discovery_usage_and_resume_paginated_models_config_options_and_unsubscribe() {
  let (adapter_write, adapter_read, mut codex) = FakeCodex::pair();
  let unsubscribed = Arc::new(Mutex::new(Vec::<String>::new()));
  let unsubscribed_srv = Arc::clone(&unsubscribed);
  let (done_tx, done_rx) = oneshot::channel::<()>();

  let page1 = json!({
    "data": [
      {
        "id": "gpt-5.4",
        "model": "gpt-5.4",
        "displayName": "GPT-5.4",
        "isDefault": true,
        "defaultReasoningEffort": "medium",
        "supportedReasoningEfforts": [
          { "reasoningEffort": "low" },
          { "reasoningEffort": "medium" },
          { "reasoningEffort": "high" },
          { "reasoningEffort": "xhigh" }
        ]
      }
    ],
    "nextCursor": "cursor-page-2"
  });
  let page2 = json!({
    "data": [
      {
        "id": "gpt-5.3-codex",
        "model": "gpt-5.3-codex",
        "displayName": "GPT-5.3 Codex",
        "defaultReasoningEffort": "medium",
        "supportedReasoningEfforts": [
          { "reasoningEffort": "medium" },
          { "reasoningEffort": "high" }
        ]
      },
      {
        "id": "gpt-4.1",
        "model": "gpt-4.1",
        "displayName": "GPT-4.1",
        "supportedReasoningEfforts": []
      }
    ],
    "nextCursor": null
  });

  let server = tokio::spawn(async move {
    codex.handshake("codex-cli/0.181.0-test", &[page1, page2]).await;

    let start = codex.recv_timed().await;
    assert_eq!(start["method"], "thread/start");
    assert_eq!(start["params"]["model"], json!("gpt-5.4"));
    codex.reply_ok(&start["id"], json!({ "thread": { "id": "t-disc" }, "model": "gpt-5.4", "reasoningEffort": "medium" })).await;

    // CloseSessionRequest -> thread/unsubscribe
    let unsub = codex.recv_timed().await;
    assert_eq!(unsub["method"], "thread/unsubscribe");
    let tid = unsub["params"]["threadId"].as_str().expect("threadId").to_owned();
    unsubscribed_srv.lock().await.push(tid);
    codex.reply_ok(&unsub["id"], json!({})).await;
    let _ = done_rx.await;
  });

  let conn = spawn_connection_io(
    "codex".to_owned(),
    adapter_write,
    adapter_read,
    &test_cfg(AcpPermissionMode::AutoAllow),
    None,
    Duration::from_secs(5),
  )
  .await
  .expect("connect codex");

  assert_eq!(conn.initialize_response().agent_info.as_ref().map(|i| i.version.as_str()), Some("codex-cli/0.181.0-test"));
  assert!(!conn.capabilities().load_session, "load_session must be false to avoid duplicate thread/resume");
  assert!(conn.capabilities().session_capabilities.resume.is_some());

  let sess = conn.new_session(PathBuf::from("/tmp"), None, Vec::new(), Duration::from_secs(5)).await.expect("new session");
  let opts = sess.config_options.as_deref().expect("configOptions");
  let discovered = discover_from_session_options("codex", opts, &sess.available_models, Some(&conn.capabilities().prompt_capabilities));
  assert!(discovered.per_model_reasoning_known);
  assert_eq!(discovered.current_model.as_deref(), Some("gpt-5.4"));
  assert_eq!(discovered.current_effort.as_deref(), Some("medium"));
  assert_eq!(discovered.models.len(), 3);

  let levels_for = |id: &str| -> Vec<String> {
    discovered
      .models
      .iter()
      .find(|m| m.id == id)
      .unwrap_or_else(|| panic!("missing model {id}"))
      .supported_reasoning_levels
      .iter()
      .map(|l| l.effort.clone())
      .collect()
  };
  assert_eq!(levels_for("gpt-5.4"), vec!["low", "medium", "high", "xhigh"]);
  assert_eq!(levels_for("gpt-5.3-codex"), vec!["medium", "high"]);
  assert!(levels_for("gpt-4.1").is_empty());

  // Set effort to xhigh -> returns updated non-empty configOptions
  let set_effort =
    conn.set_config_option("t-disc".to_owned(), "effort".to_owned(), "xhigh".to_owned(), Duration::from_secs(5)).await.expect("set effort");
  assert!(!set_effort.config_options.is_empty());
  let effort_opt = set_effort.config_options.iter().find(|o| o.id.0.as_ref() == "effort").expect("effort opt");
  let SessionConfigKind::Select(sel) = &effort_opt.kind else {
    panic!("expected select");
  };
  assert_eq!(sel.current_value.0.as_ref(), "xhigh");

  // Switch model to gpt-5.3-codex -> xhigh unsupported, resets to default_effort ("medium")
  let set_model = conn
    .set_config_option("t-disc".to_owned(), "model".to_owned(), "gpt-5.3-codex".to_owned(), Duration::from_secs(5))
    .await
    .expect("set model");
  let effort_after = set_model.config_options.iter().find(|o| o.id.0.as_ref() == "effort").expect("effort opt");
  let SessionConfigKind::Select(sel_after) = &effort_after.kind else {
    panic!("expected select");
  };
  assert_eq!(sel_after.current_value.0.as_ref(), "medium");

  // Switch model to gpt-4.1 -> no supported efforts, effort option omitted
  let set_plain = conn
    .set_config_option("t-disc".to_owned(), "model".to_owned(), "gpt-4.1".to_owned(), Duration::from_secs(5))
    .await
    .expect("set gpt-4.1");
  assert!(set_plain.config_options.iter().all(|o| o.id.0.as_ref() != "effort"));

  conn.close_session("t-disc".to_owned(), Duration::from_secs(5)).await.expect("close session");
  let _ = done_tx.send(());
  server.await.expect("server join");
  assert_eq!(*unsubscribed.lock().await, vec!["t-disc".to_owned()]);
}

#[tokio::test]
async fn discovery_usage_and_resume_exclude_turns_and_not_found_mapping() {
  let (adapter_write, adapter_read, mut codex) = FakeCodex::pair();
  let (done_tx, done_rx) = oneshot::channel::<()>();

  let page = json!({
    "data": [
      {
        "id": "gpt-5.4",
        "model": "gpt-5.4",
        "isDefault": true,
        "defaultReasoningEffort": "medium",
        "supportedReasoningEfforts": [{ "reasoningEffort": "medium" }, { "reasoningEffort": "high" }]
      }
    ]
  });

  let server = tokio::spawn(async move {
    codex.handshake("codex-cli/0.180.0", &[page]).await;

    // 1. Missing thread -> error message "no rollout found"
    let r1 = codex.recv_timed().await;
    assert_eq!(r1["method"], "thread/resume");
    assert_eq!(r1["params"]["threadId"], json!("missing-thread"));
    assert_eq!(r1["params"]["excludeTurns"], json!(true));
    codex.reply_err(&r1["id"], -32600, "no rollout found for thread missing-thread").await;

    // 2. Existing thread -> returns model & reasoningEffort
    let r2 = codex.recv_timed().await;
    assert_eq!(r2["method"], "thread/resume");
    assert_eq!(r2["params"]["threadId"], json!("existing-thread"));
    assert_eq!(r2["params"]["excludeTurns"], json!(true));
    codex.reply_ok(&r2["id"], json!({ "thread": { "id": "existing-thread" }, "model": "gpt-5.4", "reasoningEffort": "high" })).await;
    let _ = done_rx.await;
  });

  let conn = spawn_connection_io(
    "codex".to_owned(),
    adapter_write,
    adapter_read,
    &test_cfg(AcpPermissionMode::AutoAllow),
    None,
    Duration::from_secs(5),
  )
  .await
  .expect("connect codex");

  let err = conn
    .resume_session("missing-thread".to_owned(), PathBuf::from("/tmp"), Vec::new(), Duration::from_secs(5))
    .await
    .expect_err("missing thread must fail");
  assert!(err.is_session_not_found(), "expected RESOURCE_NOT_FOUND (-32002), got: {err:?}");

  let resumed = conn
    .resume_session("existing-thread".to_owned(), PathBuf::from("/tmp"), Vec::new(), Duration::from_secs(5))
    .await
    .expect("resume existing");
  assert!(!resumed.available_models.is_empty());
  let discovered = discover_from_session_options(
    "codex",
    resumed.config_options.as_deref().unwrap_or(&[]),
    &resumed.available_models,
    Some(&conn.capabilities().prompt_capabilities),
  );
  assert_eq!(discovered.current_model.as_deref(), Some("gpt-5.4"));
  assert_eq!(discovered.current_effort.as_deref(), Some("high"));

  let _ = done_tx.send(());
  server.await.expect("server join");
}

#[tokio::test]
async fn discovery_usage_and_resume_token_usage_output_delta_reasoning_separator_and_tool_outputs() {
  let (adapter_write, adapter_read, mut codex) = FakeCodex::pair();
  let (done_tx, done_rx) = oneshot::channel::<()>();

  let server = tokio::spawn(async move {
    codex.handshake("codex-cli/0.180.0", &[json!({ "data": [] })]).await;

    let start = codex.recv_timed().await;
    codex.reply_ok(&start["id"], json!({ "thread": { "id": "t-obs" } })).await;

    let turn = codex.recv_timed().await;
    codex.reply_ok(&turn["id"], json!({ "turn": { "id": "turn-obs" } })).await;

    // Reasoning summary parts with separator (leading summaryPartAdded must NOT insert leading \n\n)
    codex.send(&json!({ "method": "item/reasoning/summaryPartAdded", "params": { "threadId": "t-obs", "summaryIndex": 0 } })).await;
    codex.send(&json!({ "method": "item/reasoning/summaryTextDelta", "params": { "threadId": "t-obs", "delta": "First part." } })).await;
    codex.send(&json!({ "method": "item/reasoning/summaryPartAdded", "params": { "threadId": "t-obs", "summaryIndex": 1 } })).await;
    codex.send(&json!({ "method": "item/reasoning/summaryTextDelta", "params": { "threadId": "t-obs", "delta": "Second part." } })).await;

    // Command execution outputDelta accumulation
    codex
      .send(&json!({
        "method": "item/started",
        "params": { "threadId": "t-obs", "item": { "type": "commandExecution", "id": "cmd-1", "command": "ls" } }
      }))
      .await;
    codex
      .send(
        &json!({ "method": "item/commandExecution/outputDelta", "params": { "threadId": "t-obs", "itemId": "cmd-1", "delta": "line1\n" } }),
      )
      .await;
    codex
      .send(
        &json!({ "method": "item/commandExecution/outputDelta", "params": { "threadId": "t-obs", "itemId": "cmd-1", "delta": "line2\n" } }),
      )
      .await;

    // Extra tool types completion outputs
    codex
      .send(&json!({
        "method": "item/completed",
        "params": { "threadId": "t-obs", "item": { "type": "mcpToolCall", "id": "mcp-1", "status": "completed", "result": { "ok": true } } }
      }))
      .await;
    codex
      .send(&json!({
        "method": "item/completed",
        "params": { "threadId": "t-obs", "item": { "type": "dynamicToolCall", "id": "dyn-1", "status": "completed", "contentItems": [{ "type": "inputText", "text": "dyn-out" }] } }
      }))
      .await;
    codex
      .send(&json!({
        "method": "item/completed",
        "params": { "threadId": "t-obs", "item": { "type": "collabAgentToolCall", "id": "col-1", "status": "completed", "agentsStates": { "worker-1": "done" } } }
      }))
      .await;
    codex
      .send(&json!({
        "method": "item/completed",
        "params": { "threadId": "t-obs", "item": { "type": "webSearch", "id": "web-1", "status": "completed", "results": [{ "url": "https://example.com" }] } }
      }))
      .await;
    codex
      .send(&json!({
        "method": "item/completed",
        "params": { "threadId": "t-obs", "item": { "type": "webSearch", "id": "web-2", "status": "completed", "action": { "type": "search", "query": "rust" } } }
      }))
      .await;

    // Token usage update
    codex
      .send(&json!({
        "method": "thread/tokenUsage/updated",
        "params": {
          "threadId": "t-obs",
          "tokenUsage": {
            "last": {
              "inputTokens": 1000,
              "cachedInputTokens": 600,
              "outputTokens": 200,
              "reasoningOutputTokens": 50,
              "totalTokens": 1200
            },
            "modelContextWindow": 200000
          }
        }
      }))
      .await;

    codex
      .send(&json!({ "method": "turn/completed", "params": { "threadId": "t-obs", "turn": { "id": "turn-obs", "status": "completed" } } }))
      .await;
    let _ = done_rx.await;
  });

  let conn = spawn_connection_io(
    "codex".to_owned(),
    adapter_write,
    adapter_read,
    &test_cfg(AcpPermissionMode::AutoAllow),
    None,
    Duration::from_secs(5),
  )
  .await
  .expect("connect codex");

  let _ = conn.new_session(PathBuf::from("/tmp"), None, Vec::new(), Duration::from_secs(5)).await.expect("new session");
  let mut sub = conn.subscribe("t-obs");

  let turn_resp = conn.prompt("t-obs".to_owned(), vec![ContentBlock::Text(TextContent::new("observe"))]).await.expect("turn ok");
  assert_eq!(turn_resp.response.stop_reason, StopReason::EndTurn);
  assert_eq!(
    turn_resp.raw_usage,
    Some(json!({
      "inputTokens": 400,
      "cachedReadTokens": 600,
      "cachedWriteTokens": 0,
      "outputTokens": 200,
      "reasoningTokens": 50,
      "totalTokens": 1200
    }))
  );
  let _ = done_tx.send(());
  server.await.expect("server join");

  let mut reasoning = String::new();
  let mut cmd_deltas = Vec::new();
  let mut tool_raw_outputs: HashMap<String, Value> = HashMap::new();
  let mut usage_updates = Vec::new();

  while let Ok(Some(update)) = tokio::time::timeout(Duration::from_millis(100), sub.recv()).await {
    match update {
      SessionUpdate::AgentThoughtChunk(chunk) => {
        if let ContentBlock::Text(t) = chunk.content {
          reasoning.push_str(&t.text);
        }
      }
      SessionUpdate::ToolCallUpdate(upd) => {
        let id = upd.tool_call_id.0.to_string();
        if id == "cmd-1"
          && let Some(items) = upd.fields.content
        {
          for item in items {
            if let ToolCallContent::Content(c) = item
              && let ContentBlock::Text(t) = c.content
            {
              cmd_deltas.push(t.text);
            }
          }
        }
        if let Some(raw) = upd.fields.raw_output {
          tool_raw_outputs.insert(id, raw);
        }
      }
      SessionUpdate::UsageUpdate(u) => {
        usage_updates.push((u.used, u.size));
      }
      _ => {}
    }
  }

  assert_eq!(reasoning, "First part.\n\nSecond part.");
  assert_eq!(cmd_deltas, vec!["line1\n", "line1\nline2\n"]);
  assert_eq!(tool_raw_outputs.get("mcp-1"), Some(&json!({ "ok": true })));
  assert_eq!(tool_raw_outputs.get("dyn-1"), Some(&json!([{ "type": "inputText", "text": "dyn-out" }])));
  assert_eq!(tool_raw_outputs.get("col-1"), Some(&json!({ "worker-1": "done" })));
  assert_eq!(tool_raw_outputs.get("web-1"), Some(&json!([{ "url": "https://example.com" }])));
  assert_eq!(tool_raw_outputs.get("web-2"), Some(&json!({ "type": "search", "query": "rust" })));
  assert_eq!(usage_updates, vec![(1200, 200_000)]);
}
