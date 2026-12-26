use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use ox_automation::decision::{LATE_AFTER_MS, MISSED_AFTER_MS, RETRY_BASE_MS};
use ox_automation::lease::Lease;
use ox_automation::running::RunningBook;
use ox_automation::scheduler::{ClaimedRun, Clock, RunResult, Scheduler};
use ox_automation::store::AutomationStore;
use ox_automation::types::{Info, Outcome, Status, Trigger};
use ox_db::Db;
use serde_json::json;

struct ManualClock(AtomicI64);

impl ManualClock {
    fn new(ms: i64) -> Self {
        Self(AtomicI64::new(ms))
    }

    fn set(&self, ms: i64) {
        self.0.store(ms, Ordering::Relaxed);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::Relaxed)
    }
}

fn info(
    id: &str,
    trigger: Trigger,
    next_due_at: Option<i64>,
    expires_at: Option<i64>,
) -> Result<Info> {
    Ok(serde_json::from_value(json!({
        "id": id, "name": "report", "projectID": "project", "directory": "/",
        "trigger": trigger, "tz": "UTC",
        "action": {"type": "shell", "command": "echo ok"},
        "status": "active", "nextDueAt": next_due_at, "expiresAt": expires_at,
        "runCount": 0, "time": {"created": 1, "updated": 1}
    }))?)
}

fn every() -> Trigger {
    Trigger::Every {
        every: "30m".to_owned(),
        tz: None,
    }
}

fn at() -> Trigger {
    Trigger::At {
        at: "2026-12-20T00:00".to_owned(),
        tz: None,
    }
}

async fn raw_int(db: &Db, column: &str, id: &str) -> Result<Option<i64>> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare(&format!("SELECT {column} FROM automation WHERE id = ?1"))
        .await?;
    let mut rows = stmt.query([id]).await?;
    let Some(row) = rows.next().await? else {
        return Ok(None);
    };
    Ok(row.get(0)?)
}

#[tokio::test]
async fn tick_skips_a_malformed_grant_and_dispatches_other_due_rows() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let now = 1_000_000;
    let lease = Lease::acquire(&db, "automation", "scheduler", now, 100_000)
        .await?
        .expect("lease free");
    let scheduler = Scheduler::new(&db, AutomationStore::new(&db), lease);
    let store = AutomationStore::new(&db);
    let due = Some(now - 1_000);
    store.insert(&info("bad", every(), due, None)?).await?;
    store.insert(&info("good", every(), due, None)?).await?;
    db.acquire_write()
        .await?
        .execute(
            "UPDATE automation SET unattended_grant = '{\"version\":999}' WHERE id = 'bad'",
            (),
        )
        .await?;

    assert!(store.get("bad").await.is_err(), "fixture must be malformed");
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let report = scheduler
        .tick(&ManualClock::new(now), move |run| {
            assert_eq!(run.id, "good", "invalid rows must never dispatch");
            seen.fetch_add(1, Ordering::Relaxed);
            async { Ok(RunResult::success(Some("ok".to_owned()))) }
        })
        .await?;

    assert_eq!(report.invalid, 1);
    assert_eq!(report.fired, 1);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(store.get("good").await?.expect("good row").run_count, 1);
    Ok(())
}

#[tokio::test]
async fn tick_dispatches_a_due_slot_near_expiry_and_lease_end() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let lease = Lease::acquire(&db, "automation", "scheduler", 0, 1_000)
        .await?
        .expect("lease free");
    let scheduler = Scheduler::new(&db, AutomationStore::new(&db), lease);
    let clock = ManualClock::new(999);
    let now = clock.now_ms();
    let store = AutomationStore::new(&db);
    store
        .insert(&info("a", every(), Some(now - 5_000), Some(500))?)
        .await?;
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let report = scheduler
        .tick(&clock, move |_| {
            seen.fetch_add(1, Ordering::Relaxed);
            async { Ok(RunResult::success(Some("ok".to_owned()))) }
        })
        .await?;
    assert!(report.lease_held, "lease still valid at 999 of 1000");
    assert_eq!(report.fired, 1);
    assert_eq!(report.expired, 0);
    assert_eq!(report.cancelled, 0);
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    let row = store.get("a").await?.expect("row");
    assert_eq!(row.status, Status::Done);
    assert_eq!(row.last_outcome, Some(Outcome::Fired));
    assert_eq!(row.last_output.as_deref(), Some("ok"));
    assert_eq!(row.run_count, 1);
    assert_eq!(
        row.next_due_at, None,
        "the next slot is past expiry so the repeating run finishes"
    );
    assert_eq!(raw_int(&db, "failures", "a").await?, Some(0));
    Ok(())
}

