//! End-to-end HTTP + WebSocket contract tests for `ox-alma` against a real
//! `ox-server::AppState` and a scripted `runner::Chat` transport.

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt, stream};
use salvo::conn::Listener as _;
use salvo::prelude::{Depot, Json, Response, Router, Server, TcpListener, affix_state, handler};
use serde_json::{Value, json};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use ox_alma::bridge::{MAX_OPTIMISTIC_ENTRIES, StreamHub};
use ox_alma::{AlmaListener, AlmaState, build_router};
use ox_core::config::Config;
use ox_engine::runner::{Chat, ToolRegistry};
use ox_llm::chat_completions::chat::{BoxChatStream, ChatFuture};
use ox_llm::chat_completions::{ChatRequest, StreamEvent};
use ox_mcp::Status as McpStatus;
use ox_schema::event::SessionEventData;
use ox_schema::inbox::{Delivery, UserPayload};
use ox_schema::message::Message as OxMessage;
use ox_schema::support::Prompt;
use ox_server::api::AppState;
use ox_server::api::session::{
    AdmitError, RootSessionSpec, admit_user_prompt, create_root_session,
};
use ox_server::build_state_with_home;

struct ScriptedChat {
    reply: String,
}

impl Chat for ScriptedChat {
    fn stream_chat<'a>(&'a self, _request: &'a ChatRequest) -> ChatFuture<'a> {
        let reply = self.reply.clone();
        Box::pin(async move {
            let chunks: Vec<_> = vec![
                Ok(StreamEvent::ReasoningDelta("checking".to_owned())),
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
    reply: &str,
    extra_toml: &str,
    models_payload: Value,
) -> (AppState, tempfile::TempDir, tokio::task::JoinHandle<()>) {
    let dir = tempfile::tempdir();
    let db_path = dir.path().join("ox.db");
    let (mock_base, mock_task) = start_custom_models_server(models_payload).await;
    let raw_toml = format!(
        r#"
db_path = "{}"
{extra_toml}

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
    let chat: Arc<dyn Chat> = Arc::new(ScriptedChat {
        reply: reply.to_owned(),
    });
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

async fn start_test_server(
    reply: &str,
) -> (
    AlmaListener,
    reqwest::Client,
    String,
    tempfile::TempDir,
    tokio::task::JoinHandle<()>,
) {
    let models_payload = json!({
        "object": "list",
        "data": [{
            "id": "test-model",
            "object": "model",
            "owned_by": "mock",
            "context_window": 128000,
            "reasoning": true,
            "supported_reasoning_levels": [{ "effort": "low" }, { "effort": "high" }]
        }]
    });
    let (app, dir, mock_task) = build_test_app(
        reply,
        r#"default_model = "mock/test-model""#,
        models_payload,
    )
    .await;
    let listener = AlmaListener::start(
        "127.0.0.1:0",
        app,
        Some(dir.path().join("alma-settings.json")),
    )
    .await
    .expect("start AlmaListener");
    let base = format!("http://{}", listener.local_addr());
    let client = reqwest::Client::new();
    (listener, client, base, dir, mock_task)
}

mod tempfile {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    pub struct TempDir(PathBuf);

    pub fn tempdir() -> TempDir {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("ox-alma-test-{}-{n}", std::process::id()));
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

#[tokio::test]
async fn health_catalog_settings_and_thread_crud() {
    let (listener, client, base, _dir, mock_task) = start_test_server("pong").await;

    // 1. Health check (desktop sidecar + mobile pairing)
    let health: Value = client
        .get(format!("{base}/api/health"))
        .send()
        .await
        .expect("health")
        .json()
        .await
        .expect("health json");
    assert_eq!(health["status"], "ok");
    assert_eq!(health["goVersion"], "ox-rust");
    assert!(
        health["deviceId"]
            .as_str()
            .is_some_and(|s| s.starts_with("ox-"))
    );

    // 1b. Models & providers catalog from ox's ModelCatalog
    let models: Value = client
        .get(format!("{base}/api/models"))
        .send()
        .await
        .expect("models")
        .json()
        .await
        .expect("models json");
    let model_list = models["data"].as_array().expect("models.data array");
    assert!(
        model_list
            .iter()
            .any(|m| m["providerId"] == "mock" && m["id"] == "test-model"),
        "expected mock:test-model in catalog, got {models}"
    );
    let providers: Vec<Value> = client
        .get(format!("{base}/api/providers"))
        .send()
        .await
        .expect("providers")
        .json()
        .await
        .expect("providers json");
    assert!(
        providers
            .iter()
            .any(|p| p["id"] == "mock" && p["enabled"] == true)
    );

    // 2. Settings roundtrip (deep merge)
    let settings: Value = client
        .put(format!("{base}/api/settings"))
        .json(&json!({ "general": { "theme": "dark" } }))
        .send()
        .await
        .expect("put settings")
        .json()
        .await
        .expect("settings json");
    assert_eq!(settings["general"]["theme"], "dark");
    assert_eq!(settings["chat"]["defaultSkillSelection"], "auto");

    // 3. Create thread -> list -> rename -> get -> delete
    let created: Value = client
        .post(format!("{base}/api/threads"))
        .json(&json!({ "title": "First Alma Thread" }))
        .send()
        .await
        .expect("create thread")
        .json()
        .await
        .expect("created json");
    let thread_id = created["id"].as_str().expect("thread id").to_owned();
    assert_eq!(created["title"], "First Alma Thread");
    assert_eq!(created["skillIds"], "__auto_skill__");

    let list: Vec<Value> = client
        .get(format!("{base}/api/threads?fields=list"))
        .send()
        .await
        .expect("list threads")
        .json()
        .await
        .expect("list json");
    assert!(list.iter().any(|t| t["id"] == thread_id));

    let updated: Value = client
        .put(format!("{base}/api/threads/{thread_id}"))
        .json(&json!({ "title": "Renamed Thread", "model": "mock:test-model" }))
        .send()
        .await
        .expect("update thread")
        .json()
        .await
        .expect("updated json");
    assert_eq!(updated["title"], "Renamed Thread");
    assert_eq!(updated["model"], "mock:test-model");

    let fetched: Value = client
        .get(format!("{base}/api/threads/{thread_id}?tail=20"))
        .send()
        .await
        .expect("get thread")
        .json()
        .await
        .expect("fetched json");
    assert_eq!(fetched["title"], "Renamed Thread");
    assert_eq!(fetched["messagesTotal"], 0);

    let del_status = client
        .delete(format!("{base}/api/threads/{thread_id}"))
        .send()
        .await
        .expect("delete thread")
        .status();
    assert_eq!(del_status.as_u16(), 204);

    let missing_status = client
        .get(format!("{base}/api/threads/{thread_id}"))
        .send()
        .await
        .expect("get deleted")
        .status();
    assert_eq!(missing_status.as_u16(), 404);

    listener.finish().await;
    mock_task.abort();
}

#[tokio::test]
async fn ws_threads_streams_deltas_and_reconciles_optimistic_id() {
    let (listener, client, base, _dir, mock_task) = start_test_server("hello from ox").await;

    let created: Value = client
        .post(format!("{base}/api/threads"))
        .json(&json!({ "title": "WS Stream Test", "model": "mock:test-model" }))
        .send()
        .await
        .expect("create thread")
        .json()
        .await
        .expect("created json");
    let thread_id = created["id"].as_str().expect("thread id").to_owned();

    let ws_url = format!("ws://{}/ws/threads", listener.local_addr());
    let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url)
        .await
        .expect("connect /ws/threads");

    // First frame must be `generating_snapshot`.
    let first = timeout(Duration::from_secs(3), ws.next())
        .await
        .expect("snapshot timeout")
        .expect("snapshot item")
        .expect("snapshot ok");
    let first_json: Value = serde_json::from_str(first.to_text().expect("text")).expect("json");
    assert_eq!(first_json["type"], "generating_snapshot");

    // Send a generate_response frame with an optimisticId (same shape as desktop-native).
    let send_frame = json!({
        "type": "generate_response",
        "data": {
            "threadId": thread_id,
            "userMessage": {
                "role": "user",
                "parts": [{ "type": "text", "text": "say hi" }]
            },
            "userMessageMetadata": {
                "optimisticId": "opt_test_1"
            }
        }
    });
    ws.send(WsMessage::Text(send_frame.to_string().into()))
        .await
        .expect("send generate_response");

    // Collect frames until `generation_completed` (or error).
    let mut saw_user_optimistic = false;
    let mut saw_generating_true = false;
    let mut saw_completed = false;
    let mut streamed_text = String::new();
    let mut streamed_reasoning = String::new();

    for _ in 0..40 {
        let next = timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("ws recv timeout");
        let Some(Ok(WsMessage::Text(raw))) = next else {
            break;
        };
        let ev: Value = serde_json::from_str(&raw).expect("valid ws json");
        match ev["type"].as_str().unwrap_or_default() {
            "message_added" => {
                if ev["data"]["metadata"]["optimisticId"] == "opt_test_1" {
                    saw_user_optimistic = true;
                }
            }
            "thread_generating" => {
                if ev["data"]["isGenerating"] == true {
                    saw_generating_true = true;
                }
            }
            "message_delta" => {
                if let Some(deltas) = ev["data"]["deltas"].as_array() {
                    for d in deltas {
                        if d["type"] == "text_append"
                            && let Some(t) = d["text"].as_str()
                        {
                            if d["partIndex"] == 0 {
                                streamed_reasoning.push_str(t);
                            } else {
                                streamed_text.push_str(t);
                            }
                        }
                    }
                }
            }
            "generation_completed" => {
                saw_completed = true;
                break;
            }
            "generation_error" => {
                panic!("unexpected generation_error: {ev}");
            }
            _ => {}
        }
    }

    assert!(
        saw_user_optimistic,
        "user message_added must echo optimisticId"
    );
    assert!(saw_generating_true, "must emit thread_generating=true");
    assert!(saw_completed, "must emit generation_completed");
    assert_eq!(streamed_reasoning, "checking");
    assert_eq!(streamed_text, "hello from ox");

    // Verify persisted thread read matches.
    let fetched: Value = client
        .get(format!("{base}/api/threads/{thread_id}"))
        .send()
        .await
        .expect("get thread after turn")
        .json()
        .await
        .expect("fetched json");
    let msgs = fetched["messages"].as_array().expect("messages array");
    assert!(
        msgs.len() >= 2,
        "expected user + assistant messages, got {msgs:?}"
    );
    assert_eq!(msgs[0]["message"]["role"], "user");
    assert_eq!(msgs[0]["message"]["parts"][0]["text"], "say hi");
    assert_eq!(msgs[1]["message"]["role"], "assistant");

    listener.finish().await;
    mock_task.abort();
}

#[tokio::test]
async fn closing_admission_and_service_basic_auth() {
    let models_payload = json!({
        "object": "list",
        "data": [{
            "id": "test-model",
            "object": "model",
            "owned_by": "mock",
            "context_window": 128000
        }]
    });
    let (mut app, dir, mock_task) =
        build_test_app("ok", r#"default_model = "mock/test-model""#, models_payload).await;
    app.service_password = Some("s3cr3t-pass".to_owned());

    let tcp = TcpListener::new("127.0.0.1:0")
        .try_bind()
        .await
        .expect("bind test router");
    let addr = tcp.local_addr().expect("router local addr");
    let router = build_router(AlmaState::new(
        app.clone(),
        Some(dir.path().join("alma-settings.json")),
    ));
    let server = Server::new(tcp);
    let server_handle = server.handle();
    let server_task = tokio::spawn(async move {
        server.serve(router).await;
    });

    let base = format!("http://{addr}");
    let client = reqwest::Client::new();

    // Unauthenticated request must fail closed with 401 + Basic challenge.
    let unauth = client
        .get(format!("{base}/api/models"))
        .send()
        .await
        .expect("unauth request");
    assert_eq!(unauth.status().as_u16(), 401);
    assert!(
        unauth
            .headers()
            .get("www-authenticate")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("Basic"))
    );
    let unauth_body: Value = unauth.json().await.expect("unauth json");
    assert_eq!(unauth_body["_tag"], "UnauthorizedError");

    // Wrong password must be rejected with 401.
    let wrong = client
        .get(format!("{base}/api/models"))
        .basic_auth("opencode", Some("wrong-pass"))
        .send()
        .await
        .expect("wrong auth request");
    assert_eq!(wrong.status().as_u16(), 401);

    // Valid `opencode:<password>` credential succeeds.
    let authed = client
        .get(format!("{base}/api/models"))
        .basic_auth("opencode", Some("s3cr3t-pass"))
        .send()
        .await
        .expect("authed request");
    assert_eq!(authed.status().as_u16(), 200);

    // Create one thread while open.
    let created = client
        .post(format!("{base}/api/threads"))
        .basic_auth("opencode", Some("s3cr3t-pass"))
        .json(&json!({ "title": "Before Close" }))
        .send()
        .await
        .expect("create before close");
    assert_eq!(created.status().as_u16(), 201);

    // Close admissions: subsequent requests must answer 503 with zero side effects.
    app.runtime.close_admissions(&app);

    let rejected_create = client
        .post(format!("{base}/api/threads"))
        .basic_auth("opencode", Some("s3cr3t-pass"))
        .json(&json!({ "title": "After Close" }))
        .send()
        .await
        .expect("create while closing");
    assert_eq!(rejected_create.status().as_u16(), 503);

    let rejected_health = client
        .get(format!("{base}/api/health"))
        .basic_auth("opencode", Some("s3cr3t-pass"))
        .send()
        .await
        .expect("health while closing");
    assert_eq!(rejected_health.status().as_u16(), 503);

    let sessions = ox_alma::store::list_sessions(&app.db, 50)
        .await
        .expect("list sessions");
    assert_eq!(
        sessions.len(),
        1,
        "closing admission must leave zero handler side effects"
    );
    assert_eq!(sessions[0].title.as_deref(), Some("Before Close"));

    server_handle.stop_graceful(Duration::from_secs(1));
    let _ = server_task.await;
    mock_task.abort();
}

#[tokio::test]
async fn catalog_filters_non_chat_models_respects_context_caps_and_default_entry() {
    let models_payload = json!({
        "object": "list",
        "data": [
            {
                "id": "test-chat",
                "object": "model",
                "owned_by": "mock",
                "context_window": 128000
            },
            {
                "id": "test-text",
                "type": "text",
                "object": "model",
                "owned_by": "mock",
                "context_window": 64000
            },
            {
                "id": "test-embed",
                "type": "embedding",
                "object": "model",
                "owned_by": "mock",
                "context_window": 8192
            },
            {
                "id": "test-image",
                "type": "image",
                "object": "model",
                "owned_by": "mock",
                "context_window": 4096
            }
        ]
    });
    let extra_toml = r#"
default_model = "mock/test-chat"

[context_caps]
test-chat = 32000
"#;
    let (app, dir, mock_task) = build_test_app("ok", extra_toml, models_payload).await;
    let listener = AlmaListener::start(
        "127.0.0.1:0",
        app.clone(),
        Some(dir.path().join("alma-settings.json")),
    )
    .await
    .expect("start listener");
    let base = format!("http://{}", listener.local_addr());
    let client = reqwest::Client::new();

    // GET /api/models filters out non-chat/text entries and applies [context_caps].
    let models: Value = client
        .get(format!("{base}/api/models"))
        .send()
        .await
        .expect("models")
        .json()
        .await
        .expect("models json");
    let list = models["data"].as_array().expect("models.data array");
    let ids: Vec<&str> = list.iter().filter_map(|m| m["id"].as_str()).collect();
    assert!(ids.contains(&"test-chat"), "expected test-chat in {ids:?}");
    assert!(ids.contains(&"test-text"), "expected test-text in {ids:?}");
    assert!(
        !ids.contains(&"test-embed"),
        "embedding model must be filtered out: {ids:?}"
    );
    assert!(
        !ids.contains(&"test-image"),
        "image model must be filtered out: {ids:?}"
    );

    let chat_model = list
        .iter()
        .find(|m| m["id"] == "test-chat")
        .expect("test-chat entry");
    assert_eq!(chat_model["capabilities"]["contextWindow"], 32000);

    let text_model = list
        .iter()
        .find(|m| m["id"] == "test-text")
        .expect("test-text entry");
    assert_eq!(text_model["capabilities"]["contextWindow"], 64000);

    // GET /api/settings defaultModel matches ModelCatalog::default_entry.
    let settings: Value = client
        .get(format!("{base}/api/settings"))
        .send()
        .await
        .expect("settings")
        .json()
        .await
        .expect("settings json");
    let svc = app.services();
    let expected_default = svc
        .model_catalog
        .default_entry(&svc.config.llm)
        .map(|entry| format!("{}:{}", entry.provider, entry.id));
    assert_eq!(expected_default.as_deref(), Some("mock:test-chat"));
    assert_eq!(
        settings["chat"]["defaultModel"].as_str(),
        expected_default.as_deref()
    );

    // Context usage endpoint also respects [context_caps].
    let created: Value = client
        .post(format!("{base}/api/threads"))
        .json(&json!({ "title": "Cap Thread", "model": "mock:test-chat" }))
        .send()
        .await
        .expect("create thread")
        .json()
        .await
        .expect("thread json");
    let thread_id = created["id"].as_str().expect("thread id");
    let usage: Value = client
        .get(format!("{base}/api/threads/{thread_id}/context-usage"))
        .send()
        .await
        .expect("context usage")
        .json()
        .await
        .expect("context usage json");
    assert_eq!(usage["contextWindow"], 32000);

    listener.finish().await;
    mock_task.abort();
}

#[tokio::test]
async fn create_thread_in_git_subdir_preserves_subpath_and_canonical_directory() {
    let models_payload = json!({
        "object": "list",
        "data": [{
            "id": "test-model",
            "object": "model",
            "owned_by": "mock",
            "context_window": 128000
        }]
    });
    let (app, dir, mock_task) =
        build_test_app("ok", r#"default_model = "mock/test-model""#, models_payload).await;

    let repo_root = dir.path().join("repo");
    let subdir = repo_root.join("sub").join("nested");
    std::fs::create_dir_all(&subdir).expect("create repo subdir");
    let status = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo_root)
        .status()
        .expect("run git init");
    assert!(status.success(), "git init must succeed");

    let canonical_repo = std::fs::canonicalize(&repo_root).expect("canonical repo root");
    let canonical_subdir = std::fs::canonicalize(&subdir).expect("canonical subdir");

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
        .json(&json!({
            "title": "Subdir Thread",
            "workspacePath": subdir.to_string_lossy(),
        }))
        .send()
        .await
        .expect("create subdir thread")
        .json()
        .await
        .expect("created subdir thread json");
    let thread_id = created["id"].as_str().expect("thread id");
    assert_eq!(
        created["metadata"]["directory"].as_str(),
        Some(canonical_subdir.to_string_lossy().as_ref())
    );

    let conn = app.db.acquire().await.expect("acquire db");
    let mut stmt = conn
        .prepare("SELECT directory, path, project_id FROM session_v2 WHERE id = ?1")
        .await
        .expect("prepare session query");
    let row = ox_db::optional(&mut stmt, [thread_id])
        .await
        .expect("query session")
        .expect("session row");
    let stored_dir: String = row.get(0).expect("directory");
    let stored_path: Option<String> = row.get(1).expect("path");
    let project_id: String = row.get(2).expect("project_id");
    assert_eq!(stored_dir, canonical_subdir.to_string_lossy());
    assert_eq!(stored_path.as_deref(), Some("sub/nested"));

    let project = ox_alma::store::load_project(&app.db, &project_id)
        .await
        .expect("load project")
        .expect("project row");
    assert_eq!(project.worktree, canonical_repo.to_string_lossy());

    listener.finish().await;
    mock_task.abort();
}

#[tokio::test]
async fn bounded_optimistic_dedup_and_idempotent_prompt_admission() {
    // 1. Bounded FIFO eviction cap in StreamHub prevents unbounded heap growth.
    let hub = StreamHub::new();
    let overflow = 32usize;
    let total = MAX_OPTIMISTIC_ENTRIES + overflow;
    for i in 0..total {
        let opt = format!("opt_{i}");
        let msg = format!("msg_{i}");
        assert!(hub.register_optimistic(&opt, &msg));
    }
    for i in 0..overflow {
        assert_eq!(hub.optimistic_id_for(&format!("msg_{i}")), None);
    }
    assert_eq!(
        hub.optimistic_id_for(&format!("msg_{overflow}")).as_deref(),
        Some(format!("opt_{overflow}").as_str())
    );
    let last_opt = format!("opt_{}", total - 1);
    let last_msg = format!("msg_{}", total - 1);
    assert_eq!(
        hub.optimistic_id_for(&last_msg).as_deref(),
        Some(last_opt.as_str())
    );
    assert!(
        !hub.register_optimistic(&last_opt, "msg_duplicate"),
        "retained optimisticId must deduplicate resends"
    );

    // 2. Duplicate WS generate_response with the same optimisticId enqueues only once,
    //    and re-admitting the delivered message id returns AdmitError::Conflict.
    let models_payload = json!({
        "object": "list",
        "data": [{
            "id": "test-model",
            "object": "model",
            "owned_by": "mock",
            "context_window": 128000
        }]
    });
    let (app, dir, mock_task) = build_test_app(
        "single reply",
        r#"default_model = "mock/test-model""#,
        models_payload,
    )
    .await;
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
        .json(&json!({ "title": "Dedup Thread", "model": "mock:test-model" }))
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
    let _ = timeout(Duration::from_secs(3), ws.next())
        .await
        .expect("snapshot timeout");

    let frame = json!({
        "type": "generate_response",
        "data": {
            "threadId": thread_id,
            "userMessage": {
                "role": "user",
                "parts": [{ "type": "text", "text": "dedup me" }]
            },
            "userMessageMetadata": {
                "optimisticId": "opt_dup_1"
            }
        }
    });
    ws.send(WsMessage::Text(frame.to_string().into()))
        .await
        .expect("send first");
    ws.send(WsMessage::Text(frame.to_string().into()))
        .await
        .expect("send duplicate");

    let mut completed = false;
    for _ in 0..40 {
        let next = timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("ws timeout");
        let Some(Ok(WsMessage::Text(raw))) = next else {
            break;
        };
        let ev: Value = serde_json::from_str(&raw).expect("valid json");
        if ev["type"] == "generation_completed" {
            completed = true;
            break;
        }
    }
    assert!(completed, "expected generation_completed");

    let fetched: Value = client
        .get(format!("{base}/api/threads/{thread_id}"))
        .send()
        .await
        .expect("get thread")
        .json()
        .await
        .expect("thread json");
    let user_msgs: Vec<&Value> = fetched["messages"]
        .as_array()
        .expect("messages array")
        .iter()
        .filter(|m| m["message"]["role"] == "user")
        .collect();
    assert_eq!(
        user_msgs.len(),
        1,
        "duplicate optimisticId must enqueue once"
    );
    let delivered_id = user_msgs[0]["id"].as_str().expect("user msg id");

    // Re-admitting the same delivered message id via admit_user_prompt returns Conflict.
    let conflict = admit_user_prompt(
        &app,
        &thread_id,
        delivered_id,
        Delivery::Steer,
        UserPayload {
            prompt: Prompt {
                text: "dedup me".to_owned(),
                files: None,
                agents: None,
                skills: None,
            },
            metadata: None,
        },
    )
    .await;
    assert!(
        matches!(conflict, Err(AdmitError::Conflict)),
        "expected AdmitError::Conflict, got {conflict:?}"
    );

    listener.finish().await;
    mock_task.abort();
}

#[tokio::test]
async fn mcp_servers_status_mapping_and_resources() {
    let models_payload = json!({
        "object": "list",
        "data": [{
            "id": "test-model",
            "object": "model",
            "owned_by": "mock",
            "context_window": 128000
        }]
    });
    let (app, dir, mock_task) =
        build_test_app("ok", r#"default_model = "mock/test-model""#, models_payload).await;

    let mcp = &app.services().mcp;
    mcp.set_status("alpha", McpStatus::Connected);
    mcp.set_status("beta", McpStatus::Disabled);
    mcp.set_status(
        "gamma",
        McpStatus::Failed {
            error: "connection refused".to_owned(),
        },
    );
    mcp.set_status("delta", McpStatus::Pending);

    let listener = AlmaListener::start(
        "127.0.0.1:0",
        app,
        Some(dir.path().join("alma-settings.json")),
    )
    .await
    .expect("start listener");
    let base = format!("http://{}", listener.local_addr());
    let client = reqwest::Client::new();

    let servers: Vec<Value> = client
        .get(format!("{base}/api/mcp-servers"))
        .send()
        .await
        .expect("mcp servers")
        .json()
        .await
        .expect("mcp servers json");
    let by_name = |name: &str| {
        servers
            .iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("missing server {name} in {servers:?}"))
    };

    let alpha = by_name("alpha");
    assert_eq!(alpha["enabled"], true);
    assert_eq!(alpha["status"], "connected");
    assert!(alpha.get("error").is_none());

    let beta = by_name("beta");
    assert_eq!(beta["enabled"], false);
    assert_eq!(beta["status"], "disabled");

    let gamma = by_name("gamma");
    assert_eq!(gamma["enabled"], true);
    assert_eq!(gamma["status"], "failed");
    assert_eq!(gamma["error"], "connection refused");

    let delta = by_name("delta");
    assert_eq!(delta["enabled"], true);
    assert_eq!(delta["status"], "pending");

    let resources: Value = client
        .get(format!("{base}/api/mcp-client/resources"))
        .send()
        .await
        .expect("mcp resources")
        .json()
        .await
        .expect("mcp resources json");
    assert!(resources.is_array());

    listener.finish().await;
    mock_task.abort();
}

#[tokio::test]
async fn load_message_applies_transcript_drop_overlay() {
    let models_payload = json!({
        "object": "list",
        "data": [{
            "id": "test-model",
            "object": "model",
            "owned_by": "mock",
            "context_window": 128000
        }]
    });
    let (app, _dir, mock_task) =
        build_test_app("ok", r#"default_model = "mock/test-model""#, models_payload).await;

    let created = create_root_session(
        &app,
        RootSessionSpec {
            title: Some("Overlay Test".to_owned()),
            ..RootSessionSpec::default()
        },
    )
    .await
    .expect("create root session");

    let msg_id = "msg_drop_overlay_1";
    admit_user_prompt(
        &app,
        &created.session_id,
        msg_id,
        Delivery::Queue,
        UserPayload {
            prompt: Prompt {
                text: "secret raw prompt body".to_owned(),
                files: None,
                agents: None,
                skills: None,
            },
            metadata: None,
        },
    )
    .await
    .expect("admit user prompt");

    app.bus
        .publish(SessionEventData::InboxDelivered {
            session_id: created.session_id.clone(),
            inbox_id: msg_id.to_owned(),
        })
        .await
        .expect("deliver inbox message");

    let live_meta = &app.services().tools.live_tool_metadata;
    let raw_loaded = ox_alma::store::load_message(&app.db, live_meta, &created.session_id, msg_id)
        .await
        .expect("load message before drop")
        .expect("message should exist");
    match raw_loaded {
        OxMessage::User { prompt, .. } => assert_eq!(prompt.text, "secret raw prompt body"),
        other => panic!("expected user message, got {other:?}"),
    }

    let tx = app.db.begin().await.expect("begin tx");
    tx.execute(
        "INSERT INTO mc_tag (session_id, tag, message_id, part_path, digest)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        (
            created.session_id.as_str(),
            7_i64,
            msg_id,
            "text",
            "deadbeef",
        ),
    )
    .await
    .expect("insert mc_tag");
    tx.execute(
        "INSERT INTO mc_drop (session_id, tag, reason, state, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        (
            created.session_id.as_str(),
            7_i64,
            "redundant",
            "applied",
            1_700_000_000_000_i64,
        ),
    )
    .await
    .expect("insert mc_drop");
    tx.commit().await.expect("commit drop rows");

    let overlaid = ox_alma::store::load_message(&app.db, live_meta, &created.session_id, msg_id)
        .await
        .expect("load message after applied drop")
        .expect("overlaid message should exist");
    match overlaid {
        OxMessage::User { prompt, .. } => assert_eq!(prompt.text, "[dropped §7§]"),
        other => panic!("expected user message with drop placeholder, got {other:?}"),
    }

    mock_task.abort();
}
