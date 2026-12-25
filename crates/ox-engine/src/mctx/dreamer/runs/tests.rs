use anyhow::Result;
use ox_db::Db;

use super::{
    DEFAULT_DREAM_RUN_LIMIT, DreamRunEntry, DreamRunRecord, DreamStateRecord,
    MAX_DREAM_RUN_HISTORY, MAX_DREAM_RUN_LIMIT, MemoryPoolSummary, list_dream_states, recent_runs,
    record_run,
};
use crate::mctx::dreamer::schedule::{settle_failure, settle_skip, settle_success};
use crate::mctx::dreamer::task::{DreamTask, FailureClass, TaskEntry, TaskFailure, TickStatus};
use crate::mctx::memory::MemoryPoolCounts;

fn sample_run(id: &str, started_at: i64) -> DreamRunRecord {
    DreamRunRecord {
        id: id.to_owned(),
        trigger: "scheduled".to_owned(),
        started_at,
        ended_at: Some(started_at + 50),
        status: "completed".to_owned(),
        entries: vec![DreamRunEntry {
            project: "/proj-a".to_owned(),
            task: "curate".to_owned(),
            status: "completed".to_owned(),
            detail: Some("merged 2".to_owned()),
            error_class: None,
        }],
        merged: 2,
        archived: 1,
        purged: 3,
        error: None,
    }
}

#[tokio::test]
async fn record_and_recent_runs_roundtrip_ordering_and_corrupt_entries() -> Result<()> {
    let db = Db::open_in_memory().await?;

    let older = sample_run("run-001", 1_000);
    let tied_a = DreamRunRecord {
        id: "run-002a".to_owned(),
        trigger: "manual".to_owned(),
        started_at: 2_000,
        ended_at: None,
        status: "failed".to_owned(),
        entries: vec![DreamRunEntry {
            project: "/proj-b".to_owned(),
            task: "verify".to_owned(),
            status: "failed".to_owned(),
            detail: Some("timeout".to_owned()),
            error_class: Some("provider_error".to_owned()),
        }],
        merged: 0,
        archived: 0,
        purged: 0,
        error: Some("provider unreachable".to_owned()),
    };
    let tied_b = sample_run("run-002b", 2_000);

    record_run(&db, &older).await?;
    record_run(&db, &tied_a).await?;
    record_run(&db, &tied_b).await?;

    let all = recent_runs(&db, 10).await?;
    assert_eq!(all, vec![tied_b.clone(), tied_a.clone(), older.clone()]);

    let limited = recent_runs(&db, 2).await?;
    assert_eq!(limited, vec![tied_b, tied_a]);

    // Corrupt entries_json in one row must not break loading the rest.
    {
        let conn = db.acquire_write().await?;
        conn.execute(
            "UPDATE mc_dream_run SET entries_json = '{not valid json' WHERE id = 'run-001'",
            (),
        )
        .await?;
    }
    let after_corrupt = recent_runs(&db, 10).await?;
    assert_eq!(after_corrupt.len(), 3);
    assert!(
        after_corrupt[2].entries.is_empty(),
        "corrupt entries_json should fall back to empty vec"
    );
    assert_eq!(after_corrupt[2].id, "run-001");
    Ok(())
}

#[tokio::test]
async fn record_run_prunes_beyond_history_cap_and_clamps_limits() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let total = MAX_DREAM_RUN_HISTORY + 15;

    for idx in 0..total {
        let id = format!("run-{idx:04}");
        let started_at = 10_000 + i64::try_from(idx).expect("idx fits i64");
        let run = DreamRunRecord {
            id,
            trigger: "scheduled".to_owned(),
            started_at,
            ended_at: Some(started_at + 10),
            status: "completed".to_owned(),
            entries: Vec::new(),
            merged: 0,
            archived: 0,
            purged: 0,
            error: None,
        };
        record_run(&db, &run).await?;
    }

    let count: i64 = {
        let conn = db.acquire().await?;
        let mut stmt = conn.prepare("SELECT count(*) FROM mc_dream_run").await?;
        stmt.query_row(()).await?.get(0)?
    };
    assert_eq!(
        usize::try_from(count).expect("non-negative count"),
        MAX_DREAM_RUN_HISTORY,
        "mc_dream_run must retain at most MAX_DREAM_RUN_HISTORY rows"
    );

    let oldest_kept: i64 = {
        let conn = db.acquire().await?;
        let mut stmt = conn
            .prepare("SELECT MIN(started_at) FROM mc_dream_run")
            .await?;
        stmt.query_row(()).await?.get(0)?
    };
    assert_eq!(
        oldest_kept, 10_015,
        "the 15 oldest runs should have been pruned"
    );

    // limit == 0 uses DEFAULT_DREAM_RUN_LIMIT.
    let default_page = recent_runs(&db, 0).await?;
    assert_eq!(default_page.len(), DEFAULT_DREAM_RUN_LIMIT);
    assert_eq!(default_page[0].id, format!("run-{:04}", total - 1));

    // limit > MAX_DREAM_RUN_LIMIT is clamped to MAX_DREAM_RUN_LIMIT.
    let capped_page = recent_runs(&db, MAX_DREAM_RUN_LIMIT + 50).await?;
    assert_eq!(capped_page.len(), MAX_DREAM_RUN_LIMIT);
    assert_eq!(capped_page[0].id, format!("run-{:04}", total - 1));
    assert_eq!(
        capped_page[MAX_DREAM_RUN_LIMIT - 1].id,
        format!("run-{:04}", total - MAX_DREAM_RUN_LIMIT)
    );
    Ok(())
}