#[tokio::test]
async fn tick_persists_late_for_a_successful_late_slot() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let now = 100_000;
    let lease = Lease::acquire(&db, "automation", "scheduler", now, 1_000)
        .await?
        .expect("lease free");
    let scheduler = Scheduler::new(&db, AutomationStore::new(&db), lease);
    let store = AutomationStore::new(&db);
    store
        .insert(&info("late", every(), Some(now - LATE_AFTER_MS), None)?)
        .await?;

    let clock = ManualClock::new(now);
    let report = scheduler
        .tick_claimed(&clock, |run| {
            assert!(run.late, "late marker must reach the handler");
            async { Ok(RunResult::success(Some("ok".to_owned()))) }
        })
        .await?;
    assert_eq!(report.fired, 1);
    assert_eq!(
        store.get("late").await?.expect("row").last_outcome,
        Some(Outcome::Late)
    );
    Ok(())
}

#[tokio::test]
async fn tick_keeps_failed_late_slot_failed() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let now = 100_000;
    let lease = Lease::acquire(&db, "automation", "scheduler", now, 1_000)
        .await?
        .expect("lease free");
    let scheduler = Scheduler::new(&db, AutomationStore::new(&db), lease);
    let store = AutomationStore::new(&db);
    store
        .insert(&info(
            "late-failed",
            every(),
            Some(now - LATE_AFTER_MS),
            None,
        )?)
        .await?;

    let clock = ManualClock::new(now);
    scheduler
        .tick(&clock, |_| async {
            Ok(RunResult::failed(Some("boom".to_owned())))
        })
        .await?;

    assert_eq!(
        store.get("late-failed").await?.expect("row").last_outcome,
        Some(Outcome::Failed)
    );
    Ok(())
}

#[tokio::test]
async fn manual_completion_never_marks_a_late_run() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let now = 100_000;
    let lease = Lease::acquire(&db, "automation", "scheduler", now, 1_000)
        .await?
        .expect("lease free");
    let scheduler = Scheduler::new(&db, AutomationStore::new(&db), lease);
    let store = AutomationStore::new(&db);
    store
        .insert(&info("manual", every(), Some(now - LATE_AFTER_MS), None)?)
        .await?;
    let info = store.get("manual").await?.expect("manual row");
    let run = store
        .claim_manual("manual", now, info.run_count)
        .await?
        .expect("manual claim");

    scheduler
        .complete(
            &ManualClock::new(now),
            &ClaimedRun {
                info: run,
                late: false,
                fence: None,
            },
            RunResult::success(None),
        )
        .await?;

    assert_eq!(
        store.get("manual").await?.expect("row").last_outcome,
        Some(Outcome::Fired)
    );
    Ok(())
}

#[tokio::test]
async fn tick_expires_a_timer_only_after_its_slot_is_late() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let lease = Lease::acquire(&db, "automation", "scheduler", 1_000_000, 100_000)
        .await?
        .expect("lease free");
    let scheduler = Scheduler::new(&db, AutomationStore::new(&db), lease);
    let clock = ManualClock::new(1_010_000);
    let now = clock.now_ms();
    let store = AutomationStore::new(&db);
    store
        .insert(&info(
            "a",
            every(),
            Some(now - LATE_AFTER_MS),
            Some(now - 1),
        )?)
        .await?;
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let report = scheduler
        .tick(&clock, move |_| {
            seen.fetch_add(1, Ordering::Relaxed);
            async { Ok(RunResult::success(None)) }
        })
        .await?;
    assert_eq!(report.expired, 1);
    assert_eq!(report.fired, 0);
    assert_eq!(calls.load(Ordering::Relaxed), 0, "expired slot never runs");
    let row = store.get("a").await?.expect("row");
    assert_eq!(row.status, Status::Done);
    assert_eq!(row.last_outcome, Some(Outcome::Expired));
    assert_eq!(row.next_due_at, None);
    assert_eq!(row.run_count, 0);
    assert_eq!(raw_int(&db, "failures", "a").await?, Some(0));
    Ok(())
}

