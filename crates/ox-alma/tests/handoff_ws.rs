//! End-to-end tests for `ox-alma` handoff (user questions & tool approval
//! grants), `optimisticId` persistence & unicast dedup, WS lifecycle parity
//! (`generating_snapshot`, `reason: "reset"`, compaction & context-usage
//! events), and user attachment (`Prompt.files`) round-trip.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt, stream};
use salvo::conn::Listener as _;
use salvo::prelude::{Depot, Json, Response, Router, Server, TcpListener, affix_state, handler};
use serde_json::{Value, json};
use tokio::sync::{Notify, RwLock};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use ox_alma::AlmaListener;
use ox_core::config::Config;
use ox_engine::runner::{Chat, ToolRegistry};
use ox_llm::chat_completions::chat::{BoxChatStream, ChatFuture};
use ox_llm::chat_completions::{ChatRequest, StreamEvent};
use ox_schema::event::{CompactionReason, SessionEventData};
use ox_schema::support::{FinishReason, Finite, ModelRef, SessionError, TokenCache, TokenUsage};
use ox_server::api::AppState;
use ox_server::build_state_with_home;
use ox_tools::form::{self, Field, FormValue, Option_ as FormOption, Outcome};

/// Serializes tests that depend on the process-wide `ox_tools::form::shared()`
/// EventBus slot against other tests calling `build_state_with_home` (which
/// calls `ox_tools::form::init`).
fn form_bus_lock() -> &'static RwLock<()> {
    static LOCK: OnceLock<RwLock<()>> = OnceLock::new();
    LOCK.get_or_init(|| RwLock::new(()))
}

/// Valid 1x1 transparent PNG encoded in base64 (passes `ox_tools::read::sniff_media`).
const TINY_PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

struct ScriptedChat {
    reply: String,
}

impl Chat for ScriptedChat {
    fn stream_chat<'a>(&'a self, _request: &'a ChatRequest) -> ChatFuture<'a> {
        let reply = self.reply.clone();
        Box::pin(async move {
            let chunks: Vec<_> = vec![
                Ok(StreamEvent::TextDelta(reply)),
                Ok(StreamEvent::Finish {
                    reason: "stop".to_owned(),
                }),
            ];
            Ok(Box::pin(stream::iter(chunks)) as BoxChatStream)
        })
    }
}

#[handler]
async fn serve_custom_models(depot: &mut Depot, res: &mut Response) {
    let body = depot
        .get_typed::<Value>()
        .expect("models payload in depot")
        .clone();
    res.render(Json(body));
}

async fn start_custom_models_server(payload: Value) -> (String, tokio::task::JoinHandle<()>) {
    let tcp = TcpListener::new("127.0.0.1:0")
        .try_bind()
        .await
        .expect("bind mock models");
    let addr = tcp.local_addr().expect("mock models addr");
    let router = Router::new()
        .hoop(affix_state::inject(payload))
        .push(Router::with_path("v1/models").get(serve_custom_models));
    let task = tokio::spawn(async move {
        Server::new(tcp).serve(router).await;
    });
    (format!("http://{addr}"), task)
}

async fn build_test_app_with_chat_unlocked(
    chat: Arc<dyn Chat>,
) -> (AppState, tempfile::TempDir, tokio::task::JoinHandle<()>) {
    let dir = tempfile::tempdir();
    let db_path = dir.path().join("ox.db");
    let models_payload = json!({
        "object": "list",
        "data": [{
            "id": "test-model",
            "object": "model",
            "owned_by": "mock",
            "context_window": 100000,
            "input_modalities": ["text", "image"]
        }]
    });
    let (mock_base, mock_task) = start_custom_models_server(models_payload).await;
    let raw_toml = format!(
        r#"
db_path = "{}"
default_model = "mock/test-model"

[magic_context]
enabled = false

[providers.mock]
base_url = "{mock_base}"
api_key = "test-key"
protocol = "chat_completions"
"#,
        db_path.display()
    );
    let config: Config = toml::from_str(&raw_toml).expect("parse test config");
    let app = build_state_with_home(
        config,
        chat,
        ToolRegistry::with_builtins(),
        dir.path().to_path_buf(),
    )
    .await
    .expect("build_state_with_home");
    (app, dir, mock_task)
}

async fn build_test_app_unlocked(
    reply: &str,
) -> (AppState, tempfile::TempDir, tokio::task::JoinHandle<()>) {
    let chat: Arc<dyn Chat> = Arc::new(ScriptedChat {
        reply: reply.to_owned(),
    });
    build_test_app_with_chat_unlocked(chat).await
}

async fn build_test_app_with_chat(
    chat: Arc<dyn Chat>,
) -> (AppState, tempfile::TempDir, tokio::task::JoinHandle<()>) {
    let _guard = form_bus_lock().read().await;
    build_test_app_with_chat_unlocked(chat).await
}

async fn build_test_app(reply: &str) -> (AppState, tempfile::TempDir, tokio::task::JoinHandle<()>) {
    let _guard = form_bus_lock().read().await;
    build_test_app_unlocked(reply).await
}

mod tempfile {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    pub struct TempDir(PathBuf);

