use std::time::{Duration, Instant};

use super::*;

const INSERT: &str = "INSERT INTO kv VALUES ('probe', 'value', 0, 0)";

async fn count(db: &Db) -> Result<i64> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare("SELECT count(*) FROM kv WHERE key = 'probe'")
        .await?;
    Ok(stmt.query_row(()).await?.get(0)?)
}

async fn automation_column(db: &Db, expected: &str) -> Result<bool> {
    let conn = db.acquire().await?;
    let mut stmt = conn.prepare("PRAGMA table_info(automation)").await?;
    let mut rows = stmt.query(()).await?;
    let mut matches = 0;
    while let Some(row) = rows.next().await? {
        if row.get::<String>(1)? == expected {
            anyhow::ensure!(
                row.get::<String>(2)?.eq_ignore_ascii_case("text"),
                "automation column {expected} should be text"
            );
            matches += 1;
        }
    }
    anyhow::ensure!(
        matches <= 1,
        "automation column {expected} must not be duplicated"
    );
    Ok(matches == 1)
}

// Drive the writer once, without yielding to any spawned cleanup task.
async fn assert_pending(writer: impl Future) {
    tokio::select! {
        biased;
        _ = writer => panic!("writer should have queued"),
        () = std::future::ready(()) => {}
    }
}

// ox-db doesn't enable Tokio timers. Bound waits while letting cleanup run.
async fn bounded<T>(operation: impl Future<Output = Result<T>>) -> Result<T> {
    let start = Instant::now();
    tokio::pin!(operation);
    loop {
        tokio::select! {
            biased;
            result = &mut operation => return result,
            () = tokio::task::yield_now() => {
                anyhow::ensure!(start.elapsed() < Duration::from_secs(2), "database stalled");
            }
        }
    }
}

#[tokio::test]
async fn writers_queue_before_checkout_and_do_not_block_reads() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let tx = db.begin().await?;
    tx.execute(INSERT, ()).await?;
    let mut queued = std::pin::pin!(db.acquire_write());
    assert_pending(&mut queued).await;
    assert_eq!(db.permits.available_permits(), MAX_CONNECTIONS - 1);
    assert_eq!(bounded(count(&db)).await?, 0, "uncommitted insert leaked");
    tx.rollback().await?;

    let writer = bounded(queued).await?;
    assert!(writer.is_autocommit()?, "single writes must autocommit");
    writer.execute(INSERT, ()).await?;
    assert_pending(db.begin()).await;
    assert_eq!(db.permits.available_permits(), MAX_CONNECTIONS - 1);
    assert_eq!(bounded(count(&db)).await?, 1, "insert was not committed");
    drop(writer);
    let next = bounded(db.begin()).await?;
    next.execute("DELETE FROM kv WHERE key = 'probe'", ())
        .await?;
    next.commit().await?;
    assert_eq!(count(&db).await?, 0);
    Ok(())
}

#[tokio::test]
async fn failed_transaction_keeps_gate_and_permit_until_rollback() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let tx = db.begin().await?;
    tx.execute(INSERT, ()).await?;
    assert!(
        tx.execute(INSERT, ()).await.is_err(),
        "duplicate key accepted"
    );
    assert!(!tx.is_autocommit()?, "need an open transaction for cleanup");
    drop(tx);
    // Current-thread runtime: the spawned rollback cannot have run yet.
    assert!(db.write_gate.try_lock().is_err(), "cleanup lost the gate");
    assert_eq!(db.permits.available_permits(), MAX_CONNECTIONS - 1);
    let next = bounded(db.begin()).await?;
    next.execute(INSERT, ()).await?;
    next.commit().await?;
    assert_eq!(db.permits.available_permits(), MAX_CONNECTIONS);
    assert_eq!(count(&db).await?, 1);
    bounded(db.join_cleanup()).await
}

#[tokio::test]
async fn cancelling_checkout_releases_the_gate() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let permits = db.permits.try_acquire_many(MAX_CONNECTIONS as u32)?;
    {
        let mut writer = std::pin::pin!(db.acquire_write());
        assert_pending(&mut writer).await;
        assert!(db.write_gate.try_lock().is_err(), "writer skipped the gate");
    }
    assert!(
        db.write_gate.try_lock().is_ok(),
        "cancelled waiter kept the gate"
    );
    drop(permits);
    bounded(db.acquire_write())
        .await?
        .execute(INSERT, ())
        .await?;
    assert_eq!(count(&db).await?, 1);
    Ok(())
}

#[tokio::test]
async fn cancelled_rollback_discards_the_connection_and_reports_failure() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let tx = db.begin().await?;
    tx.execute(INSERT, ()).await?;
    drop(tx);
    // Abort before the first poll, while the transaction still owns the DB lock.
    db.cleanup
        .lock()
        .expect("cleanup")
        .handles
        .last()
        .expect("rollback task")
        .abort();
    let writer = bounded(db.acquire_write()).await?;
    writer.execute(INSERT, ()).await?;
    drop(writer);
    assert_eq!(db.permits.available_permits(), MAX_CONNECTIONS);
    let failure = bounded(db.join_cleanup())
        .await
        .expect_err("lost cancellation");
    assert!(failure.to_string().contains("cancelled"), "{failure}");
    Ok(())
}

