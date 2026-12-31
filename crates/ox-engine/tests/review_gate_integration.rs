//! End-to-end integration tests for the synchronous `review_gate` wired into
//! `Runner` / `drain`:
//! - Completed `APPROVED` review locks `ScopeGate` AND runs the parent turn
//!   (never swallowed as `DrainOutcome::Complete`), denying post-approval edits.
//! - Completed `DESIGN_GAP` review locks `ScopeGate` AND runs the parent turn
//!   without any blocking modal, denying writes until a `Primary` user turn
//!   resets the gate.
//! - Multi-steer L2 review batch (`IN_SCOPE_DEFECT` + `APPROVED`) delivered in
//!   one `promote` pass observes both notices and keeps `ScopeGate` open for
//!   the fix, then closes after a post-write re-review `APPROVED`.
//! - Mid-turn steer (`deliver_pending_steers`) observes a `DESIGN_GAP` notice
//!   before step 2 and blocks step 2's `write` tool call.
//! - `Runner::forget_session` cleans up per-session `ScopeGate` state.

use std::collections::VecDeque;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ox_core::config::{CandidateConfig, Config, ModelRouteConfig, ProviderConfig};
use ox_core::event_bus::EventBus;
use ox_db::Db;
use ox_engine::runner::{Chat, Runner, Tool, ToolContext, ToolOutput, ToolRegistry};
use ox_llm::chat_completions::router::EndpointRouter;
use ox_llm::model_catalog::ModelCatalog;
use ox_schema::event::SessionEventData;
use ox_schema::inbox::{Delivery, Item, SyntheticPayload, UserPayload};
use ox_schema::support::{LocationRef, Prompt, Record};
use ox_schema::wire::ToolDef;
use ox_tools::agent::{REVIEW_AGENT, RUST_EXPERT_AGENT};
use ox_tools::review::{ReviewClassification, ReviewReport, ReviewVerdict};
use ox_tools::scope::{ScopeStatus, WriteBlockReason};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::timeout;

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

struct BarrierGate {
    entered: Notify,
    release: Notify,
}

impl BarrierGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: Notify::new(),
            release: Notify::new(),
        })
    }
}

/// Test tool that pauses step 1 while the test enqueues a mid-turn steer.
struct BarrierTool {
    gate: Arc<BarrierGate>,
}

impl Tool for BarrierTool {
    fn name(&self) -> &str {
        "barrier"
    }

    fn definition(&self) -> ToolDef {
        ToolDef::function(
            "barrier",
            "Synchronization barrier for integration tests.",
            json!({
                "type": "object",
                "properties": {},
                "required": [],
            }),
        )
    }

    fn execute(
        &self,
        _ctx: ToolContext,
        _input: Value,
    ) -> Pin<Box<dyn Future<Output = ToolOutput> + Send + '_>> {
        let gate = Arc::clone(&self.gate);
        Box::pin(async move {
            let released = gate.release.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            gate.entered.notify_waiters();
            released.await;
            ToolOutput {
                content: json!("barrier released"),
                error: None,
                metadata: None,
                attachments: None,
            }
        })
    }
}

struct MockLlm {
    base_url: String,
    requests: Arc<Mutex<Vec<Value>>>,
    responses: Arc<Mutex<VecDeque<String>>>,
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

        let req_log = Arc::clone(&requests);
        let resp_queue = Arc::clone(&responses);

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let req_log = Arc::clone(&req_log);
                let resp_queue = Arc::clone(&resp_queue);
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
            server,
        }
    }

    fn push_response(&self, sse: String) {
        self.responses
            .lock()
            .expect("lock responses")
            .push_back(sse);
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
        model: None,
        metadata: None,
        permissions: None,
        version: "0.0.0".to_owned(),
    })
    .await?;
    Ok(())
}

async fn enqueue_user(
    bus: &EventBus,
    session_id: &str,
    inbox_id: &str,
    text: &str,
    delivery: Delivery,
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
                metadata: None,
            },
            delivery,
        },
    })
    .await?;
    Ok(())
}

