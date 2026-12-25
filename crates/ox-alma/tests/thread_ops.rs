//! End-to-end integration tests for `ox-alma` B-group thread & message
//! operations:
//! - `POST /api/threads/{id}/compact`
//! - `POST /api/threads/{id}/branch`
//! - `GET /api/threads/{id}/messages` (flat and `?page=1` paginated)
//! - `POST /api/messages/{id}/rollback`
//! - `DELETE /api/messages/{id}`

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{StreamExt, stream};
use salvo::conn::Listener as _;
use salvo::prelude::{Depot, Json, Response, Router, Server, TcpListener, affix_state, handler};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use ox_alma::AlmaListener;
use ox_core::config::Config;
use ox_engine::runner::{Chat, ToolRegistry};
use ox_llm::chat_completions::chat::{BoxChatStream, ChatFuture};
use ox_llm::chat_completions::{ChatRequest, StreamEvent};
use ox_schema::event::{CompactionReason, SessionEventData};
use ox_schema::inbox::{Delivery, Item, UserPayload};
use ox_schema::support::{FinishReason, Finite, ModelRef, Prompt, TokenCache, TokenUsage};
use ox_server::api::AppState;
use ox_server::build_state_with_home;

struct ScriptedChat {
    reply: String,
    gate: Option<Arc<Notify>>,
}

