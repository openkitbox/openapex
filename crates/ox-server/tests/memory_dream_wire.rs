//! Wire-level HTTP integration tests for the `/api/memory/dream/*` control plane.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ox_core::config::{CandidateConfig, Config, ModelRouteConfig, ProviderConfig};
use ox_core::event_bus::EventBus;
use ox_db::Db;
use ox_engine::mctx::memory;
use ox_llm::chat_completions::EndpointRouter;
use ox_schema::id::now_millis;
use salvo::http::StatusCode;
use salvo::prelude::*;
use salvo::test::{ResponseExt, TestClient};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::timeout;

use ox_server::api::AppState;
use ox_server::{build_router, build_state_on_with_bus, runner};

const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const MODEL_LIST: &str = r#"{"object":"list","data":[{"id":"mock","object":"model","owned_by":"mock","context_length":200000}]}"#;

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
        let addr = listener.local_addr().expect("mock LLM address");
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
                        let read = match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(read) => read,
                        };
                        buf.extend_from_slice(&chunk[..read]);
                        if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let headers = String::from_utf8_lossy(&buf[..body_start]).into_owned();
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
                            line.split_once(':').and_then(|(key, value)| {
                                key.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                        })
                        .unwrap_or_default();
                    while buf.len() < body_start + content_length {
                        let read = match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(read) => read,
                        };
                        buf.extend_from_slice(&chunk[..read]);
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
                        .unwrap_or_else(|| text_sse("<curate></curate>"));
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

    fn push_text(&self, text: &str) {
        self.responses
            .lock()
            .expect("lock responses")
            .push_back(text_sse(text));
    }

    fn push_gate(&self, gate: Arc<RequestGate>) {
        self.gates.lock().expect("lock gates").push_back(gate);
    }

    fn request_count(&self) -> usize {
        self.requests.lock().expect("lock requests").len()
    }
}

