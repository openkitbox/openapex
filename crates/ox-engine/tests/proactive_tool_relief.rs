//! End-to-end integration tests for proactive watermark tool-output relief.
//!
//! Each test runs the real [`Runner`] over an in-memory [`Db`], a local HTTP/SSE
//! mock endpoint with a finite `100_000`-token window, and an isolated temporary
//! workspace. Synchronization uses [`Runner::wait_idle`] and [`Runner::join`]
//! with zero fixed sleeps.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ox_context::tokens;
use ox_core::config::{CandidateConfig, Config, ModelRouteConfig, ProviderConfig};
use ox_core::event_bus::EventBus;
use ox_db::Db;
use ox_engine::runner::{Chat, Runner, ToolRegistry};
use ox_llm::chat_completions::router::EndpointRouter;
use ox_llm::model_catalog::ModelCatalog;
use ox_schema::event::SessionEventData;
use ox_schema::inbox::{Delivery, Item, UserPayload};
use ox_schema::message::{AssistantContent, Message, ToolState};
use ox_schema::support::{Content, LocationRef, Prompt, tool_view_relief_key};
use ox_tools::read::ReadTool;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio::time::timeout;

/// Finite context window so 60% = 60,000 tokens (~240 KiB) and 80% = 80,000
/// tokens (~320 KiB), giving a clean band for proactive 128 KiB relief sweeps
/// well ahead of 80% compaction.
const CONTEXT_WINDOW: usize = 100_000;
const WATERMARK_TOKENS: usize = 60_000;
const COMPACTION_TOKENS: usize = 80_000;
const WAIT_TIMEOUT: Duration = Duration::from_secs(15);

const ELIDED_SNIPPET: &str = "[older tool output elided by aggregate budget; full output stored in session history, ctx_search source=transcript]";
const AGGREGATE_MARKER: &str = r#"{"output":"[older tool output elided by aggregate budget; full output stored in session history, ctx_search source=transcript]"}"#;

const SUMMARY_MARKER: &str = "You MUST summarize the conversation above";
const UPDATE_MARKER: &str = "Update the existing checkpoint in the conversation above";

struct TempWorkspace {
    root: PathBuf,
    work_dir: PathBuf,
    home_dir: PathBuf,
}

impl TempWorkspace {
    fn new(prefix: &str) -> anyhow::Result<Self> {
        let root = std::env::temp_dir().join(format!(
            "ox-{prefix}-{}-{}",
            std::process::id(),
            ox_schema::id::id("tmp")
        ));
        let work_dir = root.join("work");
        let home_dir = root.join("home");
        std::fs::create_dir_all(&work_dir)?;
        std::fs::create_dir_all(&home_dir)?;
        let work_dir = work_dir.canonicalize().unwrap_or(work_dir);
        let home_dir = home_dir.canonicalize().unwrap_or(home_dir);
        Ok(Self {
            root,
            work_dir,
            home_dir,
        })
    }

    /// Write a ~28 KiB text file (strictly under the 32 KiB single-output cap)
    /// with distinct start and end markers so tests can verify verbatim vs
    /// elided delivery and durable history integrity.
    fn write_large_doc(&self, index: usize) -> anyhow::Result<DocFixture> {
        let path = self.work_dir.join(format!("doc_{index:02}.txt"));
        let padding = "x".repeat(975);
        let mut content = String::with_capacity(28_500);
        for line in 1..=28 {
            let _ = writeln!(content, "DOC-{index:02}-LINE-{line:02}-{padding}");
        }
        std::fs::write(&path, &content)?;
        Ok(DocFixture {
            path: path.display().to_string(),
            first_marker: format!("DOC-{index:02}-LINE-01-"),
            last_marker: format!("DOC-{index:02}-LINE-28-"),
        })
    }

