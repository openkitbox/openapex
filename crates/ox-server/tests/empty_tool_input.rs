//! End-to-end: a model that issues tool calls with no arguments.
//!
//! The mock LLM returns `shell` with empty arguments on every step. The real
//! runner must refuse each call before the permission gate and before
//! execution, and stop the turn once two consecutive steps produced nothing —
//! without ever asking the user to approve an empty call.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ox_core::config::{
    CandidateConfig, Config, ModelRouteConfig, Permission, PermissionsConfig, ProviderConfig,
};
use ox_core::event_bus::EventBus;
use ox_db::Db;
use ox_llm::chat_completions::router::EndpointRouter;
use ox_schema::permission::{Effect, Rule};
use salvo::http::StatusCode;
use salvo::prelude::*;
use salvo::test::TestClient;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio::time::timeout;

use ox_server::api::AppState;
use ox_server::{build_router, build_state_on_with_bus, project, runner};

const MODEL_LIST: &str = r#"{"data":[{"id":"mock","owned_by":"mock"}]}"#;

/// One `shell` call whose `arguments` string is empty, then `tool_calls`.
const EMPTY_TOOL_CHUNKS: &str = concat!(
    "data: {\"id\":\"chatcmpl-empty\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"mock\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call_empty\",\"type\":\"function\",\"function\":{\"name\":\"shell\",\"arguments\":\"\"}}]},\"finish_reason\":null}]}\n\n",
    "data: {\"id\":\"chatcmpl-empty\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"mock\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
    "data: {\"id\":\"chatcmpl-empty\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"mock\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2,\"total_tokens\":12}}\n\n",
    "data: [DONE]\n\n",
);

/// A tiny chat-completions SSE endpoint that always answers with the same
/// argument-free tool call.
async fn spawn_llm() -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a local mock LLM endpoint");
    let address = listener.local_addr().expect("mock LLM address");
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buffer = Vec::new();
                let mut chunk = [0_u8; 4096];
                let body_start = loop {
                    let read = stream.read(&mut chunk).await.expect("read LLM request");
                    if read == 0 {
                        return;
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                    if let Some(position) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                        break position + 4;
                    }
                };
                let headers = String::from_utf8_lossy(&buffer[..body_start]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        line.split_once(':').and_then(|(name, value)| {
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                    })
                    .unwrap_or_default();
                if buffer.starts_with(b"GET /v1/models") {
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        MODEL_LIST.len(),
                        MODEL_LIST
                    );
                    stream
                        .write_all(response.as_bytes())
                        .await
                        .expect("write model list");
                    let _ = stream.shutdown().await;
                    return;
                }
                while buffer.len() < body_start + content_length {
                    let read = stream.read(&mut chunk).await.expect("read LLM body");
                    if read == 0 {
                        return;
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                    EMPTY_TOOL_CHUNKS.len(),
                    EMPTY_TOOL_CHUNKS
                );
                stream
                    .write_all(response.as_bytes())
                    .await
                    .expect("write LLM response");
                let _ = stream.shutdown().await;
            });
        }
    });
    (format!("http://{address}"), server)
}

struct Fixture {
    state: AppState,
    router: Arc<Router>,
    bus: EventBus,
    directory: String,
    home: PathBuf,
    llm: JoinHandle<()>,
}

