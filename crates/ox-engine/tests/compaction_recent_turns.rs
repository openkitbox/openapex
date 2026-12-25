//! End-to-end integration tests for recent-turn retention across quiet
//! background folds (`template_fold`) and visible `/compact` compactions.

use std::sync::{Arc, Mutex};

use ox_core::checkpoint_window::{self, COVERED_THROUGH};
use ox_core::config::{CandidateConfig, Config, ModelRouteConfig, ProviderConfig};
use ox_core::event_bus::EventBus;
use ox_db::Db;
use ox_engine::runner::compaction::RESPONSES_COMPACTED_KEY;
use ox_engine::runner::{Chat, Runner, ToolRegistry};
use ox_llm::chat_completions::chat::ChatFuture;
use ox_llm::chat_completions::router::EndpointRouter;
use ox_llm::chat_completions::wire::{ChatMessage, ChatRequest, UserContent};
use ox_llm::config::Protocol;
use ox_llm::model_catalog::ModelCatalog;
use ox_llm::responses::REPLAY_KEY;
use ox_schema::event::SessionEventData;
use ox_schema::inbox::{CompactionPayload, Delivery, Item, UserPayload};
use ox_schema::support::Prompt;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

const SESSION: &str = "ses_recent_turns";
const SUMMARY_MARKER: &str = "You MUST summarize the conversation above";
const UPDATE_MARKER: &str = "Update the existing checkpoint in the conversation above";

fn is_summary_text(text: &str) -> bool {
    text.contains(SUMMARY_MARKER) || text.contains(UPDATE_MARKER)
}

fn request_is_summary(request: &ChatRequest) -> bool {
    request.messages.iter().any(|msg| match msg {
        ChatMessage::User {
            content: UserContent::Text(text),
        } => is_summary_text(text),
        _ => false,
    })
}

fn request_text(request: &ChatRequest) -> String {
    let mut out = String::new();
    for msg in &request.messages {
        match msg {
            ChatMessage::System { content } => {
                out.push_str(content);
                out.push('\n');
            }
            ChatMessage::User { content } => {
                out.push_str(content.as_str());
                out.push('\n');
            }
            ChatMessage::Assistant { content, .. } => {
                if let Some(text) = content {
                    out.push_str(text);
                    out.push('\n');
                }
            }
            ChatMessage::Tool { content, .. } => {
                out.push_str(content);
                out.push('\n');
            }
        }
    }
    out
}

fn turn_of(body: &str) -> u32 {
    const MARKER: &str = "user-marker-";
    let Some(at) = body.rfind(MARKER) else {
        return 0;
    };
    body[at + MARKER.len()..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .unwrap_or(0)
}

fn sse_stream(text: &str, prompt_tokens: i64) -> String {
    let text_chunk = json!({
        "id": "chatcmpl-mock",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "mock",
        "choices": [{
            "index": 0,
            "delta": { "role": "assistant", "content": text },
            "finish_reason": null
        }]
    });
    let finish_chunk = json!({
        "id": "chatcmpl-mock",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "mock",
        "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }]
    });
    let usage_chunk = json!({
        "id": "chatcmpl-mock",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "mock",
        "choices": [],
        "usage": {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": 8,
            "total_tokens": prompt_tokens + 8
        }
    });
    format!("data: {text_chunk}\n\ndata: {finish_chunk}\n\ndata: {usage_chunk}\n\ndata: [DONE]\n\n")
}

fn responses_sse_stream(text: &str, prompt_tokens: i64) -> String {
    let delta = json!({
        "type": "response.output_text.delta",
        "delta": text,
    });
    let completed = json!({
        "type": "response.completed",
        "response": {
            "id": "resp_mock",
            "status": "completed",
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": text }]
            }],
            "usage": {
                "input_tokens": prompt_tokens,
                "output_tokens": 8,
                "total_tokens": prompt_tokens + 8
            }
        }
    });
    format!(
        "event: response.output_text.delta\ndata: {delta}\n\nevent: response.completed\ndata: {completed}\n\n"
    )
}

struct MockConfig {
    window: i64,
    high_turns: Vec<u32>,
    oversized_turn: Option<(u32, usize)>,
}

