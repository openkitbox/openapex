//! End-to-end: a natural stop is accepted only after an independent review.
//!
//! The mock LLM serves both the parent step and the silent review child over
//! one chat-completions endpoint. The child is recognized by the brief marker
//! in its prompt; the parent answer is a plain stop.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use ox_core::config::{CandidateConfig, Config, ModelRouteConfig, ProviderConfig};
use ox_core::event_bus::EventBus;
use ox_db::Db;
use ox_llm::chat_completions::router::EndpointRouter;
use salvo::http::StatusCode;
use salvo::prelude::*;
use salvo::test::TestClient;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use ox_server::api::AppState;
use ox_server::{build_router, build_state_on_with_bus, project, runner};

const MODEL_ID: &str = "mock-review";
const REVIEW_MARKER: &str = "independent reviewer of an agent's natural stop";
const REWORK_MARKER: &str = "The independent reviewer did not approve this stop.";

fn json_escape(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

fn sse_chunk(model: &str, delta: &str, finish: Option<&str>) -> String {
    let finish_json = finish.map_or("null".to_owned(), |reason| format!("\"{reason}\""));
    format!(
        "data: {{\"id\":\"chatcmpl-review\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"{model}\",\"choices\":[{{\"index\":0,\"delta\":{delta},\"finish_reason\":{finish_json}}}]}}\n\n"
    )
}

fn text_answer(model: &str, text: &str) -> String {
    let mut chunks = vec![sse_chunk(
        model,
        &format!(
            "{{\"role\":\"assistant\",\"content\":\"{}\"}}",
            json_escape(text)
        ),
        None,
    )];
    chunks.push(sse_chunk(model, "{}", Some("stop")));
    chunks.push(format!(
        "data: {{\"id\":\"chatcmpl-review\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"{model}\",\"choices\":[],\"usage\":{{\"prompt_tokens\":10,\"completion_tokens\":3,\"total_tokens\":13}}}}\n\n"
    ));
    chunks.push("data: [DONE]\n\n".to_owned());
    chunks.concat()
}

fn approved() -> &'static str {
    "APPROVED deadbeef /tmp/ox-critic-gate\nPASS criteria were checked"
}

fn needs_fix() -> &'static str {
    "NEEDS_FIX deadbeef /tmp/ox-critic-gate\nFAIL the requested change is missing\n1. Implement the missing change"
}

type Script = VecDeque<String>;

