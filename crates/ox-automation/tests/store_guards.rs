use anyhow::Result;
use ox_automation::store::{AutomationStore, Completion, FinishResult};
use ox_automation::types::{Action, Info, Outcome, Status, Trigger};
use ox_db::Db;
use serde_json::{Value, json};

fn info(id: &str) -> Result<Info> {
    Ok(serde_json::from_value(json!({
        "id": id, "name": "report", "projectID": "project", "sessionID": "session",
        "directory": "/work",
        "trigger": {"type": "every", "every": "30m"}, "tz": "UTC",
        "action": {"type": "shell", "command": "echo ok"},
        "status": "active", "nextDueAt": 50, "runCount": 0,
        "lastRunAt": 100, "lastOutcome": "failed", "lastOutput": "old",
        "timeout": "10 minutes", "state": {"v": 1},
        "time": {"created": 1, "updated": 1}
    }))?)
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

async fn raw_text(db: &Db, column: &str, id: &str) -> Result<Option<String>> {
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
async fn save_preserves_identity_history_and_allows_done_with_timeout_state_clear() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let store = AutomationStore::new(&db);
    let mut original = info("a")?;
    original.run_count = 2;
    store.insert(&original).await?;
    db.acquire_write()
        .await?
        .execute(
            "UPDATE automation SET failures = 2, retry_at = 999 WHERE id = 'a'",
            (),
        )
        .await?;

    let mut update = original.clone();
    update.name = "renamed".to_owned();
    update.project_id = "hijack".to_owned();
    update.session_id = Some("hijack".to_owned());
    update.directory = "/changed".to_owned();
    update.trigger = Trigger::Every {
        every: "1h".to_owned(),
        tz: None,
    };
    update.tz = "Europe/Paris".to_owned();
    update.action = Action::Shell {
        command: "echo new".to_owned(),
    };
    update.status = Status::Done;
    update.next_due_at = Some(4_321);
    update.expires_at = Some(9_999);
    update.timeout = None;
    update.state = None;
    update.last_run_at = Some(999);
    update.last_outcome = Some(Outcome::Fired);
    update.last_output = Some("changed".to_owned());
    update.time.created = 999;
    update.time.updated = 777;

    assert!(store.save(&update, &original).await?, "CAS should apply");
    let stored = store.get("a").await?.expect("row remains");
    assert_eq!(stored.id, "a");
    assert_eq!(stored.project_id, "project");
    assert_eq!(stored.session_id.as_deref(), Some("session"));
    assert_eq!(stored.directory, "/work");
    assert_eq!(stored.run_count, 2);
    assert_eq!(stored.last_run_at, Some(100));
    assert_eq!(stored.last_outcome, Some(Outcome::Failed));
    assert_eq!(stored.last_output.as_deref(), Some("old"));
    assert_eq!(stored.time.created, 1);
    assert_eq!(stored.name, "renamed");
    assert_eq!(stored.trigger, update.trigger);
    assert_eq!(stored.tz, "Europe/Paris");
    assert_eq!(stored.action, update.action);
    assert_eq!(stored.status, Status::Done);
    assert_eq!(stored.next_due_at, Some(4_321));
    assert_eq!(stored.expires_at, Some(9_999));
    assert_eq!(stored.timeout, None);
    assert_eq!(stored.state, None);
    assert_eq!(stored.time.updated, 777);
    assert_eq!(raw_int(&db, "failures", "a").await?, Some(0));
    assert_eq!(raw_int(&db, "retry_at", "a").await?, None);

    let mut stale = stored.clone();
    stale.name = "stale".to_owned();
    let mut old_snapshot = stored.clone();
    old_snapshot.status = Status::Active;
    assert!(
        !store.save(&stale, &old_snapshot).await?,
        "old status must fail CAS"
    );
    assert_eq!(store.get("a").await?.expect("row").name, "renamed");

    let mut done_edit = stored.clone();
    done_edit.name = "done-edit".to_owned();
    assert!(
        store.save(&done_edit, &stored).await?,
        "save may update a row already done"
    );
    assert_eq!(store.get("a").await?.expect("row").name, "done-edit");
    Ok(())
}

#[tokio::test]
async fn claim_manual_requires_active_and_revision_but_not_due_or_expiry() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let store = AutomationStore::new(&db);
    let mut row = info("a")?;
    row.next_due_at = Some(10_000);
    row.expires_at = Some(5);
    store.insert(&row).await?;
    db.acquire_write()
        .await?
        .execute("UPDATE automation SET retry_at = 555 WHERE id = 'a'", ())
        .await?;

    let claimed = store
        .claim_manual("a", 100, 0)
        .await?
        .expect("manual claim ignores due and expiry");
    assert_eq!(claimed.run_count, 1);
    assert_eq!(claimed.last_run_at, Some(100));
    assert_eq!(claimed.last_outcome, None);
    assert_eq!(claimed.last_output, None);
    assert_eq!(claimed.timeout.as_deref(), Some("10 minutes"));
    assert_eq!(raw_int(&db, "retry_at", "a").await?, None);

    assert!(
        store.claim_manual("a", 101, 0).await?.is_none(),
        "stale expected run count must fail"
    );
    let second = store
        .claim_manual("a", 101, 1)
        .await?
        .expect("matching run count claims");
    assert_eq!(second.run_count, 2);
    assert_eq!(second.last_run_at, Some(101));

    assert!(
        store
            .set_status("a", Status::Paused, 102, second.run_count)
            .await?
    );
    assert!(
        store.claim_manual("a", 103, 2).await?.is_none(),
        "paused rows cannot be claimed"
    );
    let mut done = info("done")?;
    done.status = Status::Done;
    store.insert(&done).await?;
    assert!(store.claim_manual("done", 103, 0).await?.is_none());
    assert!(store.claim_manual("missing", 103, 0).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn finish_rejects_completed_and_stale_tickets_without_writing() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let store = AutomationStore::new(&db);
    store.insert(&info("a")?).await?;
    assert!(store.claim_manual("a", 100, 0).await?.is_some());
    let claimed = store.get("a").await?.expect("claimed row");
    let first = Completion {
        id: &claimed.id,
        run_count: claimed.run_count,
        status: Status::Done,
        next_due_at: None,
        retry_at: None,
        outcome: Outcome::Fired,
        output: Some("first".to_owned()),
        state: Some(json!({"result": 1})),
        now_ms: 200,
        count_failure: false,
        trigger: &claimed.trigger,
        state_snapshot: claimed.state.as_ref(),
        expires_snapshot: claimed.expires_at,
        fence: None,
    };
    assert_eq!(store.finish(&first).await?, FinishResult::Applied);
    let completed = store.get("a").await?.expect("row");
    assert_eq!(completed.status, Status::Done);
    assert_eq!(completed.last_outcome, Some(Outcome::Fired));
    assert_eq!(completed.last_output.as_deref(), Some("first"));
    assert_eq!(completed.state, Some(json!({"result": 1})));

    let replay = Completion {
        status: Status::Active,
        next_due_at: Some(999),
        outcome: Outcome::Failed,
        output: Some("stale".to_owned()),
        state: Some(json!({"stale": true})),
        now_ms: 300,
        count_failure: true,
        ..first
    };
    assert_eq!(store.finish(&replay).await?, FinishResult::MissingTicket);
    let unchanged = store.get("a").await?.expect("row");
    assert_eq!(unchanged.status, Status::Done);
    assert_eq!(unchanged.last_outcome, Some(Outcome::Fired));
    assert_eq!(unchanged.last_output.as_deref(), Some("first"));
    assert_eq!(unchanged.state, Some(json!({"result": 1})));
    assert_eq!(unchanged.time.updated, 200);
    assert_eq!(raw_int(&db, "failures", "a").await?, Some(0));

    store.insert(&info("b")?).await?;
    assert!(store.claim_manual("b", 100, 0).await?.is_some());
    let old = store.get("b").await?.expect("first claim");
    assert!(store.claim_manual("b", 110, 1).await?.is_some());
    let stale = Completion {
        id: &old.id,
        run_count: old.run_count,
        status: Status::Done,
        next_due_at: None,
        retry_at: None,
        outcome: Outcome::Fired,
        output: Some("old".to_owned()),
        state: None,
        now_ms: 120,
        count_failure: false,
        trigger: &old.trigger,
        state_snapshot: old.state.as_ref(),
        expires_snapshot: old.expires_at,
        fence: None,
    };
    assert_eq!(store.finish(&stale).await?, FinishResult::MissingTicket);
    let advanced = store.get("b").await?.expect("row");
    assert_eq!(advanced.run_count, 2);
    assert_eq!(advanced.status, Status::Active);
    assert_eq!(advanced.last_outcome, None);
    assert_eq!(advanced.last_output, None);
    assert_eq!(raw_text(&db, "last_output", "b").await?, None);

    store.insert(&info("c")?).await?;
    assert!(store.claim_manual("c", 100, 0).await?.is_some());
    let paused_run = store.get("c").await?.expect("claim");
    assert!(
        store
            .set_status("c", Status::Paused, 120, paused_run.run_count)
            .await?
    );
    let paused_finish = Completion {
        id: &paused_run.id,
        run_count: paused_run.run_count,
        status: Status::Done,
        next_due_at: None,
        retry_at: None,
        outcome: Outcome::Fired,
        output: Some("paused".to_owned()),
        state: None,
        now_ms: 130,
        count_failure: false,
        trigger: &paused_run.trigger,
        state_snapshot: paused_run.state.as_ref(),
        expires_snapshot: paused_run.expires_at,
        fence: None,
    };
    assert_eq!(
        store.finish(&paused_finish).await?,
        FinishResult::MissingTicket
    );
    assert_eq!(raw_text(&db, "last_output", "c").await?, None);
    assert_eq!(raw_text(&db, "last_outcome", "c").await?, None);
    Ok(())
}

#[tokio::test]
async fn finish_counts_failures_only_when_requested_and_keeps_output_on_none() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let store = AutomationStore::new(&db);
    store.insert(&info("diag")?).await?;
    assert!(store.claim_manual("diag", 100, 0).await?.is_some());
    let claimed = store.get("diag").await?.expect("claim");
    let diagnostic = Completion {
        id: &claimed.id,
        run_count: claimed.run_count,
        status: Status::Active,
        next_due_at: Some(50),
        retry_at: None,
        outcome: Outcome::Skipped,
        output: Some("cancelled".to_owned()),
        state: None,
        now_ms: 150,
        count_failure: false,
        trigger: &claimed.trigger,
        state_snapshot: claimed.state.as_ref(),
        expires_snapshot: claimed.expires_at,
        fence: None,
    };
    assert_eq!(store.finish(&diagnostic).await?, FinishResult::Applied);
    assert_eq!(raw_int(&db, "failures", "diag").await?, Some(0));
    assert_eq!(raw_int(&db, "retry_at", "diag").await?, None);
    assert_eq!(
        raw_text(&db, "last_output", "diag").await?.as_deref(),
        Some("cancelled")
    );

    store.insert(&info("fail")?).await?;
    assert!(store.claim_manual("fail", 100, 0).await?.is_some());
    let claimed = store.get("fail").await?.expect("claim");
    let failed = Completion {
        id: &claimed.id,
        run_count: claimed.run_count,
        status: Status::Active,
        next_due_at: Some(50),
        retry_at: Some(999),
        outcome: Outcome::Failed,
        output: Some("boom".to_owned()),
        state: None,
        now_ms: 150,
        count_failure: true,
        trigger: &claimed.trigger,
        state_snapshot: claimed.state.as_ref(),
        expires_snapshot: claimed.expires_at,
        fence: None,
    };
    assert_eq!(store.finish(&failed).await?, FinishResult::Applied);
    assert_eq!(raw_int(&db, "failures", "fail").await?, Some(1));
    assert_eq!(raw_int(&db, "retry_at", "fail").await?, Some(999));

    store.insert(&info("coalesce")?).await?;
    assert!(store.claim_manual("coalesce", 100, 0).await?.is_some());
    db.acquire_write()
        .await?
        .execute(
            "UPDATE automation SET last_output = 'kept' WHERE id = 'coalesce'",
            (),
        )
        .await?;
    let claimed = store.get("coalesce").await?.expect("claim");
    let no_output = Completion {
        id: &claimed.id,
        run_count: claimed.run_count,
        status: Status::Done,
        next_due_at: None,
        retry_at: None,
        outcome: Outcome::Fired,
        output: None,
        state: None,
        now_ms: 150,
        count_failure: false,
        trigger: &claimed.trigger,
        state_snapshot: claimed.state.as_ref(),
        expires_snapshot: claimed.expires_at,
        fence: None,
    };
    assert_eq!(store.finish(&no_output).await?, FinishResult::Applied);
    assert_eq!(
        raw_text(&db, "last_output", "coalesce").await?.as_deref(),
        Some("kept")
    );
    Ok(())
}