async fn read_request(stream: &mut TcpStream) -> Option<(String, String)> {
    fn find(buffer: &[u8], needle: &[u8]) -> Option<usize> {
        buffer
            .windows(needle.len())
            .position(|window| window == needle)
    }
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        if let Some(head_end) = find(&buffer, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
            let lower = head.to_ascii_lowercase();
            let length = lower
                .lines()
                .find_map(|line| line.trim().strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            let body_start = head_end + 4;
            while buffer.len() < body_start + length {
                let read = stream.read(&mut chunk).await.ok()?;
                if read == 0 {
                    break;
                }
                buffer.extend_from_slice(&chunk[..read]);
            }
            return Some((
                head,
                String::from_utf8_lossy(&buffer[body_start..]).into_owned(),
            ));
        }
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

async fn spawn_mock(cfg: MockConfig) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback mock");
    let addr = listener.local_addr().expect("mock addr");
    let cfg = Arc::new(cfg);
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let cfg = Arc::clone(&cfg);
            tokio::spawn(async move {
                let Some((head, body)) = read_request(&mut stream).await else {
                    return;
                };
                let (content_type, reply) = if head.starts_with("GET") {
                    (
                        "application/json",
                        json!({
                            "object": "list",
                            "data": [{
                                "id": "mock",
                                "object": "model",
                                "owned_by": "mock",
                                "context_length": cfg.window,
                                "max_output_tokens": 4096
                            }]
                        })
                        .to_string(),
                    )
                } else if head.contains(" /responses ") || head.contains("/v1/responses") {
                    let turn = turn_of(&body);
                    (
                        "text/event-stream",
                        responses_sse_stream(&format!("assistant-marker-{turn}"), 1_000),
                    )
                } else if is_summary_text(&body) {
                    (
                        "text/event-stream",
                        sse_stream("## Objective\n- Summarized earlier turns.\n", 1_000),
                    )
                } else {
                    let turn = turn_of(&body);
                    let usage = if cfg.high_turns.contains(&turn) {
                        cfg.window * 80 / 100
                    } else {
                        1_000
                    };
                    let reply_text = match cfg.oversized_turn {
                        Some((target, bytes)) if target == turn => {
                            format!("assistant-marker-{turn} {}", "w".repeat(bytes))
                        }
                        _ => format!("assistant-marker-{turn}"),
                    };
                    ("text/event-stream", sse_stream(&reply_text, usage))
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncache-control: no-cache\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{reply}",
                    reply.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (format!("http://{addr}"), server)
}

struct RecordingChat {
    inner: Arc<dyn Chat>,
    requests: Arc<Mutex<Vec<ChatRequest>>>,
}

impl Chat for RecordingChat {
    fn stream_chat<'a>(&'a self, request: &'a ChatRequest) -> ChatFuture<'a> {
        self.requests
            .lock()
            .expect("record chat request")
            .push(request.clone());
        self.inner.stream_chat(request)
    }

    fn stream_chat_for<'a>(
        &'a self,
        request: &'a ChatRequest,
        provider: Option<&'a str>,
    ) -> ChatFuture<'a> {
        self.requests
            .lock()
            .expect("record chat request")
            .push(request.clone());
        self.inner.stream_chat_for(request, provider)
    }
}

struct Fixture {
    db: Db,
    bus: EventBus,
    base_url: String,
    config: Arc<Config>,
    catalog: Arc<ModelCatalog>,
    chat: Arc<dyn Chat>,
    requests: Arc<Mutex<Vec<ChatRequest>>>,
    directory: std::path::PathBuf,
    home: std::path::PathBuf,
    root: std::path::PathBuf,
    server: JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Fixture {
    async fn new(cfg: MockConfig) -> Self {
        let (base_url, server) = spawn_mock(cfg).await;
        let root = std::env::temp_dir().join(ox_schema::id::id("recent_turns"));
        let directory = root.join("work");
        let home = root.join("home");
        std::fs::create_dir_all(&directory).expect("create work dir");
        std::fs::create_dir_all(&home).expect("create home dir");
        let directory = directory.canonicalize().unwrap_or(directory);

        let mut config = Config::default();
        config.magic_context.enabled = false;
        config.magic_context.dreamer_enabled = false;
        config.event_heartbeat_ms = 60_000;
        config.llm.providers.insert(
            "mock".to_owned(),
            ProviderConfig {
                base_url: base_url.clone(),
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

        let db = Db::open_in_memory().await.expect("in-memory db");
        let bus = EventBus::new(db.clone());
        let conn = db.acquire().await.expect("db conn");
        conn.execute(
            "INSERT INTO session_v2
               (id, project_id, slug, directory, version, time_created, time_updated, title)
             VALUES (?1, 'prj_recent', 'recent', ?2, '0.0.0', 1, 1, 'Recent')",
            (SESSION, directory.display().to_string()),
        )
        .await
        .expect("insert session");
        drop(conn);

        let requests = Arc::new(Mutex::new(Vec::new()));
        let inner = Arc::new(EndpointRouter::from_config(&config.llm).expect("endpoint router"))
            as Arc<dyn Chat>;
        let chat: Arc<dyn Chat> = Arc::new(RecordingChat {
            inner,
            requests: Arc::clone(&requests),
        });
        let catalog = ModelCatalog::new(&config.llm);
        catalog.refresh().await.expect("refresh mock model catalog");

        Self {
            db,
            bus,
            base_url,
            config,
            catalog,
            chat,
            requests,
            directory,
            home,
            root,
            server,
        }
    }

    fn runner(&self) -> Runner {
        self.runner_with_config(Arc::clone(&self.config), Arc::clone(&self.chat))
    }

    fn runner_with_config(&self, config: Arc<Config>, chat: Arc<dyn Chat>) -> Runner {
        Runner::new_with_mcp_and_home(
            config,
            self.directory.clone(),
            self.db.clone(),
            self.bus.clone(),
            chat,
            Arc::new(ToolRegistry::new()),
            Arc::clone(&self.catalog),
            Arc::new(ox_mcp::Hub::empty()),
            self.home.clone(),
        )
    }

    async fn turn(&self, turn: u32) {
        self.turn_with_runner(&self.runner(), turn).await;
    }

    async fn turn_with_runner(&self, runner: &Runner, turn: u32) {
        let inbox_id = format!("inbox_turn_{turn}");
        self.bus
            .publish(SessionEventData::InboxEnqueued {
                session_id: SESSION.to_owned(),
                inbox_id: inbox_id.clone(),
                item: Item::User {
                    payload: UserPayload {
                        prompt: Prompt {
                            text: format!("user-marker-{turn}"),
                            files: None,
                            agents: None,
                            skills: None,
                        },
                        metadata: None,
                    },
                    delivery: Delivery::Queue,
                },
            })
            .await
            .expect("enqueue user turn");
        runner
            .dispatch(SESSION, &inbox_id)
            .await
            .expect("dispatch user turn");
        runner.wait_idle(SESSION).await;
        runner.join().await.expect("join runner tasks");
    }

    async fn compact(&self, id: &str) {
        let runner = self.runner();
        self.bus
            .publish(SessionEventData::InboxEnqueued {
                session_id: SESSION.to_owned(),
                inbox_id: id.to_owned(),
                item: Item::Compaction {
                    payload: CompactionPayload {},
                    delivery: Delivery::Queue,
                },
            })
            .await
            .expect("enqueue compaction");
        runner
            .dispatch(SESSION, id)
            .await
            .expect("dispatch compaction");
        runner.wait_idle(SESSION).await;
        runner.join().await.expect("join compaction tasks");
    }

    async fn latest_compaction(&self) -> (i64, serde_json::Value) {
        let conn = self.db.acquire().await.expect("db conn");
        let mut rows = conn
            .query(
                "SELECT seq, data FROM session_message
                 WHERE session_id = ?1 AND type = 'compaction'
                 ORDER BY seq DESC LIMIT 1",
                [SESSION],
            )
            .await
            .expect("query compaction");
        let row = rows
            .next()
            .await
            .expect("next compaction")
            .expect("compaction row exists");
        let seq: i64 = row.get(0).expect("seq");
        let data: String = row.get(1).expect("data");
        (seq, serde_json::from_str(&data).expect("decode compaction"))
    }

    async fn count_compactions(&self, status: &str) -> i64 {
        let conn = self.db.acquire().await.expect("db conn");
        let mut rows = conn
            .query(
                "SELECT COUNT(*) FROM session_message
                 WHERE session_id = ?1 AND type = 'compaction'
                   AND json_extract(data, '$.status') = ?2",
                (SESSION, status),
            )
            .await
            .expect("count compactions");
        rows.next()
            .await
            .expect("next count")
            .expect("count row")
            .get(0)
            .expect("count")
    }

    async fn turn_user_seq(&self, turn: u32) -> i64 {
        let conn = self.db.acquire().await.expect("db conn");
        let mut rows = conn
            .query(
                "SELECT seq FROM session_message
                 WHERE session_id = ?1 AND type = 'user' AND data LIKE ?2",
                (SESSION, format!("%user-marker-{turn}%")),
            )
            .await
            .expect("query user seq");
        rows.next()
            .await
            .expect("next user seq")
            .expect("user row exists")
            .get(0)
            .expect("seq")
    }

    fn summary_requests(&self) -> Vec<ChatRequest> {
        self.requests
            .lock()
            .expect("read requests")
            .iter()
            .filter(|req| request_is_summary(req))
            .cloned()
            .collect()
    }

    fn last_step_request(&self) -> ChatRequest {
        self.requests
            .lock()
            .expect("read requests")
            .iter()
            .rev()
            .find(|req| !request_is_summary(req))
            .cloned()
            .expect("at least one step request")
    }
}

#[tokio::test]
async fn quiet_template_fold_preserves_latest_two_complete_turns_verbatim() {
    let fixture = Fixture::new(MockConfig {
        window: 200_000,
        high_turns: vec![3],
        oversized_turn: None,
    })
    .await;

    fixture.turn(1).await;
    fixture.turn(2).await;
    fixture.turn(3).await;

    assert_eq!(fixture.count_compactions("completed").await, 1);
    assert_eq!(fixture.count_compactions("running").await, 0);

    let (physical_seq, checkpoint) = fixture.latest_compaction().await;
    assert_eq!(checkpoint["reason"], "idle");
    assert_eq!(
        checkpoint["recent"], "",
        "quiet fold omits <recent-context>"
    );
    let covered = checkpoint_window::covered_through(physical_seq, &checkpoint)
        .expect("valid covered_through");
    let turn2_seq = fixture.turn_user_seq(2).await;
    assert!(
        covered < turn2_seq && covered < physical_seq,
        "covered ({covered}) must stop before turn 2 ({turn2_seq}) and physical ({physical_seq})"
    );
    assert_eq!(checkpoint["providerState"][COVERED_THROUGH], covered);

    let summaries = fixture.summary_requests();
    assert_eq!(summaries.len(), 1, "one quiet template fold summary");
    let summary_body = request_text(&summaries[0]);
    assert!(
        summary_body.contains("user-marker-1") && summary_body.contains("assistant-marker-1"),
        "quiet fold must summarize turn 1"
    );
    assert!(
        !summary_body.contains("user-marker-2") && !summary_body.contains("user-marker-3"),
        "quiet fold must not summarize preserved turns 2 and 3"
    );

    // Turn 4 sees the checkpoint (without <recent-context>) plus raw turns 2 and 3.
    fixture.turn(4).await;
    let turn4_body = request_text(&fixture.last_step_request());
    assert!(turn4_body.contains("<conversation-checkpoint>"));
    assert!(
        !turn4_body.contains("<recent-context>"),
        "preserved turns must not be duplicated into <recent-context>"
    );
    assert!(turn4_body.contains("user-marker-2") && turn4_body.contains("assistant-marker-2"));
    assert!(turn4_body.contains("user-marker-3") && turn4_body.contains("assistant-marker-3"));
    assert!(turn4_body.contains("user-marker-4"));
    assert!(
        !turn4_body.contains("user-marker-1"),
        "folded turn 1 must not replay verbatim"
    );
}

#[tokio::test]
async fn visible_compact_preserves_latest_turn_broadcasts_and_strips_stale_replay() {
    let fixture = Fixture::new(MockConfig {
        window: 200_000,
        high_turns: vec![],
        oversized_turn: None,
    })
    .await;

    fixture.turn(1).await;
    fixture.turn(2).await;
    fixture.turn(3).await;

    // Seed a stale Responses replay marker on turn 3's assistant row to verify
    // `filter_prefix_replay` strips it once the visible prefix checkpoint lands.
    {
        let conn = fixture.db.acquire().await.expect("db conn");
        let mut rows = conn
            .query(
                "SELECT id, data FROM session_message
                 WHERE session_id = ?1 AND type = 'assistant' AND data LIKE '%assistant-marker-3%'",
                [SESSION],
            )
            .await
            .expect("query turn 3 assistant");
        let row = rows
            .next()
            .await
            .expect("next assistant")
            .expect("turn 3 assistant exists");
        let id: String = row.get(0).expect("id");
        let mut data: serde_json::Value =
            serde_json::from_str(&row.get::<String>(1).expect("data")).expect("parse assistant");
        let endpoint = format!("{}/responses", fixture.base_url.trim_end_matches('/'));
        data["providerState"] = json!({
            REPLAY_KEY: {
                "provider": "mock",
                "endpoint": endpoint,
                "protocol_marker": "responses",
                "model": "mock",
                "items": [{ "type": "reasoning", "id": "rs_stale" }],
                "input_fingerprint": "hash",
                "input_len": 1
            }
        });
        conn.execute(
            "UPDATE session_message SET data = ?1 WHERE id = ?2",
            (data.to_string(), id),
        )
        .await
        .expect("seed stale responses replay state");
    }

    let mut rx = fixture.bus.subscribe();
    fixture.compact("inbox_compact_1").await;

    let mut saw_started = false;
    let mut ended_covered = None;
    while let Ok(env) = rx.try_recv() {
        if env.kind == "session.compaction.started" {
            saw_started = true;
        }
        if env.kind == "session.compaction.ended" {
            ended_covered = env.data["providerState"][COVERED_THROUGH].as_i64();
        }
    }
    assert!(
        saw_started,
        "visible compact must broadcast CompactionStarted"
    );
    let turn3_seq = fixture.turn_user_seq(3).await;
    let covered = ended_covered.expect("visible compact must broadcast COVERED_THROUGH");
    assert!(
        covered < turn3_seq,
        "covered ({covered}) must precede turn 3 ({turn3_seq})"
    );

    assert_eq!(fixture.count_compactions("running").await, 0);
    assert_eq!(fixture.count_compactions("completed").await, 1);

    let (physical_seq, checkpoint) = fixture.latest_compaction().await;
    assert_eq!(checkpoint["reason"], "manual");
    assert_eq!(checkpoint["recent"], "");
    assert_eq!(checkpoint["providerState"][RESPONSES_COMPACTED_KEY], true);
    assert_eq!(
        checkpoint_window::covered_through(physical_seq, &checkpoint)
            .expect("valid visible covered_through"),
        covered
    );

    let summaries = fixture.summary_requests();
    assert_eq!(summaries.len(), 1);
    let summary_body = request_text(&summaries[0]);
    assert!(summary_body.contains("user-marker-1"));
    assert!(summary_body.contains("user-marker-2"));
    assert!(
        !summary_body.contains("user-marker-3") && !summary_body.contains("assistant-marker-3"),
        "visible compact must summarize only prefix turns 1..2, never preserved turn 3"
    );

    // Run turn 4 on Responses protocol to prove:
    // 1. preserved turn 3 replays verbatim after the checkpoint;
    // 2. stale REPLAY_KEY on preserved pre-compaction turn 3 assistant is stripped.
    let mut resp_config = (*fixture.config).clone();
    resp_config
        .llm
        .providers
        .get_mut("mock")
        .expect("mock provider")
        .protocol = Some(Protocol::Responses);
    let resp_config = Arc::new(resp_config);
    let resp_inner =
        Arc::new(EndpointRouter::from_config(&resp_config.llm).expect("responses router"))
            as Arc<dyn Chat>;
    let resp_chat: Arc<dyn Chat> = Arc::new(RecordingChat {
        inner: resp_inner,
        requests: Arc::clone(&fixture.requests),
    });
    let resp_runner = fixture.runner_with_config(resp_config, resp_chat);
    fixture.turn_with_runner(&resp_runner, 4).await;

    let turn4_req = fixture.last_step_request();
    assert!(
        turn4_req.responses_replay_state.is_none(),
        "filter_prefix_replay must strip stale REPLAY_KEY from preserved pre-compaction assistant"
    );
    let turn4_body = request_text(&turn4_req);
    assert!(turn4_body.contains("<conversation-checkpoint>"));
    assert!(turn4_body.contains("user-marker-3") && turn4_body.contains("assistant-marker-3"));
    assert!(turn4_body.contains("user-marker-4"));
    assert!(!turn4_body.contains("user-marker-1") && !turn4_body.contains("user-marker-2"));

    // A second visible compact (where the prior checkpoint's physical seq > turn 3's seq)
    // must fold the prior checkpoint + turn 3 while keeping turn 4 verbatim.
    fixture.compact("inbox_compact_2").await;
    assert_eq!(fixture.count_compactions("completed").await, 2);
    let (physical_seq_2, checkpoint_2) = fixture.latest_compaction().await;
    let covered_2 = checkpoint_window::covered_through(physical_seq_2, &checkpoint_2)
        .expect("valid second covered_through");
    let turn4_seq = fixture.turn_user_seq(4).await;
    assert!(
        covered_2 > covered && covered_2 < turn4_seq,
        "second compact must advance coverage past {covered} and stop before turn 4 ({turn4_seq}), got {covered_2}"
    );
    let summaries = fixture.summary_requests();
    assert_eq!(summaries.len(), 2);
    let second_summary_body = request_text(&summaries[1]);
    assert!(second_summary_body.contains("user-marker-3"));
    assert!(
        !second_summary_body.contains("user-marker-4"),
        "second compact must preserve turn 4 raw"
    );
}

#[tokio::test]
async fn visible_compact_on_single_turn_falls_back_to_full_compaction() {
    let fixture = Fixture::new(MockConfig {
        window: 200_000,
        high_turns: vec![],
        oversized_turn: None,
    })
    .await;

    fixture.turn(1).await;
    fixture.compact("inbox_compact_single").await;

    assert_eq!(fixture.count_compactions("running").await, 0);
    assert_eq!(fixture.count_compactions("completed").await, 1);

    let (physical_seq, checkpoint) = fixture.latest_compaction().await;
    assert!(
        checkpoint["providerState"].get(COVERED_THROUGH).is_none(),
        "single-turn compact must fall back to full compaction without COVERED_THROUGH"
    );
    assert_eq!(
        checkpoint_window::covered_through(physical_seq, &checkpoint).expect("full coverage"),
        physical_seq
    );

    let summaries = fixture.summary_requests();
    assert_eq!(summaries.len(), 1);
    let summary_body = request_text(&summaries[0]);
    assert!(
        summary_body.contains("user-marker-1") && summary_body.contains("assistant-marker-1"),
        "full compaction fallback must summarize the single turn"
    );

    fixture.turn(2).await;
    let turn2_body = request_text(&fixture.last_step_request());
    assert!(turn2_body.contains("<conversation-checkpoint>"));
    assert!(
        !turn2_body.contains("user-marker-1"),
        "single turn was fully compacted, not kept raw"
    );
    assert!(turn2_body.contains("user-marker-2"));
}

#[tokio::test]
async fn oversized_final_turn_shrinks_preserved_turns_to_zero_so_context_shrinks() {
    // Window 20_000 -> target = 5_600 -> visible keep budget = 2_800 tokens (~11_200 bytes).
    // Turn 3's assistant reply is 20_000 bytes (~5_000 tokens), exceeding the keep budget.
    let fixture = Fixture::new(MockConfig {
        window: 20_000,
        high_turns: vec![],
        oversized_turn: Some((3, 20_000)),
    })
    .await;

    fixture.turn(1).await;
    fixture.turn(2).await;
    fixture.turn(3).await;
    fixture.compact("inbox_compact_oversized").await;

    assert_eq!(fixture.count_compactions("running").await, 0);
    assert_eq!(fixture.count_compactions("completed").await, 1);

    let (_, checkpoint) = fixture.latest_compaction().await;
    assert!(
        checkpoint["providerState"].get(COVERED_THROUGH).is_none(),
        "oversized final turn must shrink kept turns to 0 (full compaction)"
    );

    let summaries = fixture.summary_requests();
    assert_eq!(summaries.len(), 1);
    let summary_body = request_text(&summaries[0]);
    assert!(
        summary_body.contains("user-marker-3"),
        "full compaction fallback must include the oversized turn 3"
    );

    fixture.turn(4).await;
    let turn4_body = request_text(&fixture.last_step_request());
    assert!(turn4_body.contains("<conversation-checkpoint>"));
    assert!(
        !turn4_body.contains(&"w".repeat(1_000)),
        "post-compaction request must actually shrink instead of keeping the oversized turn raw"
    );
    assert!(turn4_body.contains("user-marker-4"));
}