async fn enqueue_review_notice(
    bus: &EventBus,
    session_id: &str,
    inbox_id: &str,
    agent: &str,
    child_id: &str,
    report: &ReviewReport,
    delivery: Delivery,
) -> anyhow::Result<()> {
    let mut entries: Vec<(&'static str, Value)> = vec![
        ("source", json!("subagent")),
        ("state", json!("completed")),
        ("agent", json!(agent)),
        ("childID", json!(child_id)),
    ];
    report.write_metadata(&mut entries);
    let metadata: Record = entries
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
    bus.publish(SessionEventData::InboxEnqueued {
        session_id: session_id.to_owned(),
        inbox_id: inbox_id.to_owned(),
        item: Item::Synthetic {
            payload: SyntheticPayload {
                text: format!("<subagent id=\"{child_id}\" state=\"completed\">review</subagent>"),
                description: Some(format!("Subagent {child_id} completed")),
                metadata: Some(metadata),
            },
            delivery,
        },
    })
    .await?;
    Ok(())
}

async fn build_runner(
    config: Arc<Config>,
    work_dir: &Path,
    home_dir: &Path,
    db: Db,
    bus: EventBus,
    tools: Arc<ToolRegistry>,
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
        tools,
        catalog,
        Arc::new(ox_mcp::Hub::empty()),
        home_dir.to_path_buf(),
    ))
}

async fn tool_failures(bus: &EventBus, session_id: &str) -> anyhow::Result<Vec<(String, String)>> {
    let events = bus.event_log(session_id, -1, 200).await?;
    let mut out = Vec::new();
    for env in events {
        if env.kind == "session.tool.failed" {
            let id = env
                .data
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let message = env
                .data
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            out.push((id, message));
        }
    }
    Ok(out)
}

