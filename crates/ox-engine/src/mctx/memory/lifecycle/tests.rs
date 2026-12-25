use anyhow::Result;
use ox_core::config::MAX_ARCHIVE_RETENTION_DAYS;
use ox_db::Db;

use super::*;
use crate::mctx::memory::{
    MemorySource, allocate_memory_ids, archive_duplicates, archive_memories, clear_owner,
    directive_shaped_project_rule, expire_memories, insert_promoted_with_embedding, merge_memories,
    normalize_fact, touch_memories, write_memory, write_memory_with_embedding,
};

const PROJECT: &str = "/lifecycle-test-project";
const OTHER_PROJECT: &str = "/lifecycle-other-project";
const EMBED_ID: &str = "test-embed-v1";
const UNCONFIRMED_TTL: i64 = 30 * DAY_MS;
const UNUSED_TTL: i64 = 180 * DAY_MS;
const EXPIRE_REASON: &str = "expired: unconfirmed or unused";

async fn row_archive_state(
    db: &Db,
    id: &str,
) -> Result<(String, Option<i64>, Option<Vec<u8>>, Option<String>)> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare(
            "SELECT status, archived_at, embedding, embedding_model
               FROM mc_memory WHERE id = ?1",
        )
        .await?;
    let row = stmt.query_row([id]).await?;
    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
}

#[tokio::test]
async fn expire_ignores_verified_at_keeps_manual_and_matches_count() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let now = UNUSED_TTL + 10_000;
    let policy = ExpirePolicy {
        unconfirmed_before: now - UNCONFIRMED_TTL,
        unused_before: now - UNUSED_TTL,
        reason: EXPIRE_REASON,
    };

    // #1: unconfirmed historian fact, old updated_at, VERY RECENT verified_at -> MUST expire.
    // #2: confirmed historian fact (seen_count=2), old updated_at, VERY RECENT verified_at -> MUST expire.
    // #3: confirmed historian fact, old updated_at, recent last_used_at -> MUST stay active.
    // #4: manual fact, very old updated_at -> MUST stay active.
    {
        let tx = db.begin().await?;
        insert_promoted_with_embedding(
            &tx,
            "1",
            PROJECT,
            "ARCHITECTURE",
            "unconfirmed historian fact",
            100,
            Some((EMBED_ID, &[1.0, 0.0])),
        )
        .await?;
        insert_promoted_with_embedding(
            &tx,
            "2",
            PROJECT,
            "ARCHITECTURE",
            "confirmed stale historian fact",
            100,
            Some((EMBED_ID, &[0.0, 1.0])),
        )
        .await?;
        tx.execute("UPDATE mc_memory SET seen_count = 2 WHERE id = '2'", ())
            .await?;
        insert_promoted_with_embedding(
            &tx,
            "3",
            PROJECT,
            "ARCHITECTURE",
            "confirmed recently used fact",
            100,
            Some((EMBED_ID, &[0.5, 0.5])),
        )
        .await?;
        tx.execute(
            "UPDATE mc_memory SET seen_count = 2, last_used_at = ?1 WHERE id = '3'",
            (now - 1_000,),
        )
        .await?;
        tx.commit().await?;
    }
    let manual_id =
        write_memory_with_embedding(&db, PROJECT, "manual rule", "PROJECT_RULES", None).await?;
    {
        let conn = db.acquire_write().await?;
        conn.execute(
            "UPDATE mc_memory SET updated_at = 100 WHERE id = ?1",
            [manual_id.as_str()],
        )
        .await?;
    }

    // Stamp a fresh verified_at right at `now - 10` on #1 and #2.
    let touched = touch_memories(&db, PROJECT, &["1".to_owned(), "2".to_owned()], now - 10).await?;
    assert_eq!(touched, 2);

    let expected = count_expirable_memories(&db, PROJECT, &policy).await?;
    assert_eq!(expected, 2);

    let archived = expire_memories(&db, PROJECT, &policy, now).await?;
    assert_eq!(archived, expected);
    assert_eq!(count_expirable_memories(&db, PROJECT, &policy).await?, 0);

    for id in ["1", "2"] {
        let (status, archived_at, embedding, embedding_model) = row_archive_state(&db, id).await?;
        assert_eq!(status, "archived");
        assert_eq!(archived_at, Some(now));
        assert!(embedding.is_none(), "expired #{id} must clear embedding");
        assert!(
            embedding_model.is_none(),
            "expired #{id} must clear embedding_model"
        );
    }
    assert_eq!(row_archive_state(&db, "3").await?.0, "active");
    assert_eq!(row_archive_state(&db, &manual_id).await?.0, "active");
    Ok(())
}

