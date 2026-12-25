use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use ox_db::Db;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::mctx::EmbeddingConfig;
use crate::mctx::embed::Embedder;
use crate::mctx::memory::{
    CtxMemoryTool, LessonPublication, WriteMemoryOutcome, archive_memories,
    publish_lesson_with_embedding, store_embedding, write_memory_deduped,
    write_memory_with_embedding,
};
use crate::runner::{Tool, ToolContext, ToolRegistry};

const PROJECT: &str = "/dedup-test-project";
const EMBED_ID: &str = "test-embed-v1";

fn row(id: &str, category: &str, content: &str, embedding: Option<Vec<f32>>) -> DedupRow {
    DedupRow {
        id: id.to_owned(),
        category: category.to_owned(),
        content: content.to_owned(),
        status: "active".to_owned(),
        embedding,
    }
}

/// Unit vector in R^2 with cosine similarity `cos_sim` to `[1.0, 0.0]`.
fn unit_with_cosine(cos_sim: f32) -> [f32; 2] {
    let y = (1.0 - cos_sim * cos_sim).max(0.0).sqrt();
    [cos_sim, y]
}

#[test]
fn blank_candidate_is_unique() {
    let existing = [row("1", "ARCHITECTURE", "some fact", Some(vec![1.0, 0.0]))];
    let candidate = DedupCandidate {
        category: "ARCHITECTURE",
        content: "   \n\t  ",
        embedding: Some(&[1.0, 0.0]),
    };
    assert_eq!(
        find_duplicate(&candidate, &existing, &DedupPolicy::for_write()),
        WriteDedupVerdict::Unique
    );
}

#[test]
fn exact_match_normalizes_case_and_whitespace_and_respects_category_policy() {
    let existing = [row("7", "CONSTRAINTS", "  SQLite uses   WAL mode\n", None)];
    let same_cat = DedupCandidate {
        category: "CONSTRAINTS",
        content: "sqlite   uses wal\tmode",
        embedding: None,
    };
    assert_eq!(
        find_duplicate(&same_cat, &existing, &DedupPolicy::for_write()),
        WriteDedupVerdict::ExactDuplicate { id: "7" }
    );
    assert_eq!(
        find_duplicate(&same_cat, &existing, &DedupPolicy::for_promotion()),
        WriteDedupVerdict::ExactDuplicate { id: "7" }
    );

    let other_cat = DedupCandidate {
        category: "ARCHITECTURE",
        content: "sqlite uses wal mode",
        embedding: None,
    };
    assert_eq!(
        find_duplicate(&other_cat, &existing, &DedupPolicy::for_write()),
        WriteDedupVerdict::ExactDuplicate { id: "7" }
    );
    assert_eq!(
        find_duplicate(&other_cat, &existing, &DedupPolicy::for_retrospective()),
        WriteDedupVerdict::ExactDuplicate { id: "7" }
    );
    assert_eq!(
        find_duplicate(&other_cat, &existing, &DedupPolicy::for_promotion()),
        WriteDedupVerdict::Unique
    );
}