#[tokio::test]
async fn tick_records_missed_slots_as_diagnostics() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let lease = Lease::acquire(&db, "automation", "scheduler", 1_000_000, 100_000)
        .await?
        .expect("lease free");
    let scheduler = Scheduler::new(&db, AutomationStore::new(&db), lease);
    let clock = ManualClock::new(1_000_000);
    let now = clock.now_ms();
    let due = Some(now - MISSED_AFTER_MS - 1);
    let store = AutomationStore::new(&db);
    store.insert(&info("repeat", every(), due, None)?).await?;
    store.insert(&info("at", at(), due, None)?).await?;
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let report = scheduler
        .tick(&clock, move |_| {
            seen.fetch_add(1, Ordering::Relaxed);
            async { Ok(RunResult::success(None)) }
        })
        .await?;
    assert_eq!(report.missed, 2);
    assert_eq!(report.fired, 0);
    assert_eq!(calls.load(Ordering::Relaxed), 0);

    let repeat = store.get("repeat").await?.expect("row");
    assert_eq!(repeat.status, Status::Active);
    assert_eq!(repeat.last_outcome, Some(Outcome::Skipped));
    assert_eq!(repeat.next_due_at, Some(now + 1_800_000));
    assert_eq!(raw_int(&db, "failures", "repeat").await?, Some(0));
    assert_eq!(raw_int(&db, "retry_at", "repeat").await?, None);

    let one_shot = store.get("at").await?.expect("row");
    assert_eq!(one_shot.status, Status::Done);
    assert_eq!(one_shot.last_outcome, Some(Outcome::Skipped));
    assert_eq!(one_shot.next_due_at, None);
    assert_eq!(raw_int(&db, "failures", "at").await?, Some(0));
    Ok(())
}

#[tokio::test]
async fn tick_cancelled_run_is_a_skipped_diagnostic_without_failure_or_retry() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let lease = Lease::acquire(&db, "automation", "scheduler", 1_000_000, 100_000)
        .await?
        .expect("lease free");
    let scheduler = Scheduler::new(&db, AutomationStore::new(&db), lease);
    let clock = ManualClock::new(1_000_000);
    let now = clock.now_ms();
    let due = now - 1_000;
    let store = AutomationStore::new(&db);
    store.insert(&info("a", every(), Some(due), None)?).await?;
    let report = scheduler
        .tick(&clock, |_| async {
            Ok(RunResult::cancelled(Some("shutdown".to_owned())))
        })
        .await?;
    assert_eq!(report.cancelled, 1);
    assert_eq!(report.fired, 0);
    let row = store.get("a").await?.expect("row");
    assert_eq!(row.status, Status::Active);
    assert_eq!(row.last_outcome, Some(Outcome::Skipped));
    assert_eq!(row.last_output.as_deref(), Some("shutdown"));
    assert_eq!(row.next_due_at, Some(due));
    assert_eq!(row.run_count, 1);
    assert_eq!(raw_int(&db, "failures", "a").await?, Some(0));
    assert_eq!(raw_int(&db, "retry_at", "a").await?, None);
    Ok(())
}

