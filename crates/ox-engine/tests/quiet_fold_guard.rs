//! The quiet-checkpoint publish guard, driven through the real publish path.
//!
//! `publish_quiet_checkpoint` refuses to record a background fold when the rows
//! it stands in for were rewritten underneath it, or when any row landed past
//! them, and accepts it when the session merely moved on inside the window the
//! fold read. These tests publish through [`EventBus`] against a seeded
//! `session_message` table, so the guard, the projector and the commit are the
//! production ones.

use ox_core::checkpoint_window::CheckpointWindow;
use ox_core::event_bus::EventBus;
use ox_db::Db;
use ox_schema::event::SessionEventData;
use ox_schema::message::CompactionReason;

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