#[tokio::test]
async fn all_archive_paths_set_archived_at_and_clear_embeddings() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let vec = [0.25_f32, 0.75_f32];

    let id_archive = write_memory_with_embedding(
        &db,
        PROJECT,
        "for archive_memories",
        "ARCHITECTURE",
        Some((EMBED_ID, &vec)),
    )
    .await?;
    let id_merge_keep = write_memory_with_embedding(
        &db,
        PROJECT,
        "merge survivor",
        "ARCHITECTURE",
        Some((EMBED_ID, &vec)),
    )
    .await?;
    let id_merge_lose = write_memory_with_embedding(
        &db,
        PROJECT,
        "merge loser",
        "ARCHITECTURE",
        Some((EMBED_ID, &vec)),
    )
    .await?;
    let id_dup_keep = write_memory_with_embedding(
        &db,
        PROJECT,
        "dup survivor",
        "ARCHITECTURE",
        Some((EMBED_ID, &vec)),
    )
    .await?;
    let id_dup_lose = write_memory_with_embedding(
        &db,
        PROJECT,
        "  DUP   SURVIVOR ",
        "ARCHITECTURE",
        Some((EMBED_ID, &vec)),
    )
    .await?;
    let id_clear = write_memory_with_embedding(
        &db,
        OTHER_PROJECT,
        "for clear_owner",
        "ARCHITECTURE",
        Some((EMBED_ID, &vec)),
    )
    .await?;

    // 1. archive_memories
    let archived = archive_memories(
        &db,
        PROJECT,
        std::slice::from_ref(&id_archive),
        Some("manual"),
    )
    .await?;
    assert_eq!(archived, vec![id_archive.clone()]);

    // 2. merge_memories -> archive_superseded
    let merged = merge_memories(
        &db,
        PROJECT,
        &[id_merge_keep.clone(), id_merge_lose.clone()],
        "merged text",
        None,
    )
    .await?
    .expect("merge should succeed");
    assert_eq!(merged.survivor, id_merge_keep);

    // 3. archive_duplicates
    let (keep_ts, lose_ts) = {
        let conn = db.acquire().await?;
        let mut stmt = conn
            .prepare("SELECT updated_at FROM mc_memory WHERE id = ?1")
            .await?;
        let k: i64 = stmt.query_row([id_dup_keep.as_str()]).await?.get(0)?;
        let l: i64 = stmt.query_row([id_dup_lose.as_str()]).await?.get(0)?;
        (k, l)
    };
    let dup_count = archive_duplicates(
        &db,
        PROJECT,
        &id_dup_keep,
        keep_ts,
        &[(id_dup_lose.clone(), lose_ts)],
        "exact_dup",
        5_000,
    )
    .await?;
    assert_eq!(dup_count, 1);

    // 4. clear_owner
    let cleared = clear_owner(&db, OTHER_PROJECT, "user reset").await?;
    assert_eq!(cleared, 1);

    for id in [&id_archive, &id_merge_lose, &id_dup_lose, &id_clear] {
        let (status, archived_at, embedding, embedding_model) = row_archive_state(&db, id).await?;
        assert_eq!(status, "archived", "row #{id} should be archived");
        assert!(archived_at.is_some(), "row #{id} should have archived_at");
        assert!(embedding.is_none(), "row #{id} must clear embedding");
        assert!(
            embedding_model.is_none(),
            "row #{id} must clear embedding_model"
        );
    }
    Ok(())
}