async fn tool_successes(bus: &EventBus, session_id: &str) -> anyhow::Result<Vec<String>> {
    let events = bus.event_log(session_id, -1, 200).await?;
    Ok(events
        .into_iter()
        .filter(|env| env.kind == "session.tool.success")
        .filter_map(|env| {
            env.data
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect())
}

#[tokio::test]
async fn approved_review_runs_parent_turn_and_denies_post_approval_edit() -> anyhow::Result<()> {
    let tmp = TempDir::new("review-approved");
    let work_dir = tmp.path().join("work");
    let home_dir = tmp.path().join("home");
    std::fs::create_dir_all(&work_dir)?;
    std::fs::create_dir_all(&home_dir)?;
    let target = work_dir.join("note.txt");
    std::fs::write(&target, "original\n")?;

    let mock = MockLlm::spawn().await;
    let config = Arc::new(base_config(mock.base_url.clone()));
    let db = Db::open_in_memory().await?;
    let bus = EventBus::new(db.clone());
    let tools = Arc::new(ToolRegistry::with_builtins());
    let runner = build_runner(
        config,
        &work_dir,
        &home_dir,
        db,
        bus.clone(),
        Arc::clone(&tools),
    )
    .await?;
    create_session(&bus, "ses-parent", &work_dir, None, Some("apex")).await?;

    // Parent attempts an edit after APPROVED review, then finishes with text.
    mock.push_response(tool_call_sse(
        "call-edit-approved",
        "edit",
        &json!({
            "path": "note.txt",
            "oldString": "original",
            "newString": "tampered",
        }),
    ));
    mock.push_response(text_sse("Review approved; stopping without edits."));

    let approved = ReviewReport {
        verdict: ReviewVerdict::Approved,
        classifications: vec![],
    };
    enqueue_review_notice(
        &bus,
        "ses-parent",
        "inb-approved",
        REVIEW_AGENT,
        "ses-rev-1",
        &approved,
        Delivery::Queue,
    )
    .await?;

    runner.dispatch("ses-parent", "inb-approved").await?;
    timeout(Duration::from_secs(5), runner.wait_idle("ses-parent")).await?;

    assert_eq!(
        tools.scope_status_for("ses-parent"),
        ScopeStatus::Blocked(WriteBlockReason::ReviewApproved),
        "APPROVED review must lock ScopeGate"
    );
    assert_eq!(
        mock.requests().len(),
        2,
        "APPROVED review must run the parent turn instead of swallowing the notice"
    );
    let failures = tool_failures(&bus, "ses-parent").await?;
    assert_eq!(
        failures.len(),
        1,
        "expected denied edit failure: {failures:?}"
    );
    assert_eq!(failures[0].0, "call-edit-approved");
    assert!(
        failures[0].1.contains("Write denied by ScopeGate")
            && failures[0].1.contains("review approved"),
        "unexpected edit denial message: {}",
        failures[0].1
    );
    assert_eq!(
        std::fs::read_to_string(&target)?,
        "original\n",
        "blocked edit must not modify the workspace file"
    );

    runner.join().await?;
    Ok(())
}

#[tokio::test]
async fn design_gap_blocks_without_modal_and_primary_user_turn_reopens_writes() -> anyhow::Result<()>
{
    let tmp = TempDir::new("review-design-gap");
    let work_dir = tmp.path().join("work");
    let home_dir = tmp.path().join("home");
    std::fs::create_dir_all(&work_dir)?;
    std::fs::create_dir_all(&home_dir)?;

    let mock = MockLlm::spawn().await;
    let config = Arc::new(base_config(mock.base_url.clone()));
    let db = Db::open_in_memory().await?;
    let bus = EventBus::new(db.clone());
    let tools = Arc::new(ToolRegistry::with_builtins());
    let runner = build_runner(
        config,
        &work_dir,
        &home_dir,
        db,
        bus.clone(),
        Arc::clone(&tools),
    )
    .await?;
    create_session(&bus, "ses-parent", &work_dir, None, Some("apex")).await?;

    // Turn 1: DESIGN_GAP notice locks writes and runs parent turn (no hanging form).
    mock.push_response(tool_call_sse(
        "call-write-blocked",
        "write",
        &json!({
            "path": "gap.txt",
            "content": "should not be written",
        }),
    ));
    mock.push_response(text_sse("Reporting DESIGN_GAP to user."));

    let gap = ReviewReport {
        verdict: ReviewVerdict::NeedsFix,
        classifications: vec![ReviewClassification::DesignGap],
    };
    enqueue_review_notice(
        &bus,
        "ses-parent",
        "inb-gap",
        REVIEW_AGENT,
        "ses-rev-gap",
        &gap,
        Delivery::Steer,
    )
    .await?;

    runner.dispatch("ses-parent", "inb-gap").await?;
    timeout(Duration::from_secs(5), runner.wait_idle("ses-parent")).await?;

    assert_eq!(
        tools.scope_status_for("ses-parent"),
        ScopeStatus::Blocked(WriteBlockReason::DesignGap),
        "DESIGN_GAP review must lock ScopeGate"
    );
    assert_eq!(
        mock.requests().len(),
        2,
        "DESIGN_GAP notice must run the parent turn instead of hanging on a modal"
    );
    let failures = tool_failures(&bus, "ses-parent").await?;
    assert_eq!(failures.len(), 1, "expected blocked write: {failures:?}");
    assert_eq!(failures[0].0, "call-write-blocked");
    assert!(
        failures[0].1.contains("Write denied by ScopeGate") && failures[0].1.contains("DESIGN_GAP"),
        "unexpected DESIGN_GAP denial message: {}",
        failures[0].1
    );
    assert!(
        !work_dir.join("gap.txt").exists(),
        "blocked write must not create gap.txt"
    );

    // Turn 2: Primary user message reopens ScopeGate and write succeeds.
    mock.push_response(tool_call_sse(
        "call-write-allowed",
        "write",
        &json!({
            "path": "gap.txt",
            "content": "approved by user",
        }),
    ));
    mock.push_response(text_sse("Written after user decision."));

    enqueue_user(
        &bus,
        "ses-parent",
        "inb-user-reopen",
        "Approve option A and write gap.txt",
        Delivery::Queue,
    )
    .await?;
    runner.dispatch("ses-parent", "inb-user-reopen").await?;
    timeout(Duration::from_secs(5), runner.wait_idle("ses-parent")).await?;

    assert_eq!(
        tools.scope_status_for("ses-parent"),
        ScopeStatus::Open,
        "Primary user turn must reset ScopeGate to Open"
    );
    let successes = tool_successes(&bus, "ses-parent").await?;
    assert!(
        successes.iter().any(|id| id == "call-write-allowed"),
        "write after Primary user reset must succeed: {successes:?}"
    );
    assert_eq!(
        std::fs::read_to_string(work_dir.join("gap.txt"))?,
        "approved by user"
    );

    runner.join().await?;
    Ok(())
}

#[tokio::test]
async fn multi_steer_l2_review_batch_keeps_gate_open_for_defect_fix_then_closes_on_rereview()
-> anyhow::Result<()> {
    let tmp = TempDir::new("review-multi-steer");
    let work_dir = tmp.path().join("work");
    let home_dir = tmp.path().join("home");
    std::fs::create_dir_all(&work_dir)?;
    std::fs::create_dir_all(&home_dir)?;

    let mock = MockLlm::spawn().await;
    let config = Arc::new(base_config(mock.base_url.clone()));
    let db = Db::open_in_memory().await?;
    let bus = EventBus::new(db.clone());
    let tools = Arc::new(ToolRegistry::with_builtins());
    let runner = build_runner(
        config,
        &work_dir,
        &home_dir,
        db,
        bus.clone(),
        Arc::clone(&tools),
    )
    .await?;
    create_session(&bus, "ses-parent", &work_dir, None, Some("apex")).await?;

    // Register both parallel L2 reviewers at the same write generation.
    tools.record_review_started("ses-parent", "ses-rev-1");
    tools.record_review_started("ses-parent", "ses-rev-2");

    let defect = ReviewReport {
        verdict: ReviewVerdict::NeedsFix,
        classifications: vec![ReviewClassification::InScopeDefect],
    };
    let approved = ReviewReport {
        verdict: ReviewVerdict::Approved,
        classifications: vec![],
    };

    // Enqueue both steers before a single dispatch so promote delivers both in one batch.
    enqueue_review_notice(
        &bus,
        "ses-parent",
        "inb-steer-1",
        REVIEW_AGENT,
        "ses-rev-1",
        &defect,
        Delivery::Steer,
    )
    .await?;
    enqueue_review_notice(
        &bus,
        "ses-parent",
        "inb-steer-2",
        RUST_EXPERT_AGENT,
        "ses-rev-2",
        &approved,
        Delivery::Steer,
    )
    .await?;

    mock.push_response(tool_call_sse(
        "call-fix-write",
        "write",
        &json!({
            "path": "fix.txt",
            "content": "minimal defect fix",
        }),
    ));
    mock.push_response(text_sse("Applied fix for IN_SCOPE_DEFECT."));

    runner.dispatch("ses-parent", "inb-steer-1").await?;
    timeout(Duration::from_secs(5), runner.wait_idle("ses-parent")).await?;

    assert_eq!(
        tools.scope_status_for("ses-parent"),
        ScopeStatus::Open,
        "multi-steer batch with IN_SCOPE_DEFECT + same-generation APPROVED must stay Open"
    );
    let successes = tool_successes(&bus, "ses-parent").await?;
    assert!(
        successes.iter().any(|id| id == "call-fix-write"),
        "fix write must succeed while IN_SCOPE_DEFECT is unresolved: {successes:?}"
    );
    assert_eq!(
        std::fs::read_to_string(work_dir.join("fix.txt"))?,
        "minimal defect fix"
    );

    // Post-write re-review started after fix.txt was written clears the defect and closes writes.
    tools.record_review_started("ses-parent", "ses-rev-3");
    mock.push_response(text_sse("Re-review approved."));
    enqueue_review_notice(
        &bus,
        "ses-parent",
        "inb-rereview",
        REVIEW_AGENT,
        "ses-rev-3",
        &approved,
        Delivery::Steer,
    )
    .await?;
    runner.dispatch("ses-parent", "inb-rereview").await?;
    timeout(Duration::from_secs(5), runner.wait_idle("ses-parent")).await?;

    assert_eq!(
        tools.scope_status_for("ses-parent"),
        ScopeStatus::Blocked(WriteBlockReason::ReviewApproved),
        "post-write APPROVED re-review must close ScopeGate"
    );

    runner.join().await?;
    Ok(())
}

#[tokio::test]
async fn mid_turn_steer_observes_design_gap_before_next_step_write() -> anyhow::Result<()> {
    let tmp = TempDir::new("review-mid-turn-steer");
    let work_dir = tmp.path().join("work");
    let home_dir = tmp.path().join("home");
    std::fs::create_dir_all(&work_dir)?;
    std::fs::create_dir_all(&home_dir)?;

    let mock = MockLlm::spawn().await;
    let config = Arc::new(base_config(mock.base_url.clone()));
    let db = Db::open_in_memory().await?;
    let bus = EventBus::new(db.clone());

    let gate = BarrierGate::new();
    let mut registry = ToolRegistry::with_builtins();
    registry.register(Arc::new(BarrierTool {
        gate: Arc::clone(&gate),
    }))?;
    let tools = Arc::new(registry);

    let runner = build_runner(
        config,
        &work_dir,
        &home_dir,
        db,
        bus.clone(),
        Arc::clone(&tools),
    )
    .await?;
    create_session(&bus, "ses-parent", &work_dir, None, Some("apex")).await?;

    // Step 1 pauses inside `barrier`; step 2 tries to write after the mid-turn steer lands.
    mock.push_response(tool_call_sse("call-barrier", "barrier", &json!({})));
    mock.push_response(tool_call_sse(
        "call-step2-write",
        "write",
        &json!({
            "path": "midturn.txt",
            "content": "must be denied",
        }),
    ));
    mock.push_response(text_sse("Stopped after mid-turn DESIGN_GAP."));

    let entered = gate.entered.notified();
    tokio::pin!(entered);
    entered.as_mut().enable();

    enqueue_user(
        &bus,
        "ses-parent",
        "inb-start",
        "run barrier then write",
        Delivery::Queue,
    )
    .await?;
    runner.dispatch("ses-parent", "inb-start").await?;
    timeout(Duration::from_secs(5), entered).await?;

    // Enqueue a DESIGN_GAP review steer while step 1 is still executing.
    let gap = ReviewReport {
        verdict: ReviewVerdict::NeedsFix,
        classifications: vec![ReviewClassification::DesignGap],
    };
    enqueue_review_notice(
        &bus,
        "ses-parent",
        "inb-mid-gap",
        REVIEW_AGENT,
        "ses-rev-mid",
        &gap,
        Delivery::Steer,
    )
    .await?;

    // Release step 1 so `deliver_pending_steers` runs before step 2.
    gate.release.notify_waiters();
    timeout(Duration::from_secs(5), runner.wait_idle("ses-parent")).await?;

    assert_eq!(
        tools.scope_status_for("ses-parent"),
        ScopeStatus::Blocked(WriteBlockReason::DesignGap),
        "mid-turn steer must update ScopeGate before step 2"
    );
    let failures = tool_failures(&bus, "ses-parent").await?;
    assert_eq!(
        failures.len(),
        1,
        "expected step 2 write failure: {failures:?}"
    );
    assert_eq!(failures[0].0, "call-step2-write");
    assert!(
        failures[0].1.contains("Write denied by ScopeGate") && failures[0].1.contains("DESIGN_GAP"),
        "unexpected mid-turn denial message: {}",
        failures[0].1
    );
    assert!(
        !work_dir.join("midturn.txt").exists(),
        "mid-turn blocked write must not create midturn.txt"
    );

    runner.join().await?;
    Ok(())
}

#[tokio::test]
async fn forget_session_clears_scope_gate_state() -> anyhow::Result<()> {
    let tmp = TempDir::new("review-forget");
    let work_dir = tmp.path().join("work");
    let home_dir = tmp.path().join("home");
    std::fs::create_dir_all(&work_dir)?;
    std::fs::create_dir_all(&home_dir)?;

    let mock = MockLlm::spawn().await;
    let config = Arc::new(base_config(mock.base_url.clone()));
    let db = Db::open_in_memory().await?;
    let bus = EventBus::new(db.clone());
    let tools = Arc::new(ToolRegistry::with_builtins());
    let runner = build_runner(
        config,
        &work_dir,
        &home_dir,
        db,
        bus.clone(),
        Arc::clone(&tools),
    )
    .await?;
    create_session(&bus, "ses-forget", &work_dir, None, Some("apex")).await?;

    mock.push_response(text_sse("acknowledged approval"));
    let approved = ReviewReport {
        verdict: ReviewVerdict::Approved,
        classifications: vec![],
    };
    enqueue_review_notice(
        &bus,
        "ses-forget",
        "inb-forget-approved",
        REVIEW_AGENT,
        "ses-rev-forget",
        &approved,
        Delivery::Queue,
    )
    .await?;

    runner.dispatch("ses-forget", "inb-forget-approved").await?;
    timeout(Duration::from_secs(5), runner.wait_idle("ses-forget")).await?;
    assert_eq!(
        tools.scope_status_for("ses-forget"),
        ScopeStatus::Blocked(WriteBlockReason::ReviewApproved),
    );

    runner.forget_session("ses-forget");
    assert_eq!(
        tools.scope_status_for("ses-forget"),
        ScopeStatus::Open,
        "forget_session must clear per-session ScopeGate state"
    );

    runner.join().await?;
    Ok(())
}
