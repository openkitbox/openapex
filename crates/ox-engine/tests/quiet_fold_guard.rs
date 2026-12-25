//! The quiet-checkpoint publish guard, driven through the real publish path.
//!
//! Strict windows reject any unseen tail. Stable prefixes let that tail grow,
//! but neither can publish after their inputs change.

use ox_core::checkpoint_window::{self, CheckpointWindow};
use ox_core::event_bus::EventBus;
use ox_db::Db;
use ox_schema::event::SessionEventData;
use ox_schema::inbox::{Delivery, Item, SyntheticPayload};
use ox_schema::message::CompactionReason;
use ox_schema::support::ForkBoundary;

const SESSION: &str = "ses_quiet_fold";

/// The rows every test summarizes: the three seeded rows, at seq 5..=7, so the
/// session's own event sequence has room to grow past them before the publish
/// (`session_message.seq` is the event seq a message was projected from, so a
/// test that publishes durable events first must not seed low ordinals).
const SUMMARIZED: (i64, i64) = (0, 7);
const LAST_ROW: i64 = 7;
const FIRST_ROW: i64 = 5;
/// The session's event watermark before the fold: above the seeded rows, so the
/// checkpoint a test accepts projects *after* its own window.
const EVENT_WATERMARK: i64 = 20;

async fn seeded_session() -> Db {
    let db = Db::open_in_memory().await.expect("in-memory database");
    let conn = db.acquire().await.expect("connection pool");
    conn.execute(
        "INSERT INTO session_v2
           (id, project_id, slug, directory, version, time_created, time_updated)
         VALUES (?1, 'prj_quiet_fold', 'quiet-fold', '/tmp/quiet-fold', '0.0.0', 1, 1)",
        [SESSION],
    )
    .await
    .expect("insert session row");
    // A real session has published events before its first fold, and a message
    // row's seq is the seq of the event it was projected from. Starting the
    // watermark above the seeded rows keeps that ordering intact, so an
    // accepted checkpoint lands *after* the window it covers, as in production.
    conn.execute(
        "INSERT INTO event_sequence (aggregate_id, seq) VALUES (?1, ?2)",
        (SESSION, EVENT_WATERMARK),
    )
    .await
    .expect("insert event watermark");
    drop(conn);
    for seq in FIRST_ROW..=LAST_ROW {
        let data = format!(
            "{{\"role\":\"user\",\"time\":{{\"created\":{seq}}},\"content\":\"turn {seq}\"}}"
        );
        insert_row(&db, "user", seq, &data).await;
    }
    db
}

async fn insert_row(db: &Db, kind: &str, seq: i64, data: &str) {
    let id = format!("msg_{kind}_{seq}");
    let conn = db.acquire().await.expect("connection pool");
    conn.execute(
        "INSERT INTO session_message
           (id, session_id, type, seq, time_created, time_updated, data)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6)",
        (id, SESSION, kind, seq, seq + 1000, data),
    )
    .await
    .expect("insert session_message row");
}

/// How many `session_message` rows of `kind` the session has, optionally only
/// those whose `status` field is `status`.
async fn count_rows(db: &Db, kind: &str, status: Option<&str>) -> i64 {
    let conn = db.acquire().await.expect("connection pool");
    let sql = match status {
        Some(_) => {
            "SELECT count(*) FROM session_message
             WHERE session_id = ?1 AND type = ?2 AND json_extract(data, '$.status') = ?3"
        }
        None => "SELECT count(*) FROM session_message WHERE session_id = ?1 AND type = ?2",
    };
    let mut rows = match status {
        Some(status) => conn.query(sql, (SESSION, kind, status)).await,
        None => conn.query(sql, (SESSION, kind)).await,
    }
    .expect("count session_message rows");
    let row = rows
        .next()
        .await
        .expect("count query")
        .expect("count returns one row");
    row.get::<i64>(0).expect("count column")
}

/// A quiet fold: an idle compaction with no usage, the only shape
/// `publish_quiet_checkpoint` accepts.
fn quiet_fold() -> SessionEventData {
    SessionEventData::CompactionEnded {
        session_id: SESSION.to_string(),
        reason: CompactionReason::Idle,
        model: None,
        provider_state: None,
        provider_context: None,
        text: "summary of turns 5..7".to_string(),
        recent: "turn 8".to_string(),
        cost: None,
        tokens: None,
    }
}

/// The seq the session's single row of `kind` occupies.
async fn message_seq(db: &Db, kind: &str) -> i64 {
    let conn = db.acquire().await.expect("connection pool");
    let mut rows = conn
        .query(
            "SELECT seq FROM session_message WHERE session_id = ?1 AND type = ?2",
            (SESSION, kind),
        )
        .await
        .expect("query session_message seq");
    rows.next()
        .await
        .expect("query session_message seq")
        .expect("the row must exist")
        .get::<i64>(0)
        .expect("seq column")
}