    pub fn tempdir() -> TempDir {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("ox-alma-handoff-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        TempDir(dir)
    }

    impl TempDir {
        pub fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

async fn next_ws_json<S>(ws: &mut S) -> Value
where
    S: StreamExt<Item = Result<WsMessage, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    loop {
        let item = timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("ws recv timed out")
            .expect("ws stream ended unexpectedly")
            .expect("ws frame error");
        if let WsMessage::Text(raw) = item {
            return serde_json::from_str(&raw).expect("valid json ws frame");
        }
    }
}

#[tokio::test]
async fn user_questions_rest_and_ws_accept_cancel_and_conflict() {
    let _exclusive = form_bus_lock().write().await;
    let (app, dir, mock_task) = build_test_app_unlocked("ok").await;
    form::init(app.bus.clone());

    let listener = AlmaListener::start(
        "127.0.0.1:0",
        app.clone(),
        Some(dir.path().join("alma-settings.json")),
    )
    .await
    .expect("start listener");
    let base = format!("http://{}", listener.local_addr());
    let client = reqwest::Client::new();

    // Connect /ws/handoff/user-questions before creating the form.
    let ws_url = format!("ws://{}/ws/handoff/user-questions", listener.local_addr());
    let (mut q_ws, _) = tokio_tungstenite::connect_async(&ws_url)
        .await
        .expect("connect /ws/handoff/user-questions");

    let fields = vec![
        Field::String {
            key: "q0".to_owned(),
            title: Some("Auth".to_owned()),
            description: Some("Which auth strategy?".to_owned()),
            required: Some(true),
            options: Some(vec![
                FormOption {
                    value: "oauth2".to_owned(),
                    label: "OAuth 2.0".to_owned(),
                    description: Some("Delegated auth".to_owned()),
                },
                FormOption {
                    value: "apikey".to_owned(),
                    label: "API Key".to_owned(),
                    description: None,
                },
            ]),
            custom: Some(true),
        },
        Field::Multiselect {
            key: "q1".to_owned(),
            title: Some("Targets".to_owned()),
            description: Some("Pick platforms".to_owned()),
            required: Some(true),
            options: vec![
                FormOption {
                    value: "ios".to_owned(),
                    label: "iOS".to_owned(),
                    description: None,
                },
                FormOption {
                    value: "mac".to_owned(),
                    label: "macOS".to_owned(),
                    description: None,
                },
            ],
            custom: Some(true),
        },
        Field::Boolean {
            key: "q2".to_owned(),
            title: Some("Confirm".to_owned()),
            description: Some("Enable telemetry?".to_owned()),
            default: Some(false),
        },
    ];
    let pending = form::shared().create("ses_q_1", "/tmp/work", "Questions", fields);
    let form_id = pending.info().id.clone();

    // 1. WS must receive `show` with mapped Alma UserQuestionDialogRequest.
    let show_frame = next_ws_json(&mut q_ws).await;
    assert_eq!(show_frame["type"], "show");
    assert_eq!(show_frame["request"]["requestId"], form_id);
    assert_eq!(show_frame["request"]["source"], "claude");
    assert_eq!(show_frame["request"]["threadId"], "ses_q_1");
    let qs = show_frame["request"]["questions"]
        .as_array()
        .expect("questions array");
    assert_eq!(qs.len(), 3);
    assert_eq!(qs[0]["header"], "Auth");
    assert_eq!(qs[0]["question"], "Which auth strategy?");
    assert_eq!(qs[0]["multiSelect"], false);
    assert_eq!(qs[0]["allowCustomAnswer"], true);
    assert_eq!(qs[0]["options"][0]["label"], "OAuth 2.0");
    assert_eq!(qs[1]["multiSelect"], true);
    assert_eq!(qs[2]["options"][0]["label"], "Yes");
    assert_eq!(qs[2]["options"][1]["label"], "No");

    // 2. GET /api/handoff/user-questions lists the pending question.
    let listed: Vec<Value> = client
        .get(format!("{base}/api/handoff/user-questions"))
        .send()
        .await
        .expect("list questions")
        .json()
        .await
        .expect("list json");
    assert!(
        listed.iter().any(|q| q["requestId"] == form_id),
        "expected {form_id} in {listed:?}"
    );

    // 3. Invalid POST requests return 400.
    let bad_empty_id = client
        .post(format!("{base}/api/handoff/user-questions"))
        .json(&json!({ "requestId": "", "response": { "action": "cancel" } }))
        .send()
        .await
        .expect("bad empty id");
    assert_eq!(bad_empty_id.status().as_u16(), 400);

    let bad_missing_answers = client
        .post(format!("{base}/api/handoff/user-questions"))
        .json(&json!({ "requestId": form_id, "response": { "action": "accept" } }))
        .send()
        .await
        .expect("bad accept without answers");
    assert_eq!(bad_missing_answers.status().as_u16(), 400);

    let bad_action = client
        .post(format!("{base}/api/handoff/user-questions"))
        .json(&json!({ "requestId": form_id, "response": { "action": "bogus" } }))
        .send()
        .await
        .expect("bad action");
    assert_eq!(bad_action.status().as_u16(), 400);

    // 4. Valid accept POST settles the form and resolves WS.
    let accept_resp = client
        .post(format!("{base}/api/handoff/user-questions"))
        .json(&json!({
            "requestId": form_id,
            "response": {
                "action": "accept",
                "answers": [
                    { "selected": ["OAuth 2.0"] },
                    { "selected": ["iOS"], "custom": "Linux" },
                    { "selected": ["Yes"] }
                ]
            }
        }))
        .send()
        .await
        .expect("post accept");
    assert_eq!(accept_resp.status().as_u16(), 200);
    let accept_body: Value = accept_resp.json().await.expect("accept json");
    assert_eq!(accept_body, json!({ "ok": true }));

    let outcome = pending
        .wait(Duration::from_secs(1))
        .await
        .expect("form should settle");
    match outcome {
        Outcome::Answered(answer) => {
            assert_eq!(
                answer.get("q0"),
                Some(&FormValue::String("oauth2".to_owned()))
            );
            assert_eq!(
                answer.get("q1"),
                Some(&FormValue::Multiple(vec![
                    "ios".to_owned(),
                    "Linux".to_owned()
                ]))
            );
            assert_eq!(answer.get("q2"), Some(&FormValue::Boolean(true)));
        }
        other => panic!("expected Outcome::Answered, got {other:?}"),
    }

    let resolved_frame = next_ws_json(&mut q_ws).await;
    assert_eq!(resolved_frame["type"], "resolved");
    assert_eq!(resolved_frame["decision"]["requestId"], form_id);
    assert_eq!(resolved_frame["decision"]["action"], "accept");
    assert_eq!(resolved_frame["decision"]["reason"], "answered");

    // 5. Duplicate POST returns 409 { "ok": false }.
    let dup = client
        .post(format!("{base}/api/handoff/user-questions"))
        .json(&json!({
            "requestId": form_id,
            "response": { "action": "cancel" }
        }))
        .send()
        .await
        .expect("duplicate post");
    assert_eq!(dup.status().as_u16(), 409);
    let dup_body: Value = dup.json().await.expect("dup json");
    assert_eq!(dup_body, json!({ "ok": false }));

    // 6. Cancel path settles with Outcome::Cancelled and broadcasts resolved(cancel).
    let pending_cancel = form::shared().create(
        "ses_q_2",
        "/tmp/work",
        "Cancel Question",
        vec![Field::String {
            key: "q0".to_owned(),
            title: None,
            description: Some("Proceed?".to_owned()),
            required: None,
            options: None,
            custom: None,
        }],
    );
    let cancel_id = pending_cancel.info().id.clone();
    let show_cancel = next_ws_json(&mut q_ws).await;
    assert_eq!(show_cancel["type"], "show");
    assert_eq!(show_cancel["request"]["requestId"], cancel_id);
    assert_eq!(
        show_cancel["request"]["questions"][0]["allowCustomAnswer"],
        true
    );

    let cancel_resp = client
        .post(format!("{base}/api/handoff/user-questions"))
        .json(&json!({
            "requestId": cancel_id,
            "response": { "action": "cancel" }
        }))
        .send()
        .await
        .expect("post cancel");
    assert_eq!(cancel_resp.status().as_u16(), 200);
    assert_eq!(
        cancel_resp.json::<Value>().await.expect("cancel json"),
        json!({ "ok": true })
    );

    let cancel_outcome = pending_cancel
        .wait(Duration::from_secs(1))
        .await
        .expect("cancel form settles");
    assert!(
        matches!(cancel_outcome, Outcome::Cancelled(_)),
        "expected Outcome::Cancelled, got {cancel_outcome:?}"
    );

    let cancel_resolved = next_ws_json(&mut q_ws).await;
    assert_eq!(cancel_resolved["type"], "resolved");
    assert_eq!(cancel_resolved["decision"]["requestId"], cancel_id);
    assert_eq!(cancel_resolved["decision"]["action"], "cancel");
    assert_eq!(cancel_resolved["decision"]["reason"], "cancelled");

    listener.finish().await;
    mock_task.abort();
}

#[tokio::test]
async fn tool_approval_grants_list_validate_and_revoke() {
    let (app, dir, mock_task) = build_test_app("ok").await;
    let listener = AlmaListener::start(
        "127.0.0.1:0",
        app.clone(),
        Some(dir.path().join("alma-settings.json")),
    )
    .await
    .expect("start listener");
    let base = format!("http://{}", listener.local_addr());
    let client = reqwest::Client::new();

    // Create a thread and save a project-scoped permission grant.
    let created: Value = client
        .post(format!("{base}/api/threads"))
        .json(&json!({ "title": "Grant Thread" }))
        .send()
        .await
        .expect("create thread")
        .json()
        .await
        .expect("thread json");
    let thread_id = created["id"].as_str().expect("thread id").to_owned();
    let session = ox_alma::store::load_session(&app.db, &thread_id)
        .await
        .expect("load session")
        .expect("session exists");

    app.permissions
        .saved()
        .save(&session.project_id, "shell", &["cargo test".to_owned()])
        .await
        .expect("save grant");

    // GET /api/handoff/tool-approvals/grants includes the thread ID.
    let grants: Value = client
        .get(format!("{base}/api/handoff/tool-approvals/grants"))
        .send()
        .await
        .expect("get grants")
        .json()
        .await
        .expect("grants json");
    let thread_ids = grants["threadIds"].as_array().expect("threadIds array");
    assert!(
        thread_ids.iter().any(|id| id == &thread_id),
        "expected {thread_id} in {grants}"
    );

    // DELETE without threadId returns 400.
    let missing_query = client
        .delete(format!("{base}/api/handoff/tool-approvals/grants"))
        .send()
        .await
        .expect("delete without query");
    assert_eq!(missing_query.status().as_u16(), 400);

    // DELETE with ?threadId=<id> revokes saved grants and returns 200 { ok: true }.
    let revoke = client
        .delete(format!(
            "{base}/api/handoff/tool-approvals/grants?threadId={thread_id}"
        ))
        .send()
        .await
        .expect("delete grants");
    assert_eq!(revoke.status().as_u16(), 200);
    assert_eq!(
        revoke.json::<Value>().await.expect("revoke json"),
        json!({ "ok": true })
    );

    let remaining = app
        .permissions
        .saved()
        .list(&session.project_id)
        .await
        .expect("list saved");
    assert!(
        remaining.is_empty(),
        "saved store must be empty after revoke"
    );

    let after_grants: Value = client
        .get(format!("{base}/api/handoff/tool-approvals/grants"))
        .send()
        .await
        .expect("get grants after revoke")
        .json()
        .await
        .expect("after grants json");
    assert_eq!(after_grants, json!({ "threadIds": [] }));

    listener.finish().await;
    mock_task.abort();
}

#[tokio::test]
async fn optimistic_id_persists_across_restart_and_unicasts_on_duplicate_resend() {
    let (app, dir, mock_task) = build_test_app("first reply").await;
    let listener1 = AlmaListener::start(
        "127.0.0.1:0",
        app.clone(),
        Some(dir.path().join("alma-settings.json")),
    )
    .await
    .expect("start listener1");
    let base1 = format!("http://{}", listener1.local_addr());
    let client = reqwest::Client::new();

    let created: Value = client
        .post(format!("{base1}/api/threads"))
        .json(&json!({ "title": "Optimistic Persist", "model": "mock:test-model" }))
        .send()
        .await
        .expect("create thread")
        .json()
        .await
        .expect("thread json");
    let thread_id = created["id"].as_str().expect("thread id").to_owned();

    let ws_url1 = format!("ws://{}/ws/threads", listener1.local_addr());
    let (mut ws1, _) = tokio_tungstenite::connect_async(&ws_url1)
        .await
        .expect("connect ws1");
    let _snapshot = next_ws_json(&mut ws1).await;

    let send_frame = json!({
        "type": "generate_response",
        "data": {
            "threadId": thread_id,
            "userMessage": {
                "role": "user",
                "parts": [{ "type": "text", "text": "persist me" }]
            },
            "userMessageMetadata": {
                "optimisticId": "opt_persist_99"
            }
        }
    });
    ws1.send(WsMessage::Text(send_frame.to_string().into()))
        .await
        .expect("send turn");

    for _ in 0..40 {
        let ev = next_ws_json(&mut ws1).await;
        if ev["type"] == "generation_completed" {
            break;
        }
        assert_ne!(ev["type"], "generation_error", "unexpected error: {ev}");
    }

    // Shut down listener1 and start listener2 (fresh StreamHub with cold in-memory cache).
    drop(ws1);
    listener1.finish().await;

    let listener2 = AlmaListener::start(
        "127.0.0.1:0",
        app.clone(),
        Some(dir.path().join("alma-settings.json")),
    )
    .await
    .expect("start listener2");
    let base2 = format!("http://{}", listener2.local_addr());

    // 1. GET /api/threads/{id} still echoes persisted optimisticId after cold start.
    let fetched: Value = client
        .get(format!("{base2}/api/threads/{thread_id}"))
        .send()
        .await
        .expect("get thread on cold hub")
        .json()
        .await
        .expect("thread json");
    let msgs = fetched["messages"].as_array().expect("messages array");
    let user_msg = msgs
        .iter()
        .find(|m| m["message"]["role"] == "user")
        .expect("user message");
    let original_id = user_msg["id"].as_str().expect("user msg id").to_owned();
    assert_eq!(user_msg["metadata"]["optimisticId"], "opt_persist_99");

    // 2. Duplicate resend on cold hub unicasts `message_added` ONLY to sender.
    let ws_url2 = format!("ws://{}/ws/threads", listener2.local_addr());
    let (mut ws_sender, _) = tokio_tungstenite::connect_async(&ws_url2)
        .await
        .expect("connect sender");
    let (mut ws_other, _) = tokio_tungstenite::connect_async(&ws_url2)
        .await
        .expect("connect other");
    let _ = next_ws_json(&mut ws_sender).await;
    let _ = next_ws_json(&mut ws_other).await;

    ws_sender
        .send(WsMessage::Text(send_frame.to_string().into()))
        .await
        .expect("resend duplicate");

    let unicast = next_ws_json(&mut ws_sender).await;
    assert_eq!(unicast["type"], "message_added");
    assert_eq!(unicast["data"]["id"], original_id);
    assert_eq!(
        unicast["data"]["metadata"]["optimisticId"],
        "opt_persist_99"
    );

    // Other socket must NOT receive the duplicate message_added.
    let other_recv = timeout(Duration::from_millis(250), ws_other.next()).await;
    assert!(
        other_recv.is_err(),
        "duplicate resend must be unicast only, but peer received {other_recv:?}"
    );

    // Still only one user message in DB.
    let fetched_after: Value = client
        .get(format!("{base2}/api/threads/{thread_id}"))
        .send()
        .await
        .expect("get thread after resend")
        .json()
        .await
        .expect("after json");
    let user_count = fetched_after["messages"]
        .as_array()
        .expect("messages array")
        .iter()
        .filter(|m| m["message"]["role"] == "user")
        .count();
    assert_eq!(user_count, 1, "duplicate resend must not create second row");

    // 3. Failed materialization rolls back optimisticId so a retry succeeds.
    let bad_attach = json!({
        "type": "generate_response",
        "data": {
            "threadId": thread_id,
            "userMessage": {
                "role": "user",
                "parts": [
                    { "type": "file", "url": "data:image/png;base64,not-valid-base64!!!", "filename": "bad.png" }
                ]
            },
            "userMessageMetadata": {
                "optimisticId": "opt_retry_after_fail"
            }
        }
    });
    ws_sender
        .send(WsMessage::Text(bad_attach.to_string().into()))
        .await
        .expect("send bad attach");
    let err_ev = next_ws_json(&mut ws_sender).await;
    assert_eq!(err_ev["type"], "generation_error");

    let retry_ok = json!({
        "type": "generate_response",
        "data": {
            "threadId": thread_id,
            "userMessage": {
                "role": "user",
                "parts": [{ "type": "text", "text": "retry succeeded" }]
            },
            "userMessageMetadata": {
                "optimisticId": "opt_retry_after_fail"
            }
        }
    });
    ws_sender
        .send(WsMessage::Text(retry_ok.to_string().into()))
        .await
        .expect("send retry");
    let mut saw_retry_added = false;
    for _ in 0..40 {
        let ev = next_ws_json(&mut ws_sender).await;
        if ev["type"] == "message_added"
            && ev["data"]["metadata"]["optimisticId"] == "opt_retry_after_fail"
        {
            saw_retry_added = true;
        }
        if ev["type"] == "generation_completed" {
            break;
        }
    }
    assert!(
        saw_retry_added,
        "retry after forget_optimistic must be admitted"
    );

    listener2.finish().await;
    mock_task.abort();
}

#[tokio::test]
async fn ws_lifecycle_snapshot_reset_compaction_and_context_usage() {
    let (app, dir, mock_task) = build_test_app("ok").await;
    let listener = AlmaListener::start(
        "127.0.0.1:0",
        app.clone(),
        Some(dir.path().join("alma-settings.json")),
    )
    .await
    .expect("start listener");
    let base = format!("http://{}", listener.local_addr());
    let client = reqwest::Client::new();

    let created: Value = client
        .post(format!("{base}/api/threads"))
        .json(&json!({ "title": "Lifecycle Thread", "model": "mock:test-model" }))
        .send()
        .await
        .expect("create thread")
        .json()
        .await
        .expect("thread json");
    let thread_id = created["id"].as_str().expect("thread id").to_owned();

    let ws_url = format!("ws://{}/ws/threads", listener.local_addr());
    let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url)
        .await
        .expect("connect /ws/threads");

    // 1. generating_snapshot: has ids + compacting, no top-level timestamp, omits empty subagents.
    let snap = next_ws_json(&mut ws).await;
    assert_eq!(snap["type"], "generating_snapshot");
    assert!(
        snap.get("timestamp").is_none(),
        "generating_snapshot must omit top-level timestamp, got {snap}"
    );
    assert!(snap["data"]["ids"].is_array());
    assert_eq!(snap["data"]["compacting"], json!([]));
    assert!(
        snap["data"].get("subagents").is_none(),
        "empty subagents must be omitted, got {snap}"
    );

    // 2. stop_generation on an idle thread emits thread_generating with reason: "reset".
    ws.send(WsMessage::Text(
        json!({
            "type": "stop_generation",
            "data": { "threadId": thread_id }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send stop_generation");

    let reset_ev = next_ws_json(&mut ws).await;
    assert_eq!(reset_ev["type"], "thread_generating");
    assert_eq!(reset_ev["data"]["id"], thread_id);
    assert_eq!(reset_ev["data"]["isGenerating"], false);
    assert_eq!(reset_ev["data"]["reason"], "reset");

    // 3. CompactionStarted -> context_compaction_started + snapshot includes compacting thread.
    app.bus
        .publish(SessionEventData::CompactionStarted {
            session_id: thread_id.clone(),
            reason: CompactionReason::Manual,
            recent: String::new(),
            input_id: None,
        })
        .await
        .expect("publish CompactionStarted");

    let started_ev = next_ws_json(&mut ws).await;
    assert_eq!(started_ev["type"], "context_compaction_started");
    assert_eq!(started_ev["data"]["threadId"], thread_id);
    assert_eq!(started_ev["data"]["messageCount"], 0);

    let (mut ws_during, _) = tokio_tungstenite::connect_async(&ws_url)
        .await
        .expect("connect during compaction");
    let snap_during = next_ws_json(&mut ws_during).await;
    assert_eq!(snap_during["type"], "generating_snapshot");
    assert_eq!(snap_during["data"]["compacting"], json!([thread_id]));
    drop(ws_during);

    // 4. CompactionEnded -> context_compacted(success=true) and clears compacting set.
    app.bus
        .publish(SessionEventData::CompactionEnded {
            session_id: thread_id.clone(),
            reason: CompactionReason::Manual,
            model: None,
            provider_state: None,
            provider_context: None,
            text: "summary".to_owned(),
            recent: String::new(),
            cost: None,
            tokens: None,
        })
        .await
        .expect("publish CompactionEnded");

    let ended_ev = next_ws_json(&mut ws).await;
    assert_eq!(ended_ev["type"], "context_compacted");
    assert_eq!(ended_ev["data"]["threadId"], thread_id);
    assert_eq!(ended_ev["data"]["success"], true);

    // 5. CompactionFailed -> context_compacted(success=false).
    app.bus
        .publish(SessionEventData::CompactionStarted {
            session_id: thread_id.clone(),
            reason: CompactionReason::Manual,
            recent: String::new(),
            input_id: None,
        })
        .await
        .expect("publish CompactionStarted 2");
    let _ = next_ws_json(&mut ws).await;

    app.bus
        .publish(SessionEventData::CompactionFailed {
            session_id: thread_id.clone(),
            reason: CompactionReason::Manual,
            error: SessionError {
                kind: "CompactionError".to_owned(),
                message: "boom".to_owned(),
                status: None,
                response: None,
            },
            input_id: None,
            cost: None,
            tokens: None,
        })
        .await
        .expect("publish CompactionFailed");
    let failed_ev = next_ws_json(&mut ws).await;
    assert_eq!(failed_ev["type"], "context_compacted");
    assert_eq!(failed_ev["data"]["threadId"], thread_id);
    assert_eq!(failed_ev["data"]["success"], false);

    // 6. StepEnded emits context_usage_update with 1-decimal usagePercent.
    let step_msg_id = "msg_step_usage_1".to_owned();
    app.bus
        .publish(SessionEventData::StepStarted {
            session_id: thread_id.clone(),
            assistant_message_id: step_msg_id.clone(),
            agent: "apex".to_owned(),
            model: ModelRef {
                id: "test-model".to_owned(),
                provider_id: "mock".to_owned(),
                variant: None,
            },
            snapshot: None,
            started: ox_schema::id::now_millis(),
        })
        .await
        .expect("publish StepStarted");

    app.bus
        .publish(SessionEventData::StepEnded {
            session_id: thread_id.clone(),
            assistant_message_id: step_msg_id,
            finish: FinishReason::Stop,
            raw_finish: None,
            provider_state: None,
            cost: Finite::Int(0),
            tokens: TokenUsage {
                input: 12_345,
                output: 500,
                reasoning: 0,
                cache: TokenCache {
                    read: 1_000,
                    write: 0,
                },
                estimated: None,
                reasoning_reported: None,
            },
            snapshot: None,
            files: None,
        })
        .await
        .expect("publish StepEnded");

    let mut usage_ev = None;
    for _ in 0..10 {
        let ev = next_ws_json(&mut ws).await;
        if ev["type"] == "context_usage_update" {
            usage_ev = Some(ev);
            break;
        }
    }
    let usage_ev = usage_ev.expect("expected context_usage_update after StepEnded");
    assert_eq!(usage_ev["data"]["threadId"], thread_id);
    assert_eq!(usage_ev["data"]["totalTokens"], 13_345);
    assert_eq!(usage_ev["data"]["contextWindow"], 100_000);
    assert_eq!(usage_ev["data"]["usagePercent"], 13.3);

    listener.finish().await;
    mock_task.abort();
}

#[tokio::test]
async fn user_file_attachment_round_trip_via_ws_and_rest() {
    let (app, dir, mock_task) = build_test_app("saw your image").await;
    let listener = AlmaListener::start(
        "127.0.0.1:0",
        app.clone(),
        Some(dir.path().join("alma-settings.json")),
    )
    .await
    .expect("start listener");
    let base = format!("http://{}", listener.local_addr());
    let client = reqwest::Client::new();

    let created: Value = client
        .post(format!("{base}/api/threads"))
        .json(&json!({ "title": "Attachment Thread", "model": "mock:test-model" }))
        .send()
        .await
        .expect("create thread")
        .json()
        .await
        .expect("thread json");
    let thread_id = created["id"].as_str().expect("thread id").to_owned();

    let ws_url = format!("ws://{}/ws/threads", listener.local_addr());
    let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url)
        .await
        .expect("connect /ws/threads");
    let _snapshot = next_ws_json(&mut ws).await;

    let data_url = format!("data:image/png;base64,{TINY_PNG_BASE64}");
    // Send a file-only turn (no text part) to verify attachments alone are accepted.
    ws.send(WsMessage::Text(
        json!({
            "type": "generate_response",
            "data": {
                "threadId": thread_id,
                "userMessage": {
                    "role": "user",
                    "parts": [{
                        "type": "file",
                        "mediaType": "image/png",
                        "url": data_url,
                        "filename": "pixel.png"
                    }]
                },
                "userMessageMetadata": {
                    "optimisticId": "opt_img_1"
                }
            }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send file-only turn");

    let mut saw_ws_file_part = false;
    let mut saw_completed = false;
    for _ in 0..40 {
        let ev = next_ws_json(&mut ws).await;
        match ev["type"].as_str().unwrap_or_default() {
            "message_added" if ev["data"]["message"]["role"] == "user" => {
                let parts = ev["data"]["message"]["parts"]
                    .as_array()
                    .expect("user parts");
                assert_eq!(parts[0]["type"], "file");
                assert_eq!(parts[0]["mediaType"], "image/png");
                assert_eq!(parts[0]["url"], data_url);
                assert_eq!(parts[0]["filename"], "pixel.png");
                saw_ws_file_part = true;
            }
            "generation_completed" => {
                saw_completed = true;
                break;
            }
            "generation_error" => panic!("unexpected generation_error: {ev}"),
            _ => {}
        }
    }
    assert!(saw_ws_file_part, "WS message_added must include file part");
    assert!(saw_completed, "turn must complete");

    // Verify REST GET /api/threads/{id} echoes the materialized file part.
    let fetched: Value = client
        .get(format!("{base}/api/threads/{thread_id}"))
        .send()
        .await
        .expect("get thread")
        .json()
        .await
        .expect("thread json");
    let msgs = fetched["messages"].as_array().expect("messages array");
    let user_msg = msgs
        .iter()
        .find(|m| m["message"]["role"] == "user")
        .expect("persisted user message");
    let file_part = user_msg["message"]["parts"]
        .as_array()
        .expect("parts")
        .iter()
        .find(|p| p["type"] == "file")
        .expect("persisted file part");
    assert_eq!(file_part["mediaType"], "image/png");
    assert_eq!(file_part["url"], data_url);
    assert_eq!(file_part["filename"], "pixel.png");

    listener.finish().await;
    mock_task.abort();
}

struct GatedFirstTurnChat {
    entered: Arc<Notify>,
    release: Arc<Notify>,
    gated_once: AtomicBool,
}

impl Chat for GatedFirstTurnChat {
    fn stream_chat<'a>(&'a self, _request: &'a ChatRequest) -> ChatFuture<'a> {
        let should_gate = !self.gated_once.swap(true, Ordering::SeqCst);
        let entered = Arc::clone(&self.entered);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            if should_gate {
                entered.notify_one();
                release.notified().await;
            }
            let chunks: Vec<_> = vec![
                Ok(StreamEvent::TextDelta("done".to_owned())),
                Ok(StreamEvent::Finish {
                    reason: "stop".to_owned(),
                }),
            ];
            Ok(Box::pin(stream::iter(chunks)) as BoxChatStream)
        })
    }
}

#[tokio::test]
async fn optimistic_id_pending_in_inbox_unicasts_on_warm_and_cold_hub() {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let chat: Arc<dyn Chat> = Arc::new(GatedFirstTurnChat {
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
        gated_once: AtomicBool::new(false),
    });
    let (app, dir, mock_task) = build_test_app_with_chat(chat).await;

    let listener_warm = AlmaListener::start(
        "127.0.0.1:0",
        app.clone(),
        Some(dir.path().join("alma-settings.json")),
    )
    .await
    .expect("start warm listener");
    let base = format!("http://{}", listener_warm.local_addr());
    let client = reqwest::Client::new();

    let created: Value = client
        .post(format!("{base}/api/threads"))
        .json(&json!({ "title": "Pending Inbox Dedup", "model": "mock:test-model" }))
        .send()
        .await
        .expect("create thread")
        .json()
        .await
        .expect("thread json");
    let thread_id = created["id"].as_str().expect("thread id").to_owned();

    let ws_warm_url = format!("ws://{}/ws/threads", listener_warm.local_addr());
    let (mut ws_sender, _) = tokio_tungstenite::connect_async(&ws_warm_url)
        .await
        .expect("connect warm sender");
    let (mut ws_other, _) = tokio_tungstenite::connect_async(&ws_warm_url)
        .await
        .expect("connect warm other");
    let _ = next_ws_json(&mut ws_sender).await;
    let _ = next_ws_json(&mut ws_other).await;

    // 1. Start turn 1 and hold it inside `stream_chat` so turn 2 remains pending in `session_inbox`.
    let turn1 = json!({
        "type": "generate_response",
        "data": {
            "threadId": thread_id,
            "userMessage": {
                "role": "user",
                "parts": [{ "type": "text", "text": "hold turn 1" }]
            },
            "userMessageMetadata": { "optimisticId": "opt_hold_1" }
        }
    });
    ws_sender
        .send(WsMessage::Text(turn1.to_string().into()))
        .await
        .expect("send turn 1");
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("turn 1 should enter stream_chat");

    // 2. Admit turn 2 with `opt_pending_inbox` while turn 1 is still executing.
    let turn2 = json!({
        "type": "generate_response",
        "data": {
            "threadId": thread_id,
            "userMessage": {
                "role": "user",
                "parts": [{ "type": "text", "text": "queued while busy" }]
            },
            "userMessageMetadata": { "optimisticId": "opt_pending_inbox" }
        }
    });
    ws_sender
        .send(WsMessage::Text(turn2.to_string().into()))
        .await
        .expect("send turn 2");

    // Wait for the initial broadcast of turn 2's `message_added` on both sockets.
    let mut pending_msg_id = None;
    for _ in 0..20 {
        let ev = next_ws_json(&mut ws_sender).await;
        if ev["type"] == "message_added"
            && ev["data"]["metadata"]["optimisticId"] == "opt_pending_inbox"
        {
            pending_msg_id = ev["data"]["id"].as_str().map(str::to_owned);
            break;
        }
    }
    let pending_msg_id = pending_msg_id.expect("turn 2 initial message_added");
    for _ in 0..20 {
        let ev = next_ws_json(&mut ws_other).await;
        if ev["type"] == "message_added" && ev["data"]["id"] == pending_msg_id {
            break;
        }
    }

    // Confirm turn 2 is in `session_inbox` and NOT yet promoted to `session_message`.
    let in_message_table = ox_alma::store::load_message(
        &app.db,
        &app.services().tools.live_tool_metadata,
        &thread_id,
        &pending_msg_id,
    )
    .await
    .expect("load_message");
    assert!(
        in_message_table.is_none(),
        "turn 2 must still be pending in session_inbox, not promoted yet"
    );
    let in_inbox_table =
        ox_alma::store::load_pending_user_inbox_message(&app.db, &thread_id, &pending_msg_id)
            .await
            .expect("load_pending_user_inbox_message");
    assert!(
        in_inbox_table.is_some(),
        "turn 2 must exist as a pending user row in session_inbox"
    );

    let count_inbox_rows = || async {
        let conn = app.db.acquire().await.expect("acquire db");
        let mut stmt = conn
            .prepare("SELECT COUNT(*) FROM session_inbox WHERE session_id = ?1 AND id = ?2")
            .await
            .expect("prepare count");
        let row = ox_db::optional(&mut stmt, (thread_id.as_str(), pending_msg_id.as_str()))
            .await
            .expect("query count")
            .expect("count row");
        row.get::<i64>(0).expect("i64 count")
    };
    assert_eq!(count_inbox_rows().await, 1);

    // 3. Warm-hub duplicate resend while still pending in `session_inbox`:
    //    must unicast `message_added` ONLY to `ws_sender` and add no second inbox row.
    ws_sender
        .send(WsMessage::Text(turn2.to_string().into()))
        .await
        .expect("resend turn 2 on warm hub");

    let warm_unicast = next_ws_json(&mut ws_sender).await;
    assert_eq!(warm_unicast["type"], "message_added");
    assert_eq!(warm_unicast["data"]["id"], pending_msg_id);
    assert_eq!(
        warm_unicast["data"]["metadata"]["optimisticId"],
        "opt_pending_inbox"
    );
    assert_eq!(
        warm_unicast["data"]["message"]["parts"][0]["text"],
        "queued while busy"
    );

    let warm_other = timeout(Duration::from_millis(250), ws_other.next()).await;
    assert!(
        warm_other.is_err(),
        "warm-hub pending resend must be unicast only, peer received {warm_other:?}"
    );
    assert_eq!(count_inbox_rows().await, 1);

    // 4. Cold-hub duplicate resend (fresh AlmaListener with empty OptimisticCache)
    //    while turn 2 is STILL pending in `session_inbox`:
    //    must unicast `message_added` ONLY to `ws_cold_sender` and add no second inbox row.
    let listener_cold = AlmaListener::start(
        "127.0.0.1:0",
        app.clone(),
        Some(dir.path().join("alma-settings.json")),
    )
    .await
    .expect("start cold listener");
    let ws_cold_url = format!("ws://{}/ws/threads", listener_cold.local_addr());
    let (mut ws_cold_sender, _) = tokio_tungstenite::connect_async(&ws_cold_url)
        .await
        .expect("connect cold sender");
    let (mut ws_cold_other, _) = tokio_tungstenite::connect_async(&ws_cold_url)
        .await
        .expect("connect cold other");
    let _ = next_ws_json(&mut ws_cold_sender).await;
    let _ = next_ws_json(&mut ws_cold_other).await;

    ws_cold_sender
        .send(WsMessage::Text(turn2.to_string().into()))
        .await
        .expect("resend turn 2 on cold hub");

    let cold_unicast = next_ws_json(&mut ws_cold_sender).await;
    assert_eq!(cold_unicast["type"], "message_added");
    assert_eq!(cold_unicast["data"]["id"], pending_msg_id);
    assert_eq!(
        cold_unicast["data"]["metadata"]["optimisticId"],
        "opt_pending_inbox"
    );
    assert_eq!(
        cold_unicast["data"]["message"]["parts"][0]["text"],
        "queued while busy"
    );

    let cold_other = timeout(Duration::from_millis(250), ws_cold_other.next()).await;
    assert!(
        cold_other.is_err(),
        "cold-hub pending resend must be unicast only, peer received {cold_other:?}"
    );
    assert_eq!(count_inbox_rows().await, 1);

    // Release turn 1 so the runner drains cleanly before shutdown.
    release.notify_waiters();
    timeout(Duration::from_secs(5), app.runner.wait_idle(&thread_id))
        .await
        .expect("runner should go idle after release");

    drop(ws_cold_sender);
    drop(ws_cold_other);
    drop(ws_sender);
    drop(ws_other);
    listener_cold.finish().await;
    listener_warm.finish().await;
    mock_task.abort();
}
