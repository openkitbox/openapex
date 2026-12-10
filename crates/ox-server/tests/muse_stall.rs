//! End-to-end: a Muse-family step that stops with open todo work is
//! continued, then falls through to the todo reminder once the stall budget
//! is spent.
//!
//! The mock LLM speaks as `muse-ember-1.1`. Step 1 writes a todo list with an
//! open item through the real `todowrite` tool (permission allowed) and
//! finishes with `tool_calls`; every later step answers with a visible
//! progress report and `finish_reason: stop` — the reported stall shape. With
//! `MAX_CONTINUATIONS = 2` the drain must publish two stall continuations and
//! then hand the turn to the todo reminder, whose steer is the one
//! `session.inbox.enqueued` carrying a `<system-reminder>` payload. The turn
//! must end without an execution failure.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use ox_core::config::{
    CandidateConfig, Config, ModelRouteConfig, Permission, PermissionsConfig, ProviderConfig,
};
use ox_core::event_bus::EventBus;
use ox_db::Db;
use ox_llm::chat_completions::router::EndpointRouter;
use salvo::http::StatusCode;
use salvo::prelude::*;
use salvo::test::TestClient;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio::time::timeout;

use ox_server::api::AppState;
use ox_server::{build_router, build_state_on_with_bus, project, runner};

const MODEL_ID: &str = "muse-ember-1.1";
const REMINDER_MARKER: &str = "<system-reminder>";
const STALL_MARKER: &str =
    "Your last response ended the turn before the work it had open was finished";
/// `muse::MAX_CONTINUATIONS`: two continuations, then the reminder.
const EXPECTED_STALLS: usize = 2;

fn sse_chunk(delta: &str, finish: Option<&str>) -> String {
    let finish_json = finish.map_or("null".to_owned(), |f| format!("\"{f}\""));
    format!(
        "data: {{\"id\":\"chatcmpl-stall\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"{MODEL_ID}\",\"choices\":[{{\"index\":0,\"delta\":{delta},\"finish_reason\":{finish_json}}}]}}\n\n"
    )
}

fn tool_call_chunk(arguments: &str) -> String {
    let escaped = arguments.replace('\\', "\\\\").replace('"', "\\\"");
    sse_chunk(
        &format!(
            "{{\"role\":\"assistant\",\"tool_calls\":[{{\"index\":0,\"id\":\"call_todo\",\"type\":\"function\",\"function\":{{\"name\":\"todowrite\",\"arguments\":\"{escaped}\"}}}}]}}"
        ),
        None,
    )
}

fn text_chunk(text: &str) -> String {
    let escaped = text.replace('\\', "\\\\").replace('"', "\\\"");
    sse_chunk(
        &format!("{{\"role\":\"assistant\",\"content\":\"{escaped}\"}}"),
        None,
    )
}

fn finish_chunk(reason: &str) -> String {
    sse_chunk("{}", Some(reason))
}

const USAGE_CHUNK: &str = "data: {\"id\":\"chatcmpl-stall\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"muse-ember-1.1\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2,\"total_tokens\":12}}\n\n";

/// Scripted LLM answers in order; each entry is one step's joined SSE body.
type Script = VecDeque<String>;

fn join_chunks(chunks: &[String]) -> String {
    let mut out = String::new();
    for chunk in chunks {
        out.push_str(chunk);
    }
    out.push_str(USAGE_CHUNK);
    out.push_str("data: [DONE]\n\n");
    out
}