#[tokio::test]
async fn tick_completes_at_runs_and_terminal_results_atomically() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let lease = Lease::acquire(&db, "automation", "scheduler", 1_000_000, 100_000)
        .await?
        .expect("lease free");
    let scheduler = Scheduler::new(&db, AutomationStore::new(&db), lease);
    let clock = ManualClock::new(1_000_000);
    let now = clock.now_ms();
    let due = Some(now - 100);
    let store = AutomationStore::new(&db);
    store.insert(&info("fail-at", at(), due, None)?).await?;
    store.insert(&info("ok-at", at(), due, None)?).await?;
    store.insert(&info("terminal", every(), due, None)?).await?;
    let report = scheduler
        .tick(&clock, |run| {
            let id = run.id.clone();
            async move {
                match id.as_str() {
                    "fail-at" => Ok(RunResult::failed(Some("boom".to_owned()))),
                    "ok-at" => Ok(RunResult::success(Some("ok".to_owned()))),
                    "terminal" => {
                        let mut result = RunResult::success(Some("done".to_owned()));
                        result.terminal = true;
                        Ok(result)
                    }
                    other => anyhow::bail!("unexpected run {other}"),
                }
            }
        })
        .await?;
    assert_eq!(report.fired, 3);
    assert_eq!(report.stale_finish, 0);

    let failed = store.get("fail-at").await?.expect("row");
    assert_eq!(failed.status, Status::Done);
    assert_eq!(failed.last_outcome, Some(Outcome::Failed));
    assert_eq!(failed.next_due_at, None);
    assert_eq!(failed.run_count, 1);
    assert_eq!(raw_int(&db, "failures", "fail-at").await?, Some(1));
    assert_eq!(raw_int(&db, "retry_at", "fail-at").await?, None);

    let succeeded = store.get("ok-at").await?.expect("row");
    assert_eq!(succeeded.status, Status::Done);
    assert_eq!(succeeded.last_outcome, Some(Outcome::Fired));
    assert_eq!(succeeded.next_due_at, None);
    assert_eq!(raw_int(&db, "failures", "ok-at").await?, Some(0));

    let terminal = store.get("terminal").await?.expect("row");
    assert_eq!(terminal.status, Status::Done);
    assert_eq!(terminal.last_outcome, Some(Outcome::Fired));
    assert_eq!(terminal.next_due_at, None);
    Ok(())
}

#[tokio::test]
async fn failed_repeating_runs_back_off_then_stop_at_max_attempts() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let lease = Lease::acquire(&db, "automation", "scheduler", 0, 10_000_000)
        .await?
        .expect("lease free");
    let scheduler = Scheduler::new(&db, AutomationStore::new(&db), lease);
    let start = 1_000_000;
    let clock = ManualClock::new(start);
    let store = AutomationStore::new(&db);
    store
        .insert(&info("a", every(), Some(start - 1_000), None)?)
        .await?;
    let results = Arc::new(Mutex::new(vec![
        RunResult::failed(Some("one".to_owned())),
        RunResult::failed(Some("two".to_owned())),
        RunResult::failed(Some("three".to_owned())),
    ]));
    let calls = Arc::new(AtomicUsize::new(0));
    let queue = Arc::clone(&results);
    let seen = Arc::clone(&calls);
    let handler = move |_: &Info| {
        seen.fetch_add(1, Ordering::Relaxed);
        let result = queue.lock().expect("results queue").remove(0);
        async move { Ok(result) }
    };

    assert_eq!(scheduler.tick(&clock, &handler).await?.fired, 1);
    let first = store.get("a").await?.expect("row");
    assert_eq!(first.status, Status::Active);
    assert_eq!(first.last_outcome, Some(Outcome::Failed));
    assert_eq!(first.next_due_at, Some(start - 1_000));
    assert_eq!(raw_int(&db, "failures", "a").await?, Some(1));
    assert_eq!(
        raw_int(&db, "retry_at", "a").await?,
        Some(start + RETRY_BASE_MS)
    );

    let skipped = scheduler.tick(&clock, &handler).await?;
    assert_eq!(skipped.fired, 0);
    assert_eq!(calls.load(Ordering::Relaxed), 1, "retry not due yet");

    clock.set(start + RETRY_BASE_MS);
    assert_eq!(scheduler.tick(&clock, &handler).await?.fired, 1);
    assert_eq!(raw_int(&db, "failures", "a").await?, Some(2));
    assert_eq!(
        raw_int(&db, "retry_at", "a").await?,
        Some(start + RETRY_BASE_MS + 2 * RETRY_BASE_MS)
    );

    clock.set(start + 3 * RETRY_BASE_MS);
    assert_eq!(scheduler.tick(&clock, &handler).await?.fired, 1);
    let done = store.get("a").await?.expect("row");
    assert_eq!(done.status, Status::Done);
    assert_eq!(done.last_outcome, Some(Outcome::Failed));
    assert_eq!(done.next_due_at, None);
    assert_eq!(raw_int(&db, "failures", "a").await?, Some(3));
    assert_eq!(raw_int(&db, "retry_at", "a").await?, None);
    assert_eq!(calls.load(Ordering::Relaxed), 3);
    Ok(())
}