#[tokio::test]
async fn archive_duplicates_inherits_max_metadata_and_preserves_survivor() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let vec = [1.0_f32, 0.0_f32];
    let survivor = write_memory_with_embedding(
        &db,
        PROJECT,
        "keep exact wording",
        "ARCHITECTURE",
        Some((EMBED_ID, &vec)),
    )
    .await?;
    let loser_a = write_memory_with_embedding(
        &db,
        PROJECT,
        "dup a",
        "ARCHITECTURE",
        Some((EMBED_ID, &vec)),
    )
    .await?;
    let loser_b = write_memory_with_embedding(
        &db,
        PROJECT,
        "dup b",
        "ARCHITECTURE",
        Some((EMBED_ID, &vec)),
    )
    .await?;
    let foreign = write_memory(&db, OTHER_PROJECT, "foreign", "ARCHITECTURE").await?;

    {
        let conn = db.acquire_write().await?;
        conn.execute(
            "UPDATE mc_memory
                SET importance = 0.4, last_used_at = 200, seen_count = 1,
                    verified_at = 777, updated_at = 111
              WHERE id = ?1",
            [survivor.as_str()],
        )
        .await?;
        conn.execute(
            "UPDATE mc_memory
                SET importance = 0.9, last_used_at = 150, seen_count = 3, updated_at = 222
              WHERE id = ?1",
            [loser_a.as_str()],
        )
        .await?;
        conn.execute(
            "UPDATE mc_memory
                SET importance = 0.6, last_used_at = 950, seen_count = 2, updated_at = 333
              WHERE id = ?1",
            [loser_b.as_str()],
        )
        .await?;
    }

    let archived = archive_duplicates(
        &db,
        PROJECT,
        &survivor,
        111,
        &[
            (survivor.clone(), 111),
            (loser_a.clone(), 222),
            (loser_b.clone(), 333),
            (loser_a.clone(), 222),
            (foreign.clone(), 111),
        ],
        "similarity_merge",
        9_999,
    )
    .await?;
    assert_eq!(archived, 2);

    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare(
            "SELECT content, importance, last_used_at, seen_count, verified_at, updated_at,
                    embedding, embedding_model
               FROM mc_memory WHERE id = ?1",
        )
        .await?;
    let row = stmt.query_row([survivor.as_str()]).await?;
    assert_eq!(row.get::<String>(0)?, "keep exact wording");
    assert!((row.get::<f64>(1)? - 0.9).abs() < f64::EPSILON);
    assert_eq!(row.get::<i64>(2)?, 950);
    assert_eq!(row.get::<i64>(3)?, 3);
    assert_eq!(row.get::<i64>(4)?, 777);
    assert_eq!(row.get::<i64>(5)?, 111);
    assert!(row.get::<Option<Vec<u8>>>(6)?.is_some());
    assert_eq!(row.get::<Option<String>>(7)?.as_deref(), Some(EMBED_ID));

    let mut loser_stmt = conn
        .prepare(
            "SELECT status, archive_reason, superseded_by, archived_at, embedding
               FROM mc_memory WHERE id = ?1",
        )
        .await?;
    for id in [&loser_a, &loser_b] {
        let lrow = loser_stmt.query_row([id.as_str()]).await?;
        assert_eq!(lrow.get::<String>(0)?, "archived");
        assert_eq!(
            lrow.get::<Option<String>>(1)?.as_deref(),
            Some("similarity_merge")
        );
        assert_eq!(
            lrow.get::<Option<String>>(2)?.as_deref(),
            Some(survivor.as_str())
        );
        assert_eq!(lrow.get::<Option<i64>>(3)?, Some(9_999));
        assert!(lrow.get::<Option<Vec<u8>>>(4)?.is_none());
    }
    assert_eq!(row_archive_state(&db, &foreign).await?.0, "active");
    Ok(())
}

