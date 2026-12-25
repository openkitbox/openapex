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

#[tokio::test]
async fn scheduler_with_running_holds_book_through_finish_and_reschedules_http_every() -> Result<()>
{
    use std::sync::Mutex;

    struct NotifyOnCompleteClock {
        now_ms: i64,
        reads: AtomicUsize,
        complete_entered: Arc<tokio::sync::Notify>,
    }

    impl Clock for NotifyOnCompleteClock {
        fn now_ms(&self) -> i64 {
            if self.reads.fetch_add(1, Ordering::SeqCst) == 1 {
                self.complete_entered.notify_one();
            }
            self.now_ms
        }
    }

    let db = Db::open_in_memory().await?;
    let now = 1_000_000;
    let lease = Lease::acquire(&db, LEASE_NAME, "test", now, 60_000)
        .await?
        .expect("lease free");
    let store = AutomationStore::new(&db);
    let info: Info = serde_json::from_value(json!({
        "id": "aut_http_every",
        "name": "report",
        "projectID": "project",
        "directory": "/",
        "trigger": {"type": "every", "every": "5 minutes"},
        "tz": "UTC",
        "action": {"type": "prompt", "prompt": "report"},
        "status": "active",
        "nextDueAt": now - 1_000,
        "runCount": 0,
        "time": {"created": 1, "updated": 1}
    }))?;
    store.insert(&info).await?;

    let running = Arc::new(RunningBook::default());
    let scheduler =
        scheduler_with_running(&db, lease, SchedulerConfig::default(), Arc::clone(&running));
    let complete_entered = Arc::new(tokio::sync::Notify::new());
    let clock = NotifyOnCompleteClock {
        now_ms: now,
        reads: AtomicUsize::new(0),
        complete_entered: Arc::clone(&complete_entered),
    };

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (proceed_tx, proceed_rx) = tokio::sync::oneshot::channel();
    let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
    let proceed_rx = Arc::new(Mutex::new(Some(proceed_rx)));
    let running_in_handler = Arc::clone(&running);

    let tick_fut = scheduler.tick(&clock, move |_| {
        assert!(running_in_handler.contains("aut_http_every"));
        assert!(running_in_handler.try_begin("aut_http_every").is_none());
        let entered = entered_tx
            .lock()
            .expect("entered sender")
            .take()
            .expect("single call");
        let proceed = proceed_rx
            .lock()
            .expect("proceed receiver")
            .take()
            .expect("single call");
        async move {
            let _ = entered.send(());
            let _ = proceed.await;
            Ok(RunResult::success(Some("ok".to_owned())))
        }
    });

    let observer_fut = async {
        entered_rx.await.expect("handler entered");
        let tx = db.begin().await?;
        proceed_tx.send(()).expect("release handler");
        complete_entered.notified().await;
        tokio::task::yield_now().await;
        assert!(
            running.try_begin("aut_http_every").is_none(),
            "RunningBook must remain held during finish settlement"
        );
        tx.rollback().await?;
        Ok::<(), anyhow::Error>(())
    };

    let (tick_result, observer_result) = tokio::join!(tick_fut, observer_fut);
    observer_result?;
    let report = tick_result?;
    assert_eq!(report.fired, 1);
    assert!(!running.contains("aut_http_every"));
    let row = store.get("aut_http_every").await?.expect("row");
    assert_eq!(row.last_outcome, Some(Outcome::Fired));
    assert_eq!(row.next_due_at, Some(now + 300_000));
    Ok(())
}
