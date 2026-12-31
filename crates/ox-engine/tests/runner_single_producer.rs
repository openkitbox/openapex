//! Focused integration tests for T3 single-producer refactors:
//! - Effective runtime agent resolution through `resolve_selection` -> `agent_of`
//!   (child primary-agent downgrade, mid-busy-period agent switch, `generate`).
//! - Unified `wait_idle` / `WeakRunner::wait_idle` handle capture across
//!   `forget_session` during an active run.
//! - Unified permission gate core across `authorize` and `authorize_external`
//!   (preserving `floor_key` = `tool` vs `action`, `Ask` floor, and unattended
//!   rejection).

#[cfg(unix)]
use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(unix)]
use ox_acp_client::schema::{
    PermissionOption, PermissionOptionKind, RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, SelectedPermissionOutcome, SessionId, ToolCallId, ToolCallUpdate,
    ToolCallUpdateFields, ToolKind,
};
use ox_core::config::{CandidateConfig, Config, ModelRouteConfig, ProviderConfig};
#[cfg(unix)]
use ox_core::config::{Permission, ToolPermission};
use ox_core::event_bus::EventBus;
use ox_db::Db;
use ox_engine::runner::{Chat, Runner, ToolRegistry};
use ox_llm::chat_completions::router::EndpointRouter;
#[cfg(unix)]
use ox_llm::config::{
    AcpInstructionMode, AcpModelConfig, AcpPermissionMode, AcpProcessMode, AcpProviderConfig,
    AcpTimeoutConfig,
};
use ox_llm::model_catalog::ModelCatalog;
use ox_schema::event::SessionEventData;
use ox_schema::inbox::{Delivery, Item, SyntheticPayload, UserPayload};
#[cfg(unix)]
use ox_schema::inbox::{UNATTENDED_KEY, UNATTENDED_RULES_KEY};
#[cfg(unix)]
use ox_schema::permission::Reply;
use ox_schema::support::{LocationRef, ModelRef, Prompt, Record};
use ox_tools::agent;
use ox_tools::subagent::{SubagentHandle, SubagentSpawner};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

const MODEL_LIST: &str = r#"{"object":"list","data":[{"id":"mock","object":"model","owned_by":"mock","context_length":200000}]}"#;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "ox-{prefix}-{}-{}",
            std::process::id(),
            ox_schema::id::id("tmp")
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        let canonical = path.canonicalize().unwrap_or(path);
        Self { path: canonical }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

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

struct MockLlm {
    base_url: String,
    requests: Arc<Mutex<Vec<Value>>>,
    responses: Arc<Mutex<VecDeque<String>>>,
    gates: Arc<Mutex<VecDeque<Arc<RequestGate>>>>,
    server: JoinHandle<()>,
}

impl Drop for MockLlm {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl MockLlm {
    async fn spawn() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock LLM");
        let addr = listener.local_addr().expect("mock LLM addr");
        let requests: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let responses: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
        let gates: Arc<Mutex<VecDeque<Arc<RequestGate>>>> = Arc::new(Mutex::new(VecDeque::new()));