#[tokio::test]
async fn purge_archived_memories_deletes_oldest_up_to_limit_and_preserves_monotonic_ids()
-> Result<()> {
    let db = Db::open_in_memory().await?;
    let id1 = write_memory(&db, PROJECT, "oldest archived", "ARCHITECTURE").await?;
    let id2 = write_memory(&db, PROJECT, "second oldest archived", "ARCHITECTURE").await?;
    let id3 = write_memory(&db, OTHER_PROJECT, "third oldest archived", "ARCHITECTURE").await?;
    let id4 = write_memory(&db, PROJECT, "recent archived", "ARCHITECTURE").await?;
    let id5 = write_memory(&db, PROJECT, "active row", "ARCHITECTURE").await?;

    archive_memories(
        &db,
        PROJECT,
        &[id1.clone(), id2.clone(), id4.clone()],
        Some("old"),
    )
    .await?;
    archive_memories(&db, OTHER_PROJECT, std::slice::from_ref(&id3), Some("old")).await?;
    {
        let conn = db.acquire_write().await?;
        conn.execute(
            "UPDATE mc_memory SET archived_at = 100 WHERE id = ?1",
            [id1.as_str()],
        )
        .await?;
        conn.execute(
            "UPDATE mc_memory SET archived_at = 200 WHERE id = ?1",
            [id2.as_str()],
        )
        .await?;
        conn.execute(
            "UPDATE mc_memory SET archived_at = 300 WHERE id = ?1",
            [id3.as_str()],
        )
        .await?;
        conn.execute(
            "UPDATE mc_memory SET archived_at = 900 WHERE id = ?1",
            [id4.as_str()],
        )
        .await?;
    }

    let cutoff = 500;
    assert_eq!(count_purgeable_archived(&db, None, cutoff).await?, 3);
    assert_eq!(
        count_purgeable_archived(&db, Some(PROJECT), cutoff).await?,
        2
    );
    assert_eq!(
        count_purgeable_archived(&db, Some(OTHER_PROJECT), cutoff).await?,
        1
    );

    // Purge limit = 2 deletes #1 and #2, leaving #3, #4, #5.
    assert_eq!(purge_archived_memories(&db, cutoff, 2).await?, 2);
    assert_eq!(count_purgeable_archived(&db, None, cutoff).await?, 1);

    // Purge remaining eligible (#3).
    assert_eq!(purge_archived_memories(&db, cutoff, 10).await?, 1);
    assert_eq!(count_purgeable_archived(&db, None, cutoff).await?, 0);

    // Now archive and purge the highest-ID row (#5) and verify ID monotonicity.
    archive_memories(
        &db,
        PROJECT,
        std::slice::from_ref(&id5),
        Some("retire highest"),
    )
    .await?;
    {
        let conn = db.acquire_write().await?;
        conn.execute(
            "UPDATE mc_memory SET archived_at = 100 WHERE id = ?1",
            [id5.as_str()],
        )
        .await?;
    }
    assert_eq!(purge_archived_memories(&db, cutoff, 10).await?, 1);

    let next_id = write_memory(&db, PROJECT, "brand new memory", "ARCHITECTURE").await?;
    let expected = id5.parse::<i64>()? + 1;
    assert_eq!(next_id, expected.to_string());

    // Simulate a legacy row inserted without touching kv (e.g. upgraded from V28),
    // archived and purged before any new write: monotonic guard must still hold.
    {
        let conn = db.acquire_write().await?;
        conn.execute(
            "INSERT INTO mc_memory
                 (id, project, content, category, created_at, updated_at, status, archived_at)
             VALUES ('42', ?1, 'legacy max', 'ARCHITECTURE', 10, 10, 'archived', 100)",
            [PROJECT],
        )
        .await?;
    }
    assert_eq!(purge_archived_memories(&db, cutoff, 10).await?, 1);
    let after_legacy = write_memory(&db, PROJECT, "after legacy purge", "ARCHITECTURE").await?;
    assert_eq!(after_legacy, "43");

    // Batch allocation advances kv by count.
    let first = {
        let tx = db.begin().await?;
        let first = allocate_memory_ids(&tx, 3).await?;
        tx.commit().await?;
        first
    };
    assert_eq!(first, 44);
    let after_batch = write_memory(&db, PROJECT, "after batch", "ARCHITECTURE").await?;
    assert_eq!(after_batch, "47");
    Ok(())
}