#[tokio::test]
async fn finish_keeps_new_schedule_and_state_when_the_run_snapshot_is_old() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let store = AutomationStore::new(&db);
    store.insert(&info("a")?).await?;
    assert!(store.claim_manual("a", 100, 0).await?.is_some());
    let started = store.get("a").await?.expect("claim");

    let mut edit = started.clone();
    edit.trigger = Trigger::Every {
        every: "1h".to_owned(),
        tz: None,
    };
    edit.status = Status::Active;
    edit.next_due_at = Some(9_999);
    edit.state = Some(json!({"edited": 2}));
    edit.time.updated = 150;
    assert!(store.save(&edit, &started).await?);

    let old_result = Completion {
        id: &started.id,
        run_count: started.run_count,
        status: Status::Done,
        next_due_at: Some(123),
        retry_at: Some(777),
        outcome: Outcome::Failed,
        output: Some("old result".to_owned()),
        state: Some(json!({"old": true})),
        now_ms: 200,
        count_failure: true,
        trigger: &started.trigger,
        state_snapshot: started.state.as_ref(),
        expires_snapshot: started.expires_at,
        fence: None,
    };
    assert_eq!(store.finish(&old_result).await?, FinishResult::Applied);
    let row = store.get("a").await?.expect("row");
    assert_eq!(row.status, Status::Active, "new schedule status survives");
    assert_eq!(row.next_due_at, Some(9_999), "new due survives");
    assert_eq!(row.state, Some(json!({"edited": 2})), "new state survives");
    assert_eq!(raw_int(&db, "retry_at", "a").await?, None);
    assert_eq!(row.last_outcome, Some(Outcome::Failed));
    assert_eq!(row.last_output.as_deref(), Some("old result"));
    assert_eq!(row.time.updated, 200);
    assert_eq!(raw_int(&db, "failures", "a").await?, Some(1));

    store.insert(&info("b")?).await?;
    assert!(store.claim_manual("b", 100, 0).await?.is_some());
    let matching = store.get("b").await?.expect("claim");
    let updated_state = Completion {
        id: &matching.id,
        run_count: matching.run_count,
        status: Status::Done,
        next_due_at: None,
        retry_at: None,
        outcome: Outcome::Fired,
        output: Some("done".to_owned()),
        state: Some(json!({"v": 2})),
        now_ms: 200,
        count_failure: false,
        trigger: &matching.trigger,
        state_snapshot: matching.state.as_ref(),
        expires_snapshot: matching.expires_at,
        fence: None,
    };
    assert_eq!(store.finish(&updated_state).await?, FinishResult::Applied);
    assert_eq!(
        store.get("b").await?.expect("row").state,
        Some(json!({"v": 2}))
    );

    store.insert(&info("c")?).await?;
    assert!(store.claim_manual("c", 100, 0).await?.is_some());
    let keep_state = store.get("c").await?.expect("claim");
    let no_state = Completion {
        id: &keep_state.id,
        run_count: keep_state.run_count,
        status: Status::Done,
        next_due_at: None,
        retry_at: None,
        outcome: Outcome::Fired,
        output: Some("done".to_owned()),
        state: None,
        now_ms: 200,
        count_failure: false,
        trigger: &keep_state.trigger,
        state_snapshot: keep_state.state.as_ref(),
        expires_snapshot: keep_state.expires_at,
        fence: None,
    };
    assert_eq!(store.finish(&no_state).await?, FinishResult::Applied);
    let kept: Option<Value> = store.get("c").await?.expect("row").state;
    assert_eq!(kept, Some(json!({"v": 1})));
    Ok(())
}