#[tokio::test]
async fn complete_rejects_a_stale_ticket_without_writing() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let lease = Lease::acquire(&db, "automation", "scheduler", 1_000_000, 10_000)
        .await?
        .expect("lease free");
    let scheduler = Scheduler::new(&db, AutomationStore::new(&db), lease);
    let clock = ManualClock::new(1_000_000);
    let now = clock.now_ms();
    let store = AutomationStore::new(&db);
    store.insert(&info("a", every(), Some(50), None)?).await?;
    assert!(store.claim_manual("a", now, 0).await?.is_some());
    let old = store.get("a").await?.expect("first claim");
    assert!(store.claim_manual("a", now + 1, 1).await?.is_some());
    let stale = ClaimedRun {
        info: old,
        late: false,
        fence: None,
    };
    assert!(
        !scheduler
            .complete(&clock, &stale, RunResult::success(Some("old".to_owned())))
            .await?
    );
    let row = store.get("a").await?.expect("row");
    assert_eq!(row.run_count, 2);
    assert_eq!(row.status, Status::Active);
    assert_eq!(row.last_outcome, None);
    assert_eq!(row.last_output, None);
    assert_eq!(raw_int(&db, "failures", "a").await?, Some(0));
    Ok(())
}

#[tokio::test]
async fn expired_lease_blocks_tick_and_completion() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let lease = Lease::acquire(&db, "automation", "scheduler", 1_000_000, 100)
        .await?
        .expect("lease free");
    let scheduler = Scheduler::new(&db, AutomationStore::new(&db), lease);
    let clock = ManualClock::new(1_000_200);
    let store = AutomationStore::new(&db);
    store.insert(&info("a", every(), Some(50), None)?).await?;
    assert!(store.claim_manual("a", 1_000_000, 0).await?.is_some());
    let claimed = store.get("a").await?.expect("claimed");

    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let report = scheduler
        .tick(&clock, move |_| {
            seen.fetch_add(1, Ordering::Relaxed);
            async { Ok(RunResult::success(None)) }
        })
        .await?;
    assert!(!report.lease_held);
    assert_eq!(report.fired, 0);
    assert_eq!(calls.load(Ordering::Relaxed), 0);

    let run = ClaimedRun {
        info: claimed,
        late: false,
        fence: None,
    };
    assert!(
        !scheduler
            .complete(&clock, &run, RunResult::success(Some("late".to_owned())))
            .await?
    );
    let row = store.get("a").await?.expect("row");
    assert_eq!(row.last_outcome, None);
    assert_eq!(row.last_output, None);
    assert_eq!(row.run_count, 1);
    Ok(())
}

