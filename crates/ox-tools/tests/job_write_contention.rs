use std::time::Duration;

use ox_db::Db;
use ox_tools::jobs::{JobFilter, JobStatus, Jobs};
use tokio::time;

#[tokio::test]
async fn queued_completion_survives_write_contention_and_stale_snapshots() -> anyhow::Result<()> {
    let db = Db::open_in_memory().await?;
    let jobs = Jobs::default();
    jobs.attach_db(db.clone());
    let old = jobs.record_running("job", "session", "shell", "old", None);
    let current = jobs.record_running("job", "session", "shell", "new", None);
    assert!(current.generation > old.generation, "expected a reused id");
    jobs.durable_snapshot(JobFilter::default()).await?;

    let tx = db.begin().await?;
    // A bypassing worker would borrow this spare connection and hit Busy quickly.
    db.acquire()
        .await?
        .busy_timeout(Duration::from_millis(50))?;
    jobs.complete("job", current.generation, JobStatus::Completed, None);
    let mut barrier = std::pin::pin!(jobs.durable_snapshot(JobFilter::default()));
    let early = time::timeout(Duration::from_millis(300), &mut barrier).await;
    assert!(
        early.is_err(),
        "barrier returned under write lock: {early:?}"
    );
    tx.commit().await?;

    let bound = Duration::from_secs(2);
    let first = time::timeout(bound, barrier).await??;
    let second = time::timeout(bound, jobs.durable_snapshot(JobFilter::default())).await??;
    assert_eq!(first, second);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].generation, current.generation);
    assert_eq!(first[0].status, JobStatus::Completed);

    // A fresh registry can actually enqueue stale writes past the local generation check.
    let stale = Jobs::default();
    stale.attach_db(db.clone());
    let late = stale.record_running("job", "session", "shell", "late", None);
    assert_eq!(late, old);
    stale.complete("job", late.generation, JobStatus::Error, None);
    let replay = stale.record_running("job", "session", "shell", "replay", None);
    assert_eq!(replay, current);
    stale.complete("job", replay.generation, JobStatus::Cancelled, None);
    let refreshed = time::timeout(bound, stale.durable_snapshot(JobFilter::default())).await??;
    assert_eq!(refreshed, first);
    stale.shutdown().await?;
    jobs.shutdown().await?;

    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare("SELECT generation, status, title FROM job WHERE id = 'job'")
        .await?;
    let row = stmt.query_row(()).await?;
    assert_eq!(row.get::<i64>(0)?, current.generation);
    assert_eq!(row.get::<String>(1)?, "completed");
    assert_eq!(row.get::<String>(2)?, "new");
    Ok(())
}
