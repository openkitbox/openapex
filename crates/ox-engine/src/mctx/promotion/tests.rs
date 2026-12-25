use anyhow::Result;
use ox_db::Db;

use super::*;
use crate::mctx::historian_validate::FactCandidate;
use crate::mctx::memory::{
    DedupRow, archive_memories, insert_promoted_with_embedding, write_memory_with_embedding,
};

const PROJECT: &str = "/promotion-test-project";
const EMBED_ID: &str = "promo-embed-v1";

fn fact(category: &str, content: &str) -> FactCandidate {
    FactCandidate {
        category: category.to_owned(),
        content: content.to_owned(),
        origin_compartment_index: None,
    }
}

fn existing_row(
    id: &str,
    category: &str,
    content: &str,
    status: &str,
    embedding: Option<Vec<f32>>,
) -> DedupRow {
    DedupRow {
        id: id.to_owned(),
        category: category.to_owned(),
        content: content.to_owned(),
        status: status.to_owned(),
        embedding,
    }
}

fn unit_with_cosine(cos_sim: f32) -> [f32; 2] {
    let y = (1.0 - cos_sim * cos_sim).max(0.0).sqrt();
    [cos_sim, y]
}

#[test]
fn plan_promotion_bumps_exact_and_semantic_and_preserves_batch_and_d3_invariants() {
    let existing = [
        existing_row(
            "1",
            "ARCHITECTURE",
            "SQLite uses WAL mode",
            "active",
            Some(vec![1.0, 0.0]),
        ),
        existing_row(
            "2",
            "CONSTRAINTS",
            "retired obsolete caveat",
            "archived",
            None,
        ),
        existing_row(
            "3",
            "PROJECT_RULES",
            "Always run cargo test before committing.",
            "active",
            Some(vec![0.0, 1.0]),
        ),
    ];

    let sim91 = unit_with_cosine(0.91);
    let sim85 = unit_with_cosine(0.85);
    let rule93 = [0.3675_f32, 0.93_f32]; // cosine with [0, 1] is ~0.93
    let rule96 = [0.28_f32, 0.96_f32]; // cosine with [0, 1] is 0.96

    let facts = [
        // 0: exact normalized match -> Bump #1
        fact("ARCHITECTURE", "  sqlite   uses WAL mode "),
        // 1: different category, exact text, no embedding -> Insert (same-category exact)
        fact("CONSTRAINTS", "sqlite uses wal mode"),
        // 2: semantic paraphrase >= 0.90 of #1 -> already bumped #1 in this batch, skipped
        fact("ARCHITECTURE", "Database runs with WAL journaling"),
        // 3: distinct (< 0.90) -> Insert carrying embedding
        fact("ARCHITECTURE", "Migrations run at startup"),
        // 4: batch-internal exact duplicate of #3 -> dropped
        fact("ARCHITECTURE", "  MIGRATIONS run at startup  "),
        // 5: blank -> skipped
        fact("ARCHITECTURE", "   \n "),
        // 6: D3 sticky archival hit -> Bump #2 (never re-insert)
        fact("CONSTRAINTS", "RETIRED   obsolete caveat"),
        // 7: directive PROJECT_RULES at ~0.93 (< 0.95) -> Insert
        fact("PROJECT_RULES", "Never commit without cargo test."),
        // 8: directive PROJECT_RULES at 0.96 (>= 0.95) -> Bump #3
        fact(
            "PROJECT_RULES",
            "Always execute cargo test before committing.",
        ),
    ];
    let embeddings: [Option<&[f32]>; 9] = [
        None,
        None,
        Some(&sim91),
        Some(&sim85),
        Some(&sim85),
        None,
        None,
        Some(&rule93),
        Some(&rule96),
    ];

    let actions = plan_promotion(&facts, &embeddings, &existing);
    assert_eq!(
        actions,
        vec![
            PromotionAction::Bump { id: "1" },
            PromotionAction::Insert {
                category: "CONSTRAINTS",
                content: "sqlite uses wal mode",
                embedding: None,
            },
            PromotionAction::Insert {
                category: "ARCHITECTURE",
                content: "Migrations run at startup",
                embedding: Some(&sim85),
            },
            PromotionAction::Bump { id: "2" },
            PromotionAction::Insert {
                category: "PROJECT_RULES",
                content: "Never commit without cargo test.",
                embedding: Some(&rule93),
            },
            PromotionAction::Bump { id: "3" },
        ]
    );
}

#[test]
fn plan_promotion_semantic_match_bumps_without_exact_text_overlap() {
    let existing = [existing_row(
        "5",
        "ARCHITECTURE",
        "The cache uses FNV-1a fingerprints.",
        "active",
        Some(vec![1.0, 0.0]),
    )];
    let sim92 = unit_with_cosine(0.92);
    let facts = [fact(
        "ARCHITECTURE",
        "Dirty tracking relies on FNV-1a hashes.",
    )];
    let embeddings: [Option<&[f32]>; 1] = [Some(&sim92)];

    let actions = plan_promotion(&facts, &embeddings, &existing);
    assert_eq!(actions, vec![PromotionAction::Bump { id: "5" }]);
}

