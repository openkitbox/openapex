//! End-to-end integration tests for the dreamer 3-layer consolidation funnel,
//! `PROJECT_RULES` directive safety, mega-cluster splitting, expiry without
//! `verified_at` extension, physical archive purge with monotonic IDs,
//! zero-mutation dry-run `preview`, and `run_now` concurrency / observability.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use ox_core::config::{
    CandidateConfig, Config, EmbeddingConfig, EmbeddingProvider, ModelRouteConfig, ProviderConfig,
};
use ox_db::Db;
use ox_engine::mctx::dreamer::Dreamer;
use ox_engine::mctx::embed::Embedder;
use ox_engine::mctx::memory;
use ox_engine::runner::{Chat, Live, ServiceSet, ToolRegistry};
use ox_llm::chat_completions::router::EndpointRouter;
use ox_llm::model_catalog::ModelCatalog;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::timeout;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const EMBED_MODEL: &str = "mock-embed";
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
                    if headers.starts_with("POST /embeddings") {
                        let parsed: Value = serde_json::from_slice(body).unwrap_or_default();
                        let count = parsed
                            .get("input")
                            .and_then(Value::as_array)
                            .map_or(1, Vec::len);
                        let data: Vec<Value> = (0..count)
                            .map(|idx| json!({ "index": idx, "embedding": [1.0, 0.0, 0.0, 0.0] }))
                            .collect();
                        let payload = json!({ "data": data }).to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            payload.len(),
                            payload
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.shutdown().await;
                        return;
                    }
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

fn build_config(base_url: &str, with_embedder: bool, archive_retention_days: u32) -> Config {
    let mut config = Config::default();
    config.magic_context.enabled = true;
    config.magic_context.dreamer_enabled = true;
    config.magic_context.archive_retention_days = archive_retention_days;
    if with_embedder {
        config.magic_context.embedding = EmbeddingConfig {
            provider: EmbeddingProvider::OpenAiCompatible,
            endpoint: Some(base_url.to_owned()),
            api_key: None,
            model: Some(EMBED_MODEL.to_owned()),
            query_instruction: None,
            document_prefix: None,
        };
    }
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
    config
}

async fn build_live(config: Config) -> Result<Arc<Live>> {
    let config = Arc::new(config);
    let catalog = ModelCatalog::new(&config.llm);
    catalog.refresh().await?;
    let chat: Arc<dyn Chat> = Arc::new(EndpointRouter::from_config(&config.llm)?);
    let embedder = Embedder::from_config(&config.magic_context.embedding, None);
    let live = Arc::new(Live::new(ServiceSet {
        config,
        chat,
        model_catalog: catalog,
        mcp: Arc::new(ox_mcp::Hub::empty()),
        acp: Arc::new(ox_acp_client::AcpHub::empty(std::path::PathBuf::from("."))),
        tools: Arc::new(ToolRegistry::new()),
        embedder,
    }));
    Ok(live)
}

struct SeedSpec<'a> {
    project: &'a str,
    category: &'a str,
    content: &'a str,
    importance: f64,
    last_used_at: i64,
    seen_count: i64,
    embedding: Option<&'a [f32]>,
}

async fn seed_memory(db: &Db, spec: SeedSpec<'_>) -> Result<String> {
    let emb = spec.embedding.map(|v| (EMBED_MODEL, v));
    let id =
        memory::write_memory_with_embedding(db, spec.project, spec.content, spec.category, emb)
            .await?;
    let conn = db.acquire_write().await?;
    conn.execute(
        "UPDATE mc_memory
            SET importance = ?2, last_used_at = ?3, seen_count = ?4
          WHERE id = ?1",
        (
            id.as_str(),
            spec.importance,
            spec.last_used_at,
            spec.seen_count,
        ),
    )
    .await?;
    Ok(id)
}

#[derive(Debug, PartialEq)]
struct RowSnapshot {
    status: String,
    category: String,
    content: String,
    archive_reason: Option<String>,
    superseded_by: Option<String>,
    importance: f64,
    last_used_at: i64,
    seen_count: i64,
    has_embedding: bool,
    archived_at: Option<i64>,
}

async fn row_snapshot(db: &Db, id: &str) -> Result<Option<RowSnapshot>> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare(
            "SELECT status, category, content, archive_reason, superseded_by,
                    importance, last_used_at, seen_count,
                    (embedding IS NOT NULL OR embedding_model IS NOT NULL),
                    archived_at
               FROM mc_memory WHERE id = ?1",
        )
        .await?;
    let mut rows = stmt.query([id]).await?;
    let Some(row) = rows.next().await? else {
        return Ok(None);
    };
    let has_emb: i64 = row.get(8)?;
    Ok(Some(RowSnapshot {
        status: row.get(0)?,
        category: row.get(1)?,
        content: row.get(2)?,
        archive_reason: row.get(3)?,
        superseded_by: row.get(4)?,
        importance: row.get(5)?,
        last_used_at: row.get(6)?,
        seen_count: row.get(7)?,
        has_embedding: has_emb != 0,
        archived_at: row.get(9)?,
    }))
}