        let req_log = Arc::clone(&requests);
        let resp_queue = Arc::clone(&responses);
        let gate_queue = Arc::clone(&gates);

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let req_log = Arc::clone(&req_log);
                let resp_queue = Arc::clone(&resp_queue);
                let gate_queue = Arc::clone(&gate_queue);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0_u8; 4096];
                    let body_start = loop {
                        let n = match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let headers = String::from_utf8_lossy(&buf[..body_start]);
                    if headers.starts_with("GET ") {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            MODEL_LIST.len(),
                            MODEL_LIST
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.shutdown().await;
                        return;
                    }
                    let content_length = headers
                        .lines()
                        .find_map(|line| {
                            line.split_once(':').and_then(|(k, v)| {
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                        })
                        .unwrap_or_default();
                    while buf.len() < body_start + content_length {
                        let n = match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let body = &buf[body_start..body_start + content_length];
                    if let Ok(parsed) = serde_json::from_slice::<Value>(body) {
                        req_log.lock().expect("lock requests").push(parsed);
                    }
                    let gate = gate_queue.lock().expect("lock gates").pop_front();
                    if let Some(gate) = gate {
                        gate.entered.notify_waiters();
                        gate.release.notified().await;
                    }
                    let sse = resp_queue
                        .lock()
                        .expect("lock responses")
                        .pop_front()
                        .unwrap_or_else(|| text_sse("ok"));
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        Self {
            base_url: format!("http://{addr}"),
            requests,
            responses,
            gates,
            server,
        }
    }

    fn push_response(&self, sse: String) {
        self.responses
            .lock()
            .expect("lock responses")
            .push_back(sse);
    }

    fn push_gate(&self, gate: Arc<RequestGate>) {
        self.gates.lock().expect("lock gates").push_back(gate);
    }

    fn requests(&self) -> Vec<Value> {
        self.requests.lock().expect("lock requests").clone()
    }
}

fn text_sse(text: &str) -> String {
    let chunk1 = json!({
        "id": "chatcmpl-test",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "mock",
        "choices": [{
            "index": 0,
            "delta": { "role": "assistant", "content": text },
            "finish_reason": Value::Null,
        }]
    });
    let chunk2 = json!({
        "id": "chatcmpl-test",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "mock",
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": "stop",
        }]
    });
    let chunk3 = json!({
        "id": "chatcmpl-test",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "mock",
        "choices": [],
        "usage": {
            "prompt_tokens": 10,
            "completion_tokens": 4,
            "total_tokens": 14,
        }
    });
    format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: {chunk3}\n\ndata: [DONE]\n\n")
}

#[cfg(unix)]
fn tool_call_sse(call_id: &str, tool_name: &str, args: &Value) -> String {
    let args_str = serde_json::to_string(args).expect("serialize tool args");
    let chunk1 = json!({
        "id": "chatcmpl-test",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "mock",
        "choices": [{
            "index": 0,
            "delta": {
                "role": "assistant",
                "tool_calls": [{
                    "index": 0,
                    "id": call_id,
                    "type": "function",
                    "function": {
                        "name": tool_name,
                        "arguments": args_str,
                    }
                }]
            },
            "finish_reason": Value::Null,
        }]
    });
    let chunk2 = json!({
        "id": "chatcmpl-test",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "mock",
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": "tool_calls",
        }]
    });
    let chunk3 = json!({
        "id": "chatcmpl-test",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "mock",
        "choices": [],
        "usage": {
            "prompt_tokens": 10,
            "completion_tokens": 4,
            "total_tokens": 14,
        }
    });
    format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: {chunk3}\n\ndata: [DONE]\n\n")
}

fn advertised_tool_names(request: &Value) -> Vec<String> {
    request
        .get("tools")
        .and_then(Value::as_array)
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| {
                    tool.get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn base_config(base_url: String) -> Config {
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
    config
}

async fn create_session(
    bus: &EventBus,
    session_id: &str,
    directory: &Path,
    parent_id: Option<&str>,
    agent_id: Option<&str>,
    model: Option<ModelRef>,
) -> anyhow::Result<()> {
    bus.publish(SessionEventData::SessionCreated {
        session_id: session_id.to_owned(),
        project_id: "prj-test".to_owned(),
        location: LocationRef {
            directory: directory.display().to_string(),
            workspace_id: None,
        },
        subpath: None,
        parent_id: parent_id.map(str::to_owned),
        slug: session_id.to_owned(),
        title: Some(format!("Title {session_id}")),
        agent: agent_id.map(str::to_owned),
        model,
        metadata: None,
        permissions: None,
        version: "0.0.0".to_owned(),
    })
    .await?;
    Ok(())
}

async fn enqueue_prompt(
    bus: &EventBus,
    session_id: &str,
    inbox_id: &str,
    text: &str,
    delivery: Delivery,
    metadata: Option<Record>,
) -> anyhow::Result<()> {
    bus.publish(SessionEventData::InboxEnqueued {
        session_id: session_id.to_owned(),
        inbox_id: inbox_id.to_owned(),
        item: Item::User {
            payload: UserPayload {
                prompt: Prompt {
                    text: text.to_owned(),
                    files: None,
                    agents: None,
                    skills: None,
                },
                metadata,
            },
            delivery,
        },
    })
    .await?;
    Ok(())
}

async fn inbox_ids(db: &Db, session_id: &str) -> anyhow::Result<Vec<String>> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare("SELECT id FROM session_inbox WHERE session_id = ?1 ORDER BY enqueued_seq")
        .await?;
    let mut rows = stmt.query([session_id]).await?;
    let mut ids = Vec::new();
    while let Some(row) = rows.next().await? {
        ids.push(row.get(0)?);
    }
    Ok(ids)
}

async fn synthetic_messages(db: &Db, session_id: &str) -> anyhow::Result<Vec<Value>> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare("SELECT data FROM session_message WHERE session_id = ?1 AND type = 'synthetic'")
        .await?;
    let mut rows = stmt.query([session_id]).await?;
    let mut messages = Vec::new();
    while let Some(row) = rows.next().await? {
        messages.push(serde_json::from_str(&row.get::<String>(0)?)?);
    }
    Ok(messages)
}

