//! End-to-end HTTP + WebSocket contract tests for `ox-alma` against a real
//! `ox-server::AppState` and a scripted `runner::Chat` transport.

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt, stream};
use serde_json::{Value, json};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use ox_alma::AlmaListener;
use ox_core::config::Config;
use ox_engine::runner::{Chat, ToolRegistry};
use ox_llm::chat_completions::chat::{BoxChatStream, ChatFuture};
use ox_llm::chat_completions::{ChatRequest, StreamEvent};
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

async fn start_mock_models_server() -> (String, tokio::task::JoinHandle<()>) {
    use salvo::prelude::*;

    #[handler]
    async fn models(res: &mut Response) {
        res.render(Json(json!({
            "object": "list",
            "data": [{
                "id": "test-model",
                "object": "model",
                "owned_by": "mock",
                "context_window": 128000,
                "reasoning": true,
                "supported_reasoning_levels": [{ "effort": "low" }, { "effort": "high" }]
            }]
        })));
    }

    let tcp = TcpListener::new("127.0.0.1:0")
        .try_bind()
        .await
        .expect("bind mock models");
    let addr = tcp.local_addr().expect("mock models addr");
    let router = Router::with_path("v1/models").get(models);
    let task = tokio::spawn(async move {
        Server::new(tcp).serve(router).await;
    });
    (format!("http://{addr}"), task)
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
    let dir = tempfile::tempdir();
    let db_path = dir.path().join("ox.db");
    let (mock_base, mock_task) = start_mock_models_server().await;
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
        .json(&json!({ "title": "Renamed Thread" }))
        .send()
        .await
        .expect("update thread")
        .json()
        .await
        .expect("updated json");
    assert_eq!(updated["title"], "Renamed Thread");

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