#[tokio::test]
async fn tick_skips_held_ids_before_claim_and_claims_after_release() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let lease = Lease::acquire(&db, "automation", "scheduler", 1_000_000, 100_000)
        .await?
        .expect("lease free");
    let held = Arc::new(AtomicBool::new(true));
    let checked = Arc::new(AtomicUsize::new(0));
    let guard_held = Arc::clone(&held);
    let guard_checked = Arc::clone(&checked);
    let scheduler = Scheduler::new(&db, AutomationStore::new(&db), lease).with_claim_guard(
        Arc::new(move |id| {
            assert_eq!(id, "a", "guard should receive the due automation id");
            guard_checked.fetch_add(1, Ordering::Relaxed);
            !guard_held.load(Ordering::Relaxed)
        }),
    );
    let clock = ManualClock::new(1_000_000);
    let now = clock.now_ms();
    let due = now - 1_000;
    let store = AutomationStore::new(&db);
    store.insert(&info("a", every(), Some(due), None)?).await?;

    let calls = Arc::new(AtomicUsize::new(0));
    let handler_calls = Arc::clone(&calls);
    let run = move |_: &Info| {
        let seen = Arc::clone(&handler_calls);
        async move {
            seen.fetch_add(1, Ordering::Relaxed);
            Ok(RunResult::success(Some("ok".to_owned())))
        }
    };

    let skipped = scheduler.tick(&clock, &run).await?;
    assert_eq!(skipped.already_running, 1);
    assert_eq!(skipped.fired, 0);
    assert_eq!(skipped.not_claimed, 0);
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    assert_eq!(checked.load(Ordering::Relaxed), 1);
    let held_row = store.get("a").await?.expect("row");
    assert_eq!(held_row.run_count, 0);
    assert_eq!(held_row.status, Status::Active);
    assert_eq!(held_row.next_due_at, Some(due));
    assert_eq!(held_row.last_outcome, None);

    held.store(false, Ordering::Relaxed);
    let released = scheduler.tick(&clock, &run).await?;
    assert_eq!(released.already_running, 0);
    assert_eq!(released.fired, 1);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(checked.load(Ordering::Relaxed), 2);
    let claimed = store.get("a").await?.expect("row");
    assert_eq!(claimed.run_count, 1);
    assert_eq!(claimed.last_outcome, Some(Outcome::Fired));
    assert_eq!(claimed.next_due_at, Some(now + 1_800_000));
    Ok(())
}

#[tokio::test]
async fn successful_repeating_run_finishes_when_next_slot_is_past_expiry() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let lease = Lease::acquire(&db, "automation", "scheduler", 0, 10_000_000)
        .await?
        .expect("lease free");
    let scheduler = Scheduler::new(&db, AutomationStore::new(&db), lease);
    let clock = ManualClock::new(3_600_000);
    let now = clock.now_ms();
    let store = AutomationStore::new(&db);
    let hourly = || Trigger::Every {
        every: "1h".to_owned(),
        tz: None,
    };
    store
        .insert(&info("past", hourly(), Some(now), Some(now + 1_800_000))?)
        .await?;
    store
        .insert(&info(
            "boundary",
            hourly(),
            Some(now),
            Some(now + 3_600_000),
        )?)
        .await?;
    store
        .insert(&info("later", hourly(), Some(now), Some(now + 7_200_000))?)
        .await?;

    let report = scheduler
        .tick(&clock, |_| async {
            Ok(RunResult::success(Some("ok".to_owned())))
        })
        .await?;
    assert_eq!(report.fired, 3);

    let past = store.get("past").await?.expect("row");
    assert_eq!(past.status, Status::Done);
    assert_eq!(past.next_due_at, None);
    assert_eq!(past.last_outcome, Some(Outcome::Fired));
    assert_eq!(past.run_count, 1);
    assert_eq!(raw_int(&db, "failures", "past").await?, Some(0));
    assert_eq!(raw_int(&db, "retry_at", "past").await?, None);

    let boundary = store.get("boundary").await?.expect("row");
    assert_eq!(boundary.status, Status::Active);
    assert_eq!(boundary.next_due_at, Some(now + 3_600_000));
    assert_eq!(boundary.last_outcome, Some(Outcome::Fired));

    let later = store.get("later").await?.expect("row");
    assert_eq!(later.status, Status::Active);
    assert_eq!(later.next_due_at, Some(now + 3_600_000));
    assert_eq!(later.last_outcome, Some(Outcome::Fired));
    Ok(())
}