async fn build_runner(
    config: Arc<Config>,
    work_dir: &Path,
    home_dir: &Path,
    db: Db,
    bus: EventBus,
    tools: ToolRegistry,
) -> anyhow::Result<Runner> {
    let chat: Arc<dyn Chat> = Arc::new(EndpointRouter::from_config(&config.llm)?);
    let catalog = ModelCatalog::new(&config.llm);
    catalog.refresh().await?;
    Ok(Runner::new_with_mcp_and_home(
        config,
        work_dir.to_path_buf(),
        db,
        bus,
        chat,
        Arc::new(tools),
        catalog,
        Arc::new(ox_mcp::Hub::empty()),
        home_dir.to_path_buf(),
    ))
}

#[tokio::test]
async fn runner_dispatch_consumes_durable_completion_row_once() -> anyhow::Result<()> {
    let tmp = TempDir::new("completion-wake-retry");
    let work_dir = tmp.path().join("work");
    let home_dir = tmp.path().join("home");
    std::fs::create_dir_all(&work_dir)?;
    std::fs::create_dir_all(&home_dir)?;
    let mock = MockLlm::spawn().await;
    let config = Arc::new(base_config(mock.base_url.clone()));
    let db = Db::open_in_memory().await?;
    let bus = EventBus::new(db.clone());
    let runner = build_runner(
        config,
        &work_dir,
        &home_dir,
        db.clone(),
        bus.clone(),
        ToolRegistry::with_builtins(),
    )
    .await?;
    create_session(&bus, "ses-parent", &work_dir, None, Some("apex"), None).await?;

    let inbox_id = "inb-completion";
    bus.publish(SessionEventData::InboxEnqueued {
        session_id: "ses-parent".to_owned(),
        inbox_id: inbox_id.to_owned(),
        item: Item::Synthetic {
            payload: SyntheticPayload {
                text: "child complete".to_owned(),
                description: Some("child".to_owned()),
                metadata: Some(
                    [
                        ("source".to_owned(), json!("subagent")),
                        ("childID".to_owned(), json!("ses-child")),
                    ]
                    .into_iter()
                    .collect(),
                ),
            },
            delivery: Delivery::Queue,
        },
    })
    .await?;
    assert_eq!(inbox_ids(&db, "ses-parent").await?, vec![inbox_id]);

    runner.dispatch("ses-parent", inbox_id).await?;
    timeout(Duration::from_secs(5), runner.wait_idle("ses-parent")).await?;

    assert!(inbox_ids(&db, "ses-parent").await?.is_empty());
    let synthetic = synthetic_messages(&db, "ses-parent").await?;
    assert_eq!(
        synthetic
            .iter()
            .filter(|message| message.pointer("/metadata/source") == Some(&json!("subagent")))
            .count(),
        1,
        "runner drain must promote exactly one durable completion"
    );

    runner.join().await?;
    Ok(())
}

#[tokio::test]
async fn child_session_with_primary_agent_downgrades_effective_agent_and_tools()
-> anyhow::Result<()> {
    let tmp = TempDir::new("child-agent");
    let work_dir = tmp.path().join("work");
    let home_dir = tmp.path().join("home");
    std::fs::create_dir_all(&work_dir)?;
    std::fs::create_dir_all(&home_dir)?;

    let mock = MockLlm::spawn().await;
    let config = Arc::new(base_config(mock.base_url.clone()));
    let db = Db::open_in_memory().await?;
    let bus = EventBus::new(db.clone());
    let runner = build_runner(
        config,
        &work_dir,
        &home_dir,
        db.clone(),
        bus.clone(),
        ToolRegistry::with_builtins(),
    )
    .await?;

    create_session(&bus, "ses-parent", &work_dir, None, Some("apex"), None).await?;
    create_session(
        &bus,
        "ses-child",
        &work_dir,
        Some("ses-parent"),
        Some("apex"),
        None,
    )
    .await?;

    mock.push_response(text_sse("child turn ok"));
    enqueue_prompt(&bus, "ses-child", "inb-1", "hello", Delivery::Queue, None).await?;
    runner.dispatch("ses-child", "inb-1").await?;
    timeout(Duration::from_secs(5), runner.wait_idle("ses-child")).await?;

    let events = bus.event_log("ses-child", -1, 100).await?;
    let step_agents: Vec<&str> = events
        .iter()
        .filter(|env| env.kind == "session.step.started")
        .filter_map(|env| env.data.get("agent").and_then(Value::as_str))
        .collect();
    assert_eq!(step_agents, vec![agent::subagent_default().id]);

    let turn_requests = mock.requests();
    assert_eq!(turn_requests.len(), 1);
    let turn_tools = advertised_tool_names(&turn_requests[0]);
    assert!(
        !turn_tools.iter().any(|name| name == "question"),
        "downgraded child turn must not advertise primary-only `question`: {turn_tools:?}"
    );
    assert!(
        turn_tools.iter().any(|name| name == "read"),
        "downgraded child turn should still advertise subagent tools: {turn_tools:?}"
    );

    // `generate` uses the same single `resolve_selection` path without a second agent query.
    mock.push_response(text_sse("generate ok"));
    let generated = runner.generate("ses-child", "side question").await?;
    assert_eq!(generated.text, "generate ok");
    let all_requests = mock.requests();
    assert_eq!(all_requests.len(), 2);
    let gen_tools = advertised_tool_names(&all_requests[1]);
    assert!(
        !gen_tools.iter().any(|name| name == "question"),
        "child generate must also use downgraded subagent tools: {gen_tools:?}"
    );

    runner.join().await?;
    Ok(())
}

