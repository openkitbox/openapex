//! End-to-end subagent lifecycle tests across HTTP routes, `Runner`,
//! `SubagentTool`, `Jobs`, and `EventBus` / Turso projections:
//! 1. Resumed subagent rounds without text never leak a prior round's reply.
//! 2. `agent` normalizes ASCII case (`"Explore"` -> `"explore"`) and fails
//!    closed on unknown, primary, blank, or legacy `read_only` inputs without
//!    mutating a read-only child session to `"general"`.
//! 3. `POST /api/session/{id}/interrupt` on an idle parent cascades quietly to
//!    both running and queued subagents and survives `backfill_completions`.
//! 4. `POST /api/experimental/job/{id}/cancel` delivers a cancelled `<subagent>`
//!    notice by default and suppresses it with `?quiet=true`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ox_core::config::{
    CandidateConfig, Config, ModelRouteConfig, Permission, PermissionsConfig, ProviderConfig,
};
use ox_core::event_bus::EventBus;
use ox_db::Db;
use ox_llm::chat_completions::EndpointRouter;
use ox_schema::event::EventEnvelope;
use ox_schema::message::{AssistantContent, IdleOutcome, Message, ToolState};
use ox_server::api::AppState;
use ox_server::{build_router, build_state_on_with_bus, runner};
use ox_tools::subagent::SubagentHandle;
use salvo::conn::Listener;
use salvo::http::StatusCode;
use salvo::test::{ResponseExt, TestClient};
use salvo::writing::{Json, Text};
use salvo::{Depot, Request, Response, Router, Server, affix_state, handler};
use serde_json::{Value, json};
use tokio::sync::{Notify, broadcast};
use tokio::task::JoinHandle;
use tokio::time::timeout;

const BOUNDED_WAIT: Duration = Duration::from_secs(10);

struct RequestGate {
    entered: Notify,
    release: Notify,
}

impl RequestGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: Notify::new(),
            release: Notify::new(),
        })
    }
}

struct ScriptedStep {
    sse: String,
    gate: Option<Arc<RequestGate>>,
}

#[derive(Default)]
struct LlmState {
    requests: HashMap<String, Vec<Value>>,
    steps: HashMap<String, VecDeque<ScriptedStep>>,
    entered_tags: Vec<String>,
}

#[derive(Clone)]
struct LlmShared {
    state: Arc<Mutex<LlmState>>,
    request_notify: Arc<Notify>,
    gate_notify: Arc<Notify>,
}

#[handler]
async fn llm_models(res: &mut Response) {
    res.render(Json(
        json!({ "data": [{ "id": "mock", "owned_by": "mock" }] }),
    ));
}

#[handler]
async fn llm_completions(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let shared = depot.get_typed::<LlmShared>().expect("mock LLM state");
    let parsed = req.parse_json::<Value>().await.expect("parse LLM request");
    let tag = extract_session_tag(&parsed);
    let step = {
        let mut guard = shared.state.lock().expect("mock LLM state lock");
        guard.requests.entry(tag.clone()).or_default().push(parsed);
        guard
            .steps
            .get_mut(&tag)
            .and_then(VecDeque::pop_front)
            .unwrap_or_else(|| ScriptedStep {
                sse: text_sse("fallback"),
                gate: None,
            })
    };
    shared.request_notify.notify_waiters();
    if let Some(gate) = step.gate {
        shared
            .state
            .lock()
            .expect("mock LLM state lock")
            .entered_tags
            .push(tag);
        gate.entered.notify_waiters();
        shared.gate_notify.notify_waiters();
        gate.release.notified().await;
    }
    let _ = res.add_header("content-type", "text/event-stream", true);
    res.render(Text::Plain(step.sse));
}

struct MockLlm {
    base_url: String,
    shared: LlmShared,
    server: JoinHandle<()>,
}

impl Drop for MockLlm {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl MockLlm {
    async fn spawn() -> Self {
        let acceptor = salvo::conn::TcpListener::new("127.0.0.1:0")
            .try_bind()
            .await
            .expect("bind local mock LLM listener");
        let addr = acceptor.local_addr().expect("mock LLM local address");
        let shared = LlmShared {
            state: Arc::new(Mutex::new(LlmState::default())),
            request_notify: Arc::new(Notify::new()),
            gate_notify: Arc::new(Notify::new()),
        };
        let router = Router::new()
            .hoop(affix_state::inject(shared.clone()))
            .push(Router::with_path("v1/models").get(llm_models))
            .push(Router::with_path("v1/chat/completions").post(llm_completions));
        let server = tokio::spawn(Server::new(acceptor).serve(router));
        Self {
            base_url: format!("http://{addr}"),
            shared,
            server,
        }
    }

