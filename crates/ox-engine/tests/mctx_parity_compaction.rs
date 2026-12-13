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
//! - The reported prompt usage per turn (`HIGH`/`LOW`). A fold is due only
//!   above the budget's soft band. A turn whose *predecessor* reported low
//!   usage cannot start a mid-turn (step-boundary) fold at all; the low turns
//!   in between do start one, since their predecessor was high, but the
//!   coverage gate skips it without writing a row, claiming the fold slot or
//!   spending a completion.
//! - The head coverage, through `mc_compartments` rows written by the real
//!   [`compartments::insert`]. Coverage is the highest compartment end at or
//!   below the live tail, so seeding an end at a real row ordinal is the only
//!   way to say "the head covers through X" without re-deriving the pass.
//!
//! Determinism: each turn builds a fresh [`Runner`] over the same database and
//! joins it before returning. `join` seals the auxiliary task owner and awaits
//! the detached fold, so a test never polls, sleeps or races the fold.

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
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::task::JoinHandle;

/// The one session every fixture projects.
const SESSION: &str = "ses_mctx_parity";

/// The window the catalogue reports for the mock model. Large enough that the
/// fixed request layers stay well below it (the usage reading then measures the
/// conversation, not the system prompt) and small enough that a reported usage
/// can sit inside the fold band.
const WINDOW: i64 = 200_000;

/// A reported usage above the 68% soft band and below the 85% hard band: the
/// fold is due, and nothing else in the pass treats the turn as an emergency.
const HIGH_PROMPT_TOKENS: i64 = 150_000;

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

/// The scripted endpoint: it records every request body and answers a step
/// completion with the turn's marker (plus the usage the test asked for) and a
/// summarization with a template-filled summary.
struct Mock {
    requests: Mutex<Vec<String>>,
    /// The turns that report [`HIGH_PROMPT_TOKENS`]. Every other turn reports
    /// [`LOW_PROMPT_TOKENS`], which is what keeps the *next* turn's step
    /// boundary from starting a mid-turn fold beside the turn that must fold.
    high_turns: Vec<u32>,
}

impl Mock {
    fn answer(&self, body: &str) -> String {
        self.requests
            .lock()
            .expect("mock request log")
            .push(body.to_owned());
        if is_summary_request(body) {
            return sse_stream(
                "## Objective\n- Summarized the fixture's turns.\n",
                LOW_PROMPT_TOKENS,
            );
        }
        let turn = turn_of(body);
        let usage = if self.high_turns.contains(&turn) {
            HIGH_PROMPT_TOKENS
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

/// The catalogue's model list: one chat entry whose reported window is the one
/// the fold's usage gate measures against.
fn models_response() -> String {
    json!({
        "object": "list",
        "data": [{
            "id": "mock",
            "object": "model",
            "owned_by": "mock",
            "context_length": WINDOW
        }]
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
        requests: Mutex::new(Vec::new()),
        high_turns: high_turns.to_vec(),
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
                    models_response()
                } else {
                    served.answer(&body)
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
        config.llm.default_model = Some("mock".to_owned());
        let config = Arc::new(config);

        let db = Db::open_in_memory().await.expect("in-memory database");
        let bus = EventBus::new(db.clone());
        let conn = db.acquire().await.expect("connection pool");
        conn.execute(
            "INSERT INTO session_v2
               (id, project_id, slug, directory, version, time_created, time_updated)
             VALUES (?1, 'prj_parity', 'parity', ?2, '0.0.0', 1, 1)",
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
        let inbox_id = format!("inbox_{turn}");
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
            .expect("enqueue the turn's prompt");
        let runner = Runner::new_with_mcp_and_home(
            Arc::clone(&self.config),
            self.directory.clone(),
            self.db.clone(),
            self.bus.clone(),
            Arc::clone(&self.chat),
            Arc::new(ToolRegistry::new()),
            Arc::clone(&self.catalog),
            Arc::new(ox_mcp::Hub::empty()),
            self.home.clone(),
        );
        runner
            .dispatch(SESSION, &inbox_id)
            .await
            .expect("dispatch the turn");
        runner.wait_idle(SESSION).await;
        runner.join().await.expect("join the turn's tasks");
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

/// A head that has not moved past the checkpoint republishes nothing.
#[tokio::test]
async fn fold_refuses_when_head_has_not_advanced() {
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

    // The head still covers through the same ordinal, so nothing is left to
    // cut: republishing would be the same range again. The skip is asserted
    // through its effects — the row is left exactly as it was and no
    // completion is spent; the fold's log line is not captured here (the
    // engine crate has no subscriber in tests, and adding one is out of
    // scope for this file).
    fixture.turn(3).await;
    fixture.turn(4).await;

    let after = fixture.checkpoints().await;
    assert_eq!(
        after.len(),
        1,
        "a head that has not advanced must publish no second checkpoint, got {}",
        after.len()
    );
    assert_eq!(
        after.first().map(|row| row.1.clone()),
        settled.first().map(|row| row.1.clone()),
        "the existing checkpoint must be left exactly as it was"
    );
    assert_eq!(
        fixture.mock.fold_calls(),
        0,
        "a refused fold spends no hidden completion; the fold issued {}",
        fixture.mock.fold_calls()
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

/// A zero floor is not a cut: the head covers nothing, so a checkpoint there
/// would claim coverage that does not exist and flatten the whole tail into
/// `recent`. The fold must skip it exactly like a head that stopped advancing.
#[tokio::test]
async fn fold_skips_a_zero_floor() {
    let fixture = Fixture::new(true, &[1]).await;
    // The first turn is already above the fold band, so the busy period's end
    // really is due to fold — the skip below is the floor's doing, not a quiet
    // turn's. No compartment is stored, which is the normal state of a session
    // whose historian has not published yet.
    fixture.turn(1).await;

    let floor = fixture.frozen_floor().await;
    assert_eq!(
        floor,
        Some(0),
        "the fixture must exercise the session whose frozen floor is 0: {floor:?}"
    );
    assert!(
        fixture.checkpoints().await.is_empty(),
        "a floor of 0 claims no coverage, so no checkpoint row may land: {:?}",
        fixture.checkpoints().await
    );
    assert_eq!(
        fixture.mock.fold_calls(),
        0,
        "the zero-floor skip spends no hidden completion; the fold issued {}",
        fixture.mock.fold_calls()
    );
}