/// The session's event watermark — the value the old guard compared, and the
/// reason a session that merely moved on discarded every fold.
async fn event_watermark(db: &Db) -> Option<i64> {
    let conn = db.acquire().await.expect("connection pool");
    let mut rows = conn
        .query(
            "SELECT seq FROM event_sequence WHERE aggregate_id = ?1",
            [SESSION],
        )
        .await
        .expect("query event_sequence");
    rows.next()
        .await
        .expect("query event_sequence")
        .map(|row| row.get::<i64>(0).expect("event_sequence.seq column"))
}

fn marked_fold(seq: i64) -> SessionEventData {
    let mut event = quiet_fold();
    if let SessionEventData::CompactionEnded { provider_state, .. } = &mut event {
        *provider_state = Some([("ox.fold.covered-through.v1".into(), seq.into())].into());
    }
    event
}

async fn assert_refused(db: &Db, event: SessionEventData, window: &CheckpointWindow) {
    let bus = EventBus::new(db.clone());
    let watermark = event_watermark(db).await;
    let count = count_rows(db, "compaction", None).await;
    let events = bus
        .event_log(SESSION, -1, 100)
        .await
        .expect("before refusal")
        .len();
    assert!(
        !bus.publish_quiet_checkpoint(event, window)
            .await
            .expect("publish quiet checkpoint"),
        "unsafe checkpoint accepted"
    );
    assert_eq!(event_watermark(db).await, watermark);
    assert_eq!(
        bus.event_log(SESSION, -1, 100)
            .await
            .expect("after refusal")
            .len(),
        events
    );
    assert_eq!(count_rows(db, "compaction", None).await, count);
}

#[tokio::test]
async fn a_marker_cannot_turn_a_strict_window_into_a_prefix() {
    let db = seeded_session().await;
    let (window, _) = CheckpointWindow::read_to_end(&db, SESSION, 0)
        .await
        .unwrap();
    assert_refused(&db, marked_fold(LAST_ROW), &window).await;
    let bus = EventBus::new(db.clone());
    assert!(bus.publish_quiet(marked_fold(LAST_ROW)).await.is_err());
    assert!(
        bus.publish_fork_with_notice(marked_fold(5), marked_fold(6))
            .await
            .is_err()
    );
    assert_eq!(event_watermark(&db).await, Some(EVENT_WATERMARK));
}

fn visible_fold(reason: CompactionReason, covered: Option<i64>) -> SessionEventData {
    let provider_state = covered.map(|seq| {
        let mut state = ox_schema::message::ProviderState::new();
        checkpoint_window::set_covered_through(&mut state, seq).expect("valid coverage seq");
        state
    });
    SessionEventData::CompactionEnded {
        session_id: SESSION.to_string(),
        reason,
        model: None,
        provider_state,
        provider_context: None,
        text: "visible summary of turns 5..6".to_string(),
        recent: String::new(),
        cost: None,
        tokens: None,
    }
}

async fn latest_compaction_row(db: &Db) -> (i64, serde_json::Value) {
    let conn = db.acquire().await.expect("connection pool");
    let mut rows = conn
        .query(
            "SELECT seq, data FROM session_message
             WHERE session_id = ?1 AND type = 'compaction'
             ORDER BY seq DESC LIMIT 1",
            [SESSION],
        )
        .await
        .expect("query latest compaction row");
    let row = rows
        .next()
        .await
        .expect("query latest compaction row")
        .expect("compaction row must exist");
    let seq = row.get::<i64>(0).expect("seq column");
    let raw = row.get::<String>(1).expect("data column");
    let data: serde_json::Value = serde_json::from_str(&raw).expect("decode compaction row JSON");
    (seq, data)
}