#[test]
fn semantic_bands_near_duplicate_hint_and_unique() {
    let existing = [
        row("1", "ARCHITECTURE", "older fact", Some(vec![0.0, 1.0])),
        row("2", "ARCHITECTURE", "target fact", Some(vec![1.0, 0.0])),
        row("3", "ARCHITECTURE", "unembedded fact", None),
    ];

    // 0.93 >= 0.92 -> NearDuplicate for write and retrospective
    let high = unit_with_cosine(0.93);
    let cand_high = DedupCandidate {
        category: "ARCHITECTURE",
        content: "paraphrased target fact",
        embedding: Some(&high),
    };
    match find_duplicate(&cand_high, &existing, &DedupPolicy::for_write()) {
        WriteDedupVerdict::NearDuplicate { id, similarity } => {
            assert_eq!(id, "2");
            assert!((similarity - 0.93).abs() < 1e-4);
        }
        other => panic!("expected NearDuplicate, got {other:?}"),
    }

    // 0.85 in [0.80, 0.92) -> SimilarHint for write, Unique for retrospective
    let mid = unit_with_cosine(0.85);
    let cand_mid = DedupCandidate {
        category: "ARCHITECTURE",
        content: "related target fact",
        embedding: Some(&mid),
    };
    match find_duplicate(&cand_mid, &existing, &DedupPolicy::for_write()) {
        WriteDedupVerdict::SimilarHint { id, similarity } => {
            assert_eq!(id, "2");
            assert!((similarity - 0.85).abs() < 1e-4);
        }
        other => panic!("expected SimilarHint, got {other:?}"),
    }
    assert_eq!(
        find_duplicate(&cand_mid, &existing, &DedupPolicy::for_retrospective()),
        WriteDedupVerdict::Unique
    );

    // 0.75 < 0.80 -> Unique
    let low = unit_with_cosine(0.75);
    let cand_low = DedupCandidate {
        category: "ARCHITECTURE",
        content: "unrelated fact",
        embedding: Some(&low),
    };
    assert_eq!(
        find_duplicate(&cand_low, &existing, &DedupPolicy::for_write()),
        WriteDedupVerdict::Unique
    );

    // 0.91 -> NearDuplicate under promotion (>= 0.90), SimilarHint under write (< 0.92)
    let promo = unit_with_cosine(0.91);
    let cand_promo = DedupCandidate {
        category: "ARCHITECTURE",
        content: "slightly rephrased target fact",
        embedding: Some(&promo),
    };
    assert!(matches!(
        find_duplicate(&cand_promo, &existing, &DedupPolicy::for_promotion()),
        WriteDedupVerdict::NearDuplicate { id: "2", .. }
    ));
    assert!(matches!(
        find_duplicate(&cand_promo, &existing, &DedupPolicy::for_write()),
        WriteDedupVerdict::SimilarHint { id: "2", .. }
    ));
}

#[test]
fn directive_project_rules_require_same_category_and_strict_threshold() {
    let existing = [row(
        "10",
        "PROJECT_RULES",
        "Always run cargo test before committing.",
        Some(vec![1.0, 0.0]),
    )];

    // 0.93 is >= 0.92 but < 0.95: must NOT auto-block directive rules.
    let v93 = unit_with_cosine(0.93);
    let cand_rule_93 = DedupCandidate {
        category: "PROJECT_RULES",
        content: "Never commit without running cargo test.",
        embedding: Some(&v93),
    };
    assert!(matches!(
        find_duplicate(&cand_rule_93, &existing, &DedupPolicy::for_write()),
        WriteDedupVerdict::SimilarHint { id: "10", .. }
    ));
    assert_eq!(
        find_duplicate(&cand_rule_93, &existing, &DedupPolicy::for_retrospective()),
        WriteDedupVerdict::Unique
    );
    assert_eq!(
        find_duplicate(&cand_rule_93, &existing, &DedupPolicy::for_promotion()),
        WriteDedupVerdict::Unique
    );

    // 0.96 >= 0.95 in same PROJECT_RULES category: auto-blocks.
    let v96 = unit_with_cosine(0.96);
    let cand_rule_96 = DedupCandidate {
        category: "PROJECT_RULES",
        content: "Always run cargo test prior to committing.",
        embedding: Some(&v96),
    };
    assert!(matches!(
        find_duplicate(&cand_rule_96, &existing, &DedupPolicy::for_write()),
        WriteDedupVerdict::NearDuplicate { id: "10", .. }
    ));

    // Cross-category against a directive PROJECT_RULES row even at 0.99 must NOT auto-block.
    let v99 = unit_with_cosine(0.99);
    let cand_cross = DedupCandidate {
        category: "ARCHITECTURE",
        content: "CI runs cargo test before merge.",
        embedding: Some(&v99),
    };
    assert!(matches!(
        find_duplicate(&cand_cross, &existing, &DedupPolicy::for_write()),
        WriteDedupVerdict::SimilarHint { id: "10", .. }
    ));
    assert_eq!(
        find_duplicate(&cand_cross, &existing, &DedupPolicy::for_promotion()),
        WriteDedupVerdict::Unique
    );

    // Non-directive declarative PROJECT_RULES uses normal auto_threshold (0.92).
    let declarative_existing = [row(
        "11",
        "PROJECT_RULES",
        "The HTTP server listens on port 8080.",
        Some(vec![1.0, 0.0]),
    )];
    let cand_decl = DedupCandidate {
        category: "PROJECT_RULES",
        content: "The HTTP server binds to port 8080.",
        embedding: Some(&v93),
    };
    assert!(matches!(
        find_duplicate(&cand_decl, &declarative_existing, &DedupPolicy::for_write()),
        WriteDedupVerdict::NearDuplicate { id: "11", .. }
    ));
}