#[tokio::test]
async fn apply_semantic_bump_confirms_memory_stores_new_embeddings_and_respects_d3_archival()
-> Result<()> {
    let db = Db::open_in_memory().await?;
    // Seed #1: unconfirmed historian memory with embedding [1.0, 0.0].
    {
        let tx = db.begin().await?;
        insert_promoted_with_embedding(
            &tx,
            "1",
            PROJECT,
            "ARCHITECTURE",
            "SQLite runs in WAL mode.",
            100,
            Some((EMBED_ID, &[1.0, 0.0])),
        )
        .await?;
        tx.commit().await?;
    }
    // Seed #2: archived memory (D3 sticky archival; embedding cleared on archive).
    let archived_id = write_memory_with_embedding(
        &db,
        PROJECT,
        "Deprecated flag should stay retired.",
        "CONSTRAINTS",
        Some((EMBED_ID, &[0.0, 1.0])),
    )
    .await?;
    archive_memories(
        &db,
        PROJECT,
        std::slice::from_ref(&archived_id),
        Some("retired"),
    )
    .await?;

    let facts = [
        // Paraphrase of #1 with cosine 0.93 >= 0.90 -> should Bump #1 (seen_count 1 -> 2).
        fact("ARCHITECTURE", "The database uses write-ahead logging."),
        // Exact match on archived #2 -> should Bump #2 without reactivating or re-inserting.
        fact("CONSTRAINTS", "  deprecated   flag should stay retired. "),
        // Brand-new fact -> should Insert #3 with embedding persisted atomically.
        fact("NAMING", "Worktrees live under .ox/worktrees."),
    ];
    let vectors = vec![
        Some(unit_with_cosine(0.93).to_vec()),
        Some(vec![0.0_f32, 1.0_f32]),
        Some(vec![0.0_f32, 1.0_f32]),
    ];

    let summary = {
        let tx = db.begin().await?;
        let summary = apply(&tx, PROJECT, &facts, Some((EMBED_ID, &vectors)), 500).await?;
        tx.commit().await?;
        summary
    };
    assert_eq!(
        summary,
        PromotionSummary {
            inserted: 1,
            bumped: 2,
        }
    );

    let conn = db.acquire().await?;
    // #1: seen_count bumped to 2 (confirmed!), still active, original text kept.
    {
        let mut stmt = conn
            .prepare("SELECT status, seen_count, updated_at FROM mc_memory WHERE id = '1'")
            .await?;
        let row = stmt.query_row(()).await?;
        assert_eq!(row.get::<String>(0)?, "active");
        assert_eq!(row.get::<i64>(1)?, 2);
        assert_eq!(row.get::<i64>(2)?, 500);
    }
    // #2: still archived (D3 sticky archival), seen_count bumped to 2, no duplicate row.
    {
        let mut stmt = conn
            .prepare("SELECT status, seen_count, embedding FROM mc_memory WHERE id = ?1")
            .await?;
        let row = stmt.query_row([archived_id.as_str()]).await?;
        assert_eq!(row.get::<String>(0)?, "archived");
        assert_eq!(row.get::<i64>(1)?, 2);
        assert!(row.get::<Option<Vec<u8>>>(2)?.is_none());
    }
    // Total rows == 3, and #3 carries the precomputed embedding + model identity.
    {
        let mut count_stmt = conn.prepare("SELECT count(*) FROM mc_memory").await?;
        let total: i64 = count_stmt.query_row(()).await?.get(0)?;
        assert_eq!(total, 3);

        let mut stmt = conn
            .prepare(
                "SELECT category, content, source, embedding, embedding_model
                   FROM mc_memory WHERE id = '3'",
            )
            .await?;
        let row = stmt.query_row(()).await?;
        assert_eq!(row.get::<String>(0)?, "NAMING");
        assert_eq!(row.get::<String>(1)?, "Worktrees live under .ox/worktrees.");
        assert_eq!(row.get::<String>(2)?, "historian");
        assert!(row.get::<Option<Vec<u8>>>(3)?.is_some());
        assert_eq!(row.get::<Option<String>>(4)?.as_deref(), Some(EMBED_ID));
    }
    Ok(())
}

#[tokio::test]
async fn apply_without_embeddings_falls_back_to_exact_dedup() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let facts = [fact(
        "ARCHITECTURE",
        "One-way dependencies between modules.",
    )];
    let first = {
        let tx = db.begin().await?;
        let summary = apply(&tx, PROJECT, &facts, None, 100).await?;
        tx.commit().await?;
        summary
    };
    assert_eq!(
        first,
        PromotionSummary {
            inserted: 1,
            bumped: 0,
        }
    );

    let second = {
        let tx = db.begin().await?;
        let summary = apply(
            &tx,
            PROJECT,
            &[fact(
                "ARCHITECTURE",
                "  one-way   dependencies between modules. ",
            )],
            None,
            200,
        )
        .await?;
        tx.commit().await?;
        summary
    };
    assert_eq!(
        second,
        PromotionSummary {
            inserted: 0,
            bumped: 1,
        }
    );
    Ok(())
}