#[tokio::test]
async fn tick_guard_skips_expired_and_missed_rows_before_finishing() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let lease = Lease::acquire(&db, "automation", "scheduler", 1_000_000, 100_000)
        .await?
        .expect("lease free");
    let held = Arc::new(AtomicBool::new(true));
    let guard_held = Arc::clone(&held);
    let scheduler = Scheduler::new(&db, AutomationStore::new(&db), lease)
        .with_claim_guard(Arc::new(move |_| !guard_held.load(Ordering::Relaxed)));
    let clock = ManualClock::new(1_000_000);
    let now = clock.now_ms();
    let expired_due = now - LATE_AFTER_MS;
    let missed_due = now - MISSED_AFTER_MS - 1;
    let store = AutomationStore::new(&db);
    store
        .insert(&info("expired", every(), Some(expired_due), Some(now - 1))?)
        .await?;
    store
        .insert(&info("missed", every(), Some(missed_due), None)?)
        .await?;

    let calls = Arc::new(AtomicUsize::new(0));
    let handler_calls = Arc::clone(&calls);
    let run = move |_: &Info| {
        let seen = Arc::clone(&handler_calls);
        async move {
            seen.fetch_add(1, Ordering::Relaxed);
            Ok(RunResult::success(None))
        }
    };

    let skipped = scheduler.tick(&clock, &run).await?;
    assert_eq!(skipped.already_running, 2);
    assert_eq!(skipped.expired, 0);
    assert_eq!(skipped.missed, 0);
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    let expired = store.get("expired").await?.expect("row");
    assert_eq!(expired.status, Status::Active);
    assert_eq!(expired.last_outcome, None);
    assert_eq!(expired.next_due_at, Some(expired_due));
    assert_eq!(expired.run_count, 0);
    let missed = store.get("missed").await?.expect("row");
    assert_eq!(missed.status, Status::Active);
    assert_eq!(missed.last_outcome, None);
    assert_eq!(missed.next_due_at, Some(missed_due));
    assert_eq!(missed.run_count, 0);

    held.store(false, Ordering::Relaxed);
    let released = scheduler.tick(&clock, &run).await?;
    assert_eq!(released.already_running, 0);
    assert_eq!(released.expired, 1);
    assert_eq!(released.missed, 1);
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    let expired = store.get("expired").await?.expect("row");
    assert_eq!(expired.status, Status::Done);
    assert_eq!(expired.last_outcome, Some(Outcome::Expired));
    assert_eq!(expired.next_due_at, None);
    let missed = store.get("missed").await?.expect("row");
    assert_eq!(missed.status, Status::Active);
    assert_eq!(missed.last_outcome, Some(Outcome::Skipped));
    assert_eq!(missed.next_due_at, Some(now + 1_800_000));
    assert_eq!(raw_int(&db, "failures", "missed").await?, Some(0));
    Ok(())
}

#[tokio::test]
async fn tick_reschedules_http_formatted_every_on_complete_and_missed() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let lease = Lease::acquire(&db, "automation", "scheduler", 1_000_000, 100_000)
        .await?
        .expect("lease free");
    let scheduler = Scheduler::new(&db, AutomationStore::new(&db), lease);
    let clock = ManualClock::new(1_000_000);
    let now = clock.now_ms();
    let store = AutomationStore::new(&db);
    let five_minutes = || Trigger::Every {
        every: "5 minutes".to_owned(),
        tz: None,
    };
    store
        .insert(&info("fire", five_minutes(), Some(now - 1_000), None)?)
        .await?;
    store
        .insert(&info(
            "missed",
            five_minutes(),
            Some(now - MISSED_AFTER_MS - 1),
            None,
        )?)
        .await?;

    let report = scheduler
        .tick(&clock, |_| async {
            Ok(RunResult::success(Some("ok".to_owned())))
        })
        .await?;
    assert_eq!(report.fired, 1);
    assert_eq!(report.missed, 1);

    let fired = store.get("fire").await?.expect("fired row");
    assert_eq!(fired.status, Status::Active);
    assert_eq!(fired.last_outcome, Some(Outcome::Fired));
    assert_eq!(fired.next_due_at, Some(now + 300_000));

    let missed = store.get("missed").await?.expect("missed row");
    assert_eq!(missed.status, Status::Active);
    assert_eq!(missed.last_outcome, Some(Outcome::Skipped));
    assert_eq!(missed.next_due_at, Some(now + 300_000));
    Ok(())
}