    fn push_step(&self, tag: &str, sse: String) {
        self.push(tag, ScriptedStep { sse, gate: None });
    }

    fn push_gated_step(&self, tag: &str, gate: Arc<RequestGate>, sse: String) {
        self.push(
            tag,
            ScriptedStep {
                sse,
                gate: Some(gate),
            },
        );
    }

    fn push(&self, tag: &str, step: ScriptedStep) {
        self.shared
            .state
            .lock()
            .expect("mock LLM state lock")
            .steps
            .entry(tag.to_owned())
            .or_default()
            .push_back(step);
    }

    fn requests_for(&self, tag: &str) -> Vec<Value> {
        self.shared
            .state
            .lock()
            .expect("mock LLM state lock")
            .requests
            .get(tag)
            .cloned()
            .unwrap_or_default()
    }

    async fn wait_for_requests(&self, tag: &str, expected: usize) {
        timeout(BOUNDED_WAIT, async {
            loop {
                let notified = self.shared.request_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let count = self
                    .shared
                    .state
                    .lock()
                    .expect("mock LLM state lock")
                    .requests
                    .get(tag)
                    .map_or(0, Vec::len);
                if count >= expected {
                    return;
                }
                notified.await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {expected} requests on tag `{tag}`"));
    }

    async fn wait_for_entered_gate_count(&self, expected: usize) -> Vec<String> {
        timeout(BOUNDED_WAIT, async {
            loop {
                let notified = self.shared.gate_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let snapshot = {
                    let guard = self.shared.state.lock().expect("mock LLM state lock");
                    (guard.entered_tags.len() >= expected).then(|| guard.entered_tags.clone())
                };
                if let Some(tags) = snapshot {
                    return tags;
                }
                notified.await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {expected} gated LLM request(s)"))
    }
}

fn extract_session_tag(request: &Value) -> String {
    const PREFIX: &str = "[session_tag:";
    let Some(messages) = request.get("messages").and_then(Value::as_array) else {
        return "untagged".to_owned();
    };
    for message in messages {
        if message.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let text = match &message["content"] {
            Value::String(text) => text.clone(),
            Value::Array(parts) => parts
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        };
        if let Some(rest) = text.split_once(PREFIX).map(|(_, after)| after)
            && let Some((tag, _)) = rest.split_once(']')
        {
            return tag.to_owned();
        }
    }
    "untagged".to_owned()
}

fn sse_response(delta: Value, finish_reason: &str) -> String {
    let first = json!({
        "id": "chatcmpl-subagent", "object": "chat.completion.chunk", "created": 0, "model": "mock",
        "choices": [{ "index": 0, "delta": delta, "finish_reason": Value::Null }],
    });
    let finish = json!({
        "id": "chatcmpl-subagent", "object": "chat.completion.chunk", "created": 0, "model": "mock",
        "choices": [{ "index": 0, "delta": {}, "finish_reason": finish_reason }],
    });
    let usage = json!({
        "id": "chatcmpl-subagent", "object": "chat.completion.chunk", "created": 0, "model": "mock",
        "choices": [], "usage": { "prompt_tokens": 10, "completion_tokens": 3, "total_tokens": 13 },
    });
    format!("data: {first}\n\ndata: {finish}\n\ndata: {usage}\n\ndata: [DONE]\n\n")
}

fn text_sse(text: &str) -> String {
    sse_response(json!({ "role": "assistant", "content": text }), "stop")
}

fn tool_calls_sse(calls: &[(&str, &str, Value)]) -> String {
    let wire_calls: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(index, (call_id, name, args))| {
            let arguments = serde_json::to_string(args).expect("serialize tool call args");
            json!({
                "index": index, "id": call_id, "type": "function",
                "function": { "name": name, "arguments": arguments },
            })
        })
        .collect();
    sse_response(
        json!({ "role": "assistant", "tool_calls": wire_calls }),
        "tool_calls",
    )
}

fn subagent_call(
    call_id: &str,
    agent: &str,
    description: &str,
    prompt: &str,
    session_id: Option<&str>,
) -> String {
    let mut args = json!({ "agent": agent, "description": description, "prompt": prompt });
    if let Some(id) = session_id {
        args["sessionID"] = json!(id);
    }
    tool_calls_sse(&[(call_id, "subagent", args)])
}

struct TempHome(PathBuf);

impl TempHome {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "ox-subagent-lifecycle-{}-{}",
            std::process::id(),
            ox_schema::id::id("t")
        ));
        fs::create_dir_all(root.join("work")).expect("create isolated work directory");
        fs::create_dir_all(root.join("global")).expect("create isolated global home");
        Self(root)
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Fixture {
    state: AppState,
    router: Arc<Router>,
    bus: EventBus,
    subagent_handle: Arc<SubagentHandle>,
    directory: String,
    work: PathBuf,
    llm: MockLlm,
    _home: TempHome,
}

impl Fixture {
    async fn new(max_active: usize) -> Self {
        let llm = MockLlm::spawn().await;
        let home = TempHome::new();
        let work = home.0.join("work");
        let directory = work
            .canonicalize()
            .unwrap_or_else(|_| work.clone())
            .display()
            .to_string();

        let mut config = Config {
            automations: false,
            event_heartbeat_ms: 60_000,
            ..Config::default()
        };
        config.magic_context.enabled = false;
        config.magic_context.dreamer_enabled = false;
        config.subagent.max_active = max_active;
        config.permissions = PermissionsConfig {
            default: Permission::Allow,
            ..PermissionsConfig::default()
        };
        config.llm.providers.insert(
            "mock".to_owned(),
            ProviderConfig {
                base_url: llm.base_url.clone(),
                api_key: None,
                protocol: None,
                limits: Default::default(),
            },
        );
        let candidate = CandidateConfig {
            provider: "mock".to_owned(),
            model: "mock".to_owned(),
        };
        config.llm.models.insert(
            "mock".to_owned(),
            ModelRouteConfig {
                candidates: vec![candidate],
            },
        );
        config.llm.default_model = Some("mock".to_owned());

        let db = Db::open_in_memory().await.expect("open in-memory database");
        let bus = EventBus::new(db.clone());
        let mut tools = runner::ToolRegistry::with_builtins();
        tools.register_todowrite();
        tools.register_subagent(
            db.clone(),
            bus.clone(),
            config.subagent.depth,
            config.subagent.max_active,
        );
        tools.register_shell_completion(db.clone(), bus.clone());
        tools.jobs.load(&db).await.expect("load durable job rows");
        tools
            .jobs
            .load_session_parents(&db)
            .await
            .expect("load session parent links");
        let subagent_handle = tools
            .subagent_handle
            .clone()
            .expect("subagent handle registered");

        let chat = Arc::new(EndpointRouter::from_config(&config.llm).expect("mock chat router"))
            as Arc<dyn runner::Chat>;
        let state =
            build_state_on_with_bus(config, chat, tools, db, bus.clone(), home.0.join("global"))
                .await
                .expect("build isolated server state");
        state
            .live
            .current()
            .model_catalog
            .refresh()
            .await
            .expect("refresh mock model catalog");
        let router = Arc::new(build_router(state.clone()));

        Self {
            state,
            router,
            bus,
            subagent_handle,
            directory,
            work,
            llm,
            _home: home,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://localhost{path}")
    }

    async fn get_json(&self, path: &str, queries: &[(&str, &str)]) -> Value {
        let mut req = TestClient::get(self.url(path));
        for (key, value) in queries {
            req = req.query(*key, *value);
        }
        let mut response = req.send(Arc::clone(&self.router)).await;
        assert_eq!(response.status_code, Some(StatusCode::OK), "GET {path}");
        response.take_json().await.expect("response JSON")
    }

    async fn post_ok(&self, path: &str, body: Value) {
        let response = TestClient::post(self.url(path))
            .query("location[directory]", &self.directory)
            .json(&body)
            .send(Arc::clone(&self.router))
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK), "POST {path}");
    }

    async fn create_session(&self, session_id: &str) {
        self.post_ok(
            "/api/session",
            json!({ "id": session_id, "title": "subagent lifecycle" }),
        )
        .await;
    }

    async fn prompt(&self, session_id: &str, text: &str) {
        self.post_ok(
            &format!("/api/session/{session_id}/prompt"),
            json!({ "id": ox_schema::id::id("msg"), "text": text }),
        )
        .await;
    }

    async fn interrupt(&self, session_id: &str) -> Value {
        let mut response =
            TestClient::post(self.url(&format!("/api/session/{session_id}/interrupt")))
                .query("location[directory]", &self.directory)
                .send(Arc::clone(&self.router))
                .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        response.take_json().await.expect("interrupt response JSON")
    }

    async fn cancel_job(&self, job_id: &str, quiet: Option<bool>) {
        let builder = TestClient::post(self.url(&format!("/api/experimental/job/{job_id}/cancel")));
        let builder = match quiet {
            Some(flag) => builder.query("quiet", flag.to_string()),
            None => builder,
        };
        let response = builder.send(Arc::clone(&self.router)).await;
        assert_eq!(response.status_code, Some(StatusCode::NO_CONTENT));
    }

    async fn jobs(&self, session_id: &str) -> Vec<Value> {
        let payload = self
            .get_json("/api/experimental/job", &[("sessionID", session_id)])
            .await;
        payload["data"].as_array().expect("job data array").clone()
    }

    async fn inbox(&self, session_id: &str) -> Vec<Value> {
        let payload = self
            .get_json(
                &format!("/api/session/{session_id}/inbox"),
                &[("location[directory]", &self.directory)],
            )
            .await;
        payload["data"]
            .as_array()
            .expect("inbox data array")
            .clone()
    }

    async fn messages(&self, session_id: &str) -> Vec<Message> {
        let payload = self
            .get_json(
                &format!("/api/session/{session_id}/message"),
                &[("location[directory]", &self.directory), ("order", "asc")],
            )
            .await;
        serde_json::from_value(payload["data"].clone()).expect("decode Message rows")
    }

    async fn session_agent_in_db(&self, session_id: &str) -> Option<String> {
        let conn = self.state.db.acquire().await.expect("acquire db conn");
        let mut stmt = conn
            .prepare("SELECT agent FROM session_v2 WHERE id = ?1")
            .await
            .expect("prepare session_v2 agent lookup");
        let row = ox_db::optional(&mut stmt, [session_id])
            .await
            .expect("query session_v2 agent")
            .unwrap_or_else(|| panic!("session row `{session_id}` missing in session_v2"));
        row.get::<Option<String>>(0)
            .expect("decode session_v2.agent")
    }

    async fn settle(&self, session_id: &str) {
        timeout(BOUNDED_WAIT, self.state.runner.wait_idle(session_id))
            .await
            .unwrap_or_else(|_| panic!("session `{session_id}` did not go idle within deadline"));
    }

    async fn wait_jobs_cancelled(
        &self,
        events: &mut broadcast::Receiver<EventEnvelope>,
        expected_job_ids: &[String],
    ) {
        let mut pending: HashSet<&str> = expected_job_ids.iter().map(String::as_str).collect();
        timeout(BOUNDED_WAIT, async {
            while !pending.is_empty() {
                match events.recv().await {
                    Ok(event) if event.kind == "experimental.job.updated" => {
                        if event.data["info"]["status"].as_str() == Some("cancelled") {
                            pending.remove(event.data["info"]["id"].as_str().unwrap_or_default());
                        }
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        for job in self
                            .state
                            .services()
                            .tools
                            .jobs
                            .snapshot(Default::default())
                        {
                            if job.status == ox_tools::jobs::JobStatus::Cancelled {
                                pending.remove(job.id.as_str());
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for cancelled jobs {expected_job_ids:?}"));
    }

    async fn assert_parent_untouched_by_quiet_cancel(
        &self,
        parent_id: &str,
        parent_tag: &str,
        expected_requests: usize,
    ) {
        assert!(self.inbox(parent_id).await.is_empty());
        assert!(!self.state.runner.is_active(parent_id));
        assert!(subagent_notices(&self.messages(parent_id).await).is_empty());
        assert_eq!(self.llm.requests_for(parent_tag).len(), expected_requests);
    }

    async fn spawn_gated_subagent(
        &self,
        parent_id: &str,
        parent_tag: &str,
        child_tag: &str,
        gates_expected: usize,
        expect_parent_wakeup: bool,
    ) -> (String, Arc<RequestGate>) {
        self.create_session(parent_id).await;
        let gate = RequestGate::new();
        self.llm
            .push_gated_step(child_tag, Arc::clone(&gate), text_sse("never reached"));
        let prompt = format!("[session_tag:{child_tag}] wait on gate");
        self.llm.push_step(
            parent_tag,
            subagent_call("call_child", "explore", "cancel job", &prompt, None),
        );
        self.llm
            .push_step(parent_tag, text_sse("Waiting for child."));
        if expect_parent_wakeup {
            self.llm
                .push_step(parent_tag, text_sse("Received cancelled notice."));
        }
        self.prompt(parent_id, &format!("[session_tag:{parent_tag}] launch"))
            .await;
        self.llm.wait_for_requests(parent_tag, 2).await;
        self.settle(parent_id).await;
        self.llm.wait_for_entered_gate_count(gates_expected).await;
        let job_id = self.jobs(parent_id).await[0]["id"]
            .as_str()
            .expect("child job id")
            .to_owned();
        (job_id, gate)
    }

    async fn run_completed_round(
        &self,
        parent_id: &str,
        agent: &str,
        description: &str,
        child_tag: &str,
        child_reply: &str,
    ) -> String {
        self.create_session(parent_id).await;
        let child_prompt = format!("[session_tag:{child_tag}] run round 1");
        self.llm.push_step(
            "parent",
            subagent_call("call_r1", agent, description, &child_prompt, None),
        );
        self.llm
            .push_step("parent", text_sse("Waiting for round 1."));
        self.llm
            .push_step("parent", text_sse("Acknowledged round 1."));
        self.llm.push_step(child_tag, text_sse(child_reply));
        self.prompt(parent_id, "[session_tag:parent] start").await;
        self.llm.wait_for_requests("parent", 3).await;
        self.settle(parent_id).await;
        let child_id = self.jobs(parent_id).await[0]["childSessionID"]
            .as_str()
            .expect("childSessionID")
            .to_owned();
        self.settle(&child_id).await;
        child_id
    }

    async fn finish(self) {
        self.state.runtime.stop().cancel();
        timeout(BOUNDED_WAIT, self.state.runtime.shutdown(&self.state))
            .await
            .expect("runtime shutdown within deadline")
            .expect("runtime shutdown succeeds");
    }
}

fn subagent_notices(messages: &[Message]) -> Vec<&str> {
    messages
        .iter()
        .filter_map(|message| match message {
            Message::Synthetic { text, .. } if text.starts_with("<subagent ") => {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resumed_subagent_without_text_does_not_leak_previous_round_reply() {
    let fix = Fixture::new(2).await;
    fs::write(fix.work.join("note.txt"), "context\n").expect("write fixture file");
    let parent_id = "ses_parent_resume_tail";
    let child_id = fix
        .run_completed_round(
            parent_id,
            "explore",
            "round 1 delegation",
            "child",
            "round-1-secret-answer",
        )
        .await;

    let after_round_1 = fix.messages(parent_id).await;
    let notices_1 = subagent_notices(&after_round_1);
    assert_eq!(notices_1.len(), 1);
    assert!(
        notices_1[0].contains("state=\"completed\"")
            && notices_1[0].contains("round-1-secret-answer"),
        "round 1 notice must carry round 1 answer: {}",
        notices_1[0]
    );

    fix.llm.push_step(
        "child",
        tool_calls_sse(&[("call_child_read", "read", json!({ "path": "note.txt" }))]),
    );
    fix.llm.push_step("child", text_sse("   "));
    fix.llm.push_step(
        "parent",
        subagent_call(
            "call_round_2",
            "explore",
            "round 2 delegation",
            "inspect note.txt without replying",
            Some(&child_id),
        ),
    );
    fix.llm
        .push_step("parent", text_sse("Waiting for round 2."));
    fix.llm
        .push_step("parent", text_sse("Acknowledged round 2."));

    fix.prompt(parent_id, "resume child for round 2").await;
    fix.llm.wait_for_requests("parent", 6).await;
    fix.settle(parent_id).await;
    fix.settle(&child_id).await;

    let after_round_2 = fix.messages(parent_id).await;
    let notices_2 = subagent_notices(&after_round_2);
    assert_eq!(notices_2.len(), 2);
    assert!(
        notices_2[1].contains("description=\"round 2 delegation\"")
            && notices_2[1].contains("state=\"completed\"")
            && notices_2[1].contains("Subagent completed without a text response."),
        "round 2 notice must report no text response: {}",
        notices_2[1]
    );
    assert!(
        !notices_2[1].contains("round-1-secret-answer"),
        "round 2 notice leaked round 1 reply: {}",
        notices_2[1]
    );

    fix.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_agent_normalizes_case_and_fails_closed_preserving_readonly_child() {
    let fix = Fixture::new(2).await;
    let parent_id = "ses_parent_fail_closed";
    let child_id = fix
        .run_completed_round(
            parent_id,
            "Explore",
            "case-insensitive explore",
            "child_explore",
            "survey complete",
        )
        .await;
    assert_eq!(
        fix.session_agent_in_db(&child_id).await.as_deref(),
        Some("explore"),
    );

    fix.llm.push_step(
        "parent",
        tool_calls_sse(&[
            (
                "call_bad_unknown",
                "subagent",
                json!({ "sessionID": child_id, "agent": "unknown-agent", "description": "d1", "prompt": "p1" }),
            ),
            (
                "call_bad_primary",
                "subagent",
                json!({ "sessionID": child_id, "agent": "apex", "description": "d2", "prompt": "p2" }),
            ),
            (
                "call_bad_readonly",
                "subagent",
                json!({ "sessionID": child_id, "agent": "explore", "read_only": true, "description": "d3", "prompt": "p3" }),
            ),
            (
                "call_bad_blank",
                "subagent",
                json!({ "sessionID": child_id, "agent": "", "description": "d4", "prompt": "p4" }),
            ),
        ]),
    );
    fix.llm
        .push_step("parent", text_sse("Observed all four tool errors."));

    fix.prompt(parent_id, "attempt invalid resumes").await;
    fix.llm.wait_for_requests("parent", 5).await;
    fix.settle(parent_id).await;

    let mut errors_by_call: HashMap<String, String> = HashMap::new();
    for message in &fix.messages(parent_id).await {
        if let Message::Assistant(assistant) = message {
            for part in &assistant.content {
                if let AssistantContent::Tool { id, state, .. } = part
                    && let ToolState::Error { error, .. } = state.as_ref()
                {
                    errors_by_call.insert(id.clone(), error.message.clone());
                }
            }
        }
    }
    for (call_id, expected_substring) in [
        ("call_bad_unknown", "Unknown agent `unknown-agent`"),
        ("call_bad_primary", "Agent `apex` cannot run as a subagent"),
        ("call_bad_readonly", "`read_only` was removed"),
        ("call_bad_blank", "Missing string field `agent`"),
    ] {
        let actual = errors_by_call
            .get(call_id)
            .unwrap_or_else(|| panic!("expected `{call_id}` tool error, got {errors_by_call:?}"));
        assert!(
            actual.contains(expected_substring),
            "expected `{call_id}` error `{actual}` to contain `{expected_substring}`"
        );
    }

    assert_eq!(fix.llm.requests_for("child_explore").len(), 1);
    assert_eq!(
        fix.session_agent_in_db(&child_id).await.as_deref(),
        Some("explore"),
        "read-only child session agent must never downgrade to `general`"
    );

    fix.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parent_session_interrupt_cascades_quietly_to_running_and_queued_subagents_and_survives_backfill()
 {
    let fix = Fixture::new(1).await;
    let parent_id = "ses_parent_interrupt_cascade";
    fix.create_session(parent_id).await;

    let (gate_a, gate_b) = (RequestGate::new(), RequestGate::new());
    fix.llm
        .push_gated_step("child_a", Arc::clone(&gate_a), text_sse("child a done"));
    fix.llm
        .push_gated_step("child_b", Arc::clone(&gate_b), text_sse("child b done"));
    fix.llm.push_step(
        "parent",
        tool_calls_sse(&[
            (
                "call_sub_a",
                "subagent",
                json!({ "agent": "explore", "description": "child A", "prompt": "[session_tag:child_a] gated A" }),
            ),
            (
                "call_sub_b",
                "subagent",
                json!({ "agent": "explore", "description": "child B", "prompt": "[session_tag:child_b] gated B" }),
            ),
        ]),
    );
    fix.llm
        .push_step("parent", text_sse("Launched both subagents."));

    let mut events = fix.bus.subscribe();
    fix.prompt(parent_id, "[session_tag:parent] launch two children")
        .await;
    fix.llm.wait_for_requests("parent", 2).await;
    fix.settle(parent_id).await;
    assert!(!fix.state.runner.is_active(parent_id));

    let entered = fix.llm.wait_for_entered_gate_count(1).await;
    let (running_tag, queued_tag, running_desc) = if entered[0] == "child_a" {
        ("child_a", "child_b", "child A")
    } else {
        ("child_b", "child_a", "child B")
    };
    assert_eq!(fix.llm.requests_for(running_tag).len(), 1);
    assert!(fix.llm.requests_for(queued_tag).is_empty());

    let jobs_before = fix.jobs(parent_id).await;
    assert_eq!(jobs_before.len(), 2);
    let running_child_id = jobs_before
        .iter()
        .find(|job| job["description"].as_str() == Some(running_desc))
        .and_then(|job| job["childSessionID"].as_str())
        .expect("find running child session ID")
        .to_owned();
    let job_ids: Vec<String> = jobs_before
        .iter()
        .map(|job| job["id"].as_str().expect("job id").to_owned())
        .collect();

    assert_eq!(
        fix.interrupt(parent_id).await,
        json!({ "interrupted": true })
    );

    fix.wait_jobs_cancelled(&mut events, &job_ids).await;
    fix.settle(&running_child_id).await;
    gate_a.release.notify_waiters();
    gate_b.release.notify_waiters();

    assert!(fix.messages(&running_child_id).await.iter().any(|msg| {
        matches!(
            msg,
            Message::Idle {
                outcome: IdleOutcome::Interrupted,
                ..
            }
        )
    }));
    assert!(fix.llm.requests_for(queued_tag).is_empty());
    for job in fix.jobs(parent_id).await {
        assert_eq!(job["status"], json!("cancelled"));
    }

    fix.assert_parent_untouched_by_quiet_cancel(parent_id, "parent", 2)
        .await;
    fix.subagent_handle.backfill_completions().await;
    fix.assert_parent_untouched_by_quiet_cancel(parent_id, "parent", 2)
        .await;

    fix.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job_cancel_endpoint_delivers_cancelled_notice_by_default_and_suppresses_with_quiet_query()
{
    let fix = Fixture::new(2).await;
    let mut events = fix.bus.subscribe();

    // Default cancel (no `quiet` query): delivers `<subagent ... state="cancelled">`.
    let parent_default = "ses_parent_job_cancel_default";
    let (child_default_id, gate_default) = fix
        .spawn_gated_subagent(parent_default, "parent_default", "child_default", 1, true)
        .await;
    fix.cancel_job(&child_default_id, None).await;
    fix.wait_jobs_cancelled(&mut events, std::slice::from_ref(&child_default_id))
        .await;
    fix.llm.wait_for_requests("parent_default", 3).await;
    fix.settle(parent_default).await;
    gate_default.release.notify_waiters();

    assert_eq!(
        fix.jobs(parent_default).await[0]["status"],
        json!("cancelled")
    );
    let default_messages = fix.messages(parent_default).await;
    let default_notices = subagent_notices(&default_messages);
    assert_eq!(default_notices.len(), 1);
    let expected_header = format!("<subagent sessionID=\"{child_default_id}\" state=\"cancelled\"");
    assert!(
        default_notices[0].contains(&expected_header)
            && default_notices[0].contains("Subagent cancelled"),
        "expected cancelled notice for `{child_default_id}`, got: {}",
        default_notices[0]
    );

    // Quiet cancel (`?quiet=true`): settles to `cancelled`, delivers NO notice, survives backfill.
    let parent_quiet = "ses_parent_job_cancel_quiet";
    let (child_quiet_id, gate_quiet) = fix
        .spawn_gated_subagent(parent_quiet, "parent_quiet", "child_quiet", 2, false)
        .await;
    fix.cancel_job(&child_quiet_id, Some(true)).await;
    fix.wait_jobs_cancelled(&mut events, std::slice::from_ref(&child_quiet_id))
        .await;
    fix.settle(&child_quiet_id).await;
    gate_quiet.release.notify_waiters();

    assert_eq!(
        fix.jobs(parent_quiet).await[0]["status"],
        json!("cancelled")
    );
    fix.assert_parent_untouched_by_quiet_cancel(parent_quiet, "parent_quiet", 2)
        .await;
    fix.subagent_handle.backfill_completions().await;
    fix.assert_parent_untouched_by_quiet_cancel(parent_quiet, "parent_quiet", 2)
        .await;

    fix.finish().await;
}