#[test]
fn directive_project_rule_not_blocked_by_non_rule_exact_match() {
    let rule_text = "Always run cargo test before committing.";
    let arch_existing = [row("1", "ARCHITECTURE", rule_text, None)];
    let rule_cand = DedupCandidate {
        category: "PROJECT_RULES",
        content: "  always   run cargo test before committing. ",
        embedding: None,
    };
    assert_eq!(
        find_duplicate(&rule_cand, &arch_existing, &DedupPolicy::for_write()),
        WriteDedupVerdict::Unique,
        "directive PROJECT_RULES write must not be shadowed by an unprotected ARCHITECTURE exact match"
    );
    assert_eq!(
        find_duplicate(
            &rule_cand,
            &arch_existing,
            &DedupPolicy::for_retrospective()
        ),
        WriteDedupVerdict::Unique
    );

    // Reverse direction: a non-rule ARCHITECTURE candidate matching an existing
    // PROJECT_RULES row is still recognized as ExactDuplicate under for_write().
    let rule_existing = [row("2", "PROJECT_RULES", rule_text, None)];
    let arch_cand = DedupCandidate {
        category: "ARCHITECTURE",
        content: rule_text,
        embedding: None,
    };
    assert_eq!(
        find_duplicate(&arch_cand, &rule_existing, &DedupPolicy::for_write()),
        WriteDedupVerdict::ExactDuplicate { id: "2" }
    );
}

