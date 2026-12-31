use std::time::Duration;

use super::*;
use crate::mctx::dreamer::expire;
use crate::mctx::memory;

async fn queued<T>(db: &Db, write: impl Future<Output = Result<T>>) -> Result<T> {
    let tx = db.begin().await?;
    // A bypass would take this idle connection and hit Busy before the deadline.
    db.acquire()
        .await?
        .busy_timeout(Duration::from_millis(20))?;
    tokio::pin!(write);
    if let Ok(result) = tokio::time::timeout(Duration::from_millis(200), &mut write).await {
        result?;
        anyhow::bail!("write completed while another transaction held the gate");
    }
    tx.rollback().await?;
    tokio::time::timeout(Duration::from_secs(2), write).await?
}

#[tokio::test]
async fn expire_archives_after_writer_releases_gate() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let tx = db.begin().await?;
    memory::insert_promoted_with_embedding(&tx, "1", "p", "ARCHITECTURE", "old fact", 1, None)
        .await?;
    tx.commit().await?;

    let now = expire::UNCONFIRMED_TTL + 2;
    let report = queued(&db, expire::run_expire(&db, "p", now)).await?;
    assert_eq!(report.archived, 1);
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare("SELECT status, archive_reason, updated_at FROM mc_memory WHERE id = '1'")
        .await?;
    let row = stmt.query_row(()).await?;
    assert_eq!(row.get::<String>(0)?, "archived");
    assert_eq!(row.get::<String>(1)?, expire::EXPIRE_REASON);
    assert_eq!(row.get::<i64>(2)?, now);
    Ok(())
}

#[tokio::test]
async fn queued_skip_clears_failure_without_advancing_last_success() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let task = DreamTask::Curate;
    settle_success(&db, "p", task, 1, None, None).await?;
    let failure = TaskFailure::host("curate", &anyhow::anyhow!("previous failure"));
    settle_failure(&db, "p", task, 2, &failure).await?;

    queued(&db, settle_skip(&db, "p", task, 3, Some(1))).await?;
    let state = load_state(&db, "p", task).await?;
    assert_eq!(state.last_status.as_deref(), Some("skipped"));
    assert_eq!(state.last_attempt_at, 3);
    assert_eq!(state.last_run_at, Some(1));
    assert_eq!(state.rotation_cursor, 1);
    assert_eq!(state.last_error, None);
    assert_eq!(state.consecutive_failures, 0);
    Ok(())
}

#[tokio::test]
async fn settle_success_replaces_and_preserves_batch_fingerprints() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let task = DreamTask::Curate;

    let mut first = BTreeMap::new();
    first.insert("cluster:1".to_owned(), "aaaa000000000001".to_owned());
    first.insert(
        "unembedded:ARCHITECTURE:3".to_owned(),
        "bbbb000000000002".to_owned(),
    );
    settle_success(&db, "p", task, 100, Some(2), Some(&first)).await?;

    let state = load_state(&db, "p", task).await?;
    assert_eq!(state.fingerprints, first);

    // Passing `None` keeps existing fingerprints intact.
    settle_success(&db, "p", task, 200, None, None).await?;
    let preserved = load_state(&db, "p", task).await?;
    assert_eq!(preserved.fingerprints, first);

    // Passing a new map garbage-collects stale keys.
    let mut second = BTreeMap::new();
    second.insert("cluster:9".to_owned(), "cccc000000000009".to_owned());
    settle_success(&db, "p", task, 300, Some(3), Some(&second)).await?;
    let replaced = load_state(&db, "p", task).await?;
    assert_eq!(replaced.fingerprints, second);
    assert!(!replaced.fingerprints.contains_key("cluster:1"));
    Ok(())
}
