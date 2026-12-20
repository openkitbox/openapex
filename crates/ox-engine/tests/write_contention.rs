use std::time::Duration;

use ox_db::Db;
use ox_engine::mctx::cache::{self, McCache, McCacheError, Signals, TrivialRenderer};
use ox_engine::mctx::tagger::{self, QueueOutcome, Tagger};
use tokio::time;

#[tokio::test]
async fn queue_drop_rejects_tag_deleted_while_waiting_for_writer() -> anyhow::Result<()> {
    let db = Db::open_in_memory().await?;
    let session = "session";
    let message = serde_json::json!({"type": "user", "id": "message", "text": "hello"});
    let tag = Tagger.assign(&db, session, &[message]).await?[0].tag;
    let queue = |reason| tagger::queue_drop_outcome(&db, session, tag, reason);
    assert_eq!(queue("first").await?, QueueOutcome::Queued);
    assert_eq!(queue("updated").await?, QueueOutcome::Queued);
    assert_eq!(
        tagger::peek_queued_drops(&db, session).await?,
        [(tag, "updated".to_owned())]
    );
    tagger::mark_drops_applied(&db, session, &[tag]).await?;
    assert_eq!(queue("again").await?, QueueOutcome::AlreadyApplied);

    let tx = db.begin().await?;
    tx.execute("DELETE FROM mc_tag WHERE session_id = ?1", [session])
        .await?;
    tx.execute("DELETE FROM mc_drop WHERE session_id = ?1", [session])
        .await?;
    // Validation sees the committed mapping; resume the same request after deletion.
    let mut pending = std::pin::pin!(queue("stale"));
    if let Ok(result) = time::timeout(Duration::from_millis(100), &mut pending).await {
        panic!("request finished before the writer released the gate: {result:?}");
    }
    tx.commit().await?;
    let outcome = time::timeout(Duration::from_secs(2), pending).await??;
    let remaining = tagger::drops(&db, session).await?;
    assert_eq!(outcome, QueueOutcome::UnknownTag, "drops: {remaining:?}");
    assert!(remaining.is_empty(), "orphaned drops: {remaining:?}");
    Ok(())
}

#[tokio::test]
async fn queued_frozen_update_preserves_reads_and_cas() -> anyhow::Result<()> {
    let db = Db::open_in_memory().await?;
    let cache = McCache::new(db.clone(), "session");
    let mut renderer = TrivialRenderer {
        payload: "before".into(),
        boundary_id: "boundary".into(),
        queued: Vec::new(),
    };
    let signals = Signals {
        forced: true,
        ..Signals::default()
    };
    cache::run_pass(&cache, &mut renderer, &signals).await?;
    let before = cache.load().await?.expect("initial snapshot");

    let tx = db.begin().await?;
    renderer.payload = "after".into();
    let mut update = std::pin::pin!(cache::run_pass(&cache, &mut renderer, &signals));
    // Keep the same update queued past the driver's five-second busy timeout.
    if let Ok(result) = time::timeout(Duration::from_millis(5500), &mut update).await {
        panic!("update finished while the transaction held the writer: {result:?}");
    }
    let limit = Duration::from_secs(2);
    let during = time::timeout(limit, cache.load()).await??;
    assert_eq!(during.as_ref(), Some(&before));
    tx.commit().await?;
    time::timeout(limit, update).await??;

    let after = cache.load().await?.expect("updated snapshot");
    assert_eq!(after.version, before.version + 1);
    assert_eq!(after.cached_prefix_bytes(), "after");
    let stale = time::timeout(limit, cache.save_cas(before.version, &before)).await?;
    assert!(
        matches!(stale, Err(McCacheError::CasConflict { expected, .. }) if expected == before.version),
        "stale CAS should be rejected: {stale:?}"
    );
    assert_eq!(cache.load().await?, Some(after));
    Ok(())
}