fn text_sse(text: &str) -> String {
    let chunk1 = json!({
        "id": "chatcmpl-dream-wire",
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
        "id": "chatcmpl-dream-wire",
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
        "id": "chatcmpl-dream-wire",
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

struct Fixture {
    state: AppState,
    router: Arc<Router>,
    home: PathBuf,
}

impl Fixture {
    async fn new(llm_base_url: Option<&str>) -> Self {
        let home = std::env::temp_dir().join(format!("ox-dream-wire-{}", ox_schema::id::id("t")));
        std::fs::create_dir_all(&home).expect("create isolated temp home");

        let mut config = Config {
            event_heartbeat_ms: 60_000,
            ..Config::default()
        };
        config.magic_context.enabled = true;
        config.magic_context.dreamer_enabled = true;
        config.magic_context.archive_retention_days = 30;
        if let Some(base_url) = llm_base_url {
            config.llm.providers.insert(
                "mock".to_owned(),
                ProviderConfig {
                    base_url: base_url.to_owned(),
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
        }

        let db = Db::open_in_memory().await.expect("in-memory database");
        let bus = EventBus::new(db.clone());
        let chat = Arc::new(EndpointRouter::from_config(&config.llm).expect("chat router"))
            as Arc<dyn runner::Chat>;
        let state = build_state_on_with_bus(
            config,
            chat,
            runner::ToolRegistry::with_builtins(),
            db,
            bus,
            home.join("global"),
        )
        .await
        .expect("test app state");
        if llm_base_url.is_some() {
            state
                .services()
                .model_catalog
                .refresh()
                .await
                .expect("refresh mock model catalog");
        }
        let router = Arc::new(build_router(state.clone()));
        Self {
            state,
            router,
            home,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://localhost{path}")
    }

    async fn finish(self) {
        self.state.runtime.stop().cancel();
        let _ = timeout(
            Duration::from_secs(10),
            self.state.runtime.shutdown(&self.state),
        )
        .await;
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

async fn seed_classified_memory(db: &Db, project: &str, content: &str, category: &str) -> String {
    let id = memory::write_memory_with_embedding(db, project, content, category, None)
        .await
        .expect("seed memory");
    let conn = db.acquire_write().await.expect("write conn");
    conn.execute(
        "UPDATE mc_memory SET importance = 50.0 WHERE id = ?1",
        [id.as_str()],
    )
    .await
    .expect("mark seeded memory classified");
    id
}

async fn seed_consolidation_fixture(db: &Db, project: &str, now: i64) {
    // 1. Exact duplicate pair across categories.
    seed_classified_memory(
        db,
        project,
        "SQLite uses WAL mode for concurrent reads",
        "ARCHITECTURE",
    )
    .await;
    seed_classified_memory(
        db,
        project,
        "  sqlite   uses WAL mode for concurrent reads ",
        "CONSTRAINTS",
    )
    .await;

    // 2. Expirable unconfirmed historian row (>30 days old, even with recent verified_at).
    let expirable_id = seed_classified_memory(
        db,
        project,
        "Temporary migration flag was checked once",
        "NAMING",
    )
    .await;
    {
        let conn = db.acquire_write().await.expect("write conn");
        let old = now - 40 * DAY_MS;
        conn.execute(
            "UPDATE mc_memory
                SET source = 'historian', seen_count = 1,
                    created_at = ?2, updated_at = ?2, last_used_at = ?2, verified_at = ?3
              WHERE id = ?1",
            (expirable_id.as_str(), old, now - 1_000),
        )
        .await
        .expect("age expirable historian row");
    }

    // 3. Aged archived row past archive_retention_days (30 days).
    let purgeable_id =
        seed_classified_memory(db, project, "Obsolete archived observation", "NAMING").await;
    {
        let conn = db.acquire_write().await.expect("write conn");
        let aged = now - 45 * DAY_MS;
        conn.execute(
            "UPDATE mc_memory
                SET status = 'archived', archive_reason = 'expired',
                    updated_at = ?2, archived_at = ?2,
                    embedding = NULL, embedding_model = NULL
              WHERE id = ?1",
            (purgeable_id.as_str(), aged),
        )
        .await
        .expect("archive and age row");
    }
}

async fn dump_dream_tables(db: &Db) -> (Vec<String>, Vec<String>, Vec<String>) {
    let conn = db.acquire().await.expect("read conn");
    let mut mem = Vec::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT id, project, category, content, status, archive_reason, superseded_by,
                        importance, seen_count, updated_at, last_used_at, verified_at, archived_at
                   FROM mc_memory ORDER BY CAST(id AS INTEGER)",
            )
            .await
            .expect("prepare mc_memory dump");
        let mut rows = stmt.query(()).await.expect("query mc_memory");
        while let Some(row) = rows.next().await.expect("next mc_memory row") {
            mem.push(format!(
                "{}|{}|{}|{}|{}|{:?}|{:?}|{}|{}|{}|{}|{}|{:?}",
                row.get::<String>(0).expect("id"),
                row.get::<String>(1).expect("project"),
                row.get::<String>(2).expect("category"),
                row.get::<String>(3).expect("content"),
                row.get::<String>(4).expect("status"),
                row.get::<Option<String>>(5).expect("archive_reason"),
                row.get::<Option<String>>(6).expect("superseded_by"),
                row.get::<f64>(7).expect("importance"),
                row.get::<i64>(8).expect("seen_count"),
                row.get::<i64>(9).expect("updated_at"),
                row.get::<i64>(10).expect("last_used_at"),
                row.get::<i64>(11).expect("verified_at"),
                row.get::<Option<i64>>(12).expect("archived_at"),
            ));
        }
    }
    let mut states = Vec::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT project, task, last_run_at, last_attempt_at, last_status,
                        last_error, consecutive_failures, rotation_cursor, fingerprints
                   FROM mc_dream_state ORDER BY project, task",
            )
            .await
            .expect("prepare mc_dream_state dump");
        let mut rows = stmt.query(()).await.expect("query mc_dream_state");
        while let Some(row) = rows.next().await.expect("next mc_dream_state row") {
            states.push(format!(
                "{}|{}|{:?}|{}|{:?}|{:?}|{}|{}|{:?}",
                row.get::<String>(0).expect("project"),
                row.get::<String>(1).expect("task"),
                row.get::<Option<i64>>(2).expect("last_run_at"),
                row.get::<i64>(3).expect("last_attempt_at"),
                row.get::<Option<String>>(4).expect("last_status"),
                row.get::<Option<String>>(5).expect("last_error"),
                row.get::<i64>(6).expect("consecutive_failures"),
                row.get::<i64>(7).expect("rotation_cursor"),
                row.get::<Option<String>>(8).expect("fingerprints"),
            ));
        }
    }
    let mut runs = Vec::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT id, trigger, status, entries_json, merged, archived, purged
                   FROM mc_dream_run ORDER BY id",
            )
            .await
            .expect("prepare mc_dream_run dump");
        let mut rows = stmt.query(()).await.expect("query mc_dream_run");
        while let Some(row) = rows.next().await.expect("next mc_dream_run row") {
            runs.push(format!(
                "{}|{}|{}|{}|{}|{}|{}",
                row.get::<String>(0).expect("id"),
                row.get::<String>(1).expect("trigger"),
                row.get::<String>(2).expect("status"),
                row.get::<String>(3).expect("entries_json"),
                row.get::<i64>(4).expect("merged"),
                row.get::<i64>(5).expect("archived"),
                row.get::<i64>(6).expect("purged"),
            ));
        }
    }
    (mem, states, runs)
}

#[tokio::test(flavor = "multi_thread")]
async fn dream_status_reports_initial_state_and_rejects_invalid_inputs() {
    let fixture = Fixture::new(None).await;

    let mut response = TestClient::get(fixture.url("/api/memory/dream/status"))
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(response.status_code, Some(StatusCode::OK));
    let body: Value = response.take_json().await.expect("status JSON");
    let data = &body["data"];
    assert_eq!(data["enabled"], true);
    assert_eq!(data["archive_retention_days"], 30);
    assert_eq!(data["running"], false);
    assert_eq!(data["in_flight"], json!([]));
    assert_eq!(
        data["memory_counts"],
        json!({ "active": 0, "archived": 0, "embedded": 0, "unembedded": 0 })
    );
    assert_eq!(data["states"], json!([]));
    assert_eq!(data["recent_runs"], json!([]));

    // Empty `project` query string is treated as None.
    let response = TestClient::get(fixture.url("/api/memory/dream/status"))
        .query("project", "")
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(response.status_code, Some(StatusCode::OK));

    // Non-integer `limit` returns 400 InvalidRequestError on both status and runs.
    let mut bad_status = TestClient::get(fixture.url("/api/memory/dream/status"))
        .query("limit", "abc")
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(bad_status.status_code, Some(StatusCode::BAD_REQUEST));
    let bad_status_body: Value = bad_status.take_json().await.expect("bad status JSON");
    assert_eq!(bad_status_body["_tag"], "InvalidRequestError");

    let mut bad_runs = TestClient::get(fixture.url("/api/memory/dream/runs"))
        .query("limit", "abc")
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(bad_runs.status_code, Some(StatusCode::BAD_REQUEST));
    let bad_runs_body: Value = bad_runs.take_json().await.expect("bad runs JSON");
    assert_eq!(bad_runs_body["_tag"], "InvalidRequestError");

    // Malformed JSON bodies return 400 InvalidRequestError.
    let bad_run = TestClient::post(fixture.url("/api/memory/dream/run"))
        .body("{not-json")
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(bad_run.status_code, Some(StatusCode::BAD_REQUEST));

    let bad_preview = TestClient::post(fixture.url("/api/memory/dream/preview"))
        .body("{not-json")
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(bad_preview.status_code, Some(StatusCode::BAD_REQUEST));

    fixture.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn dream_preview_is_accurate_and_strictly_read_only() {
    let fixture = Fixture::new(None).await;
    let project = "/proj-wire-preview";
    let now = now_millis();
    seed_consolidation_fixture(&fixture.state.db, project, now).await;

    let before = dump_dream_tables(&fixture.state.db).await;

    // Empty body is accepted (global preview with include_llm = false).
    let mut response = TestClient::post(fixture.url("/api/memory/dream/preview"))
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(response.status_code, Some(StatusCode::OK));
    let body: Value = response.take_json().await.expect("preview JSON");
    let data = &body["data"];
    assert_eq!(
        data["exact_merges"]
            .as_array()
            .expect("exact_merges array")
            .len(),
        1
    );
    assert_eq!(data["expirable"], 1);
    assert_eq!(data["purgeable"], 1);
    assert_eq!(data["llm_executed"], false);

    // Scoped JSON body produces the same counts and mutates zero tables.
    let mut scoped = TestClient::post(fixture.url("/api/memory/dream/preview"))
        .json(&json!({ "project": project, "include_llm": false }))
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(scoped.status_code, Some(StatusCode::OK));
    let scoped_body: Value = scoped.take_json().await.expect("scoped preview JSON");
    assert_eq!(scoped_body["data"]["expirable"], 1);
    assert_eq!(scoped_body["data"]["purgeable"], 1);
    assert_eq!(scoped_body["data"]["llm_executed"], false);

    let after = dump_dream_tables(&fixture.state.db).await;
    assert_eq!(
        before, after,
        "POST /api/memory/dream/preview must not mutate mc_memory, mc_dream_state, or mc_dream_run"
    );

    fixture.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn dream_run_consolidates_purges_persists_history_and_updates_status() {
    let fixture = Fixture::new(None).await;
    let project_a = "/proj-wire-a";
    let project_b = "/proj-wire-b";
    let now = now_millis();
    seed_consolidation_fixture(&fixture.state.db, project_a, now).await;
    seed_consolidation_fixture(&fixture.state.db, project_b, now).await;

    // Scoped manual run touches only project_a.
    let mut run_a_res = TestClient::post(fixture.url("/api/memory/dream/run"))
        .json(&json!({ "project": project_a }))
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(run_a_res.status_code, Some(StatusCode::OK));
    let run_a_body: Value = run_a_res.take_json().await.expect("run A JSON");
    let run_a = &run_a_body["data"];
    assert_eq!(run_a["trigger"], "manual", "run A: {run_a}");
    assert_eq!(run_a["status"], "completed", "run A: {run_a}");
    assert_eq!(run_a["merged"], 1);
    assert_eq!(run_a["archived"], 2);
    assert_eq!(run_a["purged"], 1);
    let run_a_id = run_a["id"].as_str().expect("run A id").to_owned();

    // project_b must remain untouched until global run.
    let mut status_b_res = TestClient::get(fixture.url("/api/memory/dream/status"))
        .query("project", project_b)
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(status_b_res.status_code, Some(StatusCode::OK));
    let status_b: Value = status_b_res.take_json().await.expect("status B JSON");
    assert_eq!(status_b["data"]["memory_counts"]["active"], 3);
    assert_eq!(status_b["data"]["memory_counts"]["archived"], 1);

    // Status for project_a reflects consolidated counts and recorded run.
    let mut status_a_res = TestClient::get(fixture.url("/api/memory/dream/status"))
        .query("project", project_a)
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(status_a_res.status_code, Some(StatusCode::OK));
    let status_a: Value = status_a_res.take_json().await.expect("status A JSON");
    assert_eq!(status_a["data"]["running"], false);
    assert_eq!(status_a["data"]["memory_counts"]["active"], 1);
    assert_eq!(status_a["data"]["memory_counts"]["archived"], 2);
    assert_eq!(
        status_a["data"]["recent_runs"]
            .as_array()
            .expect("recent_runs array")
            .len(),
        1
    );
    assert_eq!(status_a["data"]["recent_runs"][0]["id"], run_a_id);

    // Global manual run with empty body processes project_b.
    let mut run_global_res = TestClient::post(fixture.url("/api/memory/dream/run"))
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(run_global_res.status_code, Some(StatusCode::OK));
    let run_global_body: Value = run_global_res.take_json().await.expect("global run JSON");
    let run_global = &run_global_body["data"];
    assert_eq!(run_global["trigger"], "manual", "global run: {run_global}");
    assert_eq!(
        run_global["status"], "completed",
        "global run: {run_global}"
    );
    assert_eq!(run_global["merged"], 1);
    assert_eq!(run_global["archived"], 2);
    assert_eq!(run_global["purged"], 1);
    let run_global_id = run_global["id"].as_str().expect("global run id").to_owned();

    // GET /api/memory/dream/runs returns both runs newest-first and honors `?limit=`.
    let mut runs_res = TestClient::get(fixture.url("/api/memory/dream/runs"))
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(runs_res.status_code, Some(StatusCode::OK));
    let runs_body: Value = runs_res.take_json().await.expect("runs JSON");
    let runs = runs_body["data"].as_array().expect("runs array");
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0]["id"], run_global_id);
    assert_eq!(runs[1]["id"], run_a_id);

    let mut runs_limited_res = TestClient::get(fixture.url("/api/memory/dream/runs"))
        .query("limit", "1")
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(runs_limited_res.status_code, Some(StatusCode::OK));
    let runs_limited: Value = runs_limited_res
        .take_json()
        .await
        .expect("limited runs JSON");
    assert_eq!(
        runs_limited["data"]
            .as_array()
            .expect("limited runs array")
            .len(),
        1
    );
    assert_eq!(runs_limited["data"][0]["id"], run_global_id);

    // Global status reflects combined updated pool counts across both projects.
    let mut final_status_res = TestClient::get(fixture.url("/api/memory/dream/status"))
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(final_status_res.status_code, Some(StatusCode::OK));
    let final_status: Value = final_status_res.take_json().await.expect("final status");
    assert_eq!(final_status["data"]["memory_counts"]["active"], 2);
    assert_eq!(final_status["data"]["memory_counts"]["archived"], 4);
    assert_eq!(
        final_status["data"]["recent_runs"]
            .as_array()
            .expect("final runs array")
            .len(),
        2
    );

    fixture.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_dream_run_shares_in_flight_guard_and_reports_busy() {
    let llm = MockLlm::spawn().await;
    let fixture = Fixture::new(Some(&llm.base_url)).await;
    let project = "/proj-wire-busy";

    // Two distinct memories in the same category trigger Layer 3 LLM curate.
    seed_classified_memory(
        &fixture.state.db,
        project,
        "Queue drains in strict FIFO order",
        "ARCHITECTURE",
    )
    .await;
    seed_classified_memory(
        &fixture.state.db,
        project,
        "Queue enforces bounded backpressure at 1024 items",
        "ARCHITECTURE",
    )
    .await;

    let gate = RequestGate::new();
    llm.push_gate(Arc::clone(&gate));
    llm.push_text(
        r#"<curate><merge ids="1,2" category="ARCHITECTURE">Queue drains FIFO with bounded 1024-item backpressure.</merge></curate>"#,
    );

    let router_first = Arc::clone(&fixture.router);
    let url_run = fixture.url("/api/memory/dream/run");
    let first_handle = tokio::spawn(async move {
        let mut response = TestClient::post(url_run)
            .json(&json!({ "project": project }))
            .send(router_first)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        response.take_json::<Value>().await.expect("first run JSON")
    });

    timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("first HTTP dream run should reach mock LLM gate");

    // While first request holds (project, curate), status must show it running.
    let mut mid_status_res = TestClient::get(fixture.url("/api/memory/dream/status"))
        .query("project", project)
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(mid_status_res.status_code, Some(StatusCode::OK));
    let mid_status: Value = mid_status_res.take_json().await.expect("mid status JSON");
    assert_eq!(mid_status["data"]["running"], true);
    let in_flight = mid_status["data"]["in_flight"]
        .as_array()
        .expect("in_flight array");
    assert!(
        in_flight
            .iter()
            .any(|entry| entry["project"] == project && entry["task"] == "curate"),
        "expected curate in_flight, got {in_flight:?}"
    );

    // Second concurrent POST /api/memory/dream/run observes the same in_flight guard.
    let mut second_res = TestClient::post(fixture.url("/api/memory/dream/run"))
        .json(&json!({ "project": project }))
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(second_res.status_code, Some(StatusCode::OK));
    let second_body: Value = second_res.take_json().await.expect("second run JSON");
    let second_entries = second_body["data"]["entries"]
        .as_array()
        .expect("second entries array");
    assert!(
        second_entries.iter().any(|entry| {
            entry["project"] == project && entry["task"] == "curate" && entry["status"] == "busy"
        }),
        "expected busy entry for curate, got {second_entries:?}"
    );

    gate.release.notify_waiters();
    let first_body = first_handle.await.expect("join first run");
    assert_eq!(
        first_body["data"]["status"], "completed",
        "first run: {first_body}"
    );
    assert_eq!(first_body["data"]["merged"], 1);
    assert_eq!(
        llm.request_count(),
        1,
        "concurrent HTTP dream runs must not execute (project, curate) twice"
    );

    let mut final_status_res = TestClient::get(fixture.url("/api/memory/dream/status"))
        .query("project", project)
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(final_status_res.status_code, Some(StatusCode::OK));
    let final_status: Value = final_status_res
        .take_json()
        .await
        .expect("final status JSON");
    assert_eq!(final_status["data"]["running"], false);
    assert_eq!(final_status["data"]["in_flight"], json!([]));
    assert_eq!(final_status["data"]["memory_counts"]["active"], 1);
    assert_eq!(final_status["data"]["memory_counts"]["archived"], 1);
    assert_eq!(
        final_status["data"]["recent_runs"]
            .as_array()
            .expect("final recent_runs")
            .len(),
        2
    );

    fixture.finish().await;
}