#[tokio::test]
async fn tick_with_running_book_holds_guard_from_pre_claim_through_finish() -> Result<()> {
    struct NotifyOnCompleteClock {
        now_ms: i64,
        reads: AtomicUsize,
        complete_entered: Arc<tokio::sync::Notify>,
    }

    impl Clock for NotifyOnCompleteClock {
        fn now_ms(&self) -> i64 {
            // Read #1 is at tick entry; read #2 is at `complete` entry after
            // the handler future has returned.
            if self.reads.fetch_add(1, Ordering::SeqCst) == 1 {
                self.complete_entered.notify_one();
            }
            self.now_ms
        }
    }

    let db = Db::open_in_memory().await?;
    let now = 1_000_000;
    let lease = Lease::acquire(&db, "automation", "scheduler", now, 100_000)
        .await?
        .expect("lease free");
    let running = Arc::new(RunningBook::new());
    let scheduler = Scheduler::new(&db, AutomationStore::new(&db), lease)
        .with_running_book(Arc::clone(&running));
    let store = AutomationStore::new(&db);
    let trigger = Trigger::Every {
        every: "5 minutes".to_owned(),
        tz: None,
    };
    store
        .insert(&info("a", trigger, Some(now - 1_000), None)?)
        .await?;

    let complete_entered = Arc::new(tokio::sync::Notify::new());
    let clock = NotifyOnCompleteClock {
        now_ms: now,
        reads: AtomicUsize::new(0),
        complete_entered: Arc::clone(&complete_entered),
    };

    let (handler_entered_tx, handler_entered_rx) = tokio::sync::oneshot::channel();
    let (handler_proceed_tx, handler_proceed_rx) = tokio::sync::oneshot::channel();
    let handler_entered_tx = Arc::new(Mutex::new(Some(handler_entered_tx)));
    let handler_proceed_rx = Arc::new(Mutex::new(Some(handler_proceed_rx)));
    let running_in_handler = Arc::clone(&running);

    let tick_fut = scheduler.tick(&clock, move |claimed| {
        assert_eq!(claimed.id, "a");
        assert_eq!(claimed.run_count, 1, "row must be claimed before handler");
        assert!(
            running_in_handler.contains("a"),
            "RunningBook must already hold id before handler runs"
        );
        assert!(
            running_in_handler.try_begin("a").is_none(),
            "concurrent try_begin must fail while handler runs"
        );
        let entered = handler_entered_tx
            .lock()
            .expect("entered sender")
            .take()
            .expect("single handler call");
        let proceed = handler_proceed_rx
            .lock()
            .expect("proceed receiver")
            .take()
            .expect("single handler call");
        async move {
            let _ = entered.send(());
            let _ = proceed.await;
            Ok(RunResult::success(Some("ok".to_owned())))
        }
    });

    let observer_fut = async {
        handler_entered_rx.await.expect("handler entered");
        // Block `store.finish`'s write transaction so the scheduler stays
        // inside `complete` after the handler has returned.
        let tx = db.begin().await?;
        handler_proceed_tx.send(()).expect("release handler");
        complete_entered.notified().await;
        tokio::task::yield_now().await;
        assert!(
            running.contains("a"),
            "RunningBook must stay held during complete/finish window"
        );
        assert!(
            running.try_begin("a").is_none(),
            "concurrent try_begin must be blocked until finish completes"
        );
        assert_eq!(
            store.get("a").await?.expect("row").last_outcome,
            None,
            "finish must still be waiting on the write lock"
        );
        tx.rollback().await?;
        Ok::<(), anyhow::Error>(())
    };

    let (tick_result, observer_result) = tokio::join!(tick_fut, observer_fut);
    observer_result?;
    let report = tick_result?;
    assert_eq!(report.fired, 1);
    assert!(
        !running.contains("a"),
        "RunningBook must release after finish completes"
    );
    assert!(
        running.try_begin("a").is_some(),
        "id must be claimable again after finish completes"
    );
    let finished = store.get("a").await?.expect("row");
    assert_eq!(finished.last_outcome, Some(Outcome::Fired));
    assert_eq!(finished.next_due_at, Some(now + 300_000));
    Ok(())
}