/// One chat-completions endpoint; the last entry of each script repeats so a
/// review loop never hangs on an unanticipated extra request.
async fn spawn_llm(model: &'static str, parent: Script, child: Script) -> (String, JoinHandle<()>) {
    let scripts = Arc::new(Mutex::new((parent, child)));
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a local mock LLM endpoint");
    let address = listener.local_addr().expect("mock LLM address");
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let scripts = Arc::clone(&scripts);
            tokio::spawn(async move {
                let mut buffer = Vec::new();
                let mut chunk = [0_u8; 4096];
                let body_start = loop {
                    let read = stream.read(&mut chunk).await.expect("read LLM request");
                    if read == 0 {
                        return;
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                    if let Some(position) =
                        buffer.windows(4).position(|window| window == b"\r\n\r\n")
                    {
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
                    let models =
                        format!("{{\"data\":[{{\"id\":\"{model}\",\"owned_by\":\"mock\"}}]}}");
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        models.len(),
                        models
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
                let body =
                    String::from_utf8_lossy(&buffer[body_start..body_start + content_length]);
                let answer = {
                    let mut guard = scripts.lock().await;
                    let script = if body.contains(REVIEW_MARKER) {
                        &mut guard.1
                    } else {
                        &mut guard.0
                    };
                    if script.len() > 1 {
                        script.pop_front().expect("script has at least two entries")
                    } else {
                        script.front().expect("script is never empty").clone()
                    }
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                    answer.len(),
                    answer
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
    async fn new(parent: Script, child: Script) -> Self {
        let (base_url, llm) = spawn_llm(MODEL_ID, parent, child).await;
        let home = std::env::temp_dir().join(format!("ox-critic-gate-{}", ox_schema::id::id("t")));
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
            MODEL_ID.to_owned(),
            ModelRouteConfig {
                candidates: vec![CandidateConfig {
                    provider: "mock".to_owned(),
                    model: MODEL_ID.to_owned(),
                }],
            },
        );
        config.llm.default_model = Some(MODEL_ID.to_owned());
        let db = Db::open_in_memory().await.expect("in-memory database");
        let bus = EventBus::new(db.clone());
        let chat = Arc::new(EndpointRouter::from_config(&config.llm).expect("mock chat router"))
            as Arc<dyn runner::Chat>;
        let mut tools = runner::ToolRegistry::with_builtins();
        tools.register_subagent(
            db.clone(),
            bus.clone(),
            config.subagent.depth,
            config.subagent.max_active,
        );
        let state =
            build_state_on_with_bus(config, chat, tools, db, bus.clone(), home.join("global"))
                .await
                .expect("test state");
        state
            .live
            .current()
            .model_catalog
            .refresh()
            .await
            .expect("mock model catalogue");
        let _ = project::resolve_project(&state.db, Path::new(&directory))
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

    async fn prompt(&self, session_id: &str) {
        let response = TestClient::post(self.location_url("/api/session"))
            .query("location[directory]", &self.directory)
            .json(&json!({ "id": session_id, "title": "critic gate" }))
            .send(Arc::clone(&self.router))
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        let response =
            TestClient::post(self.location_url(&format!("/api/session/{session_id}/prompt")))
                .query("location[directory]", &self.directory)
                .json(&json!({ "id": "msg_critic", "text": "do the task" }))
                .send(Arc::clone(&self.router))
                .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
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

/// Subscribes before the prompt is sent, so the terminal frame cannot be
/// missed while the collector task starts.
struct Collector {
    frames: Arc<StdMutex<Vec<(String, Value)>>>,
    terminal: watch::Receiver<bool>,
    task: JoinHandle<()>,
}

impl Collector {
    fn start(fix: &Fixture, session_id: &str) -> Self {
        let mut events = fix.bus.subscribe();
        let frames = Arc::new(StdMutex::new(Vec::new()));
        let collected = Arc::clone(&frames);
        let (terminal_tx, terminal) = watch::channel(false);
        let sid = session_id.to_owned();
        let task = tokio::spawn(async move {
            loop {
                let event = events.recv().await.expect("event bus is open");
                if event.data["sessionID"] != sid {
                    continue;
                }
                let terminal = matches!(
                    event.kind.as_str(),
                    "session.execution.succeeded"
                        | "session.execution.failed"
                        | "session.execution.interrupted"
                );
                collected
                    .lock()
                    .expect("frame collector lock")
                    .push((event.kind.clone(), event.data.clone()));
                if terminal {
                    let _ = terminal_tx.send(true);
                }
            }
        });
        Self {
            frames,
            terminal,
            task,
        }
    }

    async fn wait(mut self, fix: &Fixture, session_id: &str) -> Vec<(String, Value)> {
        timeout(
            Duration::from_secs(30),
            fix.state.runner.wait_idle(session_id),
        )
        .await
        .expect("the turn settles within the bounded wait");
        timeout(Duration::from_secs(10), async {
            while !*self.terminal.borrow() {
                self.terminal
                    .changed()
                    .await
                    .expect("terminal watch stays open");
            }
        })
        .await
        .expect("terminal frame is collected");
        self.task.abort();
        self.frames.lock().expect("frame collector lock").clone()
    }
}

fn step_count(frames: &[(String, Value)]) -> usize {
    frames
        .iter()
        .filter(|(kind, _)| kind == "session.step.ended")
        .count()
}

fn rework_frames(frames: &[(String, Value)]) -> Vec<&Value> {
    frames
        .iter()
        .filter(|(kind, data)| {
            kind == "session.synthetic"
                && data["text"]
                    .as_str()
                    .is_some_and(|text| text.contains(REWORK_MARKER))
        })
        .map(|(_, data)| data)
        .collect()
}

fn failure(frames: &[(String, Value)]) -> Option<&Value> {
    frames
        .iter()
        .find(|(kind, _)| kind == "session.execution.failed")
        .map(|(_, data)| data)
}

#[tokio::test]
async fn approved_review_ends_the_stop_without_another_step() -> anyhow::Result<()> {
    let mut parent = VecDeque::new();
    parent.push_back(text_answer(MODEL_ID, "The task is finished"));
    let mut child = VecDeque::new();
    child.push_back(text_answer(MODEL_ID, approved()));
    let fix = Fixture::new(parent, child).await;
    let session_id = "ses_critic_approved";
    let collector = Collector::start(&fix, session_id);
    fix.prompt(session_id).await;
    let frames = collector.wait(&fix, session_id).await;

    assert!(failure(&frames).is_none(), "an approved stop must not fail");
    assert_eq!(
        step_count(&frames),
        1,
        "approval must not re-enter the turn: {frames:?}"
    );
    assert!(
        rework_frames(&frames).is_empty(),
        "no rework steer after approval: {frames:?}"
    );

    fix.finish().await;
    Ok(())
}

#[tokio::test]
async fn needs_fix_re_enters_the_same_then_ends_after_approval() -> anyhow::Result<()> {
    let mut parent = VecDeque::new();
    parent.push_back(text_answer(MODEL_ID, "First attempt"));
    parent.push_back(text_answer(
        MODEL_ID,
        "The missing change is now implemented",
    ));
    let mut child = VecDeque::new();
    child.push_back(text_answer(MODEL_ID, needs_fix()));
    child.push_back(text_answer(MODEL_ID, approved()));
    let fix = Fixture::new(parent, child).await;
    let session_id = "ses_critic_rework";
    let collector = Collector::start(&fix, session_id);
    fix.prompt(session_id).await;
    let frames = collector.wait(&fix, session_id).await;

    assert!(failure(&frames).is_none(), "a reworked stop must not fail");
    assert_eq!(
        rework_frames(&frames).len(),
        1,
        "the reviewer's numbered finding is steered back once: {frames:?}"
    );
    assert!(
        rework_frames(&frames)[0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("1. Implement the missing change")),
        "the numbered finding must reach the rework prompt"
    );
    assert_eq!(
        step_count(&frames),
        2,
        "the rework steer runs a second step in the same turn: {frames:?}"
    );

    fix.finish().await;
    Ok(())
}

#[tokio::test]
async fn two_unverifiable_rounds_fail_the_turn() -> anyhow::Result<()> {
    let mut parent = VecDeque::new();
    parent.push_back(text_answer(MODEL_ID, "Still unfinished"));
    let mut child = VecDeque::new();
    child.push_back(text_answer(MODEL_ID, needs_fix()));
    let fix = Fixture::new(parent, child).await;
    let session_id = "ses_critic_cap";
    let collector = Collector::start(&fix, session_id);
    fix.prompt(session_id).await;
    let frames = collector.wait(&fix, session_id).await;

    let error = failure(&frames).expect("two failed reviews must fail the turn");
    assert!(
        error
            .pointer("/error/message")
            .and_then(Value::as_str)
            .is_some_and(
                |message| message.contains("completion could not be independently verified")
            ),
        "the failure must state that verification never succeeded: {error:?}"
    );
    assert_eq!(
        rework_frames(&frames).len(),
        2,
        "the cap allows exactly two rework rounds: {frames:?}"
    );
    assert_eq!(
        step_count(&frames),
        3,
        "two reworks run after the opening step: {frames:?}"
    );

    fix.finish().await;
    Ok(())
}