impl Fixture {
    async fn new() -> Self {
        let (base_url, llm) = spawn_llm().await;
        let home = std::env::temp_dir().join(format!("ox-empty-input-{}", ox_schema::id::id("t")));
        let work = home.join("work");
        std::fs::create_dir_all(&work).expect("create isolated work directory");
        let directory = work
            .canonicalize()
            .unwrap_or_else(|_| work.clone())
            .display()
            .to_string();

        let mut config = Config::default();
        config.magic_context.enabled = false;
        config.magic_context.dreamer_enabled = false;
        config.event_heartbeat_ms = 60_000;
        config.llm.providers.insert(
            "mock".to_owned(),
            ProviderConfig {
                base_url,
                api_key: None,
                protocol: None,
                limits: Default::default(),
            },
        );
        config.llm.models.insert(
            "mock".to_owned(),
            ModelRouteConfig {
                candidates: vec![CandidateConfig {
                    provider: "mock".to_owned(),
                    model: "mock".to_owned(),
                }],
            },
        );
        config.llm.default_model = Some("mock".to_owned());
        // `shell` would normally need approval: the refusal must happen before
        // the gate, so nothing may ever be asked.
        config.permissions = PermissionsConfig {
            default: Permission::Allow,
            rules: vec![Rule {
                action: "shell".to_owned(),
                resource: "*".to_owned(),
                effect: Effect::Ask,
            }],
            ..PermissionsConfig::default()
        };
        let db = Db::open_in_memory().await.expect("in-memory database");
        let bus = EventBus::new(db.clone());
        let chat = Arc::new(EndpointRouter::from_config(&config.llm).expect("mock chat router"))
            as Arc<dyn runner::Chat>;
        let state = build_state_on_with_bus(
            config,
            chat,
            runner::ToolRegistry::with_builtins(),
            db,
            bus.clone(),
            home.join("global"),
        )
        .await
        .expect("test state");
        state
            .live
            .current()
            .model_catalog
            .refresh()
            .await
            .expect("mock model catalogue");
        let _ = project::resolve_project(&state.db, std::path::Path::new(&directory))
            .await
            .expect("resolve requested directory");
        let router = Arc::new(build_router(state.clone()));
        Self {
            state,
            router,
            bus,
            directory,
            home,
            llm,
        }
    }

    fn location_url(&self, path: &str) -> String {
        format!("http://localhost{path}")
    }

    async fn finish(self) {
        self.state.runtime.stop().cancel();
        timeout(
            Duration::from_secs(10),
            self.state.runtime.shutdown(&self.state),
        )
        .await
        .expect("shutdown completes within the bounded wait")
        .expect("shutdown succeeds");
        self.llm.abort();
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

#[tokio::test]
async fn argument_free_tool_calls_are_refused_and_stop_the_turn() -> anyhow::Result<()> {
    let fix = Fixture::new().await;
    let session_id = "ses_empty_input";
    let response = TestClient::post(fix.location_url("/api/session"))
        .query("location[directory]", &fix.directory)
        .json(&json!({ "id": session_id, "title": "empty tool input" }))
        .send(Arc::clone(&fix.router))
        .await;
    assert_eq!(response.status_code, Some(StatusCode::OK));

    let mut events = fix.bus.subscribe();
    let response = TestClient::post(fix.location_url(&format!("/api/session/{session_id}/prompt")))
        .query("location[directory]", &fix.directory)
        .json(&json!({ "id": "msg_empty_input", "text": "run something" }))
        .send(Arc::clone(&fix.router))
        .await;
    assert_eq!(response.status_code, Some(StatusCode::OK));

    let mut tool_failures = Vec::new();
    let mut called = 0_u32;
    let failure = timeout(Duration::from_secs(10), async {
        loop {
            let event = events.recv().await.expect("event bus is open");
            if event.data["sessionID"] != session_id {
                continue;
            }
            match event.kind.as_str() {
                "session.tool.failed" => {
                    assert_eq!(
                        event.data["error"]["type"], "tool.input-empty",
                        "a call with no arguments is refused as empty input: {}",
                        event.data
                    );
                    tool_failures.push(event.data["id"].clone());
                }
                "session.tool.called" => called += 1,
                "permission.asked" => {
                    panic!("an argument-free call must never reach the permission gate")
                }
                "session.execution.failed" => return event.data,
                _ => {}
            }
        }
    })
    .await
    .expect("the turn settles within the bounded wait");

    assert_eq!(
        failure["error"]["type"], "tool.input-empty",
        "the turn fails with the empty-input error: {failure}"
    );
    assert!(
        failure["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("Switch models")),
        "the failure tells the user how to continue: {failure}"
    );
    assert_eq!(
        tool_failures.len(),
        2,
        "two consecutive steps are refused before the turn stops: {tool_failures:?}"
    );
    assert_eq!(called, 0, "no argument-free call is ever executed");

    fix.finish().await;
    Ok(())
}