#[test]
fn directive_rule_never_shadows_qualifying_near_duplicate() {
    // Non-directive candidate in ARCHITECTURE: existing has a directive PROJECT_RULES row
    // at 0.94 (which must NOT auto-block cross-category) AND an ARCHITECTURE row at 0.93
    // (which DOES qualify as NearDuplicate >= 0.92). The 0.94 directive must not shadow #2.
    let existing = [
        row(
            "1",
            "PROJECT_RULES",
            "Always run cargo test before committing.",
            Some(unit_with_cosine(0.94).to_vec()),
        ),
        row(
            "2",
            "ARCHITECTURE",
            "SQLite runs in WAL mode.",
            Some(unit_with_cosine(0.93).to_vec()),
        ),
    ];
    let cand_arch = DedupCandidate {
        category: "ARCHITECTURE",
        content: "The database uses write-ahead logging.",
        embedding: Some(&[1.0, 0.0]),
    };
    match find_duplicate(&cand_arch, &existing, &DedupPolicy::for_write()) {
        WriteDedupVerdict::NearDuplicate { id, similarity } => {
            assert_eq!(id, "2");
            assert!((similarity - 0.93).abs() < 1e-4);
        }
        other => panic!("expected NearDuplicate #2, got {other:?}"),
    }

    // Directive candidate in PROJECT_RULES: existing has a non-directive ARCHITECTURE row at
    // 0.98 (disqualified by cross-category directive guard) AND a same-category directive row
    // at 0.96 (qualifies >= 0.95). The 0.98 row must not shadow #4.
    let existing_directive = [
        row(
            "3",
            "ARCHITECTURE",
            "CI invokes cargo test on every push.",
            Some(unit_with_cosine(0.98).to_vec()),
        ),
        row(
            "4",
            "PROJECT_RULES",
            "Always run cargo test before pushing.",
            Some(unit_with_cosine(0.96).to_vec()),
        ),
    ];
    let cand_rule = DedupCandidate {
        category: "PROJECT_RULES",
        content: "Always execute cargo test prior to pushing.",
        embedding: Some(&[1.0, 0.0]),
    };
    match find_duplicate(&cand_rule, &existing_directive, &DedupPolicy::for_write()) {
        WriteDedupVerdict::NearDuplicate { id, similarity } => {
            assert_eq!(id, "4");
            assert!((similarity - 0.96).abs() < 1e-4);
        }
        other => panic!("expected NearDuplicate #4, got {other:?}"),
    }

    // Directive candidate with a 0.94 non-directive ARCHITECTURE row and no qualifying
    // same-category directive row >= 0.95: falls through to SimilarHint (write) / Unique (promotion).
    let existing_no_near = [
        row(
            "5",
            "ARCHITECTURE",
            "Tests are executed with cargo test.",
            Some(unit_with_cosine(0.94).to_vec()),
        ),
        row(
            "6",
            "PROJECT_RULES",
            "Always run cargo test before merging.",
            Some(unit_with_cosine(0.92).to_vec()),
        ),
    ];
    assert!(matches!(
        find_duplicate(&cand_rule, &existing_no_near, &DedupPolicy::for_write()),
        WriteDedupVerdict::SimilarHint { id: "5", .. }
    ));
    assert_eq!(
        find_duplicate(&cand_rule, &existing_no_near, &DedupPolicy::for_promotion()),
        WriteDedupVerdict::Unique
    );
}

#[tokio::test]
async fn write_memory_deduped_is_atomic_and_ignores_archived_rows() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let vec_base = [1.0_f32, 0.0_f32];

    // 1. Fresh insert stores content + embedding atomically.
    let first = write_memory_deduped(
        &db,
        PROJECT,
        "WAL mode is enabled on startup.",
        "ARCHITECTURE",
        Some((EMBED_ID, &vec_base)),
        1_000,
    )
    .await?;
    let id1 = match first {
        WriteMemoryOutcome::Inserted { id } => id,
        other => panic!("expected Inserted, got {other:?}"),
    };

    // 2. Exact duplicate bumps updated_at inside the same WriteTx without inserting a second row.
    let exact = write_memory_deduped(
        &db,
        PROJECT,
        "  wal   mode is ENABLED on startup. ",
        "CONSTRAINTS",
        Some((EMBED_ID, &vec_base)),
        2_500,
    )
    .await?;
    assert_eq!(
        exact,
        WriteMemoryOutcome::ExactDuplicate { id: id1.clone() }
    );
    {
        let conn = db.acquire().await?;
        let mut count_stmt = conn.prepare("SELECT count(*) FROM mc_memory").await?;
        assert_eq!(count_stmt.query_row(()).await?.get::<i64>(0)?, 1);
        let mut ts_stmt = conn
            .prepare("SELECT updated_at FROM mc_memory WHERE id = ?1")
            .await?;
        assert_eq!(
            ts_stmt.query_row([id1.as_str()]).await?.get::<i64>(0)?,
            2_500
        );
    }

    // 3. Semantic near-duplicate (>= 0.92) skips insert cleanly.
    let near_vec = unit_with_cosine(0.95);
    let near = write_memory_deduped(
        &db,
        PROJECT,
        "Database enables WAL journaling at boot.",
        "ARCHITECTURE",
        Some((EMBED_ID, &near_vec)),
        3_000,
    )
    .await?;
    match near {
        WriteMemoryOutcome::NearDuplicate { id, similarity } => {
            assert_eq!(id, id1);
            assert!((similarity - 0.95).abs() < 1e-4);
        }
        other => panic!("expected NearDuplicate, got {other:?}"),
    }

    // 4. SimilarHint (0.85 in 0.80..0.92) inserts with embedding and returns hint.
    let hint_vec = unit_with_cosine(0.85);
    let hinted = write_memory_deduped(
        &db,
        PROJECT,
        "SQLite checkpoints WAL logs periodically.",
        "ARCHITECTURE",
        Some((EMBED_ID, &hint_vec)),
        4_000,
    )
    .await?;
    let id2 = match hinted {
        WriteMemoryOutcome::InsertedWithHint {
            id,
            similar_id,
            similarity,
        } => {
            assert_eq!(similar_id, id1);
            assert!((similarity - 0.85).abs() < 1e-4);
            id
        }
        other => panic!("expected InsertedWithHint, got {other:?}"),
    };
    {
        let conn = db.acquire().await?;
        let mut stmt = conn
            .prepare("SELECT embedding IS NOT NULL, embedding_model FROM mc_memory WHERE id = ?1")
            .await?;
        let row = stmt.query_row([id2.as_str()]).await?;
        assert_eq!(row.get::<i64>(0)?, 1);
        assert_eq!(row.get::<Option<String>>(1)?.as_deref(), Some(EMBED_ID));
    }

    // 5. Archiving #1 means an exact write is NOT blocked by the archived row and inserts a new row.
    archive_memories(&db, PROJECT, std::slice::from_ref(&id1), Some("obsolete")).await?;
    let reinserted = write_memory_deduped(
        &db,
        PROJECT,
        "WAL mode is enabled on startup.",
        "ARCHITECTURE",
        Some((EMBED_ID, &[0.0_f32, 1.0_f32])),
        5_000,
    )
    .await?;
    match reinserted {
        WriteMemoryOutcome::Inserted { id } => assert_ne!(id, id1),
        other => panic!("expected Inserted after archive, got {other:?}"),
    }
    Ok(())
}