#[test]
fn only_valid_completed_markers_move_the_checkpoint_boundary() {
    let mut row = serde_json::json!({"status":"completed","reason":"idle"});
    assert_eq!(checkpoint_window::covered_through(21, &row).unwrap(), 21);
    let mut state = ox_schema::message::ProviderState::new();
    checkpoint_window::set_covered_through(&mut state, 7).unwrap();
    row["providerState"] = state.into_iter().collect();
    assert_eq!(row["providerState"]["ox.fold.covered-through.v1"], 7);
    for reason in ["idle", "manual", "auto"] {
        row["reason"] = reason.into();
        assert_eq!(
            checkpoint_window::covered_through(21, &row).unwrap(),
            7,
            "completed {reason} checkpoint should accept valid coverage marker"
        );
        assert!(
            checkpoint_window::covered_through(7, &row).is_err(),
            "coverage must be strictly less than physical seq for {reason}"
        );
    }
    for bad_reason in ["other", ""] {
        row["reason"] = bad_reason.into();
        assert!(
            checkpoint_window::covered_through(21, &row).is_err(),
            "unknown reason {bad_reason:?} must be rejected"
        );
    }
    row["reason"] = serde_json::Value::Null;
    assert!(
        checkpoint_window::covered_through(21, &row).is_err(),
        "missing reason must be rejected"
    );
    row["reason"] = "manual".into();
    for bad_status in ["running", "failed"] {
        row["status"] = bad_status.into();
        assert!(
            checkpoint_window::covered_through(21, &row).is_err(),
            "non-completed status {bad_status} must be rejected"
        );
    }
    row["status"] = "completed".into();
    row["reason"] = "idle".into();
    for bad in [serde_json::Value::Null, (-1).into(), "7".into(), 22.into()] {
        row["providerState"][checkpoint_window::COVERED_THROUGH] = bad;
        assert!(checkpoint_window::covered_through(21, &row).is_err());
    }
    row["providerState"] = "not-an-object".into();
    assert!(
        checkpoint_window::covered_through(21, &row).is_err(),
        "non-object providerState must be rejected"
    );
}

#[tokio::test]
async fn visible_checkpoint_settles_running_compaction_persists_marker_and_broadcasts() {
    for reason in [CompactionReason::Manual, CompactionReason::Auto] {
        let db = seeded_session().await;
        let bus = EventBus::new(db.clone());
        let mut rx = bus.subscribe();

        bus.publish(SessionEventData::CompactionStarted {
            session_id: SESSION.to_string(),
            reason,
            recent: String::new(),
            input_id: None,
        })
        .await
        .expect("start visible compaction");
        let started = rx.try_recv().expect("started broadcast");
        assert_eq!(started.kind, "session.compaction.started");
        assert_eq!(count_rows(&db, "compaction", Some("running")).await, 1);

        let (window, _) = CheckpointWindow::read_prefix(&db, SESSION, 0, 6, |_| true)
            .await
            .expect("read prefix")
            .expect("prefix window");
        assert_eq!(window.covered_through(), Some(6));

        let published = bus
            .publish_visible_checkpoint(visible_fold(reason, Some(6)), &window)
            .await
            .expect("publish visible checkpoint");
        assert!(
            published,
            "visible checkpoint for {reason:?} must settle running compaction"
        );

        assert_eq!(count_rows(&db, "compaction", Some("running")).await, 0);
        assert_eq!(count_rows(&db, "compaction", Some("completed")).await, 1);

        let (seq, row) = latest_compaction_row(&db).await;
        assert_eq!(row["status"], "completed");
        assert_eq!(
            row["providerState"][checkpoint_window::COVERED_THROUGH],
            6,
            "providerState must persist COVERED_THROUGH"
        );
        assert_eq!(
            checkpoint_window::covered_through(seq, &row).expect("valid visible coverage"),
            6
        );

        let ended = rx.try_recv().expect("visible checkpoint must broadcast");
        assert_eq!(ended.kind, "session.compaction.ended");
        assert_eq!(
            ended.data["providerState"][checkpoint_window::COVERED_THROUGH],
            6
        );

        // Next prefix fold starts cleanly from the visible checkpoint's logical boundary.
        let (next, rows) = CheckpointWindow::read_prefix(&db, SESSION, 0, seq, |_| true)
            .await
            .expect("next prefix")
            .expect("next prefix window");
        assert_eq!(next.range(), (6, 7));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, 6);
        assert_eq!(rows[1].0, 7);
    }
}

