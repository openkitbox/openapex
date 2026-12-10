//! End-to-end: a natural stop is accepted only after the default goal check.
//!
//! The mock LLM serves both the parent step and the cheap goal check over one
//! chat-completions endpoint. The check is recognized by the evaluator system
//! marker in its prompt; the parent answer is a plain stop.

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

const MODEL_ID: &str = "mock-goal";
const GOAL_MARKER: &str = "goal evaluator for a coding agent session";
const REWORK_MARKER: &str = "The goal is not yet met.";
/// The engine's `MAX_GOAL_ROUNDS`: one check per natural stop.
const MAX_GOAL_ROUNDS: usize = 8;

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

fn met() -> &'static str {
    "MET all requested changes are present"
}

fn not_met() -> &'static str {
    "NOT_MET the requested change is missing"
}

fn blocked() -> &'static str {
    "BLOCKED the user must choose a migration"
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
                    let script = if body.contains(GOAL_MARKER) {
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

fn goal_notes<'a>(frames: &'a [(String, Value)], marker: &str) -> Vec<&'a Value> {
    frames
        .iter()
        .filter(|(kind, data)| {
            kind == "session.synthetic"
                && data["description"]
                    .as_str()
                    .is_some_and(|text| text.contains(marker))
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
async fn met_goal_ends_the_stop_without_another_step() -> anyhow::Result<()> {
    let mut parent = VecDeque::new();
    parent.push_back(text_answer(MODEL_ID, "The task is finished"));
    let mut checks = VecDeque::new();
    checks.push_back(text_answer(MODEL_ID, met()));
    let fix = Fixture::new(parent, checks).await;
    let session_id = "ses_goal_met";
    let collector = Collector::start(&fix, session_id);
    fix.prompt(session_id).await;
    let frames = collector.wait(&fix, session_id).await;

    assert!(failure(&frames).is_none(), "a met goal must not fail");
    assert_eq!(
        step_count(&frames),
        1,
        "a met goal must not re-enter the turn: {frames:?}"
    );
    assert!(
        rework_frames(&frames).is_empty(),
        "no continuation steer after MET: {frames:?}"
    );

    fix.finish().await;
    Ok(())
}

#[tokio::test]
async fn not_met_re_enters_the_same_turn_then_ends() -> anyhow::Result<()> {
    let mut parent = VecDeque::new();
    parent.push_back(text_answer(MODEL_ID, "First attempt"));
    parent.push_back(text_answer(
        MODEL_ID,
        "The missing change is now implemented",
    ));
    let mut checks = VecDeque::new();
    checks.push_back(text_answer(MODEL_ID, not_met()));
    checks.push_back(text_answer(MODEL_ID, met()));
    let fix = Fixture::new(parent, checks).await;
    let session_id = "ses_goal_rework";
    let collector = Collector::start(&fix, session_id);
    fix.prompt(session_id).await;
    let frames = collector.wait(&fix, session_id).await;

    assert!(failure(&frames).is_none(), "a reworked goal must not fail");
    assert_eq!(
        rework_frames(&frames).len(),
        1,
        "the unmet reason is steered back once: {frames:?}"
    );
    assert!(
        rework_frames(&frames)[0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("the requested change is missing")),
        "the evaluator's reason must reach the continuation prompt"
    );
    assert_eq!(
        step_count(&frames),
        2,
        "the continuation steer runs a second step in the same turn: {frames:?}"
    );

    fix.finish().await;
    Ok(())
}

#[tokio::test]
async fn blocked_goal_hands_back_without_failing() -> anyhow::Result<()> {
    let mut parent = VecDeque::new();
    parent.push_back(text_answer(MODEL_ID, "I need the user to choose"));
    let mut checks = VecDeque::new();
    checks.push_back(text_answer(MODEL_ID, blocked()));
    let fix = Fixture::new(parent, checks).await;
    let session_id = "ses_goal_blocked";
    let collector = Collector::start(&fix, session_id);
    fix.prompt(session_id).await;
    let frames = collector.wait(&fix, session_id).await;

    assert!(failure(&frames).is_none(), "a blocked goal must not fail");
    assert_eq!(step_count(&frames), 1, "BLOCKED ends the turn as-is");
    assert!(
        rework_frames(&frames).is_empty(),
        "a blocked goal is not steered back: {frames:?}"
    );
    assert!(
        goal_notes(&frames, "Goal blocked").len() == 1,
        "the hand-off note must reach the user: {frames:?}"
    );

    fix.finish().await;
    Ok(())
}

#[tokio::test]
async fn unavailable_check_ends_without_failing() -> anyhow::Result<()> {
    let mut parent = VecDeque::new();
    parent.push_back(text_answer(MODEL_ID, "Still unfinished"));
    let mut checks = VecDeque::new();
    checks.push_back(text_answer(MODEL_ID, "not a verdict"));
    let fix = Fixture::new(parent, checks).await;
    let session_id = "ses_goal_unavailable";
    let collector = Collector::start(&fix, session_id);
    fix.prompt(session_id).await;
    let frames = collector.wait(&fix, session_id).await;

    assert!(
        failure(&frames).is_none(),
        "an unavailable check is not evidence that the work failed"
    );
    assert_eq!(step_count(&frames), 1, "no continuation without a verdict");
    assert!(
        goal_notes(&frames, "Goal check unavailable").len() == 1,
        "the missing verdict must be surfaced: {frames:?}"
    );

    fix.finish().await;
    Ok(())
}

#[tokio::test]
async fn goal_rounds_exhaust_without_failing() -> anyhow::Result<()> {
    let mut parent = VecDeque::new();
    parent.push_back(text_answer(MODEL_ID, "Still unfinished"));
    let mut checks = VecDeque::new();
    checks.push_back(text_answer(MODEL_ID, not_met()));
    let fix = Fixture::new(parent, checks).await;
    let session_id = "ses_goal_cap";
    let collector = Collector::start(&fix, session_id);
    fix.prompt(session_id).await;
    let frames = collector.wait(&fix, session_id).await;

    assert!(
        failure(&frames).is_none(),
        "a spent goal budget hands back instead of failing the turn"
    );
    assert_eq!(
        rework_frames(&frames).len(),
        MAX_GOAL_ROUNDS,
        "the cap allows exactly this many continuation rounds: {frames:?}"
    );
    assert_eq!(
        step_count(&frames),
        MAX_GOAL_ROUNDS + 1,
        "the opening step plus one step per continuation: {frames:?}"
    );
    assert!(
        goal_notes(&frames, "Goal not met after").len() == 1,
        "the spent budget must be surfaced: {frames:?}"
    );

    fix.finish().await;
    Ok(())
}

/// The production shape that failed open: the evaluator answered
/// `NOT_MET, <reason>` — token and reason joined by a comma, exactly as the
/// prompt's own token list is punctuated. That verdict must steer the turn
/// back to work; discarding it as unusable accepts a stop while work remains.
#[tokio::test]
async fn comma_after_verdict_token_still_steers_back() -> anyhow::Result<()> {
    let mut parent = VecDeque::new();
    parent.push_back(text_answer(
        MODEL_ID,
        "规格已 APPROVED；现催质量复核最终结论。",
    ));
    let mut checks = VecDeque::new();
    checks.push_back(text_answer(
        MODEL_ID,
        "NOT_MET, Rust quality review has not concluded and batch acceptance is still in progress.",
    ));
    checks.push_back(text_answer(MODEL_ID, met()));
    let fix = Fixture::new(parent, checks).await;
    let session_id = "ses_goal_comma";
    let collector = Collector::start(&fix, session_id);
    fix.prompt(session_id).await;
    let frames = collector.wait(&fix, session_id).await;

    assert!(
        failure(&frames).is_none(),
        "the check must never fail a turn"
    );
    assert_eq!(
        rework_frames(&frames).len(),
        1,
        "a comma-separated NOT_MET is a usable verdict and steers back: {frames:?}"
    );
    assert_eq!(
        step_count(&frames),
        2,
        "the opening stop plus one continuation: {frames:?}"
    );
    assert!(
        goal_notes(&frames, "Goal check unavailable").is_empty(),
        "the verdict must not be reported as unavailable: {frames:?}"
    );

    fix.finish().await;
    Ok(())
}

fn tool_call_answer(model: &str, name: &str, args: &str, text: &str) -> String {
    // One tool-call chunk (finish tool_calls), then executed result chunk so
    // the step settles with a real call: the streak must reset on this step.
    let delta = format!(
        "{{\"role\":\"assistant\",\"content\":\"{}\",\"tool_calls\":[{{\"id\":\"call_1\",\"type\":\"function\",\"function\":{{\"name\":\"{}\",\"arguments\":\"{}\"}}}}]}}",
        json_escape(text),
        json_escape(name),
        json_escape(args),
    );
    let mut chunks = vec![sse_chunk(model, &delta, None)];
    chunks.push(sse_chunk(model, "{}", Some("tool_calls")));
    chunks.push(format!(
        "data: {{\"id\":\"chatcmpl-review\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"{model}\",\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"tool\",\"tool_call_id\":\"call_1\",\"content\":\"ok\"}},\"finish_reason\":null}}]}}\n\n"
    ));
    chunks.push(sse_chunk(model, "{}", Some("stop")));
    chunks.push(format!(
        "data: {{\"id\":\"chatcmpl-review\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"{model}\",\"choices\":[],\"usage\":{{\"prompt_tokens\":10,\"completion_tokens\":3,\"total_tokens\":13}}}}\n\n"
    ));
    chunks.push("data: [DONE]\n\n".to_owned());
    chunks.concat()
}

/// A tool-calling step is progress: the unproductive streak resets on it, so
/// stalls before and after real work do not add up to the cap. Sequence here:
/// stall -> NOT_MET (streak 1) -> tool step (reset) -> stall -> NOT_MET
/// (streak 1 again) -> stall -> MET ends. Without the reset the second
/// NOT_MET would already be at streak 2 and the MET could not rescue the
/// turn from an Exhausted hand-back on the next stall.
/// The tool step settles with finish stop (the mock's trailing chunk), so it
/// goes through the goal check too: the second entry only, then MET.
#[tokio::test]
async fn tool_step_resets_the_unproductive_streak() -> anyhow::Result<()> {
    let mut parent = VecDeque::new();
    parent.push_back(text_answer(MODEL_ID, "Still unfinished"));
    parent.push_back(tool_call_answer(
        MODEL_ID,
        "read",
        "{\"path\":\"goal.rs\"}",
        "Reading the target file",
    ));
    parent.push_back(text_answer(MODEL_ID, "Still unfinished"));
    parent.push_back(text_answer(MODEL_ID, "The change is now implemented"));
    let mut checks = VecDeque::new();
    checks.push_back(text_answer(MODEL_ID, not_met()));
    checks.push_back(text_answer(MODEL_ID, not_met()));
    checks.push_back(text_answer(MODEL_ID, met()));
    let fix = Fixture::new(parent, checks).await;
    let session_id = "ses_goal_reset";
    let collector = Collector::start(&fix, session_id);
    fix.prompt(session_id).await;
    let frames = collector.wait(&fix, session_id).await;

    assert!(failure(&frames).is_none(), "a reset streak must not fail");
    assert_eq!(
        rework_frames(&frames).len(),
        2,
        "one NOT_MET before and one after the tool step: {frames:?}"
    );
    assert!(
        goal_notes(&frames, "Goal not met after").is_empty(),
        "the streak never reached the cap: {frames:?}"
    );
    assert_eq!(
        step_count(&frames),
        3,
        "stall, tool step, stall: the mock serves the last entry (implemented) \
         only as the repeated tail for the tool step's own continuation, and \
         the second NOT_MET steers into it, which the evaluator then METs: {frames:?}"
    );

    fix.finish().await;
    Ok(())
}

fn subagent_call_answer(model: &str, prompt: &str) -> String {
    // One `subagent` tool call with finish tool_calls, then a stop chunk so
    // the parent turn continues to its next step after the call settles.
    let args = json!({ "agent": "general", "prompt": prompt, "description": "delegate the work" })
        .to_string();
    let delta = format!(
        "{{\"role\":\"assistant\",\"tool_calls\":[{{\"index\":0,\"id\":\"call_sub\",\"type\":\"function\",\"function\":{{\"name\":\"subagent\",\"arguments\":\"{}\"}}}}]}}",
        json_escape(&args),
    );
    let mut chunks = vec![sse_chunk(model, &delta, None)];
    chunks.push(sse_chunk(model, "{}", Some("tool_calls")));
    chunks.push(sse_chunk(model, "{}", Some("stop")));
    chunks.push(format!(
        "data: {{\"id\":\"chatcmpl-review\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"{model}\",\"choices\":[],\"usage\":{{\"prompt_tokens\":10,\"completion_tokens\":3,\"total_tokens\":13}}}}\n\n"
    ));
    chunks.push("data: [DONE]\n\n".to_owned());
    chunks.concat()
}

/// Subagent children are gated like primary sessions: a stall in the child
/// is steered back inside the child's own turn, and the parent's completion
/// envelope only ever says completed for a verified stop.
///
/// Parent script: delegate, then acknowledge the running hand-off. Child
/// answers: stall ("working on it") -> evaluator NOT_MET -> the child's next
/// answer is the real report -> evaluator MET. The parent must receive
/// exactly one completion envelope, state completed, carrying the report.
#[tokio::test]
async fn subagent_stall_is_checked_before_completion() -> anyhow::Result<()> {
    let mut parent = VecDeque::new();
    parent.push_back(subagent_call_answer(MODEL_ID, "do the delegated work"));
    parent.push_back(text_answer(MODEL_ID, "Delegated; waiting for the child."));
    let mut checks = VecDeque::new();
    checks.push_back(text_answer(MODEL_ID, not_met()));
    checks.push_back(text_answer(MODEL_ID, met()));
    let fix = Fixture::new(parent, checks).await;
    let session_id = "ses_goal_child";
    let collector = Collector::start(&fix, session_id);
    fix.prompt(session_id).await;
    let frames = collector.wait(&fix, session_id).await;

    assert!(
        failure(&frames).is_none(),
        "a gated child must not fail the parent: {frames:?}"
    );
    // The completion notice is an inbox item on the parent, not a synthetic
    // event: read the row the watcher enqueued.
    let child_id = child_session_id(&frames).expect("the delegate named its child");
    let (state, text) = completion_notice(&fix, &child_id).await;
    assert_eq!(
        state, "completed",
        "the verified stop reads completed: {text}"
    );
    assert!(
        !text.contains("state=\"incomplete\""),
        "a verified child is never incomplete: {text}"
    );

    fix.finish().await;
    Ok(())
}

/// Eight consecutive stalls in a child exhaust the streak: the completion
/// envelope must say incomplete (with a resume hint), never completed, so
/// the parent does not file a stall report away as a finished result.
#[tokio::test]
async fn subagent_streak_exhaustion_reports_incomplete() -> anyhow::Result<()> {
    let mut parent = VecDeque::new();
    parent.push_back(subagent_call_answer(MODEL_ID, "do the delegated work"));
    parent.push_back(text_answer(MODEL_ID, "Delegated; waiting for the child."));
    let mut checks = VecDeque::new();
    checks.push_back(text_answer(MODEL_ID, not_met()));
    let fix = Fixture::new(parent, checks).await;
    let session_id = "ses_goal_child_cap";
    let collector = Collector::start(&fix, session_id);
    fix.prompt(session_id).await;
    let frames = collector.wait(&fix, session_id).await;

    assert!(
        failure(&frames).is_none(),
        "exhaustion hands back, never fails"
    );
    let child_id = child_session_id(&frames).expect("the delegate named its child");
    let (state, text) = completion_notice(&fix, &child_id).await;
    assert_eq!(
        state, "incomplete",
        "a streak-out child reads incomplete, not completed: {text}"
    );
    assert!(
        !text.contains("state=\"completed\""),
        "the exhausted child must never claim completed: {text}"
    );
    assert!(
        text.contains("Continue this same session"),
        "the notice tells the parent to resume once: {text}"
    );

    fix.finish().await;
    Ok(())
}

/// The child session id from the subagent tool's running hand-off metadata.
fn child_session_id(frames: &[(String, Value)]) -> Option<String> {
    frames.iter().find_map(|(kind, data)| {
        (kind == "session.tool.success" && data["metadata"]["status"] == json!("running"))
            .then(|| {
                data["metadata"]["sessionID"]
                    .as_str()
                    .map(ToOwned::to_owned)
            })
            .flatten()
    })
}

/// The completion notice the watcher enqueued for `child_id`, read back from
/// the parent's inbox rows — the same rows the parent model promotes next.
/// Returns the envelope state and the notice text.
async fn completion_notice(fix: &Fixture, child_id: &str) -> (String, String) {
    let conn = fix.state.db.acquire().await.expect("db connection");
    // The notice rides the parent's inbox as a synthetic. Waiting for the
    // parent's own execution to succeed is not enough: the watcher runs on
    // its own task and may land after the parent's terminal frame, so poll
    // the row with a bounded wait instead of assuming it is already there.
    // The notice targets the parent session directly — read it by parent id
    // resolved through the child's row (the same link the watcher uses),
    // not by joining the inbox back to the child it merely names.
    // The row may already have been promoted into the parent transcript by
    // the time we look (the parent wakes on it), so fall back to the newest
    // synthetic message on the parent, which carries the same payload.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut stmt = conn
        .prepare(
            "SELECT payload FROM session_inbox
             WHERE session_id = (SELECT parent_id FROM session_v2 WHERE id = ?1)
               AND json_extract(payload, '$.metadata.source') = 'subagent'
               AND json_extract(payload, '$.metadata.childID') = ?2
             ORDER BY enqueued_seq DESC LIMIT 1",
        )
        .await
        .expect("notice statement");
    let mut promoted = conn
        .prepare(
            "SELECT data FROM session_message
             WHERE session_id = (SELECT parent_id FROM session_v2 WHERE id = ?1)
               AND type = 'synthetic'
               AND json_extract(data, '$.metadata.source') = 'subagent'
               AND json_extract(data, '$.metadata.childID') = ?2
             ORDER BY seq DESC LIMIT 1",
        )
        .await
        .expect("promoted notice statement");
    loop {
        if let Some(row) = ox_db::optional(&mut stmt, (child_id, child_id))
            .await
            .expect("notice query")
        {
            let payload: String = row.get(0).expect("payload column");
            let value: Value = serde_json::from_str(&payload).expect("notice payload JSON");
            let text = value["text"].as_str().expect("notice text").to_owned();
            let state = value["metadata"]["state"]
                .as_str()
                .expect("notice state metadata")
                .to_owned();
            return (state, text);
        }
        if let Some(row) = ox_db::optional(&mut promoted, (child_id, child_id))
            .await
            .expect("promoted notice query")
        {
            let data: String = row.get(0).expect("data column");
            let value: Value = serde_json::from_str(&data).expect("notice data JSON");
            let text = value["text"].as_str().expect("notice text").to_owned();
            let state = value["metadata"]["state"]
                .as_str()
                .expect("notice state metadata")
                .to_owned();
            return (state, text);
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the watcher enqueued exactly one notice within the bounded wait"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