#[tokio::test]
async fn mid_busy_period_agent_switch_refreshes_effective_agent_and_tools() -> anyhow::Result<()> {
    let tmp = TempDir::new("agent-switch");
    let work_dir = tmp.path().join("work");
    let home_dir = tmp.path().join("home");
    std::fs::create_dir_all(&work_dir)?;
    std::fs::create_dir_all(&home_dir)?;

    let mock = MockLlm::spawn().await;
    let config = Arc::new(base_config(mock.base_url.clone()));
    let db = Db::open_in_memory().await?;
    let bus = EventBus::new(db.clone());
    let runner = build_runner(
        config,
        &work_dir,
        &home_dir,
        db.clone(),
        bus.clone(),
        ToolRegistry::with_builtins(),
    )
    .await?;

    create_session(&bus, "ses-switch", &work_dir, None, Some("apex"), None).await?;

    let gate = RequestGate::new();
    mock.push_gate(Arc::clone(&gate));
    mock.push_response(text_sse("turn 1"));
    mock.push_response(text_sse("turn 2"));

    let entered = gate.entered.notified();
    tokio::pin!(entered);
    entered.as_mut().enable();

    enqueue_prompt(&bus, "ses-switch", "inb-1", "first", Delivery::Queue, None).await?;
    runner.dispatch("ses-switch", "inb-1").await?;
    timeout(Duration::from_secs(5), entered).await?;

    // Switch agent mid-busy-period and queue a second turn before turn 1 ends.
    bus.publish(SessionEventData::SessionAgentSelected {
        session_id: "ses-switch".to_owned(),
        agent: "explore".to_owned(),
        previous: Some("apex".to_owned()),
    })
    .await?;
    enqueue_prompt(&bus, "ses-switch", "inb-2", "second", Delivery::Queue, None).await?;

    gate.release.notify_waiters();
    timeout(Duration::from_secs(5), runner.wait_idle("ses-switch")).await?;

    let events = bus.event_log("ses-switch", -1, 200).await?;
    let step_agents: Vec<&str> = events
        .iter()
        .filter(|env| env.kind == "session.step.started")
        .filter_map(|env| env.data.get("agent").and_then(Value::as_str))
        .collect();
    assert_eq!(step_agents, vec!["apex", "explore"]);

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let turn1_tools = advertised_tool_names(&requests[0]);
    let turn2_tools = advertised_tool_names(&requests[1]);
    assert!(turn1_tools.iter().any(|name| name == "write"));
    assert!(
        !turn2_tools.iter().any(|name| name == "write"),
        "mid-busy-period switch to explore must drop write tool: {turn2_tools:?}"
    );
    assert!(turn2_tools.iter().any(|name| name == "read"));

    runner.join().await?;
    Ok(())
}