#[tokio::test]
async fn list_dream_states_orders_and_filters_by_project() -> Result<()> {
    let db = Db::open_in_memory().await?;

    settle_success(&db, "/proj-b", DreamTask::Verify, 1_000, None, None).await?;
    settle_skip(&db, "/proj-a", DreamTask::Curate, 2_000, Some(3)).await?;
    let failure = TaskFailure::host("expire", &anyhow::anyhow!("disk busy"));
    settle_failure(&db, "/proj-a", DreamTask::Expire, 3_000, &failure).await?;
    settle_failure(&db, "/proj-a", DreamTask::Expire, 3_500, &failure).await?;

    let all = list_dream_states(&db, None).await?;
    assert_eq!(
        all,
        vec![
            DreamStateRecord {
                project: "/proj-a".to_owned(),
                task: "curate".to_owned(),
                last_run_at: None,
                last_attempt_at: 2_000,
                last_status: Some("skipped".to_owned()),
                last_error: None,
                consecutive_failures: 0,
                rotation_cursor: 3,
            },
            DreamStateRecord {
                project: "/proj-a".to_owned(),
                task: "expire".to_owned(),
                last_run_at: None,
                last_attempt_at: 3_500,
                last_status: Some("failed".to_owned()),
                last_error: Some("unknown: expire: disk busy".to_owned()),
                consecutive_failures: 2,
                rotation_cursor: 0,
            },
            DreamStateRecord {
                project: "/proj-b".to_owned(),
                task: "verify".to_owned(),
                last_run_at: Some(1_000),
                last_attempt_at: 1_000,
                last_status: Some("completed".to_owned()),
                last_error: None,
                consecutive_failures: 0,
                rotation_cursor: 0,
            },
        ]
    );

    let only_a = list_dream_states(&db, Some("/proj-a")).await?;
    assert_eq!(only_a.len(), 2);
    assert!(only_a.iter().all(|row| row.project == "/proj-a"));
    assert_eq!(only_a[0].task, "curate");
    assert_eq!(only_a[1].task, "expire");

    let none = list_dream_states(&db, Some("/missing")).await?;
    assert!(none.is_empty());
    Ok(())
}

#[test]
fn dream_run_entry_from_task_entry_covers_all_statuses() {
    let cases = [
        (
            TaskEntry {
                project: "/proj".to_owned(),
                task: DreamTask::Curate,
                status: TickStatus::Completed {
                    detail: "2 merged".to_owned(),
                },
            },
            DreamRunEntry {
                project: "/proj".to_owned(),
                task: "curate".to_owned(),
                status: "completed".to_owned(),
                detail: Some("2 merged".to_owned()),
                error_class: None,
            },
        ),
        (
            TaskEntry {
                project: "/proj".to_owned(),
                task: DreamTask::Expire,
                status: TickStatus::Skipped {
                    detail: "nothing eligible".to_owned(),
                },
            },
            DreamRunEntry {
                project: "/proj".to_owned(),
                task: "expire".to_owned(),
                status: "skipped".to_owned(),
                detail: Some("nothing eligible".to_owned()),
                error_class: None,
            },
        ),
        (
            TaskEntry {
                project: "/proj".to_owned(),
                task: DreamTask::Verify,
                status: TickStatus::Failed {
                    class: FailureClass::ProviderError,
                    message: "503 upstream".to_owned(),
                },
            },
            DreamRunEntry {
                project: "/proj".to_owned(),
                task: "verify".to_owned(),
                status: "failed".to_owned(),
                detail: Some("503 upstream".to_owned()),
                error_class: Some("provider_error".to_owned()),
            },
        ),
        (
            TaskEntry {
                project: "/proj".to_owned(),
                task: DreamTask::Classify,
                status: TickStatus::Busy,
            },
            DreamRunEntry {
                project: "/proj".to_owned(),
                task: "classify".to_owned(),
                status: "busy".to_owned(),
                detail: None,
                error_class: None,
            },
        ),
    ];

    for (input, expected) in cases {
        assert_eq!(DreamRunEntry::from(&input), expected);
    }

    let summary = MemoryPoolSummary::from(MemoryPoolCounts {
        active: 10,
        archived: 4,
        embedded: 7,
        unembedded: 3,
    });
    assert_eq!(
        summary,
        MemoryPoolSummary {
            active: 10,
            archived: 4,
            embedded: 7,
            unembedded: 3,
        }
    );
}