    fn write_small_doc(&self, name: &str, body: &str) -> anyhow::Result<String> {
        let path = self.work_dir.join(name);
        std::fs::write(&path, body)?;
        Ok(path.display().to_string())
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct DocFixture {
    path: String,
    first_marker: String,
    last_marker: String,
}

#[derive(Clone)]
struct RecordedRequest {
    raw_body: String,
    json: Value,
}

enum ScriptedReply {
    ReadTool { call_id: String, path: String },
    Text(String),
}

struct MockLlm {
    base_url: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    replies: Arc<Mutex<VecDeque<ScriptedReply>>>,
    server: JoinHandle<()>,
}

impl Drop for MockLlm {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl MockLlm {
    async fn spawn() -> anyhow::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let requests: Arc<Mutex<Vec<RecordedRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let replies: Arc<Mutex<VecDeque<ScriptedReply>>> = Arc::new(Mutex::new(VecDeque::new()));

        let req_log = Arc::clone(&requests);
        let reply_queue = Arc::clone(&replies);

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let req_log = Arc::clone(&req_log);
                let reply_queue = Arc::clone(&reply_queue);
                tokio::spawn(async move {
                    let Some((headers, body)) = read_http_request(&mut stream).await else {
                        return;
                    };
                    if headers.starts_with("GET ") {
                        let model_list = json!({
                            "object": "list",
                            "data": [{ "id": "mock", "object": "model", "owned_by": "mock", "context_length": CONTEXT_WINDOW }]
                        })
                        .to_string();
                        write_http_response(&mut stream, "application/json", &model_list).await;
                        return;
                    }

                    let parsed: Value =
                        serde_json::from_str(&body).expect("outbound chat request must be JSON");
                    let prompt_tokens = tokens::heuristic(&body) as i64;
                    req_log
                        .lock()
                        .expect("mock request log poisoned")
                        .push(RecordedRequest {
                            raw_body: body,
                            json: parsed,
                        });

                    let reply = reply_queue
                        .lock()
                        .expect("mock reply queue poisoned")
                        .pop_front()
                        .unwrap_or_else(|| ScriptedReply::Text("unexpected-extra-request".into()));
                    let sse = reply.into_sse(prompt_tokens);
                    write_http_response(&mut stream, "text/event-stream", &sse).await;
                });
            }
        });

        Ok(Self {
            base_url: format!("http://{addr}"),
            requests,
            replies,
            server,
        })
    }

    fn push_read(&self, call_id: &str, path: &str) {
        self.replies
            .lock()
            .expect("mock reply queue poisoned")
            .push_back(ScriptedReply::ReadTool {
                call_id: call_id.to_owned(),
                path: path.to_owned(),
            });
    }

    fn push_text(&self, text: &str) {
        self.replies
            .lock()
            .expect("mock reply queue poisoned")
            .push_back(ScriptedReply::Text(text.to_owned()));
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests
            .lock()
            .expect("mock request log poisoned")
            .clone()
    }
}

async fn write_http_response(stream: &mut tokio::net::TcpStream, content_type: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nCache-Control: no-cache\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len(),
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> Option<(String, String)> {
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 4096];
    let body_start = loop {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..read]);
        if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers = String::from_utf8_lossy(&buf[..body_start]).into_owned();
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
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..read]);
    }
    let body = String::from_utf8_lossy(&buf[body_start..body_start + content_length]).into_owned();
    Some((headers, body))
}

impl ScriptedReply {
    fn into_sse(self, prompt_tokens: i64) -> String {
        match self {
            Self::Text(text) => sse_reply(
                json!({ "role": "assistant", "content": text }),
                "stop",
                prompt_tokens,
            ),
            Self::ReadTool { call_id, path } => {
                let args = serde_json::to_string(&json!({ "path": path }))
                    .expect("serialize read tool arguments");
                sse_reply(
                    json!({
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": call_id,
                            "type": "function",
                            "function": { "name": "read", "arguments": args }
                        }]
                    }),
                    "tool_calls",
                    prompt_tokens,
                )
            }
        }
    }
}

fn sse_reply(delta: Value, finish_reason: &str, prompt_tokens: i64) -> String {
    let chunk1 = json!({
        "id": "chatcmpl-relief", "object": "chat.completion.chunk", "created": 0, "model": "mock",
        "choices": [{ "index": 0, "delta": delta, "finish_reason": Value::Null }]
    });
    let chunk2 = json!({
        "id": "chatcmpl-relief", "object": "chat.completion.chunk", "created": 0, "model": "mock",
        "choices": [{ "index": 0, "delta": {}, "finish_reason": finish_reason }]
    });
    let chunk3 = json!({
        "id": "chatcmpl-relief", "object": "chat.completion.chunk", "created": 0, "model": "mock",
        "choices": [],
        "usage": { "prompt_tokens": prompt_tokens, "completion_tokens": 8, "total_tokens": prompt_tokens + 8 }
    });
    format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: {chunk3}\n\ndata: [DONE]\n\n")
}