#[tokio::test]
async fn wait_idle_and_weak_runner_wait_idle_survive_forget_session_while_active()
-> anyhow::Result<()> {
    let tmp = TempDir::new("wait-idle-forget");
    let work_dir = tmp.path().join("work");
    let home_dir = tmp.path().join("home");
    std::fs::create_dir_all(&work_dir)?;
    std::fs::create_dir_all(&home_dir)?;

    let mock = MockLlm::spawn().await;
    let config = Arc::new(base_config(mock.base_url.clone()));
    let db = Db::open_in_memory().await?;
    let bus = EventBus::new(db.clone());

    let mut tools = ToolRegistry::with_builtins();
    let subagent_handle = Arc::new(SubagentHandle::new(
        db.clone(),
        bus.clone(),
        4,
        Arc::clone(&tools.jobs),
    ));
    tools.subagent_handle = Some(Arc::clone(&subagent_handle));

    let runner = build_runner(config, &work_dir, &home_dir, db.clone(), bus.clone(), tools).await?;

    // Part A: `Runner::wait_idle` and `<Runner as SubagentSpawner>::wait_idle`.
    create_session(&bus, "ses-active", &work_dir, None, Some("apex"), None).await?;
    let gate_a = RequestGate::new();
    mock.push_gate(Arc::clone(&gate_a));
    mock.push_response(text_sse("done-a"));

    let entered_a = gate_a.entered.notified();
    tokio::pin!(entered_a);
    entered_a.as_mut().enable();

    enqueue_prompt(&bus, "ses-active", "inb-a", "hold", Delivery::Queue, None).await?;
    runner.dispatch("ses-active", "inb-a").await?;
    timeout(Duration::from_secs(5), entered_a).await?;

    let mut direct_wait = std::pin::pin!(runner.wait_idle("ses-active"));
    let mut spawner_wait = <Runner as SubagentSpawner>::wait_idle(&runner, "ses-active");

    // Forgetting the session removes the DashMap entry and notifies waiters;
    // both waits must re-check their captured handle and keep waiting.
    runner.forget_session("ses-active");

    assert!(
        timeout(Duration::from_millis(80), &mut direct_wait)
            .await
            .is_err(),
        "Runner::wait_idle returned early after forget_session on an active run"
    );
    assert!(
        timeout(Duration::from_millis(80), &mut spawner_wait)
            .await
            .is_err(),
        "SubagentSpawner::wait_idle returned early after forget_session on an active run"
    );

    gate_a.release.notify_waiters();
    timeout(Duration::from_secs(5), direct_wait).await?;
    timeout(Duration::from_secs(5), spawner_wait).await?;

    // Part B: `WeakRunner::wait_idle` exercised through `SubagentHandle::run_child`.
    let gate_b = RequestGate::new();
    mock.push_gate(Arc::clone(&gate_b));
    mock.push_response(text_sse("done-child"));

    let entered_b = gate_b.entered.notified();
    tokio::pin!(entered_b);
    entered_b.as_mut().enable();

    let cancel = CancellationToken::new();
    let mut child_fut = std::pin::pin!(subagent_handle.run_child(
        "ses-active",
        agent::subagent_default(),
        "child task",
        "say hi",
        &cancel,
    ));

    // Drive `child_fut` until the child turn hits our mock LLM gate.
    let child_entered = tokio::select! {
        result = &mut child_fut => {
            panic!("run_child finished before LLM gate was released: {result:?}");
        }
        () = entered_b => true,
    };
    assert!(child_entered);

    let child_id: String = {
        let conn = db.acquire().await?;
        let mut stmt = conn
            .prepare("SELECT id FROM session_v2 WHERE parent_id = ?1 LIMIT 1")
            .await?;
        ox_db::optional(&mut stmt, ["ses-active"])
            .await?
            .expect("child session row")
            .get(0)?
    };

    runner.forget_session(&child_id);
    assert!(
        timeout(Duration::from_millis(80), &mut child_fut)
            .await
            .is_err(),
        "WeakRunner::wait_idle returned early after forget_session on an active child"
    );

    gate_b.release.notify_waiters();
    let child_reply = timeout(Duration::from_secs(5), child_fut)
        .await?
        .map_err(|err| anyhow::anyhow!(err))?;
    assert_eq!(child_reply, "done-child");

    runner.join().await?;
    Ok(())
}

#[cfg(unix)]
fn acp_permission_script() -> String {
    r#"
extract_id() {
  prefix=${1%%\"params\"*}
  id=$(printf '%s' "$prefix" | sed -n 's/.*"id":\("[^"]*"\).*/\1/p')
  if [ -z "$id" ]; then
    id=$(printf '%s' "$prefix" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  fi
  printf '%s' "$id"
}
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      id=$(extract_id "$line")
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{}}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      id=$(extract_id "$line")
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"remote-1"}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*)
      id=$(extract_id "$line")
      printf '{"jsonrpc":"2.0","id":99,"method":"session/request_permission","params":%s}\n' "$OX_TEST_PERM_PARAMS"
      while IFS= read -r perm_resp; do
        case "$perm_resp" in
          *'"id":99'*)
            printf '%s\n' "$perm_resp" > "$OX_TEST_OUT_FILE"
            break
            ;;
        esac
      done
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      ;;
  esac