#[test]
fn dropping_without_a_runtime_discards_the_open_connection() -> Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread().build()?;
    let db = rt.block_on(Db::open_in_memory())?;
    let tx = rt.block_on(db.begin())?;
    rt.block_on(tx.execute(INSERT, ()))?;
    let idle = db.idle.try_lock()?.len();
    drop(tx);
    assert_eq!(
        db.idle.try_lock()?.len(),
        idle,
        "pooled an open transaction"
    );
    rt.block_on(async {
        let next = bounded(db.begin()).await?;
        next.execute(INSERT, ()).await?;
        next.commit().await
    })
}

#[tokio::test]
async fn migration_v31_creates_schema_and_backfills_v28_archives() -> Result<()> {
    // Fresh DB reaches V31 with mc_memory.archived_at, mc_dream_run, and automation grants.
    let fresh = Db::open_in_memory().await?;
    assert_eq!(fresh.user_version().await?, 31);
    assert!(fresh.table_exists("mc_dream_run").await?);
    assert!(automation_column(&fresh, "unattended_grant").await?);
    {
        let conn = fresh.acquire().await?;
        let mut stmt = conn
            .prepare("SELECT archived_at FROM mc_memory LIMIT 1")
            .await?;
        assert!(optional(&mut stmt, ()).await?.is_none());
    }
    // Re-running migrate is a no-op.
    fresh.migrate().await?;
    assert_eq!(fresh.user_version().await?, 31);

    // Simulate a V28 database with an active row and an archived row carrying embeddings.
    let dir = std::env::temp_dir().join(format!("ox-db-v29-upgrade-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let _cleanup = EphemeralFile(dir.clone());
    let db_path = dir.join("ox.db");
    let path_str = db_path.to_str().expect("utf-8 temp path");
    {
        let raw = Builder::new_local(path_str)
            .experimental_index_method(true)
            .build()
            .await?;
        let conn = raw.connect()?;
        for &(version, sql) in MIGRATIONS {
            if version > 28 {
                break;
            }
            conn.execute_batch(sql).await?;
            conn.pragma_update("user_version", version).await?;
        }
        let blob: Vec<u8> = vec![1, 2, 3, 4];
        conn.execute(
            "INSERT INTO mc_memory
                 (id, project, content, category, created_at, updated_at, status, embedding, embedding_model)
             VALUES ('1', '/p', 'active fact', 'ARCHITECTURE', 100, 200, 'active', ?1, 'm1')",
            (blob.clone(),),
        )
        .await?;
        conn.execute(
            "INSERT INTO mc_memory
                 (id, project, content, category, created_at, updated_at, status, embedding, embedding_model)
             VALUES ('2', '/p', 'archived fact', 'ARCHITECTURE', 100, 350, 'archived', ?1, 'm1')",
            (blob,),
        )
        .await?;
    }

    let upgraded = Db::open(&db_path).await?;
    assert_eq!(upgraded.user_version().await?, 31);
    assert!(upgraded.table_exists("mc_dream_run").await?);
    assert!(automation_column(&upgraded, "unattended_grant").await?);
    let conn = upgraded.acquire().await?;
    let mut stmt = conn
        .prepare("SELECT archived_at, embedding, embedding_model FROM mc_memory WHERE id = ?1")
        .await?;
    let active = stmt.query_row(["1"]).await?;
    assert_eq!(active.get::<Option<i64>>(0)?, None);
    assert!(active.get::<Option<Vec<u8>>>(1)?.is_some());
    assert_eq!(active.get::<Option<String>>(2)?.as_deref(), Some("m1"));

    let archived = stmt.query_row(["2"]).await?;
    assert_eq!(archived.get::<Option<i64>>(0)?, Some(350));
    assert_eq!(archived.get::<Option<Vec<u8>>>(1)?, None);
    assert_eq!(archived.get::<Option<String>>(2)?, None);
    Ok(())
}

#[tokio::test]
async fn delete_from_mc_memory_updates_fts_index() -> Result<()> {
    let db = Db::open_in_memory().await?;
    {
        let tx = db.begin().await?;
        tx.execute(
            "INSERT INTO mc_memory (id, project, content, category, created_at, updated_at, status)
             VALUES ('1', '/p', 'alpha_purge_token is retired', 'ARCHITECTURE', 10, 10, 'archived')",
            (),
        )
        .await?;
        tx.execute(
            "INSERT INTO mc_memory (id, project, content, category, created_at, updated_at, status)
             VALUES ('2', '/p', 'beta_keep_token stays active', 'ARCHITECTURE', 20, 20, 'active')",
            (),
        )
        .await?;
        tx.commit().await?;
    }

    let search = |query: &'static str| {
        let db = db.clone();
        async move {
            let conn = db.acquire().await?;
            let mut stmt = conn
                .prepare("SELECT id FROM mc_memory WHERE fts_match(content, ?1)")
                .await?;
            let mut rows = stmt.query([query]).await?;
            let mut ids = Vec::new();
            while let Some(row) = rows.next().await? {
                ids.push(row.get::<String>(0)?);
            }
            Ok::<Vec<String>, anyhow::Error>(ids)
        }
    };

    assert_eq!(search("\"alpha_purge_token\"").await?, vec!["1"]);
    assert_eq!(search("\"beta_keep_token\"").await?, vec!["2"]);

    {
        let tx = db.begin().await?;
        tx.execute("DELETE FROM mc_memory WHERE id = ?1", ["1"])
            .await?;
        tx.commit().await?;
    }

    assert!(search("\"alpha_purge_token\"").await?.is_empty());
    assert_eq!(search("\"beta_keep_token\"").await?, vec!["2"]);
    Ok(())
}