#[test]
fn archive_retention_cutoff_handles_zero_and_clamping() {
    let now = 2_000_000_000_000_i64;
    assert_eq!(archive_retention_cutoff(now, 0), None);
    assert_eq!(
        archive_retention_cutoff(now, 30),
        Some(now - 30 * 86_400_000)
    );
    let max_cutoff = archive_retention_cutoff(now, MAX_ARCHIVE_RETENTION_DAYS);
    assert_eq!(
        archive_retention_cutoff(now, MAX_ARCHIVE_RETENTION_DAYS + 5_000),
        max_cutoff
    );
    assert_eq!(archive_retention_cutoff(now, u32::MAX), max_cutoff);
    assert_eq!(
        archive_retention_cutoff(100, 30),
        Some(100 - 30 * 86_400_000)
    );
}

#[tokio::test]
async fn pool_counts_curate_and_dedup_loaders_and_helpers() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let id1 = write_memory_with_embedding(
        &db,
        PROJECT,
        "embedded fact",
        "ARCHITECTURE",
        Some((EMBED_ID, &[1.0, 2.0])),
    )
    .await?;
    let id2 = write_memory(&db, PROJECT, "plain fact", "GOTCHAS").await?;
    let id3 = write_memory(&db, PROJECT, "archived fact", "GOTCHAS").await?;
    archive_memories(&db, PROJECT, std::slice::from_ref(&id3), Some("done")).await?;
    {
        let conn = db.acquire_write().await?;
        conn.execute(
            "UPDATE mc_memory SET updated_at = 77777 WHERE id = ?1",
            [id2.as_str()],
        )
        .await?;
    }

    let counts = memory_pool_counts(&db, Some(PROJECT), Some(EMBED_ID)).await?;
    assert_eq!(
        counts,
        MemoryPoolCounts {
            active: 2,
            archived: 1,
            embedded: 1,
            unembedded: 1,
        }
    );
    let counts_no_embed = memory_pool_counts(&db, Some(PROJECT), None).await?;
    assert_eq!(
        counts_no_embed,
        MemoryPoolCounts {
            active: 2,
            archived: 1,
            embedded: 0,
            unembedded: 2,
        }
    );

    let curate_rows = active_memories_for_curate(&db, PROJECT, Some(EMBED_ID)).await?;
    assert_eq!(curate_rows.len(), 2);
    assert_eq!(curate_rows[0].id, id1);
    assert_eq!(
        curate_rows[0].embedding.as_deref(),
        Some(&[1.0_f32, 2.0][..])
    );
    assert_eq!(curate_rows[1].id, id2);
    assert_eq!(curate_rows[1].updated_at, 77_777);
    assert_eq!(curate_rows[1].embedding, None);
    assert_eq!(curate_rows[1].source, MemorySource::Manual);

    let tx = db.begin().await?;
    let active_dedup = active_dedup_rows(&tx, PROJECT, Some(EMBED_ID)).await?;
    let promo_dedup = promotion_dedup_rows(&tx, PROJECT, Some(EMBED_ID)).await?;
    tx.rollback().await?;
    assert_eq!(active_dedup.len(), 2);
    assert_eq!(
        active_dedup[0].embedding.as_deref(),
        Some(&[1.0_f32, 2.0][..])
    );
    assert_eq!(promo_dedup.len(), 3);
    assert_eq!(promo_dedup[2].status, "archived");
    assert_eq!(promo_dedup[2].embedding, None);

    assert_eq!(normalize_fact("  Hello\t\n  WORLD  "), "hello world");
    assert!(directive_shaped_project_rule(
        "PROJECT_RULES",
        "Always run cargo test before committing."
    ));
    assert!(!directive_shaped_project_rule(
        "ARCHITECTURE",
        "Always run cargo test before committing."
    ));
    Ok(())
}

#[tokio::test]
async fn purge_archived_memories_for_isolates_single_project() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let id_a = write_memory(&db, "/proj-a", "old a", "ARCHITECTURE").await?;
    let id_b = write_memory(&db, "/proj-b", "old b", "ARCHITECTURE").await?;
    archive_memories(&db, "/proj-a", std::slice::from_ref(&id_a), Some("retire")).await?;
    archive_memories(&db, "/proj-b", std::slice::from_ref(&id_b), Some("retire")).await?;
    {
        let conn = db.acquire_write().await?;
        conn.execute("UPDATE mc_memory SET archived_at = 100", ())
            .await?;
    }

    let purged = purge_archived_memories_for(&db, Some("/proj-a"), 1_000, 10).await?;
    assert_eq!(purged, 1);
    assert_eq!(
        count_purgeable_archived(&db, Some("/proj-a"), 1_000).await?,
        0
    );
    assert_eq!(
        count_purgeable_archived(&db, Some("/proj-b"), 1_000).await?,
        1
    );
    Ok(())
}