done
"#
    .to_owned()
}

#[cfg(unix)]
fn acp_permission_request(
    tool_name: &str,
    kind: ToolKind,
    raw_input: Value,
) -> RequestPermissionRequest {
    let mut fields = ToolCallUpdateFields::new()
        .title(format!("Invoke {tool_name}"))
        .kind(kind)
        .raw_input(raw_input);
    fields.name = Some(tool_name.to_owned());
    RequestPermissionRequest::new(
        SessionId::new("remote-1"),
        ToolCallUpdate::new(ToolCallId::new("acp-call-1"), fields),
        vec![
            PermissionOption::new("allow-once", "Allow Once", PermissionOptionKind::AllowOnce),
            PermissionOption::new(
                "allow-always",
                "Allow Always",
                PermissionOptionKind::AllowAlways,
            ),
            PermissionOption::new("reject-once", "Reject", PermissionOptionKind::RejectOnce),
        ],
    )
}

#[cfg(unix)]
fn read_acp_permission_outcome(out_file: &Path) -> anyhow::Result<RequestPermissionOutcome> {
    let raw = std::fs::read_to_string(out_file)?;
    let envelope: Value = serde_json::from_str(raw.trim())?;
    let response: RequestPermissionResponse =
        serde_json::from_value(envelope.get("result").cloned().unwrap_or(Value::Null))?;
    Ok(response.outcome)
}

#[cfg(unix)]
struct PermCaseOpts {
    unattended: bool,
    auto_reply_once: bool,
}