struct Harness {
    workspace: TempWorkspace,
    mock: MockLlm,
    db: Db,
    bus: EventBus,
    runner: Runner,
    session_id: String,
    turn_seq: usize,
}

impl Harness {
    async fn new(prefix: &str, session_id: &str) -> anyhow::Result<Self> {
        let workspace = TempWorkspace::new(prefix)?;
        let mock = MockLlm::spawn().await?;

        let mut config = Config::default();
        config.magic_context.enabled = false;
        config.magic_context.dreamer_enabled = false;
        config.event_heartbeat_ms = 60_000;
        config.llm.providers.insert(
            "mock".to_owned(),
            ProviderConfig {
                base_url: mock.base_url.clone(),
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
        let config = Arc::new(config);

        let db = Db::open_in_memory().await?;
        let bus = EventBus::new(db.clone());
        create_session(&bus, session_id, &workspace.work_dir).await?;

        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(ReadTool))?;

        let chat: Arc<dyn Chat> = Arc::new(EndpointRouter::from_config(&config.llm)?);
        let catalog = ModelCatalog::new(&config.llm);
        catalog.refresh().await?;

        let runner = Runner::new_with_mcp_and_home(
            config,
            workspace.work_dir.clone(),
            db.clone(),
            bus.clone(),
            chat,
            Arc::new(tools),
            catalog,
            Arc::new(ox_mcp::Hub::empty()),
            workspace.home_dir.clone(),
        );

        Ok(Self {
            workspace,
            mock,
            db,
            bus,
            runner,
            session_id: session_id.to_owned(),
            turn_seq: 0,
        })
    }

    async fn run_turn(&mut self, text: &str) -> anyhow::Result<()> {
        self.turn_seq += 1;
        let inbox_id = format!("inb-{}", self.turn_seq);
        self.bus
            .publish(SessionEventData::InboxEnqueued {
                session_id: self.session_id.clone(),
                inbox_id: inbox_id.clone(),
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
                    delivery: Delivery::Queue,
                },
            })
            .await?;
        self.runner.dispatch(&self.session_id, &inbox_id).await?;
        timeout(WAIT_TIMEOUT, self.runner.wait_idle(&self.session_id)).await?;
        Ok(())
    }

    async fn relief_kv(&self) -> anyhow::Result<Option<String>> {
        let key = tool_view_relief_key(&self.session_id);
        let conn = self.db.acquire().await?;
        let mut stmt = conn.prepare("SELECT value FROM kv WHERE key = ?1").await?;
        let Some(row) = ox_db::optional(&mut stmt, [key.as_str()]).await? else {
            return Ok(None);
        };
        Ok(Some(row.get(0)?))
    }

    async fn stored_tool_outputs(&self) -> anyhow::Result<BTreeMap<String, String>> {
        let conn = self.db.acquire().await?;
        let mut rows = conn
            .query(
                "SELECT id, type, data FROM session_message
                 WHERE session_id = ?1 AND type = 'assistant'
                 ORDER BY seq",
                [self.session_id.as_str()],
            )
            .await?;
        let mut out = BTreeMap::new();
        while let Some(row) = rows.next().await? {
            let row_id: String = row.get(0)?;
            let kind: String = row.get(1)?;
            let data: String = row.get(2)?;
            let mut value: Value = serde_json::from_str(&data)?;
            Message::merge_row_columns(&row_id, &kind, &mut value);
            let message: Message = serde_json::from_value(value)?;
            let Message::Assistant(assistant) = message else {
                continue;
            };
            for part in assistant.content {
                let AssistantContent::Tool { id, state, .. } = part else {
                    continue;
                };
                if let ToolState::Completed { content, .. } = *state {
                    let text: String = content
                        .into_iter()
                        .filter_map(|item| match item {
                            Content::Text { text } => Some(text),
                            Content::File { .. } => None,
                        })
                        .collect();
                    out.insert(id, text);
                }
            }
        }
        Ok(out)
    }