#[test]
fn degrades_gracefully_without_candidate_embedding() {
    let existing = [row(
        "1",
        "ARCHITECTURE",
        "SQLite uses WAL mode",
        Some(vec![1.0, 0.0]),
    )];
    let cand = DedupCandidate {
        category: "ARCHITECTURE",
        content: "Database uses write-ahead logging",
        embedding: None,
    };
    assert_eq!(
        find_duplicate(&cand, &existing, &DedupPolicy::for_write()),
        WriteDedupVerdict::Unique
    );
}

#[tokio::test]
async fn store_embedding_refuses_to_reattach_to_archived_row() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let id =
        write_memory_with_embedding(&db, PROJECT, "transient fact", "CONSTRAINTS", None).await?;
    archive_memories(&db, PROJECT, std::slice::from_ref(&id), Some("done")).await?;

    let stored = store_embedding(&db, &id, "transient fact", EMBED_ID, &[1.0, 0.0]).await?;
    assert!(
        !stored,
        "store_embedding must not reattach a vector onto an archived row"
    );

    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare("SELECT embedding, embedding_model FROM mc_memory WHERE id = ?1")
        .await?;
    let row = stmt.query_row([id.as_str()]).await?;
    assert!(row.get::<Option<Vec<u8>>>(0)?.is_none());
    assert!(row.get::<Option<String>>(1)?.is_none());
    Ok(())
}