#[tokio::test]
async fn visible_checkpoint_returns_false_without_broadcast_or_settlement_on_mismatch() {
    let db = seeded_session().await;
    let bus = EventBus::new(db.clone());
    let mut rx = bus.subscribe();

    bus.publish(SessionEventData::CompactionStarted {
        session_id: SESSION.to_string(),
        reason: CompactionReason::Manual,
        recent: String::new(),
        input_id: None,
    })
    .await
    .expect("start visible compaction");
    let _ = rx.try_recv().expect("drain started event");

    let (window, _) = CheckpointWindow::read_prefix(&db, SESSION, 0, 6, |_| true)
        .await
        .expect("read prefix")
        .expect("prefix window");

    // Wrong coverage marker must fail closed without settling or broadcasting.
    let watermark = event_watermark(&db).await;
    let events_before = bus.event_log(SESSION, -1, 100).await.unwrap().len();
    assert!(
        !bus.publish_visible_checkpoint(visible_fold(CompactionReason::Manual, Some(5)), &window)
            .await
            .expect("mismatched marker returns Ok(false)"),
        "mismatched coverage marker must return Ok(false)"
    );
    assert!(rx.try_recv().is_err(), "refused publish must not broadcast");
    assert_eq!(count_rows(&db, "compaction", Some("running")).await, 1);
    assert_eq!(count_rows(&db, "compaction", Some("completed")).await, 0);
    assert_eq!(event_watermark(&db).await, watermark);
    assert_eq!(
        bus.event_log(SESSION, -1, 100).await.unwrap().len(),
        events_before
    );

    // Mutating a row inside the prefix invalidates the window.
    db.acquire()
        .await
        .unwrap()
        .execute("UPDATE session_message SET data = '{}' WHERE seq = 6", ())
        .await
        .unwrap();
    assert!(
        !bus.publish_visible_checkpoint(visible_fold(CompactionReason::Manual, Some(6)), &window)
            .await
            .expect("mutated prefix returns Ok(false)"),
        "mutated prefix must return Ok(false)"
    );
    assert!(rx.try_recv().is_err(), "refused publish must not broadcast");
    assert_eq!(count_rows(&db, "compaction", Some("running")).await, 1);
    assert_eq!(count_rows(&db, "compaction", Some("completed")).await, 0);
    assert_eq!(event_watermark(&db).await, watermark);
    assert_eq!(
        bus.event_log(SESSION, -1, 100).await.unwrap().len(),
        events_before
    );

    // Missing session also fails closed without broadcasting.
    let db_deleted = seeded_session().await;
    let bus_deleted = EventBus::new(db_deleted.clone());
    let mut rx_deleted = bus_deleted.subscribe();
    let (window_deleted, _) = CheckpointWindow::read_prefix(&db_deleted, SESSION, 0, 6, |_| true)
        .await
        .expect("read prefix")
        .expect("prefix window");
    db_deleted
        .acquire()
        .await
        .unwrap()
        .execute("DELETE FROM session_v2 WHERE id = ?1", [SESSION])
        .await
        .unwrap();
    assert!(
        !bus_deleted
            .publish_visible_checkpoint(
                visible_fold(CompactionReason::Auto, Some(6)),
                &window_deleted,
            )
            .await
            .expect("missing session returns Ok(false)"),
        "missing session must return Ok(false)"
    );
    assert!(rx_deleted.try_recv().is_err());
}

#[tokio::test]
async fn visible_checkpoint_rejects_idle_and_non_compaction_events() {
    let db = seeded_session().await;
    let bus = EventBus::new(db.clone());
    let mut rx = bus.subscribe();
    let (window, _) = CheckpointWindow::read_prefix(&db, SESSION, 0, 6, |_| true)
        .await
        .expect("read prefix")
        .expect("prefix window");

    assert!(
        bus.publish_visible_checkpoint(marked_fold(6), &window)
            .await
            .is_err(),
        "visible checkpoint must reject Idle compaction"
    );
    assert!(
        bus.publish_visible_checkpoint(
            SessionEventData::CompactionStarted {
                session_id: SESSION.to_string(),
                reason: CompactionReason::Manual,
                recent: String::new(),
                input_id: None,
            },
            &window,
        )
        .await
        .is_err(),
        "visible checkpoint must reject CompactionStarted"
    );
    assert!(
        bus.publish_visible_checkpoint(
            SessionEventData::SessionRenamed {
                session_id: SESSION.to_string(),
                title: "nope".to_string(),
            },
            &window,
        )
        .await
        .is_err(),
        "visible checkpoint must reject non-compaction events"
    );

    assert!(rx.try_recv().is_err());
    assert_eq!(count_rows(&db, "compaction", None).await, 0);
    assert_eq!(event_watermark(&db).await, Some(EVENT_WATERMARK));
}

#[tokio::test]
async fn unguarded_publish_rejects_visible_compaction_carrying_coverage_marker() {
    let db = seeded_session().await;
    let bus = EventBus::new(db.clone());
    let mut rx = bus.subscribe();

    for reason in [CompactionReason::Manual, CompactionReason::Auto] {
        assert!(
            bus.publish(visible_fold(reason, Some(6))).await.is_err(),
            "unguarded publish must reject {reason:?} compaction with COVERED_THROUGH"
        );
        assert!(
            bus.publish_as(visible_fold(reason, Some(6)), "evt_guarded".to_string())
                .await
                .is_err(),
            "unguarded publish_as must reject {reason:?} compaction with COVERED_THROUGH"
        );
        assert!(
            bus.publish_with_created(visible_fold(reason, Some(6)))
                .await
                .is_err(),
            "unguarded publish_with_created must reject {reason:?} compaction with COVERED_THROUGH"
        );
        assert!(
            bus.publish_quiet(visible_fold(reason, Some(6)))
                .await
                .is_err(),
            "unguarded publish_quiet must reject {reason:?} compaction with COVERED_THROUGH"
        );
    }

    assert!(rx.try_recv().is_err());
    assert_eq!(count_rows(&db, "compaction", None).await, 0);
    assert_eq!(event_watermark(&db).await, Some(EVENT_WATERMARK));
}

