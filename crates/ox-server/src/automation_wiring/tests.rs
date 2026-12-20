use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

#[tokio::test]
async fn scheduler_pre_claim_guard_skips_ids_held_by_manual_run() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let now = now_millis();
    let lease = Lease::acquire(&db, LEASE_NAME, "test", now, 60_000)
        .await?
        .expect("lease free");
    let store = AutomationStore::new(&db);
    let due = now - 1_000;
    let info: Info = serde_json::from_value(json!({
        "id": "aut_1",
        "name": "report",
        "projectID": "project",
        "directory": "/",
        "trigger": {"type": "every", "every": "30m"},
        "tz": "UTC",
        "action": {"type": "prompt", "prompt": "report"},
        "status": "active",
        "nextDueAt": due,
        "runCount": 0,
        "time": {"created": 1, "updated": 1}
    }))?;
    store.insert(&info).await?;
    let running = Arc::new(RunningBook::default());
    let _guard = running.try_begin("aut_1").expect("running guard");
    let scheduler =
        scheduler_with_running(&db, lease, SchedulerConfig::default(), Arc::clone(&running));
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let report = scheduler
        .tick(&SystemClock, move |_| {
            let seen = Arc::clone(&seen);
            async move {
                seen.fetch_add(1, Ordering::Relaxed);
                Ok(RunResult::success(Some("ok".to_owned())))
            }
        })
        .await?;
    assert_eq!(
        report.already_running, 1,
        "a held automation id must skip claiming"
    );
    assert_eq!(report.fired, 0, "held automation must not fire");
    assert_eq!(
        calls.load(Ordering::Relaxed),
        0,
        "handler must not see a held automation"
    );
    let row = store.get("aut_1").await?.expect("row");
    assert_eq!(row.run_count, 0, "guard must skip before claiming");
    assert_eq!(row.next_due_at, Some(due), "schedule must stay intact");
    let manual = store
        .claim_manual("aut_1", now, 0)
        .await?
        .expect("manual claim keeps its ticket");
    assert_eq!(
        manual.run_count, 1,
        "manual claim must advance the untouched run count"
    );
    Ok(())
}