#[tokio::test]
async fn archive_duplicates_skips_rows_mutated_after_snapshot_and_guards_rules() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let s = write_memory(&db, PROJECT, "exact fact", "ARCHITECTURE").await?;
    let l1 = write_memory(&db, PROJECT, "  EXACT FACT ", "ARCHITECTURE").await?;
    let l2 = write_memory(&db, PROJECT, "exact fact", "ARCHITECTURE").await?;
    {
        let conn = db.acquire_write().await?;
        conn.execute("UPDATE mc_memory SET updated_at = 100", ())
            .await?;
    }

    // Mutate survivor updated_at -> entire archive_duplicates aborts (0 archived).
    {
        let conn = db.acquire_write().await?;
        conn.execute(
            "UPDATE mc_memory SET updated_at = 200 WHERE id = ?1",
            [s.as_str()],
        )
        .await?;
    }
    let aborted = archive_duplicates(
        &db,
        PROJECT,
        &s,
        100,
        &[(l1.clone(), 100), (l2.clone(), 100)],
        "exact_dup",
        5_000,
    )
    .await?;
    assert_eq!(aborted, 0, "stale survivor snapshot must abort");

    // Mutate l1's updated_at (and l2's content even with matching timestamp) ->
    // neither changed loser is archived under exact_dup.
    {
        let conn = db.acquire_write().await?;
        conn.execute(
            "UPDATE mc_memory SET updated_at = 300 WHERE id = ?1",
            [l1.as_str()],
        )
        .await?;
        conn.execute(
            "UPDATE mc_memory SET content = 'completely different fact' WHERE id = ?1",
            [l2.as_str()],
        )
        .await?;
    }
    let skipped = archive_duplicates(
        &db,
        PROJECT,
        &s,
        200,
        &[(l1.clone(), 100), (l2.clone(), 100)],
        "exact_dup",
        5_000,
    )
    .await?;
    assert_eq!(
        skipped, 0,
        "stale loser timestamp or diverged exact_dup content must be skipped"
    );

    // similarity_merge must never auto-archive a live directive PROJECT_RULES row.
    let rule = write_memory(
        &db,
        PROJECT,
        "Always run cargo test before committing.",
        "PROJECT_RULES",
    )
    .await?;
    {
        let conn = db.acquire_write().await?;
        conn.execute(
            "UPDATE mc_memory SET updated_at = 400 WHERE id = ?1",
            [rule.as_str()],
        )
        .await?;
    }
    let sim_blocked = archive_duplicates(
        &db,
        PROJECT,
        &s,
        200,
        &[(rule.clone(), 400)],
        "similarity_merge",
        5_000,
    )
    .await?;
    assert_eq!(
        sim_blocked, 0,
        "similarity_merge must protect directive rules"
    );
    assert_eq!(row_archive_state(&db, &rule).await?.0, "active");
    Ok(())
}

#[tokio::test]
async fn purge_archived_memories_for_clamps_usize_max_limit_safely() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let id = write_memory(&db, PROJECT, "old archived", "ARCHITECTURE").await?;
    archive_memories(&db, PROJECT, std::slice::from_ref(&id), Some("retire")).await?;
    {
        let conn = db.acquire_write().await?;
        conn.execute(
            "UPDATE mc_memory SET archived_at = 100 WHERE id = ?1",
            [id.as_str()],
        )
        .await?;
    }

    let purged = purge_archived_memories_for(&db, Some(PROJECT), 1_000, usize::MAX).await?;
    assert_eq!(
        purged, 1,
        "usize::MAX limit must saturate to i64::MAX instead of wrapping to -1"
    );
    Ok(())
}