#[tokio::test]
async fn stale_save_is_rejected_after_finish_settlement_and_newer_edit() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let store = AutomationStore::new(&db);
    store.insert(&info("a")?).await?;
    assert!(store.claim_manual("a", 100, 0).await?.is_some());
    let snapshot = store.get("a").await?.expect("claimed row");
    let settled = Completion {
        id: &snapshot.id,
        run_count: snapshot.run_count,
        status: Status::Active,
        next_due_at: Some(2_000),
        retry_at: None,
        outcome: Outcome::Fired,
        output: Some("fresh".to_owned()),
        state: Some(json!({"fresh": true})),
        now_ms: 200,
        count_failure: false,
        trigger: &snapshot.trigger,
        state_snapshot: snapshot.state.as_ref(),
        expires_snapshot: snapshot.expires_at,
        fence: None,
    };
    assert_eq!(store.finish(&settled).await?, FinishResult::Applied);
    let finished = store.get("a").await?.expect("finished row");
    assert_eq!(finished.run_count, snapshot.run_count);
    assert_eq!(finished.status, Status::Active);
    assert_eq!(finished.time.updated, 200);
    assert_eq!(finished.last_outcome, Some(Outcome::Fired));

    let mut stale_update = snapshot.clone();
    stale_update.name = "stale".to_owned();
    stale_update.next_due_at = Some(9_999);
    stale_update.time.updated = 300;
    assert!(
        !store.save(&stale_update, &snapshot).await?,
        "finish settlement must invalidate a stale update snapshot"
    );
    let untouched = store.get("a").await?.expect("row");
    assert_eq!(untouched.name, snapshot.name);
    assert_eq!(untouched.next_due_at, Some(2_000));
    assert_eq!(untouched.last_outcome, Some(Outcome::Fired));
    assert_eq!(untouched.last_output.as_deref(), Some("fresh"));
    assert_eq!(untouched.state, Some(json!({"fresh": true})));
    assert_eq!(untouched.time.updated, 200);

    let mut first_update = finished.clone();
    first_update.name = "fresh-name".to_owned();
    first_update.time.updated = 400;
    assert!(
        store.save(&first_update, &finished).await?,
        "fresh snapshot applies"
    );
    let mut second_update = finished.clone();
    second_update.name = "second-name".to_owned();
    second_update.time.updated = 500;
    assert!(
        !store.save(&second_update, &finished).await?,
        "update stale against a newer edit must be rejected"
    );
    assert_eq!(store.get("a").await?.expect("row").name, "fresh-name");

    store.insert(&info("b")?).await?;
    assert!(store.claim_manual("b", 100, 0).await?.is_some());
    let before_fail = store.get("b").await?.expect("claimed row");
    let failed = Completion {
        id: &before_fail.id,
        run_count: before_fail.run_count,
        status: Status::Active,
        next_due_at: Some(50),
        retry_at: Some(999),
        outcome: Outcome::Failed,
        output: Some("boom".to_owned()),
        state: None,
        now_ms: 250,
        count_failure: true,
        trigger: &before_fail.trigger,
        state_snapshot: before_fail.state.as_ref(),
        expires_snapshot: before_fail.expires_at,
        fence: None,
    };
    assert_eq!(store.finish(&failed).await?, FinishResult::Applied);
    let mut stale_failed_update = before_fail.clone();
    stale_failed_update.name = "stale-fail".to_owned();
    stale_failed_update.time.updated = 350;
    assert!(
        !store.save(&stale_failed_update, &before_fail).await?,
        "failed settlement must invalidate a stale update snapshot"
    );
    let failed_row = store.get("b").await?.expect("row");
    assert_eq!(failed_row.name, before_fail.name);
    assert_eq!(failed_row.last_outcome, Some(Outcome::Failed));
    assert_eq!(failed_row.last_output.as_deref(), Some("boom"));
    assert_eq!(raw_int(&db, "failures", "b").await?, Some(1));
    assert_eq!(raw_int(&db, "retry_at", "b").await?, Some(999));
    Ok(())
}

