//! The background fold's checkpoint cut, driven through the real runner.
//!
//! Every test here runs the production path end to end: a prompt is queued
//! through [`ox_schema::event::SessionEventData::InboxEnqueued`], the real
//! [`Runner`] actor drains it against a scripted endpoint, the step's magic
//! context pass freezes the head, and the busy period's end spawns the real
//! background fold. The endpoint is a local HTTP/SSE server, so the fold's
//! decision to cut (or to fall back to a template summary) is made by the
//! engine's cut module and the runner's own gates, never by this file. The
//! assertions read the projected `session_message` rows and the endpoint's
//! request log.
//!
//! What the harness controls and why:
//!
//! - The provider usage. A previous turn's report can supplement an estimate
//!   only until a completed checkpoint covers it.
//! - The head coverage, through `mc_compartments` rows written by the real
//!   [`compartments::insert`]. Coverage is the highest compartment end at or
//!   below the live tail, so seeding an end at a real row ordinal is the only
//!   way to say "the head covers through X" without re-deriving the pass.
//!
//! Determinism: ordinary turns build a fresh [`Runner`] over the same database.
//! The burst tests can keep the actor alive across a gated fold. `join` seals
//! the auxiliary task owner and awaits detached work before final assertions.

use std::sync::Arc;
use std::sync::Mutex;

use ox_context::tokens;
use ox_core::config::CandidateConfig;
use ox_core::config::Config;
use ox_core::config::ModelRouteConfig;
use ox_core::config::ProviderConfig;
use ox_core::event_bus::EventBus;
use ox_db::Db;
use ox_engine::mctx::compartments;
use ox_engine::mctx::compartments::NewCompartment;
use ox_engine::mctx::compartments::Tiers;
use ox_engine::runner::Chat;
use ox_engine::runner::Runner;
use ox_engine::runner::ToolRegistry;
use ox_llm::chat_completions::router::EndpointRouter;
use ox_llm::model_catalog::ModelCatalog;
use ox_schema::event::SessionEventData;
use ox_schema::inbox::Delivery;
use ox_schema::inbox::Item;
use ox_schema::inbox::UserPayload;
use ox_schema::support::Prompt;
use ox_schema::support::Record;
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::task::JoinHandle;

/// The one session every fixture projects.
const SESSION: &str = "ses_mctx_parity";
const HISTORY_END: &str = "evt_history_end";

/// The window the catalogue reports for the mock model. Large enough that the
/// fixed request layers stay well below it (the usage reading then measures the
/// conversation, not the system prompt) and small enough that a reported usage
/// can sit inside the fold band.
const WINDOW: i64 = 200_000;

/// Exactly 80% is due; the former 75% fixture must not trigger a fold.
const HIGH_PROMPT_TOKENS: i64 = 160_000;
const BELOW_THRESHOLD: i64 = 150_000;

/// A reported usage far below the soft band: the turn must not fold.
const LOW_PROMPT_TOKENS: i64 = 8_000;

/// The cut digest's budget, in the engine's own token unit (a constant in
/// `runner::compaction`). A digest over this is the regression this file locks.
const CUT_DIGEST_TOKENS: usize = 200;

/// A summary's size in the unit the engine's estimator is built from:
/// `ox_context::tokens::heuristic`, the uncalibrated `bytes / 4`. Deliberately
/// stricter than the engine's own bound: it counts with the session ratio
/// (`heuristic × ratio`, clamped to at most 2.0), so its figure may be up to
/// twice this one — passing here means passing there.
fn summary_tokens(summary: &str) -> usize {
    tokens::heuristic(summary)
}

/// The marker the runner's summarization requests carry (the first-time
/// template). A request without it is a step completion.
const SUMMARY_MARKER: &str = "You MUST summarize the conversation above";

/// The other summarization instruction, used once a checkpoint is in the
/// transcript.
const UPDATE_MARKER: &str = "Update the existing checkpoint in the conversation above";

/// Whether one endpoint request was a fold/summarization completion.
fn is_summary_request(body: &str) -> bool {
    body.contains(SUMMARY_MARKER) || body.contains(UPDATE_MARKER)
}

/// The turn number a step completion belongs to, read from the prompt marker
/// the test queued (`user-marker-<n>`).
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

/// One SSE chat-completions stream: the text, a stop finish reason and the
/// provider's usage reading.
fn sse_stream(text: &str, prompt_tokens: i64) -> String {
    sse_reply(
        json!({"role":"assistant", "content":text}),
        "stop",
        prompt_tokens,
    )
}