impl Chat for ScriptedChat {
    fn stream_chat<'a>(&'a self, _request: &'a ChatRequest) -> ChatFuture<'a> {
        let reply = self.reply.clone();
        let gate = self.gate.clone();
        Box::pin(async move {
            if let Some(notify) = gate {
                notify.notified().await;
            }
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

async fn build_test_app(
    chat: Arc<dyn Chat>,
) -> (AppState, tempfile::TempDir, tokio::task::JoinHandle<()>) {
    let dir = tempfile::tempdir();
    let db_path = dir.path().join("ox.db");
    let models_payload = json!({
        "object": "list",
        "data": [
            {
                "id": "test-model",
                "object": "model",
                "owned_by": "mock",
                "context_window": 100000
            },
            {
                "id": "alt-model",
                "object": "model",
                "owned_by": "mock",
                "context_window": 128000
            }
        ]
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

mod tempfile {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    pub struct TempDir(PathBuf);

    pub fn tempdir() -> TempDir {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("ox-alma-ops-{}-{n}", std::process::id()));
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

async fn next_ws_event_of_type<S>(ws: &mut S, expected_type: &str) -> Value
where
    S: StreamExt<Item = Result<WsMessage, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for WS event `{expected_type}`"
        );
        let frame = timeout(remaining, next_ws_json(ws))
            .await
            .expect("ws event wait timed out");
        if frame["type"].as_str() == Some(expected_type) {
            return frame;
        }
    }
}

async fn append_user_message(app: &AppState, session_id: &str, msg_id: &str, text: &str) {
    app.bus
        .publish(SessionEventData::InboxEnqueued {
            session_id: session_id.to_owned(),
            inbox_id: msg_id.to_owned(),
            item: Item::User {
                payload: UserPayload {
                    prompt: Prompt {
                        text: text.to_owned(),
                        files: None,
                        agents: None,
                        skills: None,
                    },
                    metadata: None,
                },
                delivery: Delivery::Steer,
            },
        })
        .await
        .expect("publish InboxEnqueued");
    app.bus
        .publish(SessionEventData::InboxDelivered {
            session_id: session_id.to_owned(),
            inbox_id: msg_id.to_owned(),
        })
        .await
        .expect("publish InboxDelivered");
}

async fn append_assistant_message(
    app: &AppState,
    session_id: &str,
    msg_id: &str,
    text: &str,
    start_snapshot: Option<ox_schema::support::SnapshotId>,
    end_snapshot: Option<ox_schema::support::SnapshotId>,
    files: Option<Vec<String>>,
) {
    let model = ModelRef {
        provider_id: "mock".to_owned(),
        id: "test-model".to_owned(),
        variant: Some("default".to_owned()),
    };
    app.bus
        .publish(SessionEventData::StepStarted {
            session_id: session_id.to_owned(),
            assistant_message_id: msg_id.to_owned(),
            agent: "build".to_owned(),
            model,
            snapshot: start_snapshot,
            started: ox_schema::id::now_millis(),
        })
        .await
        .expect("publish StepStarted");
    app.bus
        .publish(SessionEventData::TextStarted {
            session_id: session_id.to_owned(),
            assistant_message_id: msg_id.to_owned(),
            ordinal: 0,
        })
        .await
        .expect("publish TextStarted");
    app.bus
        .publish(SessionEventData::TextDelta {
            session_id: session_id.to_owned(),
            assistant_message_id: msg_id.to_owned(),
            ordinal: 0,
            delta: text.to_owned(),
        })
        .await
        .expect("publish TextDelta");
    app.bus
        .publish(SessionEventData::TextEnded {
            session_id: session_id.to_owned(),
            assistant_message_id: msg_id.to_owned(),
            ordinal: 0,
            text: text.to_owned(),
            state: None,
        })
        .await
        .expect("publish TextEnded");
    app.bus
        .publish(SessionEventData::StepEnded {
            session_id: session_id.to_owned(),
            assistant_message_id: msg_id.to_owned(),
            finish: FinishReason::Stop,
            raw_finish: Some("stop".to_owned()),
            provider_state: None,
            cost: Finite::Int(0),
            tokens: TokenUsage {
                input: 100,
                output: 20,
                reasoning: 0,
                cache: TokenCache { read: 0, write: 0 },
                estimated: None,
                reasoning_reported: None,
            },
            snapshot: end_snapshot,
            files,
        })
        .await
        .expect("publish StepEnded");
}

fn init_git_repo(repo_dir: &Path) {
    let run = |args: &[&str]| {
        let output = Command::new("git")
            .arg("-C")
            .arg(repo_dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    };
    run(&["init"]);
    run(&["config", "user.email", "test@example.com"]);
    run(&["config", "user.name", "Test User"]);
    std::fs::write(repo_dir.join("notes.txt"), "original content\n").expect("write initial file");
    run(&["add", "notes.txt"]);
    run(&["commit", "-m", "initial"]);
}

#[tokio::test]
async fn compact_thread_handles_not_found_empty_model_validation_success_and_in_flight() {
    let gate = Arc::new(Notify::new());
    let chat: Arc<dyn Chat> = Arc::new(ScriptedChat {
        reply: "Summary of conversation.".to_owned(),
        gate: Some(Arc::clone(&gate)),
    });
    let (app, dir, mock_task) = build_test_app(chat).await;
    let listener = AlmaListener::start(
        "127.0.0.1:0",
        app.clone(),
        Some(dir.path().join("alma-settings.json")),
    )
    .await
    .expect("start listener");
    let base = format!("http://{}", listener.local_addr());
    let client = reqwest::Client::new();

    // 1. Unknown thread -> 404
    let resp = client
        .post(format!("{base}/api/threads/ses_missing/compact"))
        .send()
        .await
        .expect("compact missing");
    assert_eq!(resp.status(), 404);
    let body: Value = resp.json().await.expect("404 json");
    assert_eq!(body["error"], "Thread not found");

    // Create empty thread
    let created: Value = client
        .post(format!("{base}/api/threads"))
        .json(&json!({ "title": "Compact Test" }))
        .send()
        .await
        .expect("create thread")
        .json()
        .await
        .expect("created json");
    let thread_id = created["id"].as_str().expect("thread id").to_owned();

    // 2. Invalid model format -> 400
    let resp = client
        .post(format!("{base}/api/threads/{thread_id}/compact"))
        .json(&json!({ "model": "   " }))
        .send()
        .await
        .expect("compact invalid model");
    assert_eq!(resp.status(), 400);
    let body: Value = resp.json().await.expect("invalid model json");
    assert_eq!(body["success"], false);

    // 3. Unknown provider/model -> 400
    let resp = client
        .post(format!("{base}/api/threads/{thread_id}/compact"))
        .json(&json!({ "model": "unknown:nope" }))
        .send()
        .await
        .expect("compact unknown model");
    assert_eq!(resp.status(), 400);
    let body: Value = resp.json().await.expect("unknown model json");
    assert_eq!(body["success"], false);

    // 4. Empty thread -> 200 nothing_to_compact
    let resp = client
        .post(format!("{base}/api/threads/{thread_id}/compact"))
        .send()
        .await
        .expect("compact empty");
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.expect("empty json");
    assert_eq!(body["success"], false);
    assert_eq!(body["compactedCount"], 0);
    assert_eq!(body["savedTokens"], 0);
    assert_eq!(body["code"], "nothing_to_compact");

    // Populate thread with 2 visible messages (1 user + 1 assistant)
    append_user_message(&app, &thread_id, "msg_u1", "Hello there").await;
    append_assistant_message(&app, &thread_id, "msg_a1", "Hi back!", None, None, None).await;

    // 5. Populated thread with valid model override -> 200 success: true
    let resp = client
        .post(format!("{base}/api/threads/{thread_id}/compact"))
        .json(&json!({ "model": "mock:alt-model" }))
        .send()
        .await
        .expect("compact populated");
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.expect("populated json");
    assert_eq!(body["success"], true);
    assert_eq!(body["compactedCount"], 2);
    assert_eq!(body["savedTokens"], 0);

    // Verify model switch persisted
    let fetched: Value = client
        .get(format!("{base}/api/threads/{thread_id}"))
        .send()
        .await
        .expect("get thread")
        .json()
        .await
        .expect("thread json");
    assert_eq!(fetched["model"], "mock:alt-model");

    // 6. Second compact while compaction is still in flight (queued or running) -> already_compacting
    let resp = client
        .post(format!("{base}/api/threads/{thread_id}/compact"))
        .send()
        .await
        .expect("compact already in flight");
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.expect("in flight json");
    assert_eq!(body["success"], false);
    assert_eq!(body["compactedCount"], 0);
    assert_eq!(body["savedTokens"], 0);
    assert_eq!(body["code"], "already_compacting");

    // Also verify hub-tracked CompactionStarted returns already_compacting on a separate thread
    let created2: Value = client
        .post(format!("{base}/api/threads"))
        .json(&json!({ "title": "Compact Hub Test" }))
        .send()
        .await
        .expect("create thread 2")
        .json()
        .await
        .expect("created2 json");
    let thread_id_2 = created2["id"].as_str().expect("thread id 2").to_owned();
    append_user_message(&app, &thread_id_2, "msg_u2", "Hi").await;
    app.bus
        .publish(SessionEventData::CompactionStarted {
            session_id: thread_id_2.clone(),
            reason: CompactionReason::Manual,
            recent: String::new(),
            input_id: None,
        })
        .await
        .expect("publish CompactionStarted");
    let resp = client
        .post(format!("{base}/api/threads/{thread_id_2}/compact"))
        .send()
        .await
        .expect("compact while running row exists");
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.expect("running row json");
    assert_eq!(body["code"], "already_compacting");

    gate.notify_waiters();
    listener.finish().await;
    mock_task.abort();
}

#[tokio::test]
async fn branch_thread_validates_inputs_returns_hydrated_branch_and_broadcasts_ws() {
    let chat: Arc<dyn Chat> = Arc::new(ScriptedChat {
        reply: "ok".to_owned(),
        gate: None,
    });
    let (app, dir, mock_task) = build_test_app(chat).await;
    let listener = AlmaListener::start(
        "127.0.0.1:0",
        app.clone(),
        Some(dir.path().join("alma-settings.json")),
    )
    .await
    .expect("start listener");
    let base = format!("http://{}", listener.local_addr());
    let client = reqwest::Client::new();

    // Create source thread with 3 messages (u1, a1, u2)
    let created: Value = client
        .post(format!("{base}/api/threads"))
        .json(&json!({ "title": "Source Thread" }))
        .send()
        .await
        .expect("create thread")
        .json()
        .await
        .expect("created json");
    let source_id = created["id"].as_str().expect("source id").to_owned();
    append_user_message(&app, &source_id, "msg_u1", "First prompt").await;
    append_assistant_message(&app, &source_id, "msg_a1", "First reply", None, None, None).await;
    append_user_message(&app, &source_id, "msg_u2", "Second prompt").await;

    // 1. Missing targetMessageId -> 400
    let resp = client
        .post(format!("{base}/api/threads/{source_id}/branch"))
        .json(&json!({}))
        .send()
        .await
        .expect("branch missing target");
    assert_eq!(resp.status(), 400);
    let body: Value = resp.json().await.expect("400 json");
    assert_eq!(body["error"], "targetMessageId is required");

    // 2. Bad thread -> 404
    let resp = client
        .post(format!("{base}/api/threads/ses_missing/branch"))
        .json(&json!({ "targetMessageId": "msg_u2" }))
        .send()
        .await
        .expect("branch bad thread");
    assert_eq!(resp.status(), 404);
    let body: Value = resp.json().await.expect("bad thread json");
    assert_eq!(body["error"], "Source thread not found");

    // 3. Bad message -> 404
    let resp = client
        .post(format!("{base}/api/threads/{source_id}/branch"))
        .json(&json!({ "targetMessageId": "msg_does_not_exist" }))
        .send()
        .await
        .expect("branch bad message");
    assert_eq!(resp.status(), 404);
    let body: Value = resp.json().await.expect("bad message json");
    assert_eq!(body["error"], "Target message not found in source thread");

    // Connect /ws/threads before branching
    let ws_url = format!("ws://{}/ws/threads", listener.local_addr());
    let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url)
        .await
        .expect("connect /ws/threads");
    let initial = next_ws_json(&mut ws).await;
    assert_eq!(initial["type"], "generating_snapshot");

    // 4. Valid branch at msg_u2 with custom title -> 201 + hydrated branch + thread_created WS
    let resp = client
        .post(format!("{base}/api/threads/{source_id}/branch"))
        .json(&json!({
            "targetMessageId": "msg_u2",
            "title": "Branched Exploration"
        }))
        .send()
        .await
        .expect("branch valid");
    assert_eq!(resp.status(), 201);
    let branched: Value = resp.json().await.expect("branch json");
    let branch_id = branched["id"].as_str().expect("branch id").to_owned();
    assert_ne!(branch_id, source_id);
    assert_eq!(branched["title"], "Branched Exploration");
    assert_eq!(branched["parentThreadId"], source_id);
    assert_eq!(branched["metadata"]["branchOf"], source_id);

    let branch_msgs = branched["messages"].as_array().expect("branch messages");
    assert_eq!(branch_msgs.len(), 2);
    assert_eq!(branch_msgs[0]["message"]["role"], "user");
    assert_eq!(
        branch_msgs[0]["message"]["parts"][0]["text"],
        "First prompt"
    );
    assert_eq!(branch_msgs[1]["message"]["role"], "assistant");
    assert_eq!(branch_msgs[1]["message"]["parts"][0]["text"], "First reply");

    // Verify WS broadcast `thread_created`
    let created_ev = next_ws_event_of_type(&mut ws, "thread_created").await;
    assert_eq!(created_ev["data"]["id"], branch_id);
    assert_eq!(created_ev["data"]["parentThreadId"], source_id);
    assert_eq!(created_ev["data"]["metadata"]["branchOf"], source_id);
    assert_eq!(
        created_ev["data"]["messages"]
            .as_array()
            .expect("ws branch messages")
            .len(),
        2
    );

    listener.finish().await;
    mock_task.abort();
}

#[tokio::test]
async fn get_thread_messages_supports_flat_paginated_validation_and_not_found() {
    let chat: Arc<dyn Chat> = Arc::new(ScriptedChat {
        reply: "ok".to_owned(),
        gate: None,
    });
    let (app, dir, mock_task) = build_test_app(chat).await;
    let listener = AlmaListener::start(
        "127.0.0.1:0",
        app.clone(),
        Some(dir.path().join("alma-settings.json")),
    )
    .await
    .expect("start listener");
    let base = format!("http://{}", listener.local_addr());
    let client = reqwest::Client::new();

    // 1. Unknown thread -> 404
    let resp = client
        .get(format!("{base}/api/threads/ses_missing/messages"))
        .send()
        .await
        .expect("messages missing");
    assert_eq!(resp.status(), 404);

    // Create thread with 2 visible messages
    let created: Value = client
        .post(format!("{base}/api/threads"))
        .json(&json!({ "title": "Messages Test" }))
        .send()
        .await
        .expect("create thread")
        .json()
        .await
        .expect("created json");
    let thread_id = created["id"].as_str().expect("thread id").to_owned();
    append_user_message(&app, &thread_id, "msg_m1", "Message One").await;
    append_assistant_message(&app, &thread_id, "msg_m2", "Message Two", None, None, None).await;

    // 2. Default unpaginated -> flat array in ascending order
    let resp = client
        .get(format!("{base}/api/threads/{thread_id}/messages"))
        .send()
        .await
        .expect("flat messages");
    assert_eq!(resp.status(), 200);
    let flat: Value = resp.json().await.expect("flat json");
    let arr = flat.as_array().expect("flat array");
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["id"], "msg_m1");
    assert_eq!(arr[1]["id"], "msg_m2");

    // 3. Paginated page 1: limit=1&offset=0
    let page1: Value = client
        .get(format!(
            "{base}/api/threads/{thread_id}/messages?page=1&limit=1&offset=0"
        ))
        .send()
        .await
        .expect("page 1")
        .json()
        .await
        .expect("page 1 json");
    assert_eq!(page1["total"], 2);
    assert_eq!(page1["scope"], "active-path");
    assert_eq!(page1["missingMessageIds"], json!([]));
    assert_eq!(page1["offset"], 0);
    assert_eq!(page1["limit"], 1);
    assert_eq!(page1["hasMore"], true);
    assert_eq!(page1["nextOffset"], 1);
    assert_eq!(page1["messages"].as_array().expect("p1 msgs").len(), 1);
    assert_eq!(page1["messages"][0]["id"], "msg_m1");

    // 4. Paginated page 2: limit=1&offset=1
    let page2: Value = client
        .get(format!(
            "{base}/api/threads/{thread_id}/messages?page=1&limit=1&offset=1"
        ))
        .send()
        .await
        .expect("page 2")
        .json()
        .await
        .expect("page 2 json");
    assert_eq!(page2["total"], 2);
    assert_eq!(page2["offset"], 1);
    assert_eq!(page2["limit"], 1);
    assert_eq!(page2["hasMore"], false);
    assert!(page2["nextOffset"].is_null());
    assert_eq!(page2["messages"].as_array().expect("p2 msgs").len(), 1);
    assert_eq!(page2["messages"][0]["id"], "msg_m2");

    // 5. Validation errors -> 400
    for bad_query in [
        "page=1&limit=0",
        "page=1&limit=101",
        "page=1&offset=-1",
        "page=1&limit=abc",
        "page=1&offset=nope",
    ] {
        let resp = client
            .get(format!(
                "{base}/api/threads/{thread_id}/messages?{bad_query}"
            ))
            .send()
            .await
            .expect("bad pagination request");
        assert_eq!(resp.status(), 400, "expected 400 for query `{bad_query}`");
    }

    listener.finish().await;
    mock_task.abort();
}

#[tokio::test]
async fn rollback_message_restores_git_snapshot_and_broadcasts_ws() {
    let chat: Arc<dyn Chat> = Arc::new(ScriptedChat {
        reply: "ok".to_owned(),
        gate: None,
    });
    let (app, dir, mock_task) = build_test_app(chat).await;
    let listener = AlmaListener::start(
        "127.0.0.1:0",
        app.clone(),
        Some(dir.path().join("alma-settings.json")),
    )
    .await
    .expect("start listener");
    let base = format!("http://{}", listener.local_addr());
    let client = reqwest::Client::new();

    // 1. Invalid mode -> 400
    let resp = client
        .post(format!("{base}/api/messages/msg_any/rollback"))
        .json(&json!({ "mode": "bad-mode" }))
        .send()
        .await
        .expect("rollback invalid mode");
    assert_eq!(resp.status(), 400);

    // 2. Unknown message -> 404
    let resp = client
        .post(format!("{base}/api/messages/msg_missing/rollback"))
        .json(&json!({ "mode": "files-only" }))
        .send()
        .await
        .expect("rollback missing msg");
    assert_eq!(resp.status(), 404);
    let body: Value = resp.json().await.expect("404 json");
    assert_eq!(body["error"], "Message not found");

    // 3. Set up a git repo workspace with a snapshot-backed assistant edit
    let repo_dir = dir.path().join("repo");
    std::fs::create_dir_all(&repo_dir).expect("create repo dir");
    init_git_repo(&repo_dir);

    let created: Value = client
        .post(format!("{base}/api/threads"))
        .json(&json!({
            "title": "Rollback Repo Thread",
            "workspacePath": repo_dir.to_string_lossy(),
        }))
        .send()
        .await
        .expect("create repo thread")
        .json()
        .await
        .expect("repo thread json");
    let thread_id = created["id"].as_str().expect("thread id").to_owned();

    let snapshot_store = ox_engine::snapshot::store_for(&repo_dir)
        .await
        .expect("snapshot store for git repo");
    let before_snap = snapshot_store
        .capture(&repo_dir)
        .await
        .expect("capture before snapshot");

    // User message at boundary, then assistant modifies notes.txt
    append_user_message(&app, &thread_id, "msg_rb_u1", "Edit notes.txt").await;
    std::fs::write(repo_dir.join("notes.txt"), "modified by assistant\n").expect("modify file");
    let after_snap = snapshot_store
        .capture(&repo_dir)
        .await
        .expect("capture after snapshot");
    append_assistant_message(
        &app,
        &thread_id,
        "msg_rb_a1",
        "Updated notes.txt",
        Some(before_snap),
        Some(after_snap),
        Some(vec!["notes.txt".to_owned()]),
    )
    .await;

    // Connect /ws/threads to capture `message_rollback`
    let ws_url = format!("ws://{}/ws/threads", listener.local_addr());
    let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url)
        .await
        .expect("connect /ws/threads");
    let initial = next_ws_json(&mut ws).await;
    assert_eq!(initial["type"], "generating_snapshot");

    // Trigger rollback on boundary user message
    let resp = client
        .post(format!("{base}/api/messages/msg_rb_u1/rollback"))
        .json(&json!({ "mode": "files-and-messages" }))
        .send()
        .await
        .expect("rollback valid");
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.expect("rollback json");
    assert_eq!(body["success"], true);
    assert_eq!(body["mode"], "files-and-messages");
    assert_eq!(body["restoredFiles"], json!(["notes.txt"]));
    assert_eq!(body["deletedMessageIds"], json!([]));

    // Verify file content was actually restored on disk
    let restored_content =
        std::fs::read_to_string(repo_dir.join("notes.txt")).expect("read restored file");
    assert_eq!(restored_content, "original content\n");

    // Verify WS broadcast `message_rollback`
    let ws_ev = next_ws_event_of_type(&mut ws, "message_rollback").await;
    assert_eq!(ws_ev["data"]["messageId"], "msg_rb_u1");
    assert_eq!(ws_ev["data"]["threadId"], thread_id);
    assert_eq!(ws_ev["data"]["mode"], "files-and-messages");
    assert_eq!(ws_ev["data"]["restoredFiles"], json!(["notes.txt"]));
    assert_eq!(ws_ev["data"]["deletedMessageIds"], json!([]));

    // Verify messages remain intact in DB (append-only)
    let msgs: Value = client
        .get(format!("{base}/api/threads/{thread_id}/messages"))
        .send()
        .await
        .expect("get messages after rollback")
        .json()
        .await
        .expect("messages json");
    assert_eq!(msgs.as_array().expect("messages array").len(), 2);

    listener.finish().await;
    mock_task.abort();
}

#[tokio::test]
async fn delete_message_returns_404_when_missing_and_405_preserving_row_when_present() {
    let chat: Arc<dyn Chat> = Arc::new(ScriptedChat {
        reply: "ok".to_owned(),
        gate: None,
    });
    let (app, dir, mock_task) = build_test_app(chat).await;
    let listener = AlmaListener::start(
        "127.0.0.1:0",
        app.clone(),
        Some(dir.path().join("alma-settings.json")),
    )
    .await
    .expect("start listener");
    let base = format!("http://{}", listener.local_addr());
    let client = reqwest::Client::new();

    // 1. Unknown message -> 404
    let resp = client
        .delete(format!("{base}/api/messages/msg_missing"))
        .send()
        .await
        .expect("delete missing");
    assert_eq!(resp.status(), 404);
    let body: Value = resp.json().await.expect("404 json");
    assert_eq!(body["error"], "Message not found");

    // 2. Existing message -> 405 Method Not Allowed, row intact
    let created: Value = client
        .post(format!("{base}/api/threads"))
        .json(&json!({ "title": "Delete Guard Thread" }))
        .send()
        .await
        .expect("create thread")
        .json()
        .await
        .expect("created json");
    let thread_id = created["id"].as_str().expect("thread id").to_owned();
    append_user_message(&app, &thread_id, "msg_keep_1", "Do not delete me").await;

    let resp = client
        .delete(format!("{base}/api/messages/msg_keep_1"))
        .send()
        .await
        .expect("delete existing");
    assert_eq!(resp.status(), 405);
    let body: Value = resp.json().await.expect("405 json");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|msg| msg.contains("append-only")),
        "expected append-only message in 405 error, got {body}"
    );

    // Verify row still exists in DB and via GET /messages
    let found = ox_alma::store::find_message_session(&app.db, "msg_keep_1")
        .await
        .expect("query message row");
    assert!(found.is_some(), "session_message row must remain intact");

    let msgs: Value = client
        .get(format!("{base}/api/threads/{thread_id}/messages"))
        .send()
        .await
        .expect("get messages")
        .json()
        .await
        .expect("messages json");
    let arr = msgs.as_array().expect("messages array");
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["id"], "msg_keep_1");

    listener.finish().await;
    mock_task.abort();
}