#[tokio::test]
async fn finish_requires_the_run_start_expiry_snapshot() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let store = AutomationStore::new(&db);

    let mut extended_initial = info("extend")?;
    extended_initial.expires_at = Some(1_000);
    store.insert(&extended_initial).await?;
    assert!(store.claim_manual("extend", 100, 0).await?.is_some());
    let started = store.get("extend").await?.expect("claim");
    let mut extended = started.clone();
    extended.expires_at = Some(2_000);
    extended.next_due_at = Some(2_000);
    extended.time.updated = 150;
    assert!(store.save(&extended, &started).await?);
    let stale = Completion {
        id: &started.id,
        run_count: started.run_count,
        status: Status::Done,
        next_due_at: None,
        retry_at: Some(999),
        outcome: Outcome::Fired,
        output: Some("stale-run".to_owned()),
        state: None,
        now_ms: 200,
        count_failure: false,
        trigger: &started.trigger,
        state_snapshot: started.state.as_ref(),
        expires_snapshot: started.expires_at,
        fence: None,
    };
    assert_eq!(store.finish(&stale).await?, FinishResult::Applied);
    let row = store.get("extend").await?.expect("row");
    assert_eq!(row.status, Status::Active);
    assert_eq!(row.next_due_at, Some(2_000));
    assert_eq!(row.expires_at, Some(2_000));
    assert_eq!(row.last_outcome, Some(Outcome::Fired));
    assert_eq!(row.last_output.as_deref(), Some("stale-run"));
    assert_eq!(row.time.updated, 200);
    assert_eq!(raw_int(&db, "retry_at", "extend").await?, None);
    assert_eq!(raw_int(&db, "failures", "extend").await?, Some(0));

    let mut cleared_initial = info("clear")?;
    cleared_initial.expires_at = Some(1_000);
    store.insert(&cleared_initial).await?;
    assert!(store.claim_manual("clear", 100, 0).await?.is_some());
    let started = store.get("clear").await?.expect("claim");
    let mut cleared = started.clone();
    cleared.expires_at = None;
    cleared.next_due_at = Some(3_000);
    cleared.time.updated = 160;
    assert!(store.save(&cleared, &started).await?);
    let stale = Completion {
        id: &started.id,
        run_count: started.run_count,
        status: Status::Done,
        next_due_at: None,
        retry_at: Some(888),
        outcome: Outcome::Fired,
        output: Some("cleared-run".to_owned()),
        state: None,
        now_ms: 210,
        count_failure: false,
        trigger: &started.trigger,
        state_snapshot: started.state.as_ref(),
        expires_snapshot: started.expires_at,
        fence: None,
    };
    assert_eq!(store.finish(&stale).await?, FinishResult::Applied);
    let row = store.get("clear").await?.expect("row");
    assert_eq!(row.status, Status::Active);
    assert_eq!(row.next_due_at, Some(3_000));
    assert_eq!(row.expires_at, None);
    assert_eq!(row.last_outcome, Some(Outcome::Fired));
    assert_eq!(row.last_output.as_deref(), Some("cleared-run"));
    assert_eq!(row.time.updated, 210);
    assert_eq!(raw_int(&db, "retry_at", "clear").await?, None);

    store.insert(&info("same")?).await?;
    assert!(store.claim_manual("same", 100, 0).await?.is_some());
    let started = store.get("same").await?.expect("claim");
    let mut edited = started.clone();
    edited.name = "edited".to_owned();
    edited.next_due_at = Some(500);
    edited.time.updated = 170;
    assert!(store.save(&edited, &started).await?);
    let applied = Completion {
        id: &started.id,
        run_count: started.run_count,
        status: Status::Done,
        next_due_at: None,
        retry_at: None,
        outcome: Outcome::Fired,
        output: Some("same-run".to_owned()),
        state: None,
        now_ms: 220,
        count_failure: false,
        trigger: &started.trigger,
        state_snapshot: started.state.as_ref(),
        expires_snapshot: started.expires_at,
        fence: None,
    };
    assert_eq!(store.finish(&applied).await?, FinishResult::Applied);
    let row = store.get("same").await?.expect("row");
    assert_eq!(row.status, Status::Done);
    assert_eq!(row.next_due_at, None);
    assert_eq!(row.name, "edited");
    assert_eq!(row.last_outcome, Some(Outcome::Fired));
    assert_eq!(row.last_output.as_deref(), Some("same-run"));
    assert_eq!(row.time.updated, 220);
    Ok(())
}