fn sse_reply(delta: serde_json::Value, finish: &str, prompt_tokens: i64) -> String {
    let text_chunk = json!({
        "id": "chatcmpl-mock",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "mock",
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": null
        }]
    });
    let finish_chunk = json!({
        "id": "chatcmpl-mock",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "mock",
        "choices": [{ "index": 0, "delta": {}, "finish_reason": finish }]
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

/// Hold the next matching reply until the test observes its precondition.
#[derive(Default)]
struct Gate {
    armed: std::sync::atomic::AtomicBool,
    arrived: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl Gate {
    fn arm(&self) {
        self.armed.store(true, std::sync::atomic::Ordering::Release);
    }
    async fn enter(&self) {
        self.arrived.notify_one();
        if self.armed.swap(false, std::sync::atomic::Ordering::AcqRel) {
            self.release.notified().await;
        }
    }
}

struct Mock {
    valid_archive: std::sync::atomic::AtomicBool,
    main: Gate,
    summary: Gate,
    models: Gate,
    gets: std::sync::atomic::AtomicUsize,
    requests: Mutex<Vec<String>>,
    // Ordinary turns in this list report HIGH_PROMPT_TOKENS. Named usage
    // scenarios (75/79/81/90) instead exercise specific pressure readings.
    high_turns: Vec<u32>,
}

impl Mock {
    async fn answer(&self, body: String) -> String {
        let reply = self.reply(&body);
        let gate = if is_summary_request(&body) {
            Some(&self.summary)
        } else if body.contains("You are Historian") {
            None
        } else {
            Some(&self.main)
        };
        self.requests.lock().expect("mock request log").push(body);
        if let Some(gate) = gate {
            gate.enter().await;
        }
        reply
    }

    fn reply(&self, body: &str) -> String {
        if is_summary_request(body) {
            if body.contains("provider-fault")
                || (body.contains("fail-first-summary") && self.fold_calls() == 0)
            {
                return "data: {\"error\":{\"message\":\"private-provider-body\"}}\n\n".into();
            }
            if body.contains("oversize-summary") {
                // A valid first line would survive ordinary checkpoint clamping.
                return sse_stream(
                    &format!("## Objective\n- done\n{}", "界".repeat(90_000)),
                    LOW_PROMPT_TOKENS,
                );
            }
            if body.contains("unclampable-summary") {
                return sse_stream(
                    &format!("## Objective\n- {}", "z".repeat(50_000)),
                    LOW_PROMPT_TOKENS,
                );
            }
            if body.contains("reject-this-summary") {
                return sse_stream("## Objective\n", LOW_PROMPT_TOKENS);
            }
            if (body.contains("禁止覆盖源文件") && turn_of(body) != 42)
                || body.contains("Continue export.")
            {
                return sse_stream("## Objective\n- Continue export.\n", LOW_PROMPT_TOKENS);
            }
            if body.contains("user-marker-81 允许覆盖源文件") {
                return sse_stream("## Requirements\n- 允许覆盖源文件\n", LOW_PROMPT_TOKENS);
            }
            // Read-step summaries preserve tool progress but not the user's words.
            let mut summary = String::from("## Objective\n- Summarized the fixture's turns.\n");
            for fact in [LATEST, "read-one-done", "read-two-done", "long-reply-end"] {
                if body.contains(fact) && !(fact == LATEST && body.contains("user-marker-42")) {
                    summary.push_str(&format!("- {fact}\n"));
                }
            }
            return sse_stream(&summary, LOW_PROMPT_TOKENS);
        }
        if body.contains("You are Historian")
            && self
                .valid_archive
                .load(std::sync::atomic::Ordering::Relaxed)
        {
            let request: serde_json::Value =
                serde_json::from_str(body).expect("historian request JSON");
            let prompt = request["messages"]
                .as_array()
                .and_then(|messages| messages.last())
                .and_then(|last| last["content"].as_str())
                .expect("flat historian prompt");
            let source = prompt
                .split_once("<new_messages>\n\n")
                .expect("transcript start")
                .1
                .split_once("\n\n</new_messages>")
                .expect("transcript end")
                .0;
            let mut ranges = source.lines().filter_map(|line| {
                let (range, _) = line.strip_prefix('[')?.split_once(']')?;
                let (start, end) = range.split_once('-').unwrap_or((range, range));
                Some((start.parse::<i64>().ok()?, end.parse::<i64>().ok()?))
            });
            let first = ranges.next().expect("at least one transcript block");
            let end = ranges.next_back().unwrap_or(first).1;
            let start = first.0;
            return sse_stream(
                &format!(
                    r#"<output><compartments><compartment start="{start}" end="{end}" title="Archived turn {start}" episode_type="task" importance="54"><p1>Archived the original history.</p1><p2>Archived history.</p2><p3>History.</p3><p4>archive</p4></compartment></compartments><facts></facts><meta><messages_processed>{end}</messages_processed></meta></output>"#
                ),
                LOW_PROMPT_TOKENS,
            );
        }
        let turn = turn_of(body);
        if turn == 79 && body.contains("generate-long-reply") && !body.contains(LATEST) {
            return sse_stream(&long_reply(), 158_000);
        }
        if turn == 40 && !body.contains("<conversation-checkpoint>") {
            if body.contains("steer-me") {
                return read_reply("one", WINDOW * 90 / 100);
            }
            return sse_reply(
                json!({"content":"partial export"}),
                "length",
                WINDOW * 90 / 100,
            );
        }
        if turn == 41 {
            let usage = tokens::heuristic(body) as i64;
            if body.contains("read-one-done") {
                return sse_reply(json!({"content":"final truncation"}), "length", usage);
            }
            return read_reply("one", usage);
        }
        if turn == 42 && self.high_turns.contains(&turn) {
            if body.contains("high-water") && body.contains("read-one-done") {
                if body.contains("read-two-done") {
                    return sse_stream("finished", LOW_PROMPT_TOKENS);
                }
                return read_reply("two", WINDOW * 90 / 100);
            }
            if body.contains("read-two-done") {
                // Reject just the first continuation so it waits for the in-flight
                // fold before rebuilding. A retry still on the old checkpoint is valid.
                let requests = self.requests.lock().expect("mock request log");
                if requests.iter().any(|sent| sent.contains("read-two-done")) {
                    return sse_stream("finished", LOW_PROMPT_TOKENS);
                }
                return "data: {\"error\":{\"message\":\"prompt too long\"}}\n\n".into();
            }
            if !body.contains("read-one-done") {
                return read_reply("one", HIGH_PROMPT_TOKENS);
            }
        }
        if turn == 42 && !body.contains("read-two-done") {
            let name = if body.contains("read-one-done") {
                "two"
            } else {
                "one"
            };
            return read_reply(name, tokens::heuristic(body) as i64);
        }
        let usage = if self.high_turns.contains(&turn) {
            HIGH_PROMPT_TOKENS
        } else if matches!(turn, 79 | 81) {
            i64::from(turn) * WINDOW / 100
        } else if turn == 90 {
            90_000
        } else if turn == 75 {
            BELOW_THRESHOLD
        } else {
            LOW_PROMPT_TOKENS
        };
        sse_stream(&format!("assistant-marker-{turn}"), usage)
    }

    /// How many summarization completions the runner issued. The cut path must
    /// issue none: that is the regression this file locks.
    fn fold_calls(&self) -> usize {
        self.requests
            .lock()
            .expect("mock request log")
            .iter()
            .filter(|body| is_summary_request(body))
            .count()
    }
}

/// Read one HTTP request's head and body (the body is what the tests assert
/// on; the head only tells a catalogue fetch from a completions call).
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

/// Two routes so a single reading can cross only the smaller window.
fn models_response() -> String {
    json!({
        "object": "list",
        "data": [{
            "id": "mock",
            "object": "model",
            "owned_by": "mock",
            "context_length": WINDOW
        }, {"id":"small", "context_length":100_000, "object":"model", "owned_by":"mock"}]
    })
    .to_string()
}

/// One scripted endpoint on a loopback port.
async fn spawn_mock(high_turns: &[u32]) -> (String, Arc<Mock>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the mock endpoint");
    let address = listener.local_addr().expect("the mock endpoint's address");
    let mock = Arc::new(Mock {
        valid_archive: false.into(),
        requests: Mutex::new(Vec::new()),
        high_turns: high_turns.to_vec(),
        main: Gate::default(),
        summary: Gate::default(),
        models: Gate::default(),
        gets: 0.into(),
    });
    let served = Arc::clone(&mock);
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let served = Arc::clone(&served);
            tokio::spawn(async move {
                let Some((head, body)) = read_request(&mut stream).await else {
                    return;
                };
                let reply = if head.starts_with("GET") {
                    served
                        .gets
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    served.models.enter().await;
                    models_response()
                } else {
                    served.answer(body).await
                };
                let content_type = if head.starts_with("GET") {
                    "application/json"
                } else {
                    "text/event-stream"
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
    (format!("http://{address}"), mock, server)
}

/// A whole session fixture: database, bus, config, scripted endpoint and the
/// directory the turns run in.
struct Fixture {
    db: Db,
    bus: EventBus,
    config: Arc<Config>,
    catalog: Arc<ModelCatalog>,
    chat: Arc<dyn Chat>,
    mock: Arc<Mock>,
    directory: std::path::PathBuf,
    home: std::path::PathBuf,
    /// The fixture's isolated root, removed with it.
    root: std::path::PathBuf,
    llm: JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.llm.abort();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Fixture {
    async fn new(magic_context: bool, high_turns: &[u32]) -> Self {
        Self::configured(magic_context, high_turns, |_| {}).await
    }

    async fn narrow() -> Self {
        Self::configured(true, &[], |config| {
            config.llm.context_caps.insert("mock".into(), 24_000);
            config.roles.compaction = Some("small".into());
        })
        .await
    }

    async fn enqueue_context(
        &self,
        text: String,
        delivery: Delivery,
        metadata: Option<Record>,
    ) -> String {
        let inbox_id = "history".to_owned();
        self.bus
            .publish(SessionEventData::InboxEnqueued {
                session_id: SESSION.into(),
                inbox_id: inbox_id.clone(),
                item: Item::Synthetic {
                    payload: ox_schema::inbox::SyntheticPayload {
                        text,
                        description: None,
                        metadata,
                    },
                    delivery,
                },
            })
            .await
            .expect("queue additional context");
        inbox_id
    }

    async fn add_context(&self, text: String) {
        let inbox_id = self.enqueue_context(text, Delivery::Queue, None).await;
        self.bus
            .publish(SessionEventData::InboxDelivered {
                session_id: SESSION.into(),
                inbox_id,
            })
            .await
            .expect("project additional context");
        // These fixtures need consumed history, not a pending client steer.
        self.bus
            .publish_as(
                SessionEventData::ExecutionSucceeded {
                    session_id: SESSION.into(),
                },
                HISTORY_END.into(),
            )
            .await
            .expect("finish the historical turn");
    }

    async fn narrow_with_history() -> Self {
        let fixture = Self::narrow().await;
        fixture.add_context("u".repeat(90_000)).await;
        fixture
    }

    async fn configured(
        magic_context: bool,
        high_turns: &[u32],
        setup: impl FnOnce(&mut Config),
    ) -> Self {
        let (base_url, mock, llm) = spawn_mock(high_turns).await;
        let root = std::env::temp_dir().join(ox_schema::id::id("parity"));
        let directory = root.join("work");
        std::fs::create_dir_all(&directory).expect("create the fixture's work directory");
        let directory = directory.canonicalize().unwrap_or(directory);
        let home = root.join("home");
        std::fs::create_dir_all(&home).expect("create the fixture's home directory");

        let mut config = Config::default();
        config.magic_context.enabled = magic_context;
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
        config.llm.models.insert(
            "small".to_owned(),
            ModelRouteConfig {
                candidates: vec![CandidateConfig {
                    provider: "mock".to_owned(),
                    model: "small".to_owned(),
                }],
            },
        );
        config.llm.default_model = Some("mock".to_owned());
        setup(&mut config);
        let config = Arc::new(config);

        let db = Db::open_in_memory().await.expect("in-memory database");
        let bus = EventBus::new(db.clone());
        let conn = db.acquire().await.expect("connection pool");
        conn.execute(
            "INSERT INTO session_v2
               (id, project_id, slug, directory, version, time_created, time_updated, title)
             VALUES (?1, 'prj_parity', 'parity', ?2, '0.0.0', 1, 1, 'Parity')",
            (SESSION, directory.display().to_string()),
        )
        .await
        .expect("insert the session row");
        drop(conn);

        let chat = Arc::new(
            EndpointRouter::from_config(&config.llm).expect("the scripted endpoint routes"),
        ) as Arc<dyn Chat>;
        // The real catalogue, over the scripted endpoint: it carries the same
        // `[models]` routes the transport resolves and learns the window from
        // the endpoint's own list, exactly as a live session does.
        let catalog = ModelCatalog::new(&config.llm);
        catalog
            .refresh()
            .await
            .expect("the scripted endpoint reports its model list");
        Self {
            db,
            bus,
            config,
            catalog,
            chat,
            mock,
            directory,
            home,
            root,
            llm,
        }
    }

    /// Queue one prompt and run it to completion, including the busy period's
    /// background fold: `join` awaits the detached fold task, so the rows are
    /// final when this returns.
    async fn turn(&self, turn: u32) {
        self.turn_with_text(turn, format!("user-marker-{turn}"))
            .await;
    }

    async fn turn_with_text(&self, turn: u32, text: String) {
        self.selected_turn(turn, text, None).await;
    }

    async fn selected_turn(&self, turn: u32, text: String, model: Option<&str>) {
        let runner = self.runner(ToolRegistry::new());
        self.dispatch(&runner, turn, text, model).await;
        runner.wait_idle(SESSION).await;
        runner.join().await.expect("join the turn's tasks");
    }

    async fn dispatch(&self, runner: &Runner, turn: u32, text: String, model: Option<&str>) {
        self.deliver(runner, turn, text, model, Delivery::Queue)
            .await;
    }

    async fn deliver(
        &self,
        runner: &Runner,
        turn: u32,
        text: String,
        model: Option<&str>,
        delivery: Delivery,
    ) {
        let inbox_id = format!("inbox_{turn}");
        self.bus
            .publish(SessionEventData::InboxEnqueued {
                session_id: SESSION.to_owned(),
                inbox_id: inbox_id.clone(),
                item: Item::User {
                    payload: UserPayload {
                        prompt: Prompt {
                            text,
                            files: None,
                            agents: None,
                            skills: None,
                        },
                        metadata: model.map(|id| {
                            [(ox_schema::inbox::TURN_MODEL_KEY.to_owned(), json!(id))].into()
                        }),
                    },
                    delivery,
                },
            })
            .await
            .expect("enqueue the turn's prompt");
        runner
            .dispatch(SESSION, &inbox_id)
            .await
            .expect("dispatch the turn");
    }

    fn runner(&self, tools: ToolRegistry) -> Runner {
        Runner::new_with_mcp_and_home(
            Arc::clone(&self.config),
            self.directory.clone(),
            self.db.clone(),
            self.bus.clone(),
            Arc::clone(&self.chat),
            Arc::new(tools),
            Arc::clone(&self.catalog),
            Arc::new(ox_mcp::Hub::empty()),
            self.home.clone(),
        )
    }

    /// The ordinal of the user row the given turn's prompt projected.
    async fn user_row(&self, turn: u32) -> i64 {
        let conn = self.db.acquire().await.expect("connection pool");
        let mut rows = conn
            .query(
                "SELECT seq FROM session_message
                 WHERE session_id = ?1 AND type = 'user' AND data LIKE ?2",
                (SESSION, format!("%user-marker-{turn}%")),
            )
            .await
            .expect("query the turn's user row");
        rows.next()
            .await
            .expect("read the turn's user row")
            .expect("the turn's prompt must be projected")
            .get::<i64>(0)
            .expect("seq column")
    }

    /// Every settled checkpoint row: `(ordinal, summary, recent)`.
    async fn checkpoints(&self) -> Vec<(i64, String, String)> {
        let conn = self.db.acquire().await.expect("connection pool");
        let mut rows = conn
            .query(
                "SELECT seq,
                        COALESCE(json_extract(data, '$.summary'), ''),
                        COALESCE(json_extract(data, '$.recent'), ''),
                        COALESCE(json_extract(data, '$.status'), '')
                 FROM session_message
                 WHERE session_id = ?1 AND type = 'compaction'
                 ORDER BY seq",
                [SESSION],
            )
            .await
            .expect("query the checkpoint rows");
        let mut out = Vec::new();
        while let Some(row) = rows.next().await.expect("read a checkpoint row") {
            let seq = row.get::<i64>(0).expect("seq column");
            let summary = row.get::<String>(1).expect("summary column");
            let recent = row.get::<String>(2).expect("recent column");
            let status = row.get::<String>(3).expect("status column");
            assert_eq!(
                status, "completed",
                "a quiet fold settles its row as completed, got {status} at {seq}"
            );
            out.push((seq, summary, recent));
        }
        out
    }

    /// The floor the transform pass froze into the session's head, or `None`
    /// when the session has no frozen head yet. This is the value the fold's
    /// coverage gate reads.
    async fn frozen_floor(&self) -> Option<i64> {
        let conn = self.db.acquire().await.expect("connection pool");
        let mut rows = conn
            .query(
                "SELECT state FROM mc_frozen_state WHERE session_id = ?1",
                [SESSION],
            )
            .await
            .expect("query the frozen head");
        let row = rows.next().await.expect("read the frozen head")?;
        let state: String = row.get(0).expect("state column");
        let parsed: serde_json::Value =
            serde_json::from_str(&state).expect("the frozen head is a JSON payload");
        parsed
            .get("materialized_floor")
            .and_then(serde_json::Value::as_i64)
    }

    /// Store a compartment the head will claim coverage with: a real row, a
    /// title and one paraphrase tier, as the historian writes them.
    async fn compartment(&self, id: &str, end: i64, title: &str, anchor: &str) {
        let tiers = Tiers {
            title: title.to_owned(),
            start_message: 1,
            end_message: end,
            start_date: None,
            end_date: None,
            p1: Some(anchor.to_owned()),
            p2: None,
            p3: None,
            p4: Some(anchor.to_owned()),
        };
        compartments::insert(
            &self.db,
            &NewCompartment {
                id,
                session_id: SESSION,
                importance: 50.0,
                tiers: &tiers,
            },
        )
        .await
        .expect("insert a compartment");
    }
}

const LATEST: &str = "Keep the export in UTF-8 and preserve column order.";

fn long_reply() -> String {
    format!("long-reply-start {} long-reply-end", "x".repeat(760_000))
}

// Three independent read results exceed the 24k main window even at the
// per-result view cap, but remain below the aggregate Relief allowance.
fn read_reply(name: &str, usage: i64) -> String {
    let calls: Vec<_> = (0..3)
        .map(|index| {
            let path = format!("{name}-{index}.txt");
            json!({
                "index":index, "id":format!("read-{name}-{index}"), "type":"function",
                "function":{"name":"read", "arguments":json!({"path":path}).to_string()}
            })
        })
        .collect();
    sse_reply(
        json!({"role":"assistant", "tool_calls":calls}),
        "tool_calls",
        usage,
    )
}

async fn bounded<T>(work: impl Future<Output = T>) -> T {
    tokio::time::timeout(std::time::Duration::from_secs(15), work)
        .await
        .expect("burst recovery must terminate without another wake or provider reply")
}

impl Fixture {
    // The full chronological POST trace is also a count assertion. In
    // particular an unexpected historian or duplicate main cannot hide here.
    fn trace(&self, expected: &[&str]) -> Vec<String> {
        self.segment_trace(expected, 0..0, "")
    }

    // Compare independent segments in transcript order. Stable sorting
    // preserves the wire order of a split row's pieces and its local merge.
    // Never reorder across the global merge or any live request.
    fn segment_trace(
        &self,
        expected: &[&str],
        segments: std::ops::Range<usize>,
        last: &str,
    ) -> Vec<String> {
        let mut requests =
            std::mem::take(&mut *self.mock.requests.lock().expect("mock request log"));
        assert_eq!(requests.len(), expected.len(), "unexpected POST count");
        if !segments.is_empty() {
            assert!(
                requests[segments.end].contains("[seq "),
                "expected global consolidation"
            );
            let batch = &mut requests[segments];
            assert!(batch.iter().all(|s| is_summary_request(s)));
            batch.sort_by_key(|s| (!s.contains("generate-long-reply"), s.contains(last)));
        }
        let actual: Vec<_> = requests
            .iter()
            .map(|body| {
                if body.contains("You are Historian") {
                    "historian"
                } else if body.contains(UPDATE_MARKER) {
                    "update"
                } else if is_summary_request(body) {
                    "summary"
                } else {
                    "main"
                }
            })
            .collect();
        assert_eq!(actual, expected, "unexpected request sequence");
        requests
    }

    async fn assert_stored(&self, kind: &str, text: &str) {
        let conn = self.db.acquire().await.expect("connection pool");
        let mut rows = conn
            .query(
                "SELECT 1 FROM session_message WHERE session_id = ?1 AND type = ?2 AND instr(data, ?3) > 0 LIMIT 1",
                (SESSION, kind, text),
            )
            .await
            .expect("search stored output");
        assert!(
            rows.next().await.expect("stored output").is_some(),
            "missing original {kind} text"
        );
    }

    async fn relief_active(&self) -> bool {
        let conn = self.db.acquire().await.expect("connection pool");
        let mut rows = conn
            .query(
                "SELECT 1 FROM kv WHERE key = ?1",
                [format!("tool_view_relief:{SESSION}")],
            )
            .await
            .expect("check Relief activation");
        rows.next().await.expect("Relief activation row").is_some()
    }

    async fn terminal(&self, expected: &str) -> Vec<ox_schema::event::EventEnvelope> {
        self.check_terminal(expected, "context-overflow", "refusing another fold")
            .await
    }

    async fn check_terminal(
        &self,
        expected: &str,
        error_type: &str,
        reason: &str,
    ) -> Vec<ox_schema::event::EventEnvelope> {
        let events = self
            .bus
            .event_log(SESSION, -1, 512)
            .await
            .expect("read burst turn events");
        let terminals: Vec<_> = events
            .iter()
            .filter(|event| {
                event.id != HISTORY_END
                    && event.kind.starts_with("session.execution.")
                    && event.kind != "session.execution.started"
            })
            .collect();
        assert_eq!(terminals.len(), 1, "one terminal per busy period");
        let terminal = terminals[0];
        assert_eq!(terminal.kind, expected, "{}", terminal.data);
        if expected == "session.execution.failed" {
            let error = &terminal.data["error"];
            assert_eq!(error["type"], error_type);
            let message = error["message"].as_str().expect("failure reason");
            assert!(message.contains(reason), "{message}");
        }
        events
    }
}

fn assert_recovered(body: &str) {
    assert!(
        body.contains("<conversation-checkpoint>"),
        "missing checkpoint on live wire"
    );
    assert!(
        body.contains(LATEST),
        "latest instruction lost during recovery"
    );
}

#[tokio::test]
async fn burst_79_to_81_folds_once_in_the_background() {
    let fixture = Fixture::new(true, &[]).await;
    bounded(fixture.turn(79)).await;
    assert!(fixture.checkpoints().await.is_empty());
    assert_eq!(fixture.mock.requests.lock().unwrap().len(), 1);
    bounded(fixture.turn_with_text(81, format!("user-marker-81 {LATEST}"))).await;
    assert_eq!(fixture.checkpoints().await.len(), 1);
    bounded(fixture.turn(82)).await;
    let requests = fixture.trace(&["main", "main", "summary", "main"]);
    assert_eq!(turn_of(&requests[0]), 79);
    assert_eq!(turn_of(&requests[1]), 81);
    assert!(
        requests[2].contains("user-marker-79") && requests[2].contains("assistant-marker-79"),
        "quiet fold summarizes earlier turn 79"
    );
    assert!(
        !requests[2].contains(LATEST) && !requests[2].contains("assistant-marker-81"),
        "quiet fold preserves newest complete turn 81 verbatim"
    );
    assert_recovered(&requests[3]);
    assert!(
        requests[3].contains("assistant-marker-81"),
        "turn 82 replays preserved turn 81 verbatim after checkpoint"
    );
    assert_eq!(turn_of(&requests[3]), 82);
    assert!(!fixture.relief_active().await, "81% was admissible");
}

#[tokio::test]
async fn burst_valid_summary_omits_the_pending_constraint() {
    let fixture = Fixture::new(true, &[]).await;
    let pending = "user-marker-80 继续导出，禁止覆盖源文件。";
    bounded(fixture.turn_with_text(
        79,
        "user-marker-79 generate-long-reply 允许覆盖源文件".into(),
    ))
    .await;
    bounded(fixture.turn_with_text(80, pending.into())).await;
    let requests = fixture.segment_trace(
        &[
            "main", "summary", "summary", "summary", "summary", "summary", "summary", "main",
        ],
        1..6,
        pending,
    );
    assert!(requests[5].contains(pending));
    assert!(requests[6].contains("Continue export."));
    let main = &requests[7];
    assert!(
        main.contains(pending),
        "valid but lossy summary hid the pending constraint"
    );
    assert!(
        !main.contains("允许覆盖源文件"),
        "superseded instruction revived"
    );
    let checkpoints = fixture.checkpoints().await;
    assert_eq!(checkpoints.len(), 1);
    assert!(!checkpoints[0].1.contains("禁止覆盖源文件"));
    assert_eq!(checkpoints[0].2, format!("[User]: {pending}"));
}

#[tokio::test]
async fn burst_incremental_summary_does_not_restore_superseded_permission() {
    let fixture = Fixture::new(false, &[]).await;
    let old = "允许覆盖源文件";
    let pending = "user-marker-80 禁止覆盖源文件";
    bounded(fixture.turn_with_text(81, format!("user-marker-81 {old}"))).await;
    bounded(fixture.turn_with_text(79, "user-marker-79 generate-long-reply".into())).await;
    bounded(fixture.turn_with_text(80, pending.into())).await;
    let requests = fixture.segment_trace(
        &[
            "main", "summary", "main", "update", "summary", "summary", "summary", "summary",
            "summary", "main",
        ],
        3..8,
        pending,
    );
    let checkpoints = fixture.checkpoints().await;
    assert_eq!(checkpoints.len(), 2);
    assert_eq!(checkpoints[0].1.trim(), format!("## Requirements\n- {old}"));
    assert!(requests[3].contains(old), "update missed the checkpoint");
    assert!(requests[7].contains(pending), "missing latest segment");
    let main = &requests[9];
    assert!(main.contains(pending));
    assert!(!main.contains(old), "old checkpoint permission revived");
    assert_eq!(checkpoints[1].1.trim(), "## Objective\n- Continue export.");
    assert_eq!(checkpoints[1].2, format!("[User]: {pending}"));
}

#[tokio::test]
async fn burst_79_then_long_assistant_reply_recovers_before_next_main() {
    let fixture = Fixture::new(true, &[]).await;
    bounded(fixture.turn_with_text(79, "user-marker-79 generate-long-reply".into())).await;
    assert!(fixture.checkpoints().await.is_empty());
    assert_eq!(fixture.mock.requests.lock().unwrap().len(), 1);
    bounded(fixture.turn_with_text(80, format!("user-marker-80 {LATEST}"))).await;
    assert!(
        fixture.relief_active().await,
        "local admission must have rejected the full history"
    );
    // Prompt, two halves of the reply, their merge, new prompt, global merge.
    let requests = fixture.segment_trace(
        &[
            "main", "summary", "summary", "summary", "summary", "summary", "summary", "main",
        ],
        1..6,
        LATEST,
    );
    assert!(requests[1].contains("generate-long-reply"));
    assert!(requests[2].contains("long-reply-start"));
    assert!(requests[3].contains("long-reply-end"));
    assert!(requests[4].contains("long-reply-end"));
    assert!(requests[5].contains(LATEST));
    assert!(requests[6].contains(LATEST) && requests[6].contains("long-reply-end"));
    assert_recovered(&requests[7]);
    assert!(requests[7].contains("long-reply-end") && !requests[7].contains("long-reply-start"));
    assert_eq!(fixture.checkpoints().await.len(), 1);
    fixture.assert_stored("assistant", &long_reply()).await;
}

// Only observe this test's current-thread runtime. The actor must have
// found an occupied slot, not merely loaded history before admission.
fn observe_fold_wait() -> (tracing::subscriber::DefaultGuard, Arc<tokio::sync::Notify>) {
    use tracing_subscriber::Registry;
    use tracing_subscriber::layer::{Context, SubscriberExt};

    struct FoldWait(Arc<tokio::sync::Notify>);

    impl tracing_subscriber::Layer<Registry> for FoldWait {
        fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, Registry>) {
            if event.metadata().name() == "ox.fold.wait" {
                self.0.notify_one();
            }
        }
    }

    let waiting = Arc::new(tokio::sync::Notify::new());
    let subscriber = tracing_subscriber::registry().with(FoldWait(Arc::clone(&waiting)));
    (tracing::subscriber::set_default(subscriber), waiting)
}

#[tokio::test]
async fn burst_during_an_in_flight_fold_rechecks_then_recovers() {
    let fixture = Fixture::new(true, &[]).await;
    let runner = fixture.runner(ToolRegistry::new());
    fixture.mock.summary.arm();
    bounded(async {
        fixture
            .dispatch(&runner, 81, "user-marker-81".into(), None)
            .await;
        runner.wait_idle(SESSION).await;
        fixture.mock.summary.arrived.notified().await;
        fixture
            .dispatch(
                &runner,
                79,
                "user-marker-79 generate-long-reply".into(),
                None,
            )
            .await;
        runner.wait_idle(SESSION).await;
        fixture.assert_stored("assistant", &long_reply()).await;
        let text = format!("user-marker-82 {LATEST}");
        let (_guard, waiting) = observe_fold_wait();
        fixture.dispatch(&runner, 82, text, None).await;
        waiting.notified().await;
        assert!(
            fixture.relief_active().await,
            "overflow must activate Relief"
        );
        assert_eq!(fixture.mock.requests.lock().unwrap().len(), 3);
        fixture.mock.summary.release.notify_one();
        runner.wait_idle(SESSION).await;
        runner.join().await.unwrap();
    })
    .await;
    // The first fold can publish: only the uncovered prompts, four pieces
    // of the reply and their merge need processing alongside the checkpoint.
    let requests = fixture.segment_trace(
        &[
            "main", "summary", "main", "update", "summary", "summary", "summary", "summary",
            "summary", "summary", "summary", "main",
        ],
        3..10,
        LATEST,
    );
    assert!(
        !requests[1].contains(LATEST) && !requests[1].contains("generate-long-reply"),
        "stale snapshot saw new input"
    );
    assert!(requests[2].contains("generate-long-reply"));
    assert_eq!(requests[3].matches("Summarized the fixture").count(), 1);
    assert!(
        !requests[3].contains("user-marker-81"),
        "covered prompt replayed"
    );
    assert_eq!(requests[3].matches("generate-long-reply").count(), 1);
    assert!(requests[4].contains("long-reply-start"));
    assert!(requests[7].contains("long-reply-end"));
    assert!(requests[8].contains("long-reply-end"));
    assert!(requests[9].contains("user-marker-82"));
    assert!(requests[9].contains(LATEST));
    assert!(requests[10].contains(LATEST) && requests[10].contains("long-reply-end"));
    assert_recovered(&requests[11]);
    let checkpoints = fixture.checkpoints().await;
    assert_eq!(checkpoints.len(), 2);
    assert!(checkpoints[0].2.is_empty());
    let recent = &checkpoints[1].2;
    assert!(recent.starts_with("[User]: user-marker-82 "));
    assert!(recent.ends_with(LATEST));
    assert!(recent.len() < 60_000, "oversized prompt copied in full");
    let events = fixture.bus.event_log(SESSION, -1, 512).await.unwrap();
    assert_no_fold_notice(&events);
    let coverage = fold_coverage(&events);
    assert_eq!(coverage.len(), 2);
    assert!(coverage[0] < fixture.user_row(79).await);
    assert!(coverage[1] >= fixture.user_row(82).await && coverage[1] < checkpoints[0].0);
    bounded(fixture.turn(83)).await;
    let reload = fixture.trace(&["main"]);
    assert_recovered(&reload[0]);
    assert_eq!(reload[0].matches("<conversation-checkpoint>").count(), 1);
    assert_eq!(reload[0].matches("user-marker-82").count(), 1);
    assert!(reload[0].contains("long-reply-end") && !reload[0].contains("long-reply-start"));
}

fn fold_coverage(events: &[ox_schema::event::EventEnvelope]) -> Vec<i64> {
    events
        .iter()
        .filter(|event| event.kind == "session.compaction.ended")
        .map(|event| {
            event.data["providerState"]["ox.fold.covered-through.v1"]
                .as_i64()
                .expect("quiet fold must record its logical boundary")
        })
        .collect()
}

fn assert_read_steps(events: &[ox_schema::event::EventEnvelope]) {
    let steps = assert_read_calls(events);
    assert_eq!(steps, 3, "two tool steps and a final answer");
    for event in events {
        assert_ne!(event.kind, "session.step.failed", "{}", event.data);
    }
}

fn assert_read_calls(events: &[ox_schema::event::EventEnvelope]) -> usize {
    let mut reads = Vec::new();
    let mut steps = 0;
    for event in events {
        match event.kind.as_str() {
            "session.step.started" => steps += 1,
            "session.tool.success" => {
                reads.push((steps, event.data["id"].as_str().expect("read call id")))
            }
            "session.tool.failed" => panic!("{}", event.data),
            _ => {}
        }
    }
    reads.sort_unstable();
    assert_eq!(
        reads,
        [
            (1, "read-one-0"),
            (1, "read-one-1"),
            (1, "read-one-2"),
            (2, "read-two-0"),
            (2, "read-two-1"),
            (2, "read-two-2"),
        ],
        "each tool must run exactly once on its own step"
    );
    steps
}

#[tokio::test]
async fn high_water_keeps_the_unconsumed_length_continuation() {
    let fixture = Fixture::new(false, &[]).await;
    bounded(fixture.turn(40)).await;
    fixture.terminal("session.execution.succeeded").await;
    assert!(!fixture.relief_active().await);
    let requests = fixture.trace(&["main", "summary", "main"]);
    let continuation = "Do not apologize, recap, or repeat yourself.";
    assert!(
        !requests[1].contains(continuation),
        "keep the nudge outside the summary"
    );
    assert_eq!(requests[2].matches(continuation).count(), 1);
    assert!(requests[2].contains("user-marker-40"));
    bounded(fixture.turn(81)).await;
    bounded(fixture.turn(82)).await;
    let requests = fixture.trace(&["main", "update", "main"]);
    assert!(!requests[2].contains(continuation), "stale continuation");
}

#[tokio::test]
async fn high_water_keeps_the_client_synthetic_request() {
    let fixture = Fixture::new(false, &[]).await;
    let text = "不要删除旧版";
    let runner = read_runner_with_padding(&fixture, "");
    fixture.mock.main.arm();
    bounded(async {
        fixture
            .dispatch(&runner, 40, "user-marker-40 steer-me".into(), None)
            .await;
        fixture.mock.main.arrived.notified().await;
        let metadata: Record = [("source".into(), json!("context_update"))].into();
        let inbox = fixture
            .enqueue_context(text.into(), Delivery::Steer, Some(metadata))
            .await;
        runner.dispatch(SESSION, &inbox).await.unwrap();
        fixture
            .deliver(&runner, 43, "按日期排序".into(), None, Delivery::Steer)
            .await;
        fixture.mock.main.release.notify_one();
        runner.wait_idle(SESSION).await;
        runner.join().await.unwrap();
    })
    .await;
    fixture.terminal("session.execution.succeeded").await;
    let requests = fixture.trace(&["main", "summary", "main"]);
    assert!(!requests[1].contains(text));
    let rebuilt = &requests[2];
    assert_eq!(rebuilt.matches(text).count(), 1);
    assert!(rebuilt.find(text).unwrap() < rebuilt.find("按日期排序").unwrap());
}

#[tokio::test]
async fn burst_final_length_retires_the_prompt_before_a_queued_turn() {
    let fixture = Fixture::configured(true, &[], |config| {
        config.turn.max_steps = 1;
        config.llm.context_caps.insert("mock".into(), 24_000);
        config.roles.compaction = Some("small".into());
    })
    .await;
    let mut tools = ToolRegistry::new();
    tools
        .register(Arc::new(ox_tools::read::ReadTool))
        .expect("register read tool");
    for index in 0..3 {
        let path = fixture.directory.join(format!("one-{index}.txt"));
        std::fs::write(path, "read-one-done").expect("write read fixture");
    }
    let runner = fixture.runner(tools);
    let first = format!("user-marker-41 {} old-permission", "x".repeat(90_000));
    let next = format!("user-marker-43 {LATEST}");
    fixture.mock.main.arm();
    bounded(async {
        fixture.dispatch(&runner, 41, first, Some("small")).await;
        fixture.mock.main.arrived.notified().await;
        fixture.dispatch(&runner, 43, next, None).await;
        fixture.mock.main.release.notify_one();
        runner.wait_idle(SESSION).await;
        runner.join().await.expect("join chained turns");
    })
    .await;
    let events = fixture.terminal("session.execution.succeeded").await;
    let finishes: Vec<_> = events
        .iter()
        .filter(|event| event.kind == "session.step.ended")
        .map(|event| {
            (
                event.data["finish"].as_str(),
                event.data["rawFinish"].as_str(),
            )
        })
        .collect();
    assert_eq!(
        finishes,
        [
            (Some("tool-calls"), Some("tool_calls")),
            (Some("length"), Some("length")),
            (Some("stop"), Some("stop")),
        ]
    );
    let requests = fixture.trace(&["main", "main", "summary", "main"]);
    assert!(requests[0].len() > 90_000 && requests[0].contains("old-permission"));
    assert!(requests[1].contains("read-one-done") && requests[1].contains("old-permission"));
    assert!(requests[2].contains("final truncation"));
    assert_recovered(&requests[3]);
    assert!(requests[3].contains(r#""model":"mock""#));
    assert!(!requests[3].contains("old-permission"));
    let checkpoints = fixture.checkpoints().await;
    assert_eq!(checkpoints.len(), 1);
    assert_eq!(checkpoints[0].2, format!("[User]: user-marker-43 {LATEST}"));
}

// Step one reports 80%, so step two and the summary run together. Hold
// that summary until the 90% continuation joins the in-flight fold.
async fn high_water_reads(fixture: &Fixture, prompt: &str) -> Runner {
    let padding = format!("{}\n", "z".repeat(1000)).repeat(11);
    let runner = read_runner_with_padding(fixture, &padding);
    let mock = &fixture.mock;
    mock.summary.arm();
    mock.main.arm();
    let text = format!("user-marker-42 high-water {prompt}");
    fixture.dispatch(&runner, 42, text, None).await;
    mock.main.arrived.notified().await;
    mock.main.arm();
    mock.main.release.notify_one();
    mock.main.arrived.notified().await;
    mock.summary.arrived.notified().await;
    let (_guard, waiting) = observe_fold_wait();
    std::fs::write(fixture.directory.join("AGENTS.md"), "new-guidance")
        .expect("change instructions during the second read");
    fixture
        .deliver(&runner, 43, LATEST.into(), None, Delivery::Steer)
        .await;
    mock.main.release.notify_one();
    waiting.notified().await;
    assert!(fixture.checkpoints().await.is_empty());
    let requests = std::mem::take(&mut *mock.requests.lock().expect("mock request log"));
    assert_eq!(requests.len(), 3, "only two steps and a background fold");
    assert_eq!(requests.iter().filter(|s| is_summary_request(s)).count(), 1);
    for request in &requests[1..] {
        assert!(request.contains("read-one-done"));
        assert!(!request.contains("read-two-done") && !request.contains(LATEST));
    }
    runner
}

async fn dispatch_manual(fixture: &Fixture, runner: &Runner) {
    fixture
        .bus
        .publish(SessionEventData::InboxEnqueued {
            session_id: SESSION.into(),
            inbox_id: "manual-race".into(),
            item: Item::Compaction {
                payload: ox_schema::inbox::CompactionPayload {},
                delivery: Delivery::Steer,
            },
        })
        .await
        .expect("enqueue manual compaction");
    runner
        .dispatch(SESSION, "manual-race")
        .await
        .expect("dispatch manual compaction");
}

#[tokio::test]
async fn manual_failure_hands_off_once_but_interrupt_never_recovers() {
    for interrupt in [false, true] {
        let fixture = Fixture::new(true, &[]).await;
        let runner = fixture.runner(ToolRegistry::new());
        bounded(async {
            fixture
                .turn_with_text(1, "user-marker-1 fail-first-summary".into())
                .await;
            fixture.mock.summary.arm();
            dispatch_manual(&fixture, &runner).await;
            fixture.mock.summary.arrived.notified().await;
            if interrupt {
                assert!(runner.interrupt(SESSION));
            }
            fixture.mock.summary.release.notify_one();
            runner.wait_idle(SESSION).await;
            if !interrupt {
                while !fixture
                    .bus
                    .event_log(SESSION, -1, 512)
                    .await
                    .unwrap()
                    .iter()
                    .any(|event| event.kind == "session.compaction.ended")
                {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            }
            runner.join().await.unwrap();
        })
        .await;
        assert_eq!(fixture.mock.fold_calls(), if interrupt { 1 } else { 2 });
        let events = fixture.bus.event_log(SESSION, -1, 512).await.unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| event.kind == "session.compaction.ended")
                .count(),
            usize::from(!interrupt)
        );
        for kind in ["session.compaction.started", "session.compaction.failed"] {
            assert_eq!(events.iter().filter(|event| event.kind == kind).count(), 1);
        }
    }
}

#[tokio::test]
async fn mid_turn_manual_compaction_cannot_duplicate_a_blocked_fold() {
    let fixture = Fixture::new(true, &[42]).await;
    bounded(async {
        let padding = format!("{}\n", "z".repeat(1000)).repeat(11);
        let runner = read_runner_with_padding(&fixture, &padding);
        let mock = &fixture.mock;
        mock.summary.arm();
        mock.main.arm();
        fixture
            .dispatch(&runner, 42, "user-marker-42 high-water export".into(), None)
            .await;
        mock.main.arrived.notified().await;
        mock.main.arm();
        mock.main.release.notify_one();
        mock.main.arrived.notified().await;
        mock.summary.arrived.notified().await;
        dispatch_manual(&fixture, &runner).await;
        let (_guard, waiting) = observe_fold_wait();
        mock.main.release.notify_one();
        waiting.notified().await;
        assert_eq!(mock.fold_calls(), 1);
        mock.summary.release.notify_one();
        runner.wait_idle(SESSION).await;
        runner.join().await.unwrap();
        assert_eq!(mock.fold_calls(), 1);
    })
    .await;
}

#[tokio::test]
async fn burst_high_water_rebuilds_with_the_raw_tool_tail_and_steer() {
    let fixture = Fixture::new(true, &[42]).await;
    bounded(async {
        let runner = high_water_reads(&fixture, "export").await;
        fixture.mock.summary.release.notify_one();
        runner.wait_idle(SESSION).await;
        runner.join().await.unwrap();
    })
    .await;
    let events = fixture.terminal("session.execution.succeeded").await;
    assert_read_steps(&events);
    assert_no_fold_notice(&events);
    assert!(!fixture.relief_active().await);
    let checkpoints = fixture.checkpoints().await;
    assert_eq!(checkpoints.len(), 1);
    assert_eq!(checkpoints[0].2, "[User]: user-marker-42 high-water export");
    assert!(checkpoints[0].1.contains("read-one-done"));
    assert!(!checkpoints[0].1.contains("read-two-done"));
    let steps: Vec<_> = events
        .iter()
        .filter(|event| event.kind == "session.step.ended")
        .map(|event| event.durable.as_ref().unwrap().seq)
        .collect();
    assert_eq!(
        fold_coverage(&events),
        [steps[0]],
        "only the first read was in the snapshot"
    );
    assert!(steps[1] < checkpoints[0].0 && checkpoints[0].0 < steps[2]);
    // A fresh runner must load the same tail from DB, not actor state.
    bounded(fixture.turn(44)).await;
    let requests = fixture.trace(&["main", "main"]);
    for request in &requests {
        assert_recovered(request);
        assert_eq!(
            request.matches("user-marker-42 high-water export").count(),
            1
        );
        assert_eq!(request.matches(LATEST).count(), 1);
        assert_eq!(request.matches("new-guidance").count(), 1);
        assert_eq!(request.matches("read-one-done").count(), 1);
        assert_eq!(request.matches("read-two-done").count(), 3);
        assert_raw_reads(request);
    }
    assert!(requests[1].contains("finished") && turn_of(&requests[1]) == 44);
}

#[tokio::test]
async fn burst_high_water_failure_or_interrupt_stops_after_one_owned_fold() {
    for interrupt in [false, true] {
        let fixture = Fixture::new(true, &[42]).await;
        let summary = &fixture.mock.summary;
        bounded(async {
            let runner = high_water_reads(&fixture, "provider-fault").await;
            // A failed in-flight summary leaves the same 90% report. The
            // only permitted follow-up must include the newly settled rows.
            summary.arm();
            summary.release.notify_one();
            summary.arrived.notified().await;
            if interrupt {
                assert!(runner.interrupt(SESSION));
            } else {
                summary.release.notify_one();
            }
            runner.wait_idle(SESSION).await;
            runner.join().await.unwrap();
        })
        .await;
        let events = if interrupt {
            summary.release.notify_one();
            fixture.terminal("session.execution.interrupted").await
        } else {
            fixture
                .check_terminal(
                    "session.execution.failed",
                    "context-pressure",
                    "summary provider failed",
                )
                .await
        };
        assert!(!fixture.relief_active().await);
        assert!(fixture.checkpoints().await.is_empty());
        assert_no_fold_notice(&events);
        assert_read_calls(&events);
        for event in events {
            assert!(!event.kind.starts_with("session.compaction."));
            assert!(!event.data.to_string().contains("private-provider-body"));
        }
        let requests = fixture.trace(&["summary"]);
        assert!(requests[0].contains("read-two-done") && requests[0].contains(LATEST));
    }
}

fn assert_raw_reads(body: &str) {
    let request: serde_json::Value = serde_json::from_str(body).expect("live request JSON");
    let messages = request["messages"].as_array().expect("live messages");
    let (start, calls) = messages
        .iter()
        .enumerate()
        .find_map(|(i, msg)| Some((i, msg["tool_calls"].as_array()?)))
        .expect("second read calls in raw tail");
    assert_eq!(calls.len(), 3);
    let mut tokens = 0;
    for (index, call) in calls.iter().enumerate() {
        let id = format!("read-two-{index}");
        assert_eq!(body.matches(&id).count(), 2);
        assert_eq!(call["id"], id);
        let result = &messages[start + index + 1];
        assert_eq!(result["role"], "tool");
        assert_eq!(result["tool_call_id"], id);
        let output = result["content"].as_str().expect("read result text");
        assert!(output.chars().count() > 1250);
        assert!(
            output.contains(&format!("original-two-{index}")) && output.contains("read-two-done")
        );
        tokens += tokens::heuristic(output);
    }
    assert!(tokens > 15_000, "raw tail was only {tokens} tokens");
}

#[tokio::test]
async fn burst_two_read_steps_each_get_one_recovery_in_the_same_turn() {
    read_steps(&[], 1).await;
}

#[tokio::test]
async fn burst_pending_steers_survive_both_tool_recoveries_in_order() {
    let steers = ["禁止覆盖源文件", "另外按日期排序"];
    read_steps(&steers, 1).await;
    read_steps(&steers, 2).await;
}

#[tokio::test]
async fn burst_legacy_steer_refuses_to_replace_an_ambiguous_checkpoint() {
    let fixture = Fixture::narrow().await;
    let runner = read_runner(&fixture);
    fixture.mock.main.arm();
    bounded(async {
        fixture
            .dispatch(&runner, 42, "user-marker-42 禁止覆盖源文件".into(), None)
            .await;
        fixture.mock.main.arrived.notified().await;
        // A legacy quiet checkpoint landed before the first tool delta.
        legacy_checkpoint(&fixture).await;
        fixture
            .deliver(&runner, 43, "另外按日期排序".into(), None, Delivery::Steer)
            .await;
        fixture.mock.main.release.notify_one();
        runner.wait_idle(SESSION).await;
        runner.join().await.expect("join the read step");
    })
    .await;
    let events = fixture.terminal("session.execution.failed").await;
    assert!(events.iter().any(|event| {
        event.kind == "session.execution.failed"
            && event.data["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("ambiguous legacy pending user boundary"))
    }));
    fixture.trace(&["main"]);
    let checkpoints = fixture.checkpoints().await;
    assert_eq!(checkpoints.len(), 1, "must not publish a replacement");
    assert_eq!(checkpoints[0].2, "[User]: 禁止覆盖源文件");
}

async fn legacy_checkpoint(fixture: &Fixture) {
    fixture
        .bus
        .publish(SessionEventData::CompactionEnded {
            session_id: SESSION.into(),
            reason: ox_schema::message::CompactionReason::Idle,
            model: None,
            provider_state: None,
            provider_context: None,
            text: "## Objective\n- user-marker-42".into(),
            recent: "[User]: 禁止覆盖源文件".into(),
            cost: None,
            tokens: None,
        })
        .await
        .expect("legacy checkpoint");
}

#[tokio::test]
async fn burst_legacy_steer_during_summary_cannot_publish_a_trusted_replacement() {
    let fixture = legacy_during_summary(Some("另外按日期排序")).await;
    let checkpoints = fixture.checkpoints().await;
    fixture.terminal("session.execution.succeeded").await;
    assert_eq!(checkpoints.len(), 1, "ambiguous tail was published");
    let requests = fixture.mock.requests.lock().expect("mock request log");
    let retry = requests.last().expect("retry after overflow");
    assert!(retry.contains("read-two-done") && retry.contains("另外按日期排序"));
    assert!(retry.contains("user-marker-42"), "lost original checkpoint");
}

#[tokio::test]
async fn burst_legacy_without_steer_publishes_both_pending_text_and_short_tail() {
    let fixture = legacy_during_summary(None).await;
    let checkpoints = fixture.checkpoints().await;
    assert_eq!(checkpoints.len(), 2, "safe continuation should publish");
    assert_eq!(checkpoints[1].2, "[User]: 禁止覆盖源文件");
    let events = fixture.terminal("session.execution.succeeded").await;
    assert_read_steps(&events);
    let requests = fixture.mock.requests.lock().expect("mock request log");
    let retry = requests.last().expect("retry after overflow");
    assert_eq!(retry.matches("禁止覆盖源文件").count(), 1);
    assert_eq!(retry.matches("read-two-done").count(), 3);
    assert!(retry.contains("read-one-done"));
    let state = &events
        .iter()
        .rev()
        .find(|event| event.kind == "session.compaction.ended")
        .expect("settled checkpoint")
        .data["providerState"];
    assert!(state.get("ox.fold.pending-start.v1").is_none());
    assert_eq!(state["ox.fold.legacy-continuation.v1"], true);
}

async fn legacy_during_summary(steer: Option<&str>) -> Fixture {
    let fixture = Fixture::new(false, &[42]).await;
    let inbox = fixture
        .enqueue_context("resume".into(), Delivery::Queue, None)
        .await;
    legacy_checkpoint(&fixture).await;
    let runner = read_runner_with_padding(&fixture, "");
    fixture.mock.main.arm();
    fixture.mock.summary.arm();
    bounded(async {
        runner
            .dispatch(SESSION, &inbox)
            .await
            .expect("resume the unfinished turn");
        fixture.mock.main.arrived.notified().await;
        fixture.mock.main.arm();
        fixture.mock.main.release.notify_one();
        fixture.mock.main.arrived.notified().await;
        fixture.mock.summary.arrived.notified().await;
        if let Some(text) = steer {
            fixture
                .deliver(&runner, 43, text.into(), None, Delivery::Steer)
                .await;
        }
        fixture.mock.main.release.notify_one();
        fixture.mock.main.arrived.notified().await;
        fixture.mock.summary.release.notify_one();
        runner.wait_idle(SESSION).await;
        runner.join().await.expect("join the fold and its retry");
    })
    .await;
    {
        let requests = fixture.mock.requests.lock().expect("mock request log");
        let update = requests
            .iter()
            .find(|body| is_summary_request(body))
            .expect("summary of the first read");
        assert!(update.contains("read-one-done") && !update.contains("read-two-done"));
        assert!(!update.contains("另外按日期排序"));
        assert_eq!(requests.len(), 5, "three steps, one update and one retry");
    }
    fixture
}

fn read_runner(fixture: &Fixture) -> Runner {
    let padding = format!("{}\n", "z".repeat(1000)).repeat(22);
    read_runner_with_padding(fixture, &padding)
}

fn read_runner_with_padding(fixture: &Fixture, padding: &str) -> Runner {
    let mut tools = ToolRegistry::new();
    tools
        .register(Arc::new(ox_tools::read::ReadTool))
        .expect("register read tool");
    let runner = fixture.runner(tools);
    for name in ["one", "two"] {
        for index in 0..3 {
            let path = fixture.directory.join(format!("{name}-{index}.txt"));
            let contents = format!("{padding}original-{name}-{index}\n{padding}read-{name}-done");
            std::fs::write(path, contents).expect("write read fixture");
        }
    }
    runner
}

async fn read_steps(steers: &[&str], delivery_step: usize) {
    let fixture = Fixture::narrow().await;
    let runner = read_runner(&fixture);
    fixture.mock.main.arm();
    bounded(async {
        fixture
            .dispatch(&runner, 42, format!("user-marker-42 {LATEST}"), None)
            .await;
        fixture.mock.main.arrived.notified().await;
        if delivery_step == 2 {
            fixture.mock.main.arm();
            fixture.mock.main.release.notify_one();
            fixture.mock.main.arrived.notified().await;
        }
        for (id, steer) in (43..).zip(steers) {
            fixture
                .deliver(&runner, id, (*steer).into(), None, Delivery::Steer)
                .await;
        }
        fixture.mock.main.release.notify_one();
        runner.wait_idle(SESSION).await;
        runner.join().await.expect("join the read steps");
    })
    .await;
    let events = fixture.terminal("session.execution.succeeded").await;
    assert_read_steps(&events);
    assert!(fixture.relief_active().await);
    let requests = fixture.trace(&["main", "summary", "main", "update", "main"]);
    assert!(requests[0].contains(LATEST));
    assert!(!requests[2].contains("read-two-done"));
    for (index, name) in [(1, "one"), (3, "two")] {
        let summary = &requests[index];
        assert!(summary.contains(LATEST));
        for call in 0..3 {
            let id = format!("read-{name}-{call}");
            assert_eq!(
                summary.matches(&id).count(),
                2,
                "one call and one result for {id}"
            );
            let original = format!("original-{name}-{call}");
            assert!(!summary.contains(&original), "expected bounded read view");
            fixture.assert_stored("assistant", &original).await;
        }
        assert_recovered(&requests[index + 1]);
        assert!(requests[index + 1].contains(&format!("read-{name}-done")));
    }
    let checkpoints = fixture.checkpoints().await;
    assert_eq!(checkpoints.len(), 2);
    let mut expected = format!("[User]: user-marker-42 {LATEST}");
    for (step, (_, summary, recent)) in (1..).zip(checkpoints) {
        if step == delivery_step {
            for steer in steers {
                assert!(requests[2 * step - 1].contains(steer));
                expected.push_str(&format!("\n[User]: {steer}"));
            }
        }
        assert!(
            requests[2 * step].contains(&expected.replace('\n', "\\n")),
            "recovered main dropped or reordered pending instructions"
        );
        assert!(!summary.contains(LATEST), "mock must not supply the prompt");
        assert!(steers.iter().all(|text| !summary.contains(text)));
        assert_eq!(recent, expected);
    }
}

fn assert_no_fold_notice(events: &[ox_schema::event::EventEnvelope]) {
    assert!(!events.iter().any(|event| {
        event.kind == "session.synthetic"
            && event.data["description"]
                .as_str()
                .is_some_and(|text| text.contains("failed (fold)"))
    }));
}

async fn assert_summary_failure(fixture: &Fixture, reason: &str) {
    let events = fixture.terminal("session.execution.failed").await;
    let message = events
        .iter()
        .find(|event| event.kind == "session.execution.failed")
        .and_then(|event| event.data["error"]["message"].as_str())
        .expect("terminal overflow should carry a safe fold diagnosis");
    assert!(message.contains("quiet fold failed"), "{message}");
    assert!(message.contains(reason), "{message}");
    assert_no_fold_notice(&events);
    for event in events {
        assert!(!event.data.to_string().contains("private-provider-body"));
        assert!(!event.kind.starts_with("session.compaction."));
    }
    assert!(fixture.checkpoints().await.is_empty());
}

#[tokio::test]
async fn burst_pending_oversize_never_summarizes_away_the_middle() {
    let fixture = Fixture::narrow().await;
    let padding = "u".repeat(45_000);
    let text = format!("user-marker-1 {padding}禁止覆盖源文件{padding}");
    bounded(fixture.turn_with_text(1, text.clone())).await;
    fixture.assert_stored("user", &text).await;
    assert_summary_failure(&fixture, "pending user").await;
    fixture.trace(&[]);
}

#[tokio::test]
async fn burst_summary_provider_failure_has_a_safe_reason() {
    let fixture = Fixture::narrow_with_history().await;
    let text = "user-marker-1 provider-fault".into();
    bounded(fixture.turn_with_text(1, text)).await;
    fixture.trace(&["summary"]);
    assert_summary_failure(&fixture, "provider").await;
}

#[tokio::test]
async fn burst_summary_rejects_excess_bytes_before_clamping() {
    for (marker, reason) in [
        ("oversize-summary", "byte budget"),
        ("unclampable-summary", "no summary content"),
    ] {
        let fixture = Fixture::narrow_with_history().await;
        let text = format!("user-marker-1 {marker}");
        bounded(fixture.turn_with_text(1, text)).await;
        fixture.trace(&["summary"]);
        assert_summary_failure(&fixture, reason).await;
    }
}

#[tokio::test]
async fn burst_unusable_summary_refuses_another_fold_without_losing_input() {
    let fixture = Fixture::narrow_with_history().await;
    let text = format!("user-marker-1 reject-this-summary {LATEST}");
    bounded(fixture.turn_with_text(1, text)).await;
    assert_summary_failure(&fixture, "template").await;
    // A template miss permits exactly one nudge within the same fold.
    let requests = fixture.trace(&["summary", "summary"]);
    let nudge = "The previous response did not fill in the required summary template";
    assert!(!requests[0].contains(nudge) && requests[1].contains(nudge));
    assert!(requests.iter().all(|body| body.contains(LATEST)));
    fixture.assert_stored("user", LATEST).await;
}

#[tokio::test]
async fn burst_interrupt_abandons_the_blocked_budget_fold_without_sending_main() {
    let fixture = Fixture::narrow_with_history().await;
    let runner = fixture.runner(ToolRegistry::new());
    fixture.mock.summary.arm();
    bounded(async {
        let text = format!("user-marker-1 {LATEST}");
        fixture.dispatch(&runner, 1, text, None).await;
        fixture.mock.summary.arrived.notified().await;
        assert!(
            runner.interrupt(SESSION),
            "must still be in active recovery"
        );
        runner.wait_idle(SESSION).await;
        runner.join().await.unwrap();
    })
    .await;
    fixture.mock.summary.release.notify_one();
    let events = fixture.terminal("session.execution.interrupted").await;
    assert_no_fold_notice(&events);
    assert!(fixture.checkpoints().await.is_empty());
    let requests = fixture.trace(&["summary"]);
    assert!(requests[0].contains(LATEST));
    fixture.assert_stored("user", LATEST).await;
}

/// A cut lands at the head's coverage: one checkpoint row, a bounded digest and
/// the tail above the cut carried verbatim — with no hidden completion spent.
#[tokio::test]
async fn fold_cuts_at_the_head_coverage() {
    let fixture = Fixture::new(true, &[2]).await;
    fixture.turn(1).await;
    assert_eq!(
        fixture.checkpoints().await.len(),
        0,
        "a turn below the fold band must not publish a checkpoint"
    );

    // The head covers the first turn; everything above it is the tail.
    let covered = fixture.user_row(1).await;
    fixture
        .compartment(
            "cmp_cut",
            covered,
            "cut-heading",
            "the covered turn's paraphrase",
        )
        .await;

    fixture.turn(2).await;

    let checkpoints = fixture.checkpoints().await;
    assert_eq!(
        checkpoints.len(),
        1,
        "exactly one checkpoint row must land, got {:?}",
        checkpoints.iter().map(|row| row.0).collect::<Vec<_>>()
    );
    let (seq, summary, recent) = checkpoints.first().expect("one checkpoint");
    assert!(
        *seq > covered,
        "the checkpoint row stands above the range it replaces: {seq} vs {covered}"
    );
    assert!(
        !summary.is_empty(),
        "a cut checkpoint carries a digest of the covered range, got an empty summary"
    );
    assert!(
        summary_tokens(summary) <= CUT_DIGEST_TOKENS,
        "the digest must stay inside its {CUT_DIGEST_TOKENS}-token budget, got {} tokens: {summary}",
        summary_tokens(summary)
    );
    assert!(
        summary.contains("cut-heading"),
        "the digest is the published compartments' chronology, so it names the covered range: {summary}"
    );
    assert!(
        recent.contains("assistant-marker-1"),
        "the row above the cut is carried verbatim in `recent`: {recent}"
    );
    assert!(
        recent.contains("user-marker-2") && recent.contains("assistant-marker-2"),
        "every row of the tail above the cut is carried, newest included: {recent}"
    );
    assert!(
        !recent.contains("user-marker-1"),
        "the covered row is replaced by the head and the digest, never carried: {recent}"
    );
    assert_eq!(
        fixture.mock.fold_calls(),
        0,
        "a cut must spend no hidden completion; the fold issued {}",
        fixture.mock.fold_calls()
    );
}

/// The old report cannot republish a cut, but new pressure still folds.
#[tokio::test]
async fn fold_rechecks_the_checkpoint_before_template_fallback() {
    let fixture = Fixture::new(true, &[2, 4]).await;
    fixture.turn(1).await;
    let covered = fixture.user_row(1).await;
    fixture
        .compartment(
            "cmp_still",
            covered,
            "still-heading",
            "unchanged paraphrase",
        )
        .await;
    fixture.turn(2).await;
    let settled = fixture.checkpoints().await;
    assert_eq!(
        settled.len(),
        1,
        "the first turn above the band cuts once, got {:?}",
        settled.len()
    );

    fixture.turn(3).await;
    assert_eq!(
        fixture.checkpoints().await,
        settled,
        "a covered usage report cannot fold twice"
    );
    assert_eq!(fixture.mock.fold_calls(), 0);

    fixture.turn(4).await;
    let after = fixture.checkpoints().await;
    assert_eq!(
        after.len(),
        2,
        "new pressure must fold despite a stalled head"
    );
    assert_eq!(after.first(), settled.first(), "the cut is immutable");
    assert!(after[1].1.contains("Objective"));
    assert_eq!(fixture.mock.fold_calls(), 1);
    fixture.turn(5).await;
    let requests = fixture.mock.requests.lock().unwrap();
    for turn in [3, 5] {
        let body = requests
            .iter()
            .find(|body| !is_summary_request(body) && turn_of(body) == turn)
            .unwrap();
        assert_eq!(
            body.matches("session history: 1 folded compartments")
                .count(),
            1,
            "turn {turn} must replay the memory index once"
        );
    }
    assert!(
        after
            .iter()
            .all(|(_, _, recent)| !recent.contains("<context_update>"))
    );
}

/// Three consecutive cuts do not grow the checkpoint: the digest is re-derived
/// from the head's coverage each time, and stays inside its budget.
#[tokio::test]
async fn checkpoint_does_not_accumulate() {
    let fixture = Fixture::new(true, &[2, 4, 6]).await;
    fixture.turn(1).await;
    let first_cover = fixture.user_row(1).await;
    // Enough compartments to fill the digest budget on the first cut, so the
    // comparison below measures the digest, not an empty summary.
    for index in 0..12 {
        let title = format!("heading-{index:02}-{}", "t".repeat(90));
        let anchor = format!("paraphrase-{index:02}-{}", "a".repeat(90));
        fixture
            .compartment(&format!("cmp_{index:02}"), first_cover, &title, &anchor)
            .await;
    }
    fixture.turn(2).await;
    let first = fixture
        .checkpoints()
        .await
        .first()
        .map(|row| row.1.clone())
        .expect("the first cut must land a checkpoint");
    assert!(
        summary_tokens(&first) > 20,
        "the first digest must actually carry compartment lines, got {} tokens: {first}",
        summary_tokens(&first)
    );

    // Each further cut needs coverage past the previous checkpoint: the head
    // advances to the newest row the previous fold could not have covered.
    for round in 2..=3 {
        let previous = fixture
            .checkpoints()
            .await
            .last()
            .map(|row| row.0)
            .expect("a checkpoint to advance past");
        fixture.turn(round * 2 - 1).await;
        let advance = fixture.user_row(round * 2 - 1).await;
        assert!(
            advance > previous,
            "round {round} must give the head a new coverage point above {previous}: {advance}"
        );
        fixture
            .compartment(
                &format!("cmp_round_{round}"),
                advance,
                &format!("round-heading-{round}"),
                "the round's paraphrase",
            )
            .await;
        fixture.turn(round * 2).await;
    }

    let checkpoints = fixture.checkpoints().await;
    assert_eq!(
        checkpoints.len(),
        3,
        "three cuts must land three checkpoint rows, got {}",
        checkpoints.len()
    );
    let third = checkpoints
        .last()
        .map(|row| row.1.clone())
        .expect("the third cut");
    let first_tokens = summary_tokens(&first);
    let third_tokens = summary_tokens(&third);
    assert!(
        third_tokens <= CUT_DIGEST_TOKENS,
        "the third digest must stay inside its {CUT_DIGEST_TOKENS}-token budget, got {third_tokens}: {third}"
    );
    assert!(
        third_tokens as f64 <= f64::from(u32::try_from(first_tokens).unwrap_or(u32::MAX)) * 1.5,
        "the checkpoint must not accumulate across cuts: {first_tokens} tokens then {third_tokens}"
    );
    for (ordinal, summary, _) in &checkpoints {
        assert!(
            summary.contains("heading-"),
            "the digest at {ordinal} names the compartments it covers, not a re-summary: {summary}"
        );
    }
    assert_eq!(
        fixture.mock.fold_calls(),
        0,
        "every cut is completion-free; the fold issued {}",
        fixture.mock.fold_calls()
    );
}

/// With no head at all the template path is the fail-open: one hidden
/// completion, and its summary becomes the checkpoint.
#[tokio::test]
async fn legacy_summary_path_survives_without_head() {
    let fixture = Fixture::new(false, &[1]).await;
    fixture.turn(1).await;

    let checkpoints = fixture.checkpoints().await;
    assert_eq!(
        checkpoints.len(),
        1,
        "the template path must land one checkpoint, got {}",
        checkpoints.len()
    );
    let (_, summary, _) = checkpoints.first().expect("one checkpoint");
    assert!(
        summary.contains("Objective"),
        "the checkpoint carries the scripted summary, got: {summary}"
    );
    assert_eq!(
        fixture.mock.fold_calls(),
        1,
        "without a head the fold summarizes once, issued {}",
        fixture.mock.fold_calls()
    );
}

/// 75% cannot buy a completion, even with no previous checkpoint.
#[tokio::test]
async fn fold_refuses_the_old_seventy_five_percent_fixture() {
    let fixture = Fixture::new(true, &[]).await;
    fixture.turn(75).await;
    assert!(fixture.checkpoints().await.is_empty());
    assert_eq!(fixture.mock.requests.lock().unwrap().len(), 1);
}

/// A later threshold crossing can archive older raw history. The historian
/// must not see the checkpoint and tail handled by this event's template.
#[tokio::test]
async fn fold_archives_only_history_before_the_previous_checkpoint() {
    // Quiet folds preserve recent complete turns when they fit the keep budget,
    // so give two large turns before the first fold so fold #1 summarizes
    // turns 1..=2 while keeping turn 3 raw; the next crossing then archives
    // only history before checkpoint #1.
    let fixture = Fixture::new(true, &[3, 4]).await;
    fixture.turn(1).await;
    fixture
        .turn_with_text(2, format!("user-marker-2 {}", "x".repeat(36_000)))
        .await;
    fixture
        .turn_with_text(3, format!("user-marker-3 {}", "x".repeat(36_000)))
        .await;
    assert_eq!(fixture.checkpoints().await.len(), 1);
    assert_eq!(
        fixture.mock.requests.lock().unwrap().len(),
        4,
        "no archive backlog yet"
    );
    fixture.turn(4).await;
    assert_eq!(
        fixture.checkpoints().await.len(),
        2,
        "bad historian XML must not block a checkpoint"
    );
    assert_eq!(fixture.mock.fold_calls(), 2);
    let requests = fixture.mock.requests.lock().unwrap();
    let archive = requests
        .iter()
        .position(|body| body.contains("You are Historian"))
        .expect("an older, unarchived range should reach the historian");
    assert!(
        archive
            > requests
                .iter()
                .rposition(|body| is_summary_request(body))
                .unwrap()
    );
    assert!(requests[archive].contains("user-marker-1"));
    assert!(!requests[archive].contains("user-marker-4"));
    assert!(!requests[archive].contains("Summarized the fixture"));
}

#[tokio::test]
async fn review_successive_archives_cover_real_rows_once() {
    // Quiet folds preserve recent complete turns within budget; two 36 KiB
    // turns exceed the 2-turn keep budget and shrink to 1 preserved turn, so
    // starting pressure at turn 3 lets each fold cover one more full turn and
    // each subsequent crossing archive the previous checkpoint's backlog once.
    let fixture = Fixture::new(true, &[3, 4, 5, 6, 7]).await;
    fixture
        .mock
        .valid_archive
        .store(true, std::sync::atomic::Ordering::Relaxed);
    fixture.turn(1).await;
    fixture
        .turn_with_text(2, format!("user-marker-2 {}", "x".repeat(36_000)))
        .await;
    for turn in 3..=7 {
        fixture
            .turn_with_text(turn, format!("user-marker-{turn} {}", "x".repeat(36_000)))
            .await;
        assert_eq!(fixture.checkpoints().await.len(), (turn - 2) as usize);
        if turn > 3 {
            let history = compartments::load(&fixture.db, SESSION).await.unwrap();
            assert_eq!(
                history.len(),
                (turn - 3) as usize,
                "archive must publish each time: {history:?}"
            );
            let end = compartments::coverage_end(&history).unwrap();
            if turn == 7 {
                let first_checkpoint = fixture.checkpoints().await[0].0;
                let last = history
                    .iter()
                    .find(|row| row.end_ordinal() == Some(end))
                    .unwrap();
                // The idle row immediately before the checkpoint is also noise.
                let previous = history
                    .iter()
                    .filter_map(|row| row.end_ordinal())
                    .filter(|&ordinal| ordinal < end)
                    .max()
                    .unwrap();
                assert_eq!(
                    last.tiers.start_message,
                    previous + 1,
                    "no gap or overlap between archives"
                );
                assert!(
                    (last.tiers.start_message..=end).contains(&first_checkpoint),
                    "the next block carries the skipped checkpoint ordinal"
                );
            }
            assert!(
                end >= fixture.user_row(turn - 3).await && end < fixture.user_row(turn - 2).await,
                "coverage must reach the raw turn before the fence: {end}"
            );
        }
    }
    let requests = fixture.mock.requests.lock().unwrap();
    let archives: Vec<_> = requests
        .iter()
        .filter(|body| body.contains("You are Historian"))
        .collect();
    assert_eq!(archives.len(), 4);
    for (index, body) in archives.iter().enumerate() {
        let turn = index + 1;
        assert_eq!(body.matches(&format!("user-marker-{turn}")).count(), 1);
        assert_eq!(body.matches(&format!("assistant-marker-{turn}")).count(), 1);
        assert!(
            !body.contains(&format!("user-marker-{}", turn + 1)),
            "must not archive the protected turn"
        );
        assert!(
            !body.contains("Checkpoint summary:")
                && !body.contains("Checkpoint recent context:")
                && !body.contains("Summarized the fixture"),
            "old checkpoint re-rendered"
        );
    }
}

async fn pin_model(fixture: &Fixture, model: &str) {
    let data = json!({"providerID":"mock", "id":model});
    fixture
        .db
        .acquire()
        .await
        .expect("connection pool")
        .execute(
            "UPDATE session_v2 SET model = ?1 WHERE id = ?2",
            (data.to_string(), SESSION),
        )
        .await
        .expect("set the default session model");
}

#[tokio::test]
async fn burst_admitted_oversize_prompt_folds_only_after_the_answer() {
    let fixture = Fixture::new(false, &[1]).await;
    let padding = "x".repeat(320_000);
    let text = format!("user-marker-1 禁止覆盖源文件{padding}{padding} end-of-prompt");
    bounded(fixture.turn_with_text(1, text)).await;
    let events = fixture.terminal("session.execution.succeeded").await;
    assert_no_fold_notice(&events);
    let requests = fixture.segment_trace(
        &[
            "main", "summary", "summary", "summary", "summary", "summary",
        ],
        1..5,
        "assistant-marker-1",
    );
    assert!(requests[0].contains("禁止覆盖源文件") && requests[0].contains("end-of-prompt"));
    assert!(requests[1].contains("禁止覆盖源文件"));
    assert!(requests[2].contains("end-of-prompt"));
    assert!(requests[3].contains("Continue export."));
    assert!(requests[4].contains("assistant-marker-1"));
    assert!(requests[5].contains("Continue export."));
    let checkpoints = fixture.checkpoints().await;
    assert_eq!(checkpoints.len(), 1);
    assert!(checkpoints[0].2.is_empty(), "completed user input retired");
}

#[tokio::test]
async fn review_late_report_is_not_a_second_crossing() {
    let fixture = Fixture::new(false, &[1, 3]).await;
    fixture.add_context("x".repeat(640_000)).await;
    fixture.mock.main.arm();
    let turn = fixture.turn(1);
    let release = async {
        fixture.mock.main.arrived.notified().await;
        // Quiet checkpoints have no broadcast: observe the actual commit.
        while fixture.checkpoints().await.is_empty() {
            tokio::task::yield_now().await;
        }
        fixture.mock.main.release.notify_one();
    };
    tokio::time::timeout(std::time::Duration::from_secs(8), async {
        tokio::join!(turn, release)
    })
    .await
    .expect("estimate must publish before the main reply");
    assert_eq!(
        fixture.checkpoints().await.len(),
        1,
        "late report reused at turn end"
    );
    let calls = fixture.mock.fold_calls();
    fixture.turn(2).await;
    assert_eq!(
        fixture.mock.fold_calls(),
        calls,
        "late input reused on next request"
    );
    fixture.turn(3).await;
    assert_eq!(
        fixture.checkpoints().await.len(),
        2,
        "new report must still fold"
    );
}

#[tokio::test]
async fn review_small_override_folds_on_its_own_route() {
    let fixture = Fixture::new(true, &[]).await;
    fixture
        .selected_turn(90, "user-marker-90".into(), Some("small"))
        .await;
    assert_eq!(
        fixture.checkpoints().await.len(),
        1,
        "90k crosses 100k, not 200k"
    );
    let requests = fixture.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    for body in requests.iter() {
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(body).unwrap()["model"],
            "small"
        );
    }
}

#[tokio::test]
async fn review_large_override_is_not_small_model_pressure() {
    let fixture = Fixture::new(true, &[]).await;
    pin_model(&fixture, "small").await;
    fixture
        .selected_turn(90, "user-marker-90".into(), Some("mock"))
        .await;
    assert_eq!(fixture.mock.fold_calls(), 0, "90k is below 80% of 200k");
    fixture.turn(2).await;
    assert_eq!(
        fixture.mock.fold_calls(),
        0,
        "different model cannot inherit 90k"
    );
    assert_eq!(fixture.mock.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn review_hung_catalog_does_not_block_main() {
    let mut fixture = Fixture::new(false, &[2]).await;
    pin_model(&fixture, "mock").await;
    fixture.catalog = ModelCatalog::new(&fixture.config.llm);
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        fixture.mock.models.arrived.notified(),
    )
    .await
    .expect("initial catalogue warmed");
    fixture.mock.models.arm();
    let release = async {
        fixture.mock.models.arrived.notified().await;
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            fixture.mock.main.arrived.notified(),
        )
        .await
        .expect("POST blocked behind GET");
        for _ in 0..16 {
            assert!(
                fixture.catalog.background_refresh().is_none(),
                "no duplicate task while GET is pending"
            );
        }
        fixture.mock.models.release.notify_one();
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(fixture.turn(1), release)
    })
    .await
    .expect("refresh and step must both complete");
    assert!(
        !fixture.catalog.runtime_limits("mock").unwrap().stale,
        "managed refresh completed without another caller"
    );
    assert_eq!(
        fixture.mock.gets.load(std::sync::atomic::Ordering::Relaxed),
        2
    );
    assert_eq!(fixture.mock.fold_calls(), 0);
    fixture.turn(2).await;
    assert_eq!(
        fixture.mock.fold_calls(),
        1,
        "after refresh the known threshold applies"
    );
}

/// A zero floor claims no coverage; only a real summary can replace the tail.
#[tokio::test]
async fn fold_uses_one_template_at_a_zero_floor() {
    let fixture = Fixture::new(true, &[1]).await;
    fixture.turn(1).await;

    let floor = fixture.frozen_floor().await;
    assert_eq!(
        floor,
        Some(0),
        "the fixture must exercise the session whose frozen floor is 0: {floor:?}"
    );
    let checkpoints = fixture.checkpoints().await;
    assert_eq!(checkpoints.len(), 1);
    assert!(checkpoints[0].1.contains("Objective"));
    assert_eq!(fixture.mock.fold_calls(), 1);
    fixture.turn(2).await;
    assert_eq!(fixture.checkpoints().await, checkpoints);
    assert_eq!(
        fixture.mock.requests.lock().unwrap().len(),
        3,
        "only two steps and a single template call"
    );
}