async fn set_updated_at(db: &Db, id: &str, updated_at: i64) -> Result<()> {
    let conn = db.acquire_write().await?;
    conn.execute(
        "UPDATE mc_memory SET updated_at = ?2 WHERE id = ?1",
        (id, updated_at),
    )
    .await?;
    Ok(())
}

fn user_prompt_of(req: &Value) -> &str {
    req.get("messages")
        .and_then(Value::as_array)
        .and_then(|msgs| msgs.get(1))
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

#[tokio::test]
async fn consolidation_three_layer_funnel_end_to_end() -> Result<()> {
    let llm = MockLlm::spawn().await;
    let db = Db::open_in_memory().await?;
    let live = build_live(build_config(&llm.base_url, true, 30)).await?;
    let dreamer = Dreamer::new(db.clone(), live);
    let project = "/proj-funnel";

    // Layer 1a: exact normalized duplicates across categories; PROJECT_RULES must win.
    let v_exact = [1.0_f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
    let id1 = seed_memory(
        &db,
        SeedSpec {
            project,
            category: "ARCHITECTURE",
            content: "SQLite uses WAL mode for concurrent reads",
            importance: 80.0,
            last_used_at: 5_000,
            seen_count: 3,
            embedding: Some(&v_exact),
        },
    )
    .await?;
    let id2 = seed_memory(
        &db,
        SeedSpec {
            project,
            category: "PROJECT_RULES",
            content: "  sqlite   uses WAL mode for concurrent reads ",
            importance: 40.0,
            last_used_at: 1_000,
            seen_count: 1,
            embedding: Some(&v_exact),
        },
    )
    .await?;

    // Layer 2: cosine ~0.97 near-dupes (non-directive); zero LLM, higher importance survives.
    let v_sim_a = [0.0_f32, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0];
    let v_sim_b = [0.0_f32, 0.97, 0.2431049, 0.0, 0.0, 0.0, 0.0];
    let id3 = seed_memory(
        &db,
        SeedSpec {
            project,
            category: "ARCHITECTURE",
            content: "HTTP gateway listens on loopback",
            importance: 60.0,
            last_used_at: 2_000,
            seen_count: 1,
            embedding: Some(&v_sim_a),
        },
    )
    .await?;
    let id4 = seed_memory(
        &db,
        SeedSpec {
            project,
            category: "CONSTRAINTS",
            content: "Gateway binds localhost by default",
            importance: 90.0,
            last_used_at: 9_000,
            seen_count: 4,
            embedding: Some(&v_sim_b),
        },
    )
    .await?;

    // Layer 3: 3-way cluster with every pairwise cosine = 0.81 (>=0.75, <0.95).
    let v_l3_a = [0.0_f32, 0.0, 0.0, 0.9, 0.4358899, 0.0, 0.0];
    let v_l3_b = [0.0_f32, 0.0, 0.0, 0.9, 0.0, 0.4358899, 0.0];
    let v_l3_c = [0.0_f32, 0.0, 0.0, 0.9, 0.0, 0.0, 0.4358899];
    let id5 = seed_memory(
        &db,
        SeedSpec {
            project,
            category: "CONFIG_VALUES",
            content: "Cache TTL defaults to 300 seconds",
            importance: 50.0,
            last_used_at: 100,
            seen_count: 1,
            embedding: Some(&v_l3_a),
        },
    )
    .await?;
    let id6 = seed_memory(
        &db,
        SeedSpec {
            project,
            category: "ARCHITECTURE",
            content: "Cache uses in-memory LRU eviction",
            importance: 50.0,
            last_used_at: 100,
            seen_count: 1,
            embedding: Some(&v_l3_b),
        },
    )
    .await?;
    let id7 = seed_memory(
        &db,
        SeedSpec {
            project,
            category: "CONSTRAINTS",
            content: "Cache capacity caps at 1024 entries",
            importance: 50.0,
            last_used_at: 100,
            seen_count: 1,
            embedding: Some(&v_l3_c),
        },
    )
    .await?;

    llm.push_text(
        r#"<curate><merge ids="5,6,7" category="ARCHITECTURE">In-memory LRU cache holds up to 1024 entries with a 300-second default TTL.</merge></curate>"#,
    );

    let now = 50_000;
    let run = dreamer.run_now("manual", Some(project), now).await?;
    assert_eq!(run.status, "completed");
    assert_eq!(run.merged, 3, "exact + similarity + 1 llm merge");
    assert_eq!(run.archived, 2, "1 exact loser + 1 similarity loser");

    // Only Layer 3 should have hit the LLM.
    let reqs = llm.requests();
    assert_eq!(
        reqs.len(),
        1,
        "Layer 1a and Layer 2 must cost zero LLM calls"
    );
    let prompt = user_prompt_of(&reqs[0]);
    assert!(prompt.contains(&format!("#{id5} [CONFIG_VALUES]")));
    assert!(prompt.contains(&format!("#{id6} [ARCHITECTURE]")));
    assert!(prompt.contains(&format!("#{id7} [CONSTRAINTS]")));
    assert!(!prompt.contains(&format!("#{id1} [")));
    assert!(!prompt.contains(&format!("#{id3} [")));

    // Verify Layer 1a winner/loser + metadata inheritance + cleared embedding.
    let s1 = row_snapshot(&db, &id1).await?.expect("row 1");
    let s2 = row_snapshot(&db, &id2).await?.expect("row 2");
    assert_eq!(s1.status, "archived");
    assert_eq!(s1.archive_reason.as_deref(), Some("exact_dup"));
    assert_eq!(s1.superseded_by.as_deref(), Some(id2.as_str()));
    assert!(
        !s1.has_embedding,
        "archived loser embedding must be cleared"
    );
    assert_eq!(s2.status, "active");
    assert_eq!(s2.category, "PROJECT_RULES");
    assert!((s2.importance - 80.0).abs() < f64::EPSILON);
    assert_eq!(s2.last_used_at, 5_000);
    assert_eq!(s2.seen_count, 3);
    assert!(s2.has_embedding);

    // Verify Layer 2 winner/loser.
    let s3 = row_snapshot(&db, &id3).await?.expect("row 3");
    let s4 = row_snapshot(&db, &id4).await?.expect("row 4");
    assert_eq!(s3.status, "archived");
    assert_eq!(s3.archive_reason.as_deref(), Some("similarity_merge"));
    assert_eq!(s3.superseded_by.as_deref(), Some(id4.as_str()));
    assert!(!s3.has_embedding);
    assert_eq!(s4.status, "active");
    assert!((s4.importance - 90.0).abs() < f64::EPSILON);

    // Verify Layer 3 3-way cross-category synthesis.
    let s5 = row_snapshot(&db, &id5).await?.expect("row 5");
    let s6 = row_snapshot(&db, &id6).await?.expect("row 6");
    let s7 = row_snapshot(&db, &id7).await?.expect("row 7");
    assert_eq!(s5.status, "active");
    assert_eq!(s5.category, "ARCHITECTURE");
    assert_eq!(
        s5.content,
        "In-memory LRU cache holds up to 1024 entries with a 300-second default TTL."
    );
    assert_eq!(s6.status, "archived");
    assert_eq!(s6.superseded_by.as_deref(), Some(id5.as_str()));
    assert!(!s6.has_embedding);
    assert_eq!(s7.status, "archived");
    assert_eq!(s7.superseded_by.as_deref(), Some(id5.as_str()));
    assert!(!s7.has_embedding);

    // A second pass has nothing left to merge and issues zero LLM calls.
    let second = dreamer
        .run_now("manual", Some(project), now + 1_000)
        .await?;
    assert_eq!(second.status, "completed");
    assert_eq!(llm.requests().len(), 1);
    Ok(())
}

#[tokio::test]
async fn project_rules_directive_safety_across_layer2_and_layer3() -> Result<()> {
    let llm = MockLlm::spawn().await;
    let db = Db::open_in_memory().await?;
    let live = build_live(build_config(&llm.base_url, true, 30)).await?;
    let dreamer = Dreamer::new(db.clone(), live);
    let project = "/proj-rules";

    // Two directive rules at cosine 0.99: MUST NOT auto-merge in Layer 2.
    let v1 = [1.0_f32, 0.0];
    let v2 = [0.99_f32, 0.14106736];
    let id1 = seed_memory(
        &db,
        SeedSpec {
            project,
            category: "PROJECT_RULES",
            content: "Always run cargo test and cargo clippy with -D warnings before pushing commits.",
            importance: 90.0,
            last_used_at: 100,
            seen_count: 1,
            embedding: Some(&v1),
        },
    )
    .await?;
    let id2 = seed_memory(
        &db,
        SeedSpec {
            project,
            category: "PROJECT_RULES",
            content: "Never skip cargo test or cargo clippy before pushing commits to any branch.",
            importance: 85.0,
            last_used_at: 100,
            seen_count: 1,
            embedding: Some(&v2),
        },
    )
    .await?;

    // 1. Category laundering -> refused.
    llm.push_text(
        r#"<curate><merge ids="1,2" category="ARCHITECTURE">Always run cargo test and cargo clippy with -D warnings before pushing commits.</merge></curate>"#,
    );
    dreamer.run_now("manual", Some(project), 10_000).await?;
    assert_eq!(
        llm.requests().len(),
        1,
        "cosine 0.99 directives must bypass Layer 2 and reach Layer 3"
    );
    assert_eq!(row_snapshot(&db, &id1).await?.expect("r1").status, "active");
    assert_eq!(row_snapshot(&db, &id2).await?.expect("r2").status, "active");

    // Bump updated_at so dirty check allows the next test verdict.
    set_updated_at(&db, &id1, 11_000).await?;
    // 2. Passive prose laundering -> refused.
    llm.push_text(
        r#"<curate><merge ids="1,2" category="PROJECT_RULES">The project uses cargo test and cargo clippy with -D warnings in its commit workflow.</merge></curate>"#,
    );
    dreamer.run_now("manual", Some(project), 12_000).await?;
    assert_eq!(row_snapshot(&db, &id1).await?.expect("r1").status, "active");
    assert_eq!(row_snapshot(&db, &id2).await?.expect("r2").status, "active");

    set_updated_at(&db, &id1, 13_000).await?;
    // 3. Directive archive -> refused.
    llm.push_text(r#"<curate><archive id="2" reason="covered by #1"/></curate>"#);
    dreamer.run_now("manual", Some(project), 14_000).await?;
    assert_eq!(row_snapshot(&db, &id1).await?.expect("r1").status, "active");
    assert_eq!(row_snapshot(&db, &id2).await?.expect("r2").status, "active");

    set_updated_at(&db, &id1, 15_000).await?;
    // 4. Compliant directive merge -> succeeds.
    llm.push_text(
        r#"<curate><merge ids="1,2" category="PROJECT_RULES">Always run cargo test and cargo clippy with -D warnings and never skip them before pushing commits.</merge></curate>"#,
    );
    let run = dreamer.run_now("manual", Some(project), 16_000).await?;
    assert_eq!(run.merged, 1);

    let s1 = row_snapshot(&db, &id1).await?.expect("r1");
    let s2 = row_snapshot(&db, &id2).await?.expect("r2");
    assert_eq!(s1.status, "active");
    assert_eq!(s1.category, "PROJECT_RULES");
    assert_eq!(s2.status, "archived");
    assert_eq!(s2.superseded_by.as_deref(), Some(id1.as_str()));
    Ok(())
}

#[tokio::test]
async fn oversized_cluster_splits_without_blind_auto_merge_and_caps_batches() -> Result<()> {
    let llm = MockLlm::spawn().await;
    let db = Db::open_in_memory().await?;
    let live = build_live(build_config(&llm.base_url, true, 30)).await?;
    let dreamer = Dreamer::new(db.clone(), live);
    let project = "/proj-mega";

    let identical_vec = [1.0_f32, 0.0];
    for idx in 0..55 {
        seed_memory(
            &db,
            SeedSpec {
                project,
                category: "ARCHITECTURE",
                content: &format!("Distinct architecture observation number {idx:02}"),
                importance: 50.0,
                last_used_at: 100,
                seen_count: 1,
                embedding: Some(&identical_vec),
            },
        )
        .await?;
    }
    for _ in 0..4 {
        llm.push_text("<curate></curate>");
    }

    let run = dreamer.run_now("manual", Some(project), 20_000).await?;
    assert_eq!(run.status, "completed");
    assert_eq!(
        run.merged, 0,
        "oversized cluster must skip Layer 2 blind auto-merge"
    );
    assert_eq!(run.archived, 0);

    let active_rows = memory::active_memories_for_curate(&db, project, Some(EMBED_MODEL)).await?;
    assert_eq!(active_rows.len(), 55, "all 55 rows remain active");

    let reqs = llm.requests();
    assert!(
        !reqs.is_empty() && reqs.len() <= 4,
        "expected 1..=4 LLM batches per tick, got {}",
        reqs.len()
    );
    for req in &reqs {
        let prompt = user_prompt_of(req);
        let row_lines = prompt
            .lines()
            .filter(|line| line.starts_with('#') && line.contains(" [ARCHITECTURE]: "))
            .count();
        assert!(
            (2..=20).contains(&row_lines),
            "each LLM batch must contain 2..=20 rows, got {row_lines}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn verify_does_not_extend_expire_and_physical_purge_preserves_monotonic_ids() -> Result<()> {
    let llm = MockLlm::spawn().await;
    let db = Db::open_in_memory().await?;
    let live = build_live(build_config(&llm.base_url, false, 30)).await?;
    let dreamer = Dreamer::new(db.clone(), Arc::clone(&live));
    let project = "/proj-expiry";

    // Confirmed historian fact (seen_count = 2) with old updated_at/last_used_at,
    // plus a very recent verified_at that MUST NOT extend expiry.
    let now = 1_000 + 200 * DAY_MS;
    {
        let tx = db.begin().await?;
        memory::insert_promoted_with_embedding(
            &tx,
            "1",
            project,
            "ARCHITECTURE",
            "Old historian fact",
            1_000,
            None,
        )
        .await?;
        tx.execute(
            "UPDATE mc_memory
                SET seen_count = 2, importance = 50.0, verified_at = ?1,
                    embedding = X'0000803f', embedding_model = 'mock-embed'
              WHERE id = '1'",
            (now - 1_000,),
        )
        .await?;
        tx.commit().await?;
    }
    // Equally old manual memory must never expire.
    let manual_id = seed_memory(
        &db,
        SeedSpec {
            project,
            category: "ARCHITECTURE",
            content: "Manual durable architecture fact",
            importance: 50.0,
            last_used_at: 1_000,
            seen_count: 1,
            embedding: None,
        },
    )
    .await?;
    {
        let conn = db.acquire_write().await?;
        conn.execute(
            "UPDATE mc_memory SET created_at = 1000, updated_at = 1000 WHERE id = ?1",
            [manual_id.as_str()],
        )
        .await?;
    }

    // Pass 1: expire archives #1 despite recent verified_at, clearing its embedding.
    let run1 = dreamer.run_now("manual", Some(project), now).await?;
    assert_eq!(run1.archived, 1);
    assert_eq!(run1.purged, 0);
    let s1 = row_snapshot(&db, "1").await?.expect("expired row 1");
    assert_eq!(s1.status, "archived");
    assert!(!s1.has_embedding);
    assert_eq!(s1.archived_at, Some(now));
    assert_eq!(
        row_snapshot(&db, &manual_id)
            .await?
            .expect("manual row")
            .status,
        "active"
    );

    // Pass 2: 31 days later with archive_retention_days = 0 -> physical purge disabled.
    let later = now + 31 * DAY_MS;
    let base_url = llm.base_url.clone();
    live.replace(move |old| {
        let base_url = base_url.clone();
        async move {
            Ok(ServiceSet {
                config: Arc::new(build_config(&base_url, false, 0)),
                chat: Arc::clone(&old.chat),
                model_catalog: Arc::clone(&old.model_catalog),
                mcp: Arc::clone(&old.mcp),
                acp: Arc::clone(&old.acp),
                tools: Arc::clone(&old.tools),
                embedder: old.embedder.clone(),
            })
        }
    })
    .await?;
    let run_disabled = dreamer.run_now("manual", Some(project), later).await?;
    assert_eq!(run_disabled.purged, 0);
    assert!(row_snapshot(&db, "1").await?.is_some());

    // Pass 3: restore archive_retention_days = 30 -> physically purges #1.
    let base_url = llm.base_url.clone();
    live.replace(move |old| {
        let base_url = base_url.clone();
        async move {
            Ok(ServiceSet {
                config: Arc::new(build_config(&base_url, false, 30)),
                chat: Arc::clone(&old.chat),
                model_catalog: Arc::clone(&old.model_catalog),
                mcp: Arc::clone(&old.mcp),
                acp: Arc::clone(&old.acp),
                tools: Arc::clone(&old.tools),
                embedder: old.embedder.clone(),
            })
        }
    })
    .await?;
    let run_purge = dreamer.run_now("manual", Some(project), later).await?;
    assert_eq!(run_purge.purged, 1);
    assert!(
        row_snapshot(&db, "1").await?.is_none(),
        "#1 must be physically deleted"
    );

    // Archive and purge the highest remaining ID (#2), then verify monotonic next ID.
    memory::clear_owner(&db, project, "done").await?;
    {
        let conn = db.acquire_write().await?;
        conn.execute(
            "UPDATE mc_memory SET archived_at = 100 WHERE id = ?1",
            [manual_id.as_str()],
        )
        .await?;
    }
    let run_purge_max = dreamer.run_now("manual", Some(project), later).await?;
    assert_eq!(run_purge_max.purged, 1);
    assert!(row_snapshot(&db, &manual_id).await?.is_none());

    let next_id = memory::write_memory_with_embedding(
        &db,
        project,
        "Fresh fact after purge",
        "ARCHITECTURE",
        None,
    )
    .await?;
    assert_eq!(
        next_id.parse::<i64>()?,
        manual_id.parse::<i64>()? + 1,
        "new memory ID must remain strictly monotonic after purging the highest ID"
    );
    Ok(())
}

async fn dump_dream_tables(db: &Db) -> Result<(Vec<String>, Vec<String>, Vec<String>)> {
    let conn = db.acquire().await?;
    let mut mem = Vec::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT id, project, category, content, status, archive_reason, superseded_by,
                        importance, seen_count, updated_at, last_used_at, verified_at, archived_at,
                        COALESCE(hex(embedding), ''), COALESCE(embedding_model, '')
                   FROM mc_memory ORDER BY CAST(id AS INTEGER)",
            )
            .await?;
        let mut rows = stmt.query(()).await?;
        while let Some(r) = rows.next().await? {
            mem.push(format!(
                "{}|{}|{}|{}|{}|{:?}|{:?}|{}|{}|{}|{}|{}|{:?}|{}|{}",
                r.get::<String>(0)?,
                r.get::<String>(1)?,
                r.get::<String>(2)?,
                r.get::<String>(3)?,
                r.get::<String>(4)?,
                r.get::<Option<String>>(5)?,
                r.get::<Option<String>>(6)?,
                r.get::<f64>(7)?,
                r.get::<i64>(8)?,
                r.get::<i64>(9)?,
                r.get::<i64>(10)?,
                r.get::<i64>(11)?,
                r.get::<Option<i64>>(12)?,
                r.get::<String>(13)?,
                r.get::<String>(14)?,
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
            .await?;
        let mut rows = stmt.query(()).await?;
        while let Some(r) = rows.next().await? {
            states.push(format!(
                "{}|{}|{:?}|{}|{:?}|{:?}|{}|{}|{:?}",
                r.get::<String>(0)?,
                r.get::<String>(1)?,
                r.get::<Option<i64>>(2)?,
                r.get::<i64>(3)?,
                r.get::<Option<String>>(4)?,
                r.get::<Option<String>>(5)?,
                r.get::<i64>(6)?,
                r.get::<i64>(7)?,
                r.get::<Option<String>>(8)?,
            ));
        }
    }
    let mut runs = Vec::new();
    {
        let mut stmt = conn
            .prepare("SELECT id, trigger, status, entries_json, merged, archived, purged FROM mc_dream_run ORDER BY id")
            .await?;
        let mut rows = stmt.query(()).await?;
        while let Some(r) = rows.next().await? {
            runs.push(format!(
                "{}|{}|{}|{}|{}|{}|{}",
                r.get::<String>(0)?,
                r.get::<String>(1)?,
                r.get::<String>(2)?,
                r.get::<String>(3)?,
                r.get::<i64>(4)?,
                r.get::<i64>(5)?,
                r.get::<i64>(6)?,
            ));
        }
    }
    Ok((mem, states, runs))
}

#[tokio::test]
async fn preview_is_strictly_read_only_across_all_tables() -> Result<()> {
    let llm = MockLlm::spawn().await;
    let db = Db::open_in_memory().await?;
    let live = build_live(build_config(&llm.base_url, true, 30)).await?;
    let dreamer = Dreamer::new(db.clone(), live);
    let project = "/proj-preview";
    let now = 1_000 + 200 * DAY_MS;

    // Exact dup pair (#1, #2)
    let v_exact = [1.0_f32, 0.0, 0.0, 0.0, 0.0, 0.0];
    seed_memory(
        &db,
        SeedSpec {
            project,
            category: "ARCHITECTURE",
            content: "Redis caches session state",
            importance: 50.0,
            last_used_at: now,
            seen_count: 1,
            embedding: Some(&v_exact),
        },
    )
    .await?;
    seed_memory(
        &db,
        SeedSpec {
            project,
            category: "CONSTRAINTS",
            content: "  redis caches session state ",
            importance: 50.0,
            last_used_at: now,
            seen_count: 1,
            embedding: Some(&v_exact),
        },
    )
    .await?;

    // Similarity pair (#3, #4) at cosine 0.97
    let v_s1 = [0.0_f32, 1.0, 0.0, 0.0, 0.0, 0.0];
    let v_s2 = [0.0_f32, 0.97, 0.2431049, 0.0, 0.0, 0.0];
    seed_memory(
        &db,
        SeedSpec {
            project,
            category: "ARCHITECTURE",
            content: "Metrics export over Prometheus endpoint",
            importance: 50.0,
            last_used_at: now,
            seen_count: 1,
            embedding: Some(&v_s1),
        },
    )
    .await?;
    seed_memory(
        &db,
        SeedSpec {
            project,
            category: "ARCHITECTURE",
            content: "Prometheus metrics endpoint is enabled",
            importance: 50.0,
            last_used_at: now,
            seen_count: 1,
            embedding: Some(&v_s2),
        },
    )
    .await?;

    // LLM pair (#5, #6) at cosine 0.81
    let v_l3a = [0.0_f32, 0.0, 0.0, 0.9, 0.4358899, 0.0];
    let v_l3b = [0.0_f32, 0.0, 0.0, 0.9, 0.0, 0.4358899];
    seed_memory(
        &db,
        SeedSpec {
            project,
            category: "CONFIG_VALUES",
            content: "Worker pool spawns 8 threads",
            importance: 50.0,
            last_used_at: now,
            seen_count: 1,
            embedding: Some(&v_l3a),
        },
    )
    .await?;
    seed_memory(
        &db,
        SeedSpec {
            project,
            category: "ARCHITECTURE",
            content: "Worker pool uses work-stealing queues",
            importance: 50.0,
            last_used_at: now,
            seen_count: 1,
            embedding: Some(&v_l3b),
        },
    )
    .await?;

    // Expirable historian row (#7) + purgeable aged archived row (#8).
    {
        let tx = db.begin().await?;
        memory::insert_promoted_with_embedding(
            &tx,
            "7",
            project,
            "NAMING",
            "Stale unconfirmed fact",
            1_000,
            None,
        )
        .await?;
        tx.execute(
            "INSERT INTO mc_memory
                 (id, project, content, category, created_at, updated_at, status, archived_at)
             VALUES ('8', ?1, 'Aged archived fact', 'NAMING', 100, 100, 'archived', 100)",
            [project],
        )
        .await?;
        tx.commit().await?;
    }

    let before = dump_dream_tables(&db).await?;
    llm.push_text(
        r#"<curate><merge ids="5,6" category="ARCHITECTURE">Worker pool runs 8 work-stealing threads.</merge></curate>"#,
    );

    let preview = dreamer.preview(None, now, true).await?;
    assert_eq!(preview.exact_merges.len(), 1);
    assert_eq!(preview.similarity_merges.len(), 1);
    assert_eq!(preview.llm_batches_planned, 1);
    assert!(preview.llm_executed);
    assert_eq!(preview.llm_merges.len(), 1);
    assert_eq!(preview.llm_merges[0].survivor_id, "5");
    assert_eq!(preview.llm_merges[0].loser_ids, vec!["6".to_owned()]);
    assert_eq!(preview.expirable, 1);
    assert_eq!(preview.purgeable, 1);

    let after = dump_dream_tables(&db).await?;
    assert_eq!(
        before, after,
        "preview must leave mc_memory, mc_dream_state, and mc_dream_run byte-for-byte unchanged"
    );
    Ok(())
}

#[tokio::test]
async fn run_now_concurrency_busy_guard_history_persistence_and_status() -> Result<()> {
    let llm = MockLlm::spawn().await;
    let db = Db::open_in_memory().await?;
    let live = build_live(build_config(&llm.base_url, true, 30)).await?;
    let dreamer = Dreamer::new(db.clone(), live);
    let project = "/proj-busy";

    let v_a = [0.0_f32, 0.0, 0.9, 0.4358899, 0.0];
    let v_b = [0.0_f32, 0.0, 0.9, 0.0, 0.4358899];
    seed_memory(
        &db,
        SeedSpec {
            project,
            category: "ARCHITECTURE",
            content: "Queue drains in FIFO order",
            importance: 50.0,
            last_used_at: 100,
            seen_count: 1,
            embedding: Some(&v_a),
        },
    )
    .await?;
    seed_memory(
        &db,
        SeedSpec {
            project,
            category: "CONSTRAINTS",
            content: "Queue enforces bounded backpressure",
            importance: 50.0,
            last_used_at: 100,
            seen_count: 1,
            embedding: Some(&v_b),
        },
    )
    .await?;

    let gate = RequestGate::new();
    llm.push_gate(Arc::clone(&gate));
    llm.push_text(
        r#"<curate><merge ids="1,2" category="ARCHITECTURE">Queue drains FIFO with bounded backpressure.</merge></curate>"#,
    );

    let d1 = Arc::clone(&dreamer);
    let first_task =
        tokio::spawn(async move { d1.run_now("manual-1", Some(project), 10_000).await });

    timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("first run should reach LLM gate");

    // While first run holds (project, Curate), status must show it running in_flight.
    let mid_status = dreamer.status(Some(project), 10).await?;
    assert!(mid_status.enabled);
    assert!(mid_status.running);
    assert!(
        mid_status
            .in_flight
            .iter()
            .any(|e| e.project == project && e.task == "curate"),
        "expected curate in_flight, got {:?}",
        mid_status.in_flight
    );
    assert_eq!(mid_status.memory_counts.active, 2);
    assert_eq!(mid_status.memory_counts.embedded, 2);

    // Concurrent manual run must report Busy for curate instead of running it twice.
    let second_run = dreamer.run_now("manual-2", Some(project), 10_500).await?;
    assert!(
        second_run
            .entries
            .iter()
            .any(|e| e.project == project && e.task == "curate" && e.status == "busy"),
        "expected busy entry for curate, got {:?}",
        second_run.entries
    );

    gate.release.notify_waiters();
    let first_run = first_task.await??;
    assert_eq!(first_run.status, "completed");
    assert_eq!(first_run.merged, 1);
    assert_eq!(
        llm.requests().len(),
        1,
        "concurrent run_now must not duplicate the in-flight curate completion"
    );

    // Both runs are persisted in mc_dream_run and reflected in status.
    let history = dreamer.recent_runs(10).await?;
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].trigger, "manual-2");
    assert_eq!(history[1].trigger, "manual-1");

    let final_status = dreamer.status(Some(project), 10).await?;
    assert!(!final_status.running);
    assert!(final_status.in_flight.is_empty());
    assert_eq!(final_status.memory_counts.active, 1);
    assert_eq!(final_status.memory_counts.archived, 1);
    assert_eq!(final_status.recent_runs.len(), 2);
    assert!(
        final_status.states.iter().any(|s| s.project == project
            && s.task == "curate"
            && s.last_status.as_deref() == Some("completed")),
        "expected completed curate state, got {:?}",
        final_status.states
    );
    Ok(())
}

#[tokio::test]
async fn multi_tick_cluster_traversal_and_mid_pass_failure_preserve_fingerprints_without_starvation()
-> Result<()> {
    let llm = MockLlm::spawn().await;
    let db = Db::open_in_memory().await?;
    let live = build_live(build_config(&llm.base_url, true, 30)).await?;
    let dreamer = Dreamer::new(db.clone(), live);
    let project = "/proj-multi-tick";

    // Seed 6 orthogonal embedded clusters (cosine = 0.81 within each cluster,
    // 0.0 across clusters) plus 2 unembedded NAMING rows.
    let dims = 6 * 3;
    for cluster_idx in 0..6usize {
        let mut va = vec![0.0_f32; dims];
        let mut vb = vec![0.0_f32; dims];
        let base = cluster_idx * 3;
        va[base] = 0.9;
        va[base + 1] = 0.435_889_9;
        vb[base] = 0.9;
        vb[base + 2] = 0.435_889_9;
        seed_memory(
            &db,
            SeedSpec {
                project,
                category: "ARCHITECTURE",
                content: &format!("Cluster {cluster_idx} aspect alpha"),
                importance: 50.0,
                last_used_at: 100,
                seen_count: 1,
                embedding: Some(&va),
            },
        )
        .await?;
        seed_memory(
            &db,
            SeedSpec {
                project,
                category: "CONSTRAINTS",
                content: &format!("Cluster {cluster_idx} aspect beta"),
                importance: 50.0,
                last_used_at: 100,
                seen_count: 1,
                embedding: Some(&vb),
            },
        )
        .await?;
    }
    seed_memory(
        &db,
        SeedSpec {
            project,
            category: "NAMING",
            content: "Unembedded naming convention alpha",
            importance: 50.0,
            last_used_at: 100,
            seen_count: 1,
            embedding: None,
        },
    )
    .await?;
    seed_memory(
        &db,
        SeedSpec {
            project,
            category: "NAMING",
            content: "Unembedded naming convention beta",
            importance: 50.0,
            last_used_at: 100,
            seen_count: 1,
            embedding: None,
        },
    )
    .await?;

    // Pass 1: runs clusters 0..3 (4 batches max per tick) and settles them.
    for _ in 0..4 {
        llm.push_text("<curate></curate>");
    }
    let pass1 = dreamer.run_now("manual-p1", Some(project), 10_000).await?;
    assert_eq!(pass1.status, "completed");
    assert_eq!(llm.requests().len(), 4);

    // Pass 2: skips settled clusters 0..3; cluster 4 succeeds, cluster 5 fails
    // with a truncated manifest (mid-pass break). Settled fingerprints for
    // clusters 0..3 AND newly settled cluster 4 must all be preserved.
    llm.push_text("<curate></curate>");
    llm.push_text("<curate><merge ids=\"11,12\">truncated without closing tag");
    let pass2 = dreamer.run_now("manual-p2", Some(project), 20_000).await?;
    assert_eq!(pass2.status, "completed");
    assert_eq!(
        llm.requests().len(),
        6,
        "pass 2 must run cluster 4 and attempt cluster 5 without re-running 0..3"
    );
    assert!(
        user_prompt_of(&llm.requests()[4]).contains("Cluster 4 aspect"),
        "expected cluster 4 to run on pass 2"
    );
    assert!(
        user_prompt_of(&llm.requests()[5]).contains("Cluster 5 aspect"),
        "expected cluster 5 to run on pass 2"
    );

    // Pass 3: clusters 0..4 stay skipped; ONLY cluster 5 and the unembedded
    // NAMING fallback batch execute!
    llm.push_text("<curate></curate>");
    llm.push_text("<curate></curate>");
    let pass3 = dreamer.run_now("manual-p3", Some(project), 30_000).await?;
    assert_eq!(pass3.status, "completed");
    assert_eq!(
        llm.requests().len(),
        8,
        "pass 3 must run only cluster 5 and unembedded NAMING without re-running 0..4"
    );
    assert!(
        user_prompt_of(&llm.requests()[6]).contains("Cluster 5 aspect"),
        "expected cluster 5 retry on pass 3"
    );
    assert!(
        user_prompt_of(&llm.requests()[7]).contains("Unembedded naming convention"),
        "expected unembedded NAMING fallback on pass 3"
    );

    // Pass 4: everything is settled -> preview plans 0 dirty batches and run_now
    // issues zero additional LLM requests.
    let preview = dreamer.preview(Some(project), 40_000, false).await?;
    assert_eq!(preview.llm_batches_planned, 0);
    let pass4 = dreamer.run_now("manual-p4", Some(project), 40_000).await?;
    assert_eq!(pass4.status, "completed");
    assert_eq!(llm.requests().len(), 8);
    Ok(())
}