#[tokio::test]
async fn prefix_survives_append_and_next_fold_starts_at_logical_coverage() {
    let db = seeded_session().await;
    let bus = EventBus::new(db.clone());
    let (first, _) = CheckpointWindow::read_prefix(&db, SESSION, 0, 6, |_| true)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.covered_through(), Some(6));
    insert_row(&db, "user", 10, r#"{"text":"during first fold"}"#).await;
    assert!(
        bus.publish_quiet_checkpoint(marked_fold(6), &first)
            .await
            .unwrap()
    );
    assert_refused(&db, marked_fold(6), &first).await;
    let (next, rows) =
        CheckpointWindow::read_prefix(&db, SESSION, 0, 21, |row| row["id"] != "msg_user_10")
            .await
            .unwrap()
            .unwrap();
    assert_eq!(next.range(), (6, 7));
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].0, 6);
    assert_eq!(rows[0].1["summary"], "summary of turns 5..7");
    assert_eq!(rows[1].0, 7);
    db.acquire()
        .await
        .unwrap()
        .execute("UPDATE session_message SET data = '{}' WHERE seq = 10", ())
        .await
        .unwrap();
    assert!(
        bus.publish_quiet_checkpoint(marked_fold(7), &next)
            .await
            .unwrap()
    );
    let (last, rows) = CheckpointWindow::read_prefix(&db, SESSION, 7, 22, |_| true)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(last.range(), (7, 10));
    assert_eq!(rows.len(), 1, "floor already covers both checkpoints");
    assert!(
        bus.publish_quiet_checkpoint(marked_fold(10), &last)
            .await
            .unwrap()
    );
    assert!(
        CheckpointWindow::read_prefix(&db, SESSION, 0, 23, |_| true)
            .await
            .unwrap()
            .is_none(),
        "checkpoint rows alone are not progress"
    );
}