#[tokio::test]
async fn publish_lesson_with_embedding_dedups_exact_and_semantic_and_persists_vector() -> Result<()>
{
    let db = Db::open_in_memory().await?;
    {
        let conn = db.acquire_write().await?;
        conn.execute(
            "INSERT INTO session_v2 (id, project_id, slug, directory, version, time_created, time_updated)
             VALUES ('s1', 'p1', 's1', ?1, '1', 1, 1)",
            [PROJECT],
        )
        .await?;
    }

    let vec_a = [1.0_f32, 0.0_f32];
    let first = publish_lesson_with_embedding(
        &db,
        PROJECT,
        "Cache keys include the model identity.",
        "ARCHITECTURE",
        &["s1"],
        Some((EMBED_ID, &vec_a)),
    )
    .await?;
    let recorded_id = match first {
        LessonPublication::Recorded(id) => id,
        _ => panic!("expected first lesson to be recorded"),
    };

    // Normalized exact duplicate (case + whitespace) across category -> AlreadyRecorded.
    let exact = publish_lesson_with_embedding(
        &db,
        PROJECT,
        "  cache   keys INCLUDE the model identity. ",
        "CONSTRAINTS",
        &["s1"],
        None,
    )
    .await?;
    assert!(matches!(exact, LessonPublication::AlreadyRecorded));

    // Semantic near-duplicate (>= 0.92) -> AlreadyRecorded.
    let near = unit_with_cosine(0.94);
    let semantic = publish_lesson_with_embedding(
        &db,
        PROJECT,
        "Model identity is part of every cache key.",
        "ARCHITECTURE",
        &["s1"],
        Some((EMBED_ID, &near)),
    )
    .await?;
    assert!(matches!(semantic, LessonPublication::AlreadyRecorded));

    // Distinct vector (< 0.92) -> Recorded with embedding persisted atomically.
    let distinct = [0.0_f32, 1.0_f32];
    let second = publish_lesson_with_embedding(
        &db,
        PROJECT,
        "Migrations run sequentially on startup.",
        "ARCHITECTURE",
        &["s1"],
        Some((EMBED_ID, &distinct)),
    )
    .await?;
    let second_id = match second {
        LessonPublication::Recorded(id) => id,
        _ => panic!("expected distinct lesson to be recorded"),
    };
    assert_ne!(second_id, recorded_id);

    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare("SELECT embedding, embedding_model FROM mc_memory WHERE id = ?1")
        .await?;
    let row = stmt.query_row([second_id.as_str()]).await?;
    assert!(row.get::<Option<Vec<u8>>>(0)?.is_some());
    assert_eq!(row.get::<Option<String>>(1)?.as_deref(), Some(EMBED_ID));
    Ok(())
}

async fn spawn_mock_embed_server(
    vectors: HashMap<String, Vec<f32>>,
) -> Result<(String, tokio::task::JoinHandle<()>)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let handle = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let mut socket = BufReader::new(socket);
            let mut req_line = String::new();
            if socket.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                continue;
            }
            let mut content_length = 0usize;
            loop {
                let mut line = String::new();
                if socket.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(val) = line.to_lowercase().strip_prefix("content-length:") {
                    content_length = val.trim().parse().unwrap_or(0);
                }
            }
            let mut body_bytes = vec![0u8; content_length];
            if socket.read_exact(&mut body_bytes).await.is_err() {
                continue;
            }
            let req: serde_json::Value =
                serde_json::from_slice(&body_bytes).unwrap_or_else(|_| json!({}));
            let inputs = req["input"].as_array().cloned().unwrap_or_default();
            let data: Vec<serde_json::Value> = inputs
                .iter()
                .enumerate()
                .map(|(index, item)| {
                    let text = item.as_str().unwrap_or_default();
                    let emb = vectors
                        .get(text)
                        .cloned()
                        .unwrap_or_else(|| vec![0.0_f32, 1.0_f32]);
                    json!({ "index": index, "embedding": emb })
                })
                .collect();
            let resp_body = json!({ "data": data }).to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{resp_body}",
                resp_body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    Ok((endpoint, handle))
}

fn test_tool_ctx() -> ToolContext {
    ToolContext {
        session_id: "s-tool".to_owned(),
        directory: PathBuf::from(PROJECT),
        assistant_message_id: "msg-1".to_owned(),
        call_id: "call-1".to_owned(),
        cancellation: CancellationToken::new(),
        registry: Arc::new(ToolRegistry::new()),
    }
}