#[cfg(unix)]
async fn run_acp_permission_case(
    work_dir: &Path,
    home_dir: &Path,
    mock_base_url: String,
    perm_req: RequestPermissionRequest,
    opts: PermCaseOpts,
    configure_permissions: impl FnOnce(&mut Config),
) -> anyhow::Result<(RequestPermissionOutcome, usize)> {
    let out_file = work_dir.join(format!("{}.json", ox_schema::id::id("acp")));
    let mut env = BTreeMap::new();
    env.insert(
        "OX_TEST_PERM_PARAMS".to_owned(),
        serde_json::to_string(&perm_req)?,
    );
    env.insert(
        "OX_TEST_OUT_FILE".to_owned(),
        out_file.display().to_string(),
    );

    let mut config = base_config(mock_base_url);
    config.permissions.default = Permission::Allow;
    configure_permissions(&mut config);
    config.llm.acp_providers.insert(
        "acp-mock".to_owned(),
        AcpProviderConfig {
            command: vec![
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                acp_permission_script(),
            ],
            cwd: None,
            environment: env,
            process_mode: AcpProcessMode::PerSession,
            permission_mode: AcpPermissionMode::Bridge,
            probe_models: false,
            forward_mcp: false,
            inject_instructions: AcpInstructionMode::None,
            system_prompt: None,
            instruction_files: Vec::new(),
            timeout: AcpTimeoutConfig::default(),
            models: vec![AcpModelConfig {
                id: "default".to_owned(),
                name: None,
                reasoning: Vec::new(),
                context: None,
            }],
        },
    );
    let config = Arc::new(config);
    let db = Db::open_in_memory().await?;
    let bus = EventBus::new(db.clone());
    let runner = build_runner(
        config,
        work_dir,
        home_dir,
        db.clone(),
        bus.clone(),
        ToolRegistry::with_builtins(),
    )
    .await?;

    let session_id = "ses-acp-perm";
    create_session(
        &bus,
        session_id,
        work_dir,
        None,
        Some("apex"),
        Some(ModelRef {
            id: "default".to_owned(),
            provider_id: "acp-mock".to_owned(),
            variant: None,
        }),
    )
    .await?;

    let metadata = opts.unattended.then(|| {
        let mut map = Record::new();
        map.insert(UNATTENDED_KEY.to_owned(), json!(true));
        map.insert(UNATTENDED_RULES_KEY.to_owned(), json!([]));
        map
    });
    enqueue_prompt(&bus, session_id, "inb-acp", "go", Delivery::Queue, metadata).await?;
    runner.dispatch(session_id, "inb-acp").await?;

    let mut asked_count = 0usize;
    if opts.auto_reply_once {
        let permissions = runner.permission_service();
        let req = timeout(Duration::from_secs(5), async {
            loop {
                if let Some(req) = permissions
                    .pending()
                    .into_iter()
                    .find(|p| p.session_id == session_id)
                {
                    return req;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        asked_count += 1;
        permissions
            .reply(session_id, &req.id, Reply::Once, None)
            .await?;
    }

    timeout(Duration::from_secs(10), runner.wait_idle(session_id)).await?;
    asked_count += runner.permission_service().pending().len();
    let outcome = read_acp_permission_outcome(&out_file)?;
    runner.join().await?;
    Ok((outcome, asked_count))
}

#[cfg(unix)]
async fn run_builtin_permission_case(
    work_dir: &Path,
    home_dir: &Path,
    tool_name: &str,
    tool_args: Value,
    opts: PermCaseOpts,
    configure_permissions: impl FnOnce(&mut Config),
) -> anyhow::Result<(bool, Option<String>, usize)> {
    let mock = MockLlm::spawn().await;
    let mut config = base_config(mock.base_url.clone());
    config.permissions.default = Permission::Allow;
    configure_permissions(&mut config);
    let config = Arc::new(config);

    let db = Db::open_in_memory().await?;
    let bus = EventBus::new(db.clone());
    let runner = build_runner(
        config,
        work_dir,
        home_dir,
        db.clone(),
        bus.clone(),
        ToolRegistry::with_builtins(),
    )
    .await?;

    let session_id = "ses-builtin-perm";
    create_session(&bus, session_id, work_dir, None, Some("apex"), None).await?;

    mock.push_response(tool_call_sse("call-1", tool_name, &tool_args));
    mock.push_response(text_sse("done"));

    let metadata = opts.unattended.then(|| {
        let mut map = Record::new();
        map.insert(UNATTENDED_KEY.to_owned(), json!(true));
        map.insert(UNATTENDED_RULES_KEY.to_owned(), json!([]));
        map
    });
    enqueue_prompt(
        &bus,
        session_id,
        "inb-1",
        "run tool",
        Delivery::Queue,
        metadata,
    )
    .await?;
    runner.dispatch(session_id, "inb-1").await?;

    let mut asked_count = 0usize;
    if opts.auto_reply_once {
        let permissions = runner.permission_service();
        let req = timeout(Duration::from_secs(5), async {
            loop {
                if let Some(req) = permissions
                    .pending()
                    .into_iter()
                    .find(|p| p.session_id == session_id)
                {
                    return req;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        asked_count += 1;
        permissions
            .reply(session_id, &req.id, Reply::Once, None)
            .await?;
    }

    timeout(Duration::from_secs(5), runner.wait_idle(session_id)).await?;
    asked_count += runner.permission_service().pending().len();

    let events = bus.event_log(session_id, -1, 200).await?;
    let succeeded = events.iter().any(|env| env.kind == "session.tool.success");
    let denial_message = events
        .iter()
        .find(|env| env.kind == "session.tool.failed")
        .and_then(|env| {
            env.data
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        });

    runner.join().await?;
    Ok((succeeded, denial_message, asked_count))
}

#[cfg(unix)]
#[tokio::test]
async fn permission_gate_authorize_and_authorize_external_share_floor_and_unattended_semantics()
-> anyhow::Result<()> {
    let tmp = TempDir::new("perm-core");
    let work_dir = tmp.path().join("work");
    let home_dir = tmp.path().join("home");
    std::fs::create_dir_all(&work_dir)?;
    std::fs::create_dir_all(&home_dir)?;
    let acp_catalog_mock = MockLlm::spawn().await;

    let allow_once =
        RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new("allow-once"));
    let reject_once =
        RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new("reject-once"));

    // 1a. `floor_key` = `tool` vs `action`: `[permissions.tools.write] = "deny"` blocks built-in
    // `write` (floor_key = "write") but does NOT block external ACP `edit` named "write"
    // (floor_key = "edit").
    let (builtin_ok, builtin_err, _) = run_builtin_permission_case(
        &work_dir,
        &home_dir,
        "write",
        json!({ "path": "a.txt", "content": "hello" }),
        PermCaseOpts {
            unattended: false,
            auto_reply_once: false,
        },
        |cfg| {
            cfg.permissions
                .tools
                .insert("write".to_owned(), ToolPermission::Policy(Permission::Deny));
        },
    )
    .await?;
    assert!(!builtin_ok);
    assert!(
        builtin_err
            .as_deref()
            .is_some_and(|msg| msg.contains("denied by the permissions configuration")),
        "expected tool floor deny for built-in write, got: {builtin_err:?}"
    );

    let (acp_outcome, _) = run_acp_permission_case(
        &work_dir,
        &home_dir,
        acp_catalog_mock.base_url.clone(),
        acp_permission_request("write", ToolKind::Edit, json!({ "path": "a.txt" })),
        PermCaseOpts {
            unattended: false,
            auto_reply_once: false,
        },
        |cfg| {
            cfg.permissions
                .tools
                .insert("write".to_owned(), ToolPermission::Policy(Permission::Deny));
        },
    )
    .await?;
    assert_eq!(acp_outcome, allow_once);

    // 1b. Conversely, `[permissions.tools.edit] = "deny"` blocks external ACP `edit` named
    // "write" (floor_key = "edit") but does NOT block built-in `write` (floor_key = "write").
    let (builtin_ok, builtin_err, _) = run_builtin_permission_case(
        &work_dir,
        &home_dir,
        "write",
        json!({ "path": "b.txt", "content": "allowed" }),
        PermCaseOpts {
            unattended: false,
            auto_reply_once: false,
        },
        |cfg| {
            cfg.permissions
                .tools
                .insert("edit".to_owned(), ToolPermission::Policy(Permission::Deny));
        },
    )
    .await?;
    assert!(builtin_ok, "built-in write should pass: {builtin_err:?}");

    let (acp_outcome, _) = run_acp_permission_case(
        &work_dir,
        &home_dir,
        acp_catalog_mock.base_url.clone(),
        acp_permission_request("write", ToolKind::Edit, json!({ "path": "b.txt" })),
        PermCaseOpts {
            unattended: false,
            auto_reply_once: false,
        },
        |cfg| {
            cfg.permissions
                .tools
                .insert("edit".to_owned(), ToolPermission::Policy(Permission::Deny));
        },
    )
    .await?;
    assert_eq!(acp_outcome, reject_once);

    // 2a. `Permission::Ask` floor upgrades `Allow` -> `Ask` identically on both paths; replying
    // `Once` settles both as allowed.
    let (builtin_ok, builtin_err, builtin_asked) = run_builtin_permission_case(
        &work_dir,
        &home_dir,
        "shell",
        json!({ "command": "true" }),
        PermCaseOpts {
            unattended: false,
            auto_reply_once: true,
        },
        |cfg| {
            cfg.permissions
                .tools
                .insert("shell".to_owned(), ToolPermission::Policy(Permission::Ask));
        },
    )
    .await?;
    assert!(
        builtin_ok,
        "built-in shell should pass after reply: {builtin_err:?}"
    );
    assert_eq!(builtin_asked, 1);

    let (acp_outcome, acp_asked) = run_acp_permission_case(
        &work_dir,
        &home_dir,
        acp_catalog_mock.base_url.clone(),
        acp_permission_request("shell", ToolKind::Execute, json!({ "command": "true" })),
        PermCaseOpts {
            unattended: false,
            auto_reply_once: true,
        },
        |cfg| {
            cfg.permissions
                .tools
                .insert("shell".to_owned(), ToolPermission::Policy(Permission::Ask));
        },
    )
    .await?;
    assert_eq!(acp_outcome, allow_once);
    assert_eq!(acp_asked, 1);

    // 2b. Unattended run rejects `Ask` floor immediately on BOTH paths without creating any
    // pending request.
    let (builtin_ok, builtin_err, builtin_asked) = run_builtin_permission_case(
        &work_dir,
        &home_dir,
        "shell",
        json!({ "command": "true" }),
        PermCaseOpts {
            unattended: true,
            auto_reply_once: false,
        },
        |cfg| {
            cfg.permissions
                .tools
                .insert("shell".to_owned(), ToolPermission::Policy(Permission::Ask));
        },
    )
    .await?;
    assert!(!builtin_ok);
    assert_eq!(builtin_asked, 0);
    assert!(
        builtin_err
            .as_deref()
            .is_some_and(|msg| msg.contains("unattended")),
        "expected unattended denial for built-in shell, got: {builtin_err:?}"
    );

    let (acp_outcome, acp_asked) = run_acp_permission_case(
        &work_dir,
        &home_dir,
        acp_catalog_mock.base_url.clone(),
        acp_permission_request("shell", ToolKind::Execute, json!({ "command": "true" })),
        PermCaseOpts {
            unattended: true,
            auto_reply_once: false,
        },
        |cfg| {
            cfg.permissions
                .tools
                .insert("shell".to_owned(), ToolPermission::Policy(Permission::Ask));
        },
    )
    .await?;
    assert_eq!(acp_outcome, reject_once);
    assert_eq!(acp_asked, 0);

    Ok(())
}