#[tokio::test]
async fn legacy_prefix_refuses_a_steer_at_publication() {
    let db = seeded_session().await;
    insert_row(&db, "compaction", 8, r#"{"time":{"created":8},"reason":"idle","status":"completed","summary":"old","recent":"pending"}"#).await;
    insert_row(
        &db,
        "assistant",
        9,
        r#"{"time":{"completed":9},"content":[]}"#,
    )
    .await;
    let (mut window, _) = CheckpointWindow::read_prefix(&db, SESSION, 0, 9, |_| true)
        .await
        .unwrap()
        .unwrap();
    window.reject_later_users();
    // The last read saw no steer. One arrives before the publisher gets the lock.
    insert_row(&db, "user", 10, r#"{"text":"steer"}"#).await;
    assert_refused(&db, marked_fold(9), &window).await;

    // A non-user tail is still compatible with the same guarded prefix.
    db.acquire()
        .await
        .unwrap()
        .execute("DELETE FROM session_message WHERE seq = 10", ())
        .await
        .unwrap();
    insert_row(&db, "assistant", 11, r#"{"time":{"created":11}}"#).await;
    assert!(
        EventBus::new(db.clone())
            .publish_quiet_checkpoint(marked_fold(9), &window)
            .await
            .unwrap(),
        "legacy pending text is safe without a steer"
    );
}

#[tokio::test]
async fn prefix_stops_at_the_first_unsettled_row() {
    for (kind, data) in [
        ("assistant", r#"{"time":{"created":9}}"#),
        (
            "assistant",
            r#"{"time":{"completed":9},"content":[{"type":"tool","state":{"status":"running"}}]}"#,
        ),
        ("shell", r#"{"status":"running"}"#),
    ] {
        let db = seeded_session().await;
        insert_row(&db, kind, 9, data).await;
        insert_row(&db, "user", 12, "{}").await;
        let (window, rows) = CheckpointWindow::read_prefix(&db, SESSION, 0, 12, |_| true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(window.range(), (0, 7));
        assert_eq!(rows.len(), 3);
        assert_refused(&db, marked_fold(12), &window).await;
        assert_refused(&db, quiet_fold(), &window).await;
    }
}

#[tokio::test]
async fn prefix_rejects_changes_to_inputs_or_ownership_without_writes() {
    for sql in [
        "UPDATE session_message SET data = '{}' WHERE seq = 7",
        "UPDATE session_message SET seq = 8 WHERE seq = 7",
        "DELETE FROM session_message WHERE seq = 7",
        "UPDATE session_message SET data = json_set(data, '$.summary', 'changed') WHERE seq = 21",
        "UPDATE session_message SET id = 'different' WHERE seq = 21",
        "DELETE FROM session_message WHERE seq = 21",
        "DELETE FROM session_message WHERE seq = 5",
        "UPDATE event_sequence SET seq = 0",
        "DELETE FROM session_v2",
    ] {
        let db = seeded_session().await;
        let bus = EventBus::new(db.clone());
        let (first, _) = CheckpointWindow::read_prefix(&db, SESSION, 0, 5, |_| true)
            .await
            .unwrap()
            .unwrap();
        assert!(
            bus.publish_quiet_checkpoint(marked_fold(5), &first)
                .await
                .unwrap()
        );
        let (window, _) = CheckpointWindow::read_prefix(&db, SESSION, 0, 21, |_| true)
            .await
            .unwrap()
            .unwrap();
        db.acquire().await.unwrap().execute(sql, ()).await.unwrap();
        assert_refused(&db, marked_fold(7), &window).await;
    }
    let db = seeded_session().await;
    let (window, _) = CheckpointWindow::read_prefix(&db, SESSION, 0, 7, |_| true)
        .await
        .unwrap()
        .unwrap();
    insert_row(&db, "compaction", 8, r#"{"status":"running"}"#).await;
    assert_refused(&db, marked_fold(7), &window).await;
    assert_eq!(count_rows(&db, "compaction", Some("running")).await, 1);
}

#[tokio::test]
async fn carried_row_inside_the_window_does_not_invalidate_the_fold() {
    let db = seeded_session().await;
    let (summarized, rows) = CheckpointWindow::read(&db, SESSION, SUMMARIZED.0, SUMMARIZED.1)
        .await
        .expect("read checkpoint window");
    assert_eq!(
        rows.len(),
        3,
        "the summary input must cover the three seeded rows"
    );

    // The session moves on while the summary streams. The fold re-reads the
    // tail before publishing, so the new row is inside the window it stands in
    // for — this is the shape that used to discard every long fold.
    insert_row(
        &db,
        "user",
        LAST_ROW + 1,
        "{\"role\":\"user\",\"time\":{\"created\":8},\"content\":\"turn 8\"}",
    )
    .await;
    let (carried, tail) = CheckpointWindow::read_to_end(&db, SESSION, SUMMARIZED.1)
        .await
        .expect("read checkpoint tail");
    assert_eq!(
        tail.len(),
        1,
        "the tail read must pick up the row that landed mid-fold"
    );
    let window = summarized.followed_by(carried);
    assert_eq!(
        window.range(),
        (SUMMARIZED.0, LAST_ROW + 1),
        "the window ends at the last row the fold read"
    );

    let published = EventBus::new(db.clone())
        .publish_quiet_checkpoint(quiet_fold(), &window)
        .await
        .expect("publish quiet checkpoint");
    assert!(
        published,
        "a row the fold carried in `recent` must not invalidate the checkpoint"
    );
    assert_eq!(
        count_rows(&db, "compaction", None).await,
        1,
        "the accepted fold must be projected as one compaction row"
    );
    assert_eq!(
        message_seq(&db, "compaction").await,
        EVENT_WATERMARK + 1,
        "the checkpoint must land after the window it covers, as it does in production"
    );
}

#[tokio::test]
async fn event_watermark_advancing_does_not_invalidate_the_fold() {
    let db = seeded_session().await;
    let (window, _) = CheckpointWindow::read(&db, SESSION, SUMMARIZED.0, SUMMARIZED.1)
        .await
        .expect("read checkpoint window");

    // Every live session publishes durable events while a fold runs — status,
    // usage, titles — and each one advances the aggregate's event watermark
    // without touching `session_message`. The old guard compared that watermark
    // and discarded the fold; the rows the checkpoint stands in for decide now.
    let bus = EventBus::new(db.clone());
    bus.publish(SessionEventData::SessionRenamed {
        session_id: SESSION.to_string(),
        title: "renamed mid-fold".to_string(),
    })
    .await
    .expect("publish a durable event during the fold");
    assert_eq!(
        event_watermark(&db).await,
        Some(EVENT_WATERMARK + 1),
        "the session's event watermark must have moved during the fold"
    );

    let published = bus
        .publish_quiet_checkpoint(quiet_fold(), &window)
        .await
        .expect("publish quiet checkpoint");
    assert!(
        published,
        "an unrelated durable event must not invalidate a fold whose rows are untouched"
    );
}

#[tokio::test]
async fn row_past_the_window_fails_closed() {
    let db = seeded_session().await;
    let (window, _) = CheckpointWindow::read(&db, SESSION, SUMMARIZED.0, SUMMARIZED.1)
        .await
        .expect("read checkpoint window");

    // A row lands after the fold's last read: it is in neither the summary nor
    // `recent`, and later requests render from the checkpoint row onward, so
    // publishing it would drop the row from the conversation.
    insert_row(
        &db,
        "user",
        LAST_ROW + 1,
        "{\"role\":\"user\",\"time\":{\"created\":8},\"content\":\"unseen\"}",
    )
    .await;

    let published = EventBus::new(db.clone())
        .publish_quiet_checkpoint(quiet_fold(), &window)
        .await
        .expect("publish quiet checkpoint");
    assert!(
        !published,
        "a row past the window would be hidden by the checkpoint, so the publish must fail closed"
    );
    assert_eq!(
        count_rows(&db, "compaction", None).await,
        0,
        "a refused fold must leave no compaction row behind"
    );
}

#[tokio::test]
async fn rewritten_row_inside_the_window_fails_closed() {
    let db = seeded_session().await;
    let (window, _) = CheckpointWindow::read(&db, SESSION, SUMMARIZED.0, SUMMARIZED.1)
        .await
        .expect("read checkpoint window");

    let conn = db.acquire().await.expect("connection pool");
    conn.execute(
        "UPDATE session_message SET data = ?3 WHERE session_id = ?1 AND seq = ?2",
        (
            SESSION,
            FIRST_ROW + 1,
            "{\"role\":\"user\",\"time\":{\"created\":6},\"content\":\"edited\"}",
        ),
    )
    .await
    .expect("rewrite a row inside the window");
    drop(conn);

    let published = EventBus::new(db.clone())
        .publish_quiet_checkpoint(quiet_fold(), &window)
        .await
        .expect("publish quiet checkpoint");
    assert!(
        !published,
        "a row rewritten inside the window means the fold read text that no longer exists"
    );
    assert_eq!(
        count_rows(&db, "compaction", None).await,
        0,
        "a refused fold must leave no compaction row behind"
    );
}

#[tokio::test]
async fn attachment_added_to_carried_turn_after_tail_read_refuses_publish() {
    let db = seeded_session().await;
    let (summarized, _) = CheckpointWindow::read(&db, SESSION, SUMMARIZED.0, LAST_ROW)
        .await
        .expect("summary snapshot");
    insert_row(
        &db,
        "user",
        LAST_ROW + 1,
        r#"{"time":{"created":8},"text":"turn 8"}"#,
    )
    .await;
    let (carried, _) = CheckpointWindow::read_to_end(&db, SESSION, LAST_ROW)
        .await
        .expect("tail snapshot");
    let conn = db.acquire().await.expect("connection pool");
    conn.execute(
        "UPDATE session_message SET data = ?3 WHERE session_id = ?1 AND seq = ?2",
        (SESSION, LAST_ROW + 1, r#"{"time":{"created":8},"text":"turn 8","files":[{"mime":"text/plain","data":"bmV3","source":{"type":"inline"}}]}"#),
    ).await.expect("attach file to carried text");
    drop(conn);
    let published = EventBus::new(db.clone())
        .publish_quiet_checkpoint(quiet_fold(), &summarized.followed_by(carried))
        .await
        .expect("publish quiet checkpoint");
    assert!(
        !published,
        "unchanged text does not cover the new attachment"
    );
    assert_eq!(count_rows(&db, "compaction", None).await, 0);
}

#[tokio::test]
async fn running_compaction_fails_closed() {
    let db = seeded_session().await;

    // A foreground fold is in flight: its running row must not be settled by a
    // background fold that read the transcript before it started. The row sits
    // inside the window on purpose — the bound check passes, so only the
    // ownership clause can refuse this publish.
    insert_row(
        &db,
        "compaction",
        LAST_ROW + 1,
        "{\"role\":\"compaction\",\"time\":{\"created\":8},\"status\":\"running\",\
         \"reason\":\"manual\",\"summary\":\"\",\"recent\":\"\"}",
    )
    .await;
    let (window, _) = CheckpointWindow::read(&db, SESSION, SUMMARIZED.0, LAST_ROW + 1)
        .await
        .expect("read checkpoint window");

    let published = EventBus::new(db.clone())
        .publish_quiet_checkpoint(quiet_fold(), &window)
        .await
        .expect("publish quiet checkpoint");
    assert!(
        !published,
        "a session with a running compaction must refuse a quiet checkpoint"
    );
    assert_eq!(
        count_rows(&db, "compaction", Some("completed")).await,
        0,
        "no settled checkpoint may appear next to the running one"
    );
    assert_eq!(
        count_rows(&db, "compaction", Some("running")).await,
        1,
        "the in-flight compaction row must be untouched"
    );
}

#[tokio::test]
async fn publish_fork_with_notice_scrubs_persisted_events_and_keeps_atomic_sequence() {
    let db = seeded_session().await;
    let bus = EventBus::new(db.clone());
    let mut rx = bus.subscribe();

    let forked = "ses_quiet_fold_forked";
    let fork_secret = "Bearer sk-ant-api03-1234567890abcdef1234567890";
    let notice_secret = "sk-ant-api03-abcdef1234567890abcdef1234567890";

    let fork = SessionEventData::SessionForked {
        session_id: forked.to_owned(),
        parent_id: SESSION.to_owned(),
        boundary: ForkBoundary::Through {
            message_id: format!("msg_user_{LAST_ROW}"),
        },
        instructions: Some(serde_json::json!({
            "auth": format!("Authorization: {fork_secret}")
        })),
        instruction_entries: None,
    };
    let notice = SessionEventData::InboxEnqueued {
        session_id: forked.to_owned(),
        inbox_id: format!("msg_fork_notice_{forked}"),
        item: Item::Synthetic {
            payload: SyntheticPayload {
                text: format!("Forked with {notice_secret}"),
                description: Some("Fork notice".to_owned()),
                metadata: None,
            },
            delivery: Delivery::Steer,
        },
    };

    bus.publish_fork_with_notice(fork, notice)
        .await
        .expect("publish fork with notice");

    // Verify raw persisted rows in `event` are scrubbed and sequenced atomically.
    let conn = db.acquire().await.expect("connection pool");
    let mut rows = conn
        .query(
            "SELECT seq, type, data FROM event WHERE aggregate_id = ?1 ORDER BY seq ASC",
            [forked],
        )
        .await
        .expect("query persisted fork events");
    let mut persisted = Vec::new();
    while let Some(row) = rows.next().await.expect("next persisted fork event") {
        persisted.push((
            row.get::<i64>(0).expect("seq"),
            row.get::<String>(1).expect("type"),
            row.get::<String>(2).expect("data"),
        ));
    }
    drop(rows);
    drop(conn);

    assert_eq!(persisted.len(), 2, "fork and notice commit as two rows");
    assert_eq!(persisted[0].0, 0);
    assert_eq!(persisted[0].1, "session.forked@v2");
    assert!(
        !persisted[0].2.contains(fork_secret),
        "fork event.data must not persist raw secret"
    );
    assert!(
        persisted[0].2.contains("Bearer [REDACTED_SECRET]"),
        "fork event.data must contain scrubbed placeholder"
    );

    assert_eq!(persisted[1].0, 1);
    assert_eq!(persisted[1].1, "session.inbox.enqueued@v1");
    assert!(
        !persisted[1].2.contains(notice_secret),
        "notice event.data must not persist raw secret"
    );
    assert!(
        persisted[1].2.contains("[REDACTED_SECRET]"),
        "notice event.data must contain scrubbed placeholder"
    );

    // Verify `event_log` replay preserves atomic sequence numbers and redacted payloads.
    let replayed = bus
        .event_log(forked, -1, 10)
        .await
        .expect("replay fork event log");
    assert_eq!(replayed.len(), 2);
    assert_eq!(replayed[0].kind, "session.forked");
    assert_eq!(replayed[0].durable.as_ref().expect("fork durable").seq, 0);
    assert_eq!(
        replayed[0].durable.as_ref().expect("fork durable").version,
        2
    );
    assert_eq!(
        replayed[0].data["instructions"]["auth"],
        "Authorization: Bearer [REDACTED_SECRET]"
    );

    assert_eq!(replayed[1].kind, "session.inbox.enqueued");
    assert_eq!(replayed[1].durable.as_ref().expect("notice durable").seq, 1);
    assert_eq!(
        replayed[1]
            .durable
            .as_ref()
            .expect("notice durable")
            .version,
        1
    );
    assert_eq!(
        replayed[1].data["item"]["payload"]["text"],
        "Forked with [REDACTED_SECRET]"
    );

    // Verify live broadcast matches the scrubbed fork + notice sequence.
    let live_fork = rx.try_recv().expect("live fork broadcast");
    let live_notice = rx.try_recv().expect("live notice broadcast");
    assert_eq!(
        live_fork.durable.as_ref().expect("live fork durable").seq,
        0
    );
    assert_eq!(
        live_fork.data["instructions"]["auth"],
        "Authorization: Bearer [REDACTED_SECRET]"
    );
    assert_eq!(
        live_notice
            .durable
            .as_ref()
            .expect("live notice durable")
            .seq,
        1
    );
    assert_eq!(
        live_notice.data["item"]["payload"]["text"],
        "Forked with [REDACTED_SECRET]"
    );
}