#[tokio::test]
async fn ctx_memory_write_dedup_exact_near_hint_and_unique() -> Result<()> {
    let mut map = HashMap::new();
    map.insert("SQLite uses WAL mode.".to_owned(), vec![1.0, 0.0]);
    map.insert("  sqlite   uses wal mode. ".to_owned(), vec![1.0, 0.0]);
    map.insert(
        "The database runs in WAL mode.".to_owned(),
        unit_with_cosine(0.94).to_vec(),
    );
    map.insert(
        "SQLite checkpoints WAL files periodically.".to_owned(),
        unit_with_cosine(0.84).to_vec(),
    );
    map.insert("HTTP routes live in api.rs.".to_owned(), vec![0.0, 1.0]);

    let (endpoint, server) = spawn_mock_embed_server(map).await?;
    let embed_cfg = EmbeddingConfig {
        provider: crate::mctx::EmbeddingProvider::OpenAiCompatible,
        endpoint: Some(endpoint),
        api_key: None,
        model: Some("mock-embed".to_owned()),
        query_instruction: None,
        document_prefix: None,
    };
    let embedder = Embedder::from_config(&embed_cfg, None).expect("embedder should build");
    let db = Db::open_in_memory().await?;
    let tool = CtxMemoryTool::new(db.clone(), Some(Arc::clone(&embedder)));

    // 1. Unique write -> writes row #1 with embedding persisted atomically.
    let out1 = tool
        .execute(
            test_tool_ctx(),
            json!({ "action": "write", "category": "ARCHITECTURE", "content": "SQLite uses WAL mode." }),
        )
        .await;
    assert_eq!(out1.content, "Wrote memory #1.");

    // Backdate updated_at to verify exact duplicate touches it.
    {
        let conn = db.acquire_write().await?;
        conn.execute("UPDATE mc_memory SET updated_at = 10 WHERE id = '1'", ())
            .await?;
    }

    // 2. Exact normalized duplicate (across project categories) -> skips insert, touches updated_at.
    let out2 = tool
        .execute(
            test_tool_ctx(),
            json!({ "action": "write", "category": "CONSTRAINTS", "content": "  sqlite   uses wal mode. " }),
        )
        .await;
    assert_eq!(out2.content, "Memory already recorded as #1.");
    {
        let conn = db.acquire().await?;
        let mut stmt = conn
            .prepare("SELECT updated_at, embedding IS NOT NULL FROM mc_memory WHERE id = '1'")
            .await?;
        let row = stmt.query_row(()).await?;
        assert!(row.get::<i64>(0)? > 10, "exact dup must touch updated_at");
        assert_eq!(row.get::<i64>(1)?, 1, "initial write must store embedding");
    }

    // 3. Near-duplicate (0.94 >= 0.92) -> skips insert, guides to update/merge.
    let out3 = tool
        .execute(
            test_tool_ctx(),
            json!({ "action": "write", "category": "ARCHITECTURE", "content": "The database runs in WAL mode." }),
        )
        .await;
    assert_eq!(
        out3.content,
        "Near-duplicate of existing memory #1 (similarity 0.94); kept #1. Use action=\"update\" or \"merge\" to refine it."
    );

    // 4. Similar hint (0.84 in 0.80..0.92) -> writes #2 with hint and embedding.
    let out4 = tool
        .execute(
            test_tool_ctx(),
            json!({ "action": "write", "category": "ARCHITECTURE", "content": "SQLite checkpoints WAL files periodically." }),
        )
        .await;
    assert_eq!(
        out4.content,
        "Wrote memory #2 (similar to #1, similarity 0.84; consider merging if redundant)."
    );

    // 5. Orthogonal unique write -> writes #3 cleanly.
    let out5 = tool
        .execute(
            test_tool_ctx(),
            json!({ "action": "write", "category": "ARCHITECTURE", "content": "HTTP routes live in api.rs." }),
        )
        .await;
    assert_eq!(out5.content, "Wrote memory #3.");

    server.abort();
    Ok(())
}