    async fn assert_zero_compaction(&self, requests: &[RecordedRequest]) -> anyhow::Result<()> {
        let summary_requests = requests
            .iter()
            .filter(|req| is_summary_request(&req.raw_body))
            .count();
        assert_eq!(
            summary_requests, 0,
            "proactive relief must prevent compaction summary requests"
        );

        let events = self.bus.event_log(&self.session_id, -1, 1_000).await?;
        let compaction_events: Vec<&str> = events
            .iter()
            .filter(|env| env.kind.starts_with("session.compaction."))
            .map(|env| env.kind.as_str())
            .collect();
        assert!(
            compaction_events.is_empty(),
            "expected zero session.compaction.* events, got {compaction_events:?}"
        );

        let conn = self.db.acquire().await?;
        let mut stmt = conn
            .prepare(
                "SELECT COUNT(*) FROM session_message
                 WHERE session_id = ?1 AND type = 'compaction'",
            )
            .await?;
        let compaction_rows: i64 = ox_db::optional(&mut stmt, [self.session_id.as_str()])
            .await?
            .expect("count row")
            .get(0)?;
        assert_eq!(
            compaction_rows, 0,
            "expected zero compaction rows in session_message"
        );
        Ok(())
    }

    async fn finish(self) -> anyhow::Result<()> {
        self.runner.join().await?;
        Ok(())
    }
}

async fn create_session(bus: &EventBus, session_id: &str, directory: &Path) -> anyhow::Result<()> {
    bus.publish(SessionEventData::SessionCreated {
        session_id: session_id.to_owned(),
        project_id: "prj-relief".to_owned(),
        location: LocationRef {
            directory: directory.display().to_string(),
            workspace_id: None,
        },
        subpath: None,
        parent_id: None,
        slug: session_id.to_owned(),
        title: Some(format!("Title {session_id}")),
        agent: Some("apex".to_owned()),
        model: None,
        metadata: None,
        permissions: None,
        version: "0.0.0".to_owned(),
    })
    .await?;
    Ok(())
}

fn is_summary_request(raw_body: &str) -> bool {
    raw_body.contains(SUMMARY_MARKER) || raw_body.contains(UPDATE_MARKER)
}