/// A tiny chat-completions SSE endpoint serving scripted answers in order.
/// The final entry repeats forever, so a continuation the script did not
/// anticipate still receives a well-formed answer instead of hanging.
async fn spawn_llm(model_id: &'static str, script: Script) -> (String, JoinHandle<()>) {
    let script = Arc::new(Mutex::new(script));
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a local mock LLM endpoint");
    let address = listener.local_addr().expect("mock LLM address");
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let script = Arc::clone(&script);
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
                    let models =
                        format!("{{\"data\":[{{\"id\":\"{model_id}\",\"owned_by\":\"mock\"}}]}}");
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
                let answer = {
                    let mut guard = script.lock().await;
                    if guard.len() > 1 {
                        guard.pop_front().expect("script has at least two entries")
                    } else {
                        guard.front().expect("script is never empty").clone()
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
    async fn new(model_id: &'static str, script: Script) -> Self {
        let (base_url, llm) = spawn_llm(model_id, script).await;
        let home = std::env::temp_dir().join(format!("ox-muse-stall-{}", ox_schema::id::id("t")));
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
            model_id.to_owned(),
            ModelRouteConfig {
                candidates: vec![CandidateConfig {
                    provider: "mock".to_owned(),
                    model: model_id.to_owned(),
                }],
            },
        );
        config.llm.default_model = Some(model_id.to_owned());
        // The todo write must EXECUTE for the open item to reach the
        // transcript; an asking gate would refuse it and the stall rule would
        // have nothing structural to read.
        config.permissions = PermissionsConfig {
            default: Permission::Allow,
            ..PermissionsConfig::default()
        };
        let db = Db::open_in_memory().await.expect("in-memory database");
        let bus = EventBus::new(db.clone());
        let chat = Arc::new(EndpointRouter::from_config(&config.llm).expect("mock chat router"))
            as Arc<dyn runner::Chat>;
        let mut tools = runner::ToolRegistry::with_builtins();
        tools.register_todowrite(db.clone());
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

/// Collect every frame for `session_id` until the session goes idle, so the
/// whole busy period (continuations, reminder steer, its delivery step and the
/// terminal) is observed rather than only the first terminal frame.
async fn collect_until_idle(fix: &Fixture, session_id: &str) -> Vec<(String, Value)> {
    let mut events = fix.bus.subscribe();
    let frames = Arc::new(StdMutex::new(Vec::new()));
    let collected = Arc::clone(&frames);
    let sid = session_id.to_owned();
    let collector = tokio::spawn(async move {
        loop {
            let event = events.recv().await.expect("event bus is open");
            if event.data["sessionID"] != sid {
                continue;
            }
            collected
                .lock()
                .expect("frame collector lock")
                .push((event.kind.clone(), event.data.clone()));
        }
    });
    timeout(
        Duration::from_secs(30),
        fix.state.runner.wait_idle(session_id),
    )
    .await
    .expect("the turn settles within the bounded wait");
    // One short bounded window so frames published as the period settles
    // (the reminder's enqueue and the final terminal) are captured.
    tokio::time::sleep(Duration::from_millis(200)).await;
    collector.abort();
    let frames = frames.lock().expect("frame collector lock");
    frames.clone()
}

fn stall_frames(frames: &[(String, Value)]) -> Vec<&Value> {
    frames
        .iter()
        .filter(|(kind, data)| {
            *kind == "session.synthetic"
                && data["text"]
                    .as_str()
                    .is_some_and(|text| text.contains(STALL_MARKER))
        })
        .map(|(_, data)| data)
        .collect()
}

/// Stall continuations that preceded the first reminder. The reminder steer
/// ends the turn and opens a fresh one, whose continuation budget is the
/// turn-local counter again (the known cross-turn refill); counting only up to
/// the reminder is what the per-turn contract actually promises.
fn stalls_before_first_reminder(frames: &[(String, Value)]) -> usize {
    let mut count = 0;
    for (kind, data) in frames {
        if *kind == "session.inbox.enqueued"
            && data
                .pointer("/item/payload/text")
                .and_then(Value::as_str)
                .is_some_and(|text| text.contains(REMINDER_MARKER))
        {
            return count;
        }
        if *kind == "session.synthetic"
            && data["text"]
                .as_str()
                .is_some_and(|text| text.contains(STALL_MARKER))
        {
            count += 1;
        }
    }
    count
}

fn reminder_frames(frames: &[(String, Value)]) -> Vec<&Value> {
    frames
        .iter()
        .filter(|(kind, data)| {
            *kind == "session.inbox.enqueued"
                && data
                    .pointer("/item/payload/text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| text.contains(REMINDER_MARKER))
        })
        .map(|(_, data)| data)
        .collect()
}

fn todo_open_script() -> Script {
    let arguments = json!({
        "todos": [{
            "content": "implement the thing",
            "status": "pending",
            "kind": "judgment",
        }]
    })
    .to_string();
    let mut script = VecDeque::new();
    script.push_back(join_chunks(&[
        tool_call_chunk(&arguments),
        finish_chunk("tool_calls"),
    ]));
    script.push_back(join_chunks(&[
        text_chunk(
            "Progress update: the design is drafted and the remaining implementation is next.",
        ),
        finish_chunk("stop"),
    ]));
    script
}

#[tokio::test]
async fn muse_stop_with_open_todo_continues_then_reminds() -> anyhow::Result<()> {
    let fix = Fixture::new(MODEL_ID, todo_open_script()).await;
    let session_id = "ses_muse_stall";
    let response = TestClient::post(fix.location_url("/api/session"))
        .query("location[directory]", &fix.directory)
        .json(&json!({ "id": session_id, "title": "muse stall" }))
        .send(Arc::clone(&fix.router))
        .await;
    assert_eq!(response.status_code, Some(StatusCode::OK));

    let response = TestClient::post(fix.location_url(&format!("/api/session/{session_id}/prompt")))
        .query("location[directory]", &fix.directory)
        .json(&json!({ "id": "msg_muse_stall", "text": "do the multi-step task" }))
        .send(Arc::clone(&fix.router))
        .await;
    assert_eq!(response.status_code, Some(StatusCode::OK));

    let frames = collect_until_idle(&fix, session_id).await;
    let kinds: Vec<&str> = frames.iter().map(|(kind, _)| kind.as_str()).collect();

    assert!(
        !kinds.contains(&"session.execution.failed"),
        "the stall path must never fail the turn: {kinds:?}"
    );
    assert!(
        kinds.contains(&"session.tool.called"),
        "the todowrite call must actually execute for the open item to exist: {kinds:?}"
    );
    assert_eq!(
        stalls_before_first_reminder(&frames),
        EXPECTED_STALLS,
        "MAX_CONTINUATIONS stall prompts must each be published before the reminder: {kinds:?}"
    );
    assert!(
        stall_frames(&frames).len() >= EXPECTED_STALLS,
        "the stall arm stays active after the reminder opens a new turn: {kinds:?}"
    );
    assert_eq!(
        reminder_frames(&frames).len(),
        1,
        "after the budget the todo reminder speaks exactly once per revision: {kinds:?}"
    );
    let reminder_text = reminder_frames(&frames)[0]
        .pointer("/item/payload/text")
        .and_then(Value::as_str)
        .expect("reminder text");
    assert!(
        reminder_text.contains("implement the thing"),
        "the reminder names the open item: {reminder_text}"
    );

    fix.finish().await;
    Ok(())
}

/// The same stall shape on a non-Muse model must not be continued: the
/// family gate owns that decision, and a regression here would hijack every
/// other model's natural stop.
#[tokio::test]
async fn non_muse_model_stop_is_not_continued() -> anyhow::Result<()> {
    let fix = Fixture::new("mock", todo_open_script()).await;
    let session_id = "ses_non_muse_stop";
    let response = TestClient::post(fix.location_url("/api/session"))
        .query("location[directory]", &fix.directory)
        .json(&json!({ "id": session_id, "title": "non muse stop" }))
        .send(Arc::clone(&fix.router))
        .await;
    assert_eq!(response.status_code, Some(StatusCode::OK));

    let response = TestClient::post(fix.location_url(&format!("/api/session/{session_id}/prompt")))
        .query("location[directory]", &fix.directory)
        .json(&json!({ "id": "msg_non_muse", "text": "do the multi-step task" }))
        .send(Arc::clone(&fix.router))
        .await;
    assert_eq!(response.status_code, Some(StatusCode::OK));

    let frames = collect_until_idle(&fix, session_id).await;
    let kinds: Vec<&str> = frames.iter().map(|(kind, _)| kind.as_str()).collect();
    assert_eq!(
        stall_frames(&frames).len(),
        0,
        "only Muse-family steps are continued: {kinds:?}"
    );
    assert!(
        kinds.contains(&"session.tool.called"),
        "the control run still used the tool: {kinds:?}"
    );

    fix.finish().await;
    Ok(())
}