fn tool_messages(request: &RecordedRequest) -> BTreeMap<String, String> {
    request
        .json
        .get("messages")
        .and_then(Value::as_array)
        .map(|messages| {
            messages
                .iter()
                .filter(|msg| msg.get("role").and_then(Value::as_str) == Some("tool"))
                .filter_map(|msg| {
                    let call_id = msg.get("tool_call_id").and_then(Value::as_str)?;
                    let content = msg.get("content").and_then(Value::as_str)?;
                    Some((call_id.to_owned(), content.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn request_messages(request: &RecordedRequest) -> &[Value] {
    request
        .json
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .expect("outbound chat request must include messages array")
}

fn partition_tool_outputs(tools: &BTreeMap<String, String>) -> (Vec<String>, Vec<String>) {
    let mut elided = Vec::new();
    let mut kept = Vec::new();
    for (call_id, content) in tools {
        if content == AGGREGATE_MARKER {
            elided.push(call_id.clone());
        } else {
            kept.push(call_id.clone());
        }
    }
    (elided, kept)
}

fn assert_doc_verbatim(wire: &str, doc: &DocFixture, label: &str) {
    assert!(
        wire.contains(&doc.first_marker)
            && wire.contains(&doc.last_marker)
            && !wire.contains(ELIDED_SNIPPET),
        "{label} must preserve full document markers without elision"
    );
}

#[tokio::test]
async fn proactive_relief_sweeps_at_60_percent_without_triggering_compaction() -> anyhow::Result<()>
{
    let mut harness = Harness::new("relief-60pct", "ses-relief-60pct").await?;
    let mut docs = BTreeMap::new();
    for idx in 1..=9 {
        let doc = harness.workspace.write_large_doc(idx)?;
        let call_id = format!("call_{idx:02}");
        harness.mock.push_read(&call_id, &doc.path);
        docs.insert(call_id, doc);
    }
    harness.mock.push_text("wave1-complete");

    harness.run_turn("read all nine documents").await?;

    let requests = harness.mock.requests();
    assert_eq!(
        requests.len(),
        10,
        "expected 1 initial request + 9 post-read requests"
    );

    // Before crossing 60%, the first read output was sent verbatim.
    assert_doc_verbatim(
        &tool_messages(&requests[1])["call_01"],
        &docs["call_01"],
        "pre-sweep call_01",
    );

    assert!(
        harness.relief_kv().await?.is_some(),
        "kv must persist tool_view_relief:<session> after crossing 60%"
    );

    let final_tools = tool_messages(requests.last().expect("final request"));
    assert_eq!(final_tools.len(), 9);
    let (elided_ids, kept_ids) = partition_tool_outputs(&final_tools);

    assert!(
        elided_ids.len() >= 3 && kept_ids.len() >= 4,
        "expected older outputs elided and newest ~128 KiB kept: elided={elided_ids:?}, kept={kept_ids:?}"
    );
    assert!(
        elided_ids
            .iter()
            .all(|elided| kept_ids.iter().all(|kept| elided < kept)),
        "only older read outputs may be elided: elided={elided_ids:?}, kept={kept_ids:?}"
    );
    assert_eq!(
        final_tools.get("call_01").map(String::as_str),
        Some(AGGREGATE_MARKER),
        "oldest read output must be elided to AGGREGATE_MARKER"
    );
    assert_doc_verbatim(&final_tools["call_09"], &docs["call_09"], "newest call_09");
    for call_id in &kept_ids {
        assert_doc_verbatim(&final_tools[call_id], &docs[call_id], call_id);
    }

    // Durable history in `session_message` keeps the full original output of
    // every elided read intact.
    let stored = harness.stored_tool_outputs().await?;
    for call_id in &elided_ids {
        let durable = stored
            .get(call_id)
            .unwrap_or_else(|| panic!("missing durable tool output for {call_id}"));
        assert_doc_verbatim(durable, &docs[call_id], &format!("durable {call_id}"));
        assert!(
            durable.len() > 27_000,
            "durable output for {call_id} unexpectedly short: {} bytes",
            durable.len()
        );
    }

    harness.assert_zero_compaction(&requests).await?;
    harness.finish().await?;
    Ok(())
}

#[tokio::test]
async fn proactive_relief_keeps_prefix_stable_between_waves_and_sweeps_monotonically()
-> anyhow::Result<()> {
    let mut harness = Harness::new("relief-waves", "ses-relief-waves").await?;
    let mut docs = BTreeMap::new();
    for idx in 1..=18 {
        let doc = harness.workspace.write_large_doc(idx)?;
        docs.insert(format!("call_{idx:02}"), doc);
    }
    let small_path = harness
        .workspace
        .write_small_doc("small.txt", "SMALL-NOTE-VERBATIM\n")?;

    // Wave 1: 9 large reads cross 60% and trigger the first proactive sweep.
    for idx in 1..=9 {
        let call_id = format!("call_{idx:02}");
        harness.mock.push_read(&call_id, &docs[&call_id].path);
    }
    harness.mock.push_text("wave1-done");
    harness.run_turn("wave one reads").await?;

    let after_wave1 = harness.mock.requests();
    assert_eq!(after_wave1.len(), 10);
    assert!(harness.relief_kv().await?.is_some());

    let wave1_final = after_wave1.last().expect("wave 1 final request");
    let wave1_final_msgs = request_messages(wave1_final);
    let (wave1_elided, wave1_kept) = partition_tool_outputs(&tool_messages(wave1_final));
    assert!(
        !wave1_elided.is_empty() && !wave1_kept.is_empty(),
        "wave 1 must elide older outputs and keep newer ones: elided={wave1_elided:?}, kept={wave1_kept:?}"
    );

    // Intervening turn with a small tool output stays well below 60%: the
    // shared prefix of outbound messages must stay byte-for-byte identical.
    harness.mock.push_read("call_small", &small_path);
    harness.mock.push_text("small-done");
    harness.run_turn("small intervening check").await?;

    let after_small = harness.mock.requests();
    assert_eq!(after_small.len(), 12);
    let small_step1_msgs = request_messages(&after_small[10]);
    let small_step2_msgs = request_messages(&after_small[11]);

    assert_eq!(
        serde_json::to_string(&small_step1_msgs[..wave1_final_msgs.len()])?,
        serde_json::to_string(wave1_final_msgs)?,
        "non-sweep turn opening must preserve the exact byte-for-byte post-sweep prefix"
    );
    assert_eq!(
        serde_json::to_string(&small_step2_msgs[..small_step1_msgs.len()])?,
        serde_json::to_string(small_step1_msgs)?,
        "non-sweep tool step must preserve the exact byte-for-byte prefix"
    );
    assert!(
        tool_messages(&after_small[11])["call_small"].contains("SMALL-NOTE-VERBATIM"),
        "small intervening read must stay verbatim"
    );

    // Wave 2: 9 additional large reads push past 60% again, triggering a
    // monotonic sweep that never resurrects Wave 1's elided outputs while
    // eliding Wave 1's previously-kept outputs and Wave 2's older outputs.
    for idx in 10..=18 {
        let call_id = format!("call_{idx:02}");
        harness.mock.push_read(&call_id, &docs[&call_id].path);
    }
    harness.mock.push_text("wave2-done");
    harness.run_turn("wave two reads").await?;

    let all_requests = harness.mock.requests();
    assert_eq!(all_requests.len(), 22);

    for (req_idx, req) in all_requests.iter().enumerate().skip(10) {
        let tools = tool_messages(req);
        for call_id in &wave1_elided {
            assert_eq!(
                tools.get(call_id).map(String::as_str),
                Some(AGGREGATE_MARKER),
                "wave 1 elided output {call_id} resurrected on request #{req_idx}"
            );
        }
    }

    let wave2_final_tools = tool_messages(all_requests.last().expect("wave 2 final request"));
    for call_id in &wave1_kept {
        assert_eq!(
            wave2_final_tools.get(call_id).map(String::as_str),
            Some(AGGREGATE_MARKER),
            "wave 1 previously-kept output {call_id} must be elided in wave 2"
        );
    }
    assert_eq!(
        wave2_final_tools.get("call_10").map(String::as_str),
        Some(AGGREGATE_MARKER),
        "wave 2 older output call_10 must be newly elided"
    );
    for idx in 16..=18 {
        let call_id = format!("call_{idx:02}");
        assert_doc_verbatim(&wave2_final_tools[&call_id], &docs[&call_id], &call_id);
    }

    harness.assert_zero_compaction(&all_requests).await?;
    harness.finish().await?;
    Ok(())
}

#[tokio::test]
async fn proactive_relief_does_not_activate_on_text_only_session_above_60_percent()
-> anyhow::Result<()> {
    let mut harness = Harness::new("relief-text-only", "ses-relief-text-only").await?;

    // Two ~125 KiB user text turns accumulate ~250 KiB (~65k tokens > 60%
    // watermark, < 80% compaction) with zero reclaimable tool outputs.
    let turn1_text = format!("TEXT-ONLY-1-{}", "a".repeat(125_000));
    let turn2_text = format!("TEXT-ONLY-2-{}", "b".repeat(125_000));

    harness.mock.push_text("ack-1");
    harness.run_turn(&turn1_text).await?;

    harness.mock.push_text("ack-2");
    harness.run_turn(&turn2_text).await?;

    harness.mock.push_text("ack-3");
    harness.run_turn("final text confirmation").await?;

    let requests = harness.mock.requests();
    assert_eq!(requests.len(), 3);

    let peak_tokens = requests
        .iter()
        .map(|req| tokens::heuristic(&req.raw_body))
        .max()
        .unwrap_or(0);
    assert!(
        (WATERMARK_TOKENS..COMPACTION_TOKENS).contains(&peak_tokens),
        "text-only fixture must sit inside the 60%..80% band, got {peak_tokens} tokens"
    );

    assert!(
        harness.relief_kv().await?.is_none(),
        "text-only session above 60% must not write tool_view_relief:<session>"
    );
    for (idx, req) in requests.iter().enumerate() {
        assert!(
            !req.raw_body.contains(ELIDED_SNIPPET),
            "unexpected tool relief marker in text-only request #{idx}"
        );
    }

    harness.assert_zero_compaction(&requests).await?;
    harness.finish().await?;
    Ok(())
}
