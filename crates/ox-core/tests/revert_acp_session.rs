//! Integration tests for `acp_session` cleanup during session revert projection.

use anyhow::Result;
use ox_core::event_bus::EventBus;
use ox_db::Db;
use ox_schema::event::{SessionEventData, SessionRevert};
use ox_schema::support::LocationRef;

async fn create_session(bus: &EventBus, session_id: &str) -> Result<()> {
    bus.publish(SessionEventData::SessionCreated {
        session_id: session_id.to_owned(),
        project_id: "proj-revert".to_owned(),
        location: LocationRef {
            directory: "/tmp/revert-test".to_owned(),
            workspace_id: None,
        },
        subpath: None,
        parent_id: None,
        slug: format!("slug-{session_id}"),
        title: Some(format!("Session {session_id}")),
        agent: None,
        model: None,
        metadata: None,
        permissions: None,
        version: "1".to_owned(),
    })
    .await
}

async fn insert_acp_session(db: &Db, session_id: &str, remote_session_id: &str) -> Result<()> {
    let conn = db.acquire_write().await?;
    conn.execute(
        "INSERT INTO acp_session
         (session_id, provider, remote_session_id, cwd, remote_model, remote_mode,
          capabilities_json, last_synced_seq, time_created, time_updated)
         VALUES (?1, 'agy', ?2, '/tmp/revert-test', 'gemini-4-neon', 'auto', '{}', 5, 1000, 1000)",
        (session_id, remote_session_id),
    )
    .await?;
    Ok(())
}

async fn read_session_revert(db: &Db, session_id: &str) -> Result<Option<String>> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare("SELECT revert FROM session_v2 WHERE id = ?1")
        .await?;
    let row = ox_db::optional(&mut stmt, [session_id])
        .await?
        .expect("session_v2 row must exist");
    Ok(row.get::<Option<String>>(0)?)
}

async fn read_acp_remote_session_id(db: &Db, session_id: &str) -> Result<Option<String>> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare("SELECT remote_session_id FROM acp_session WHERE session_id = ?1")
        .await?;
    let Some(row) = ox_db::optional(&mut stmt, [session_id]).await? else {
        return Ok(None);
    };
    Ok(Some(row.get::<String>(0)?))
}

#[tokio::test]
async fn revert_cleared_keeps_acp_session_and_committed_deletes_only_target() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let bus = EventBus::new(db.clone());

    let target_id = "ses-revert-target";
    let control_id = "ses-revert-control";
    create_session(&bus, target_id).await?;
    create_session(&bus, control_id).await?;
    insert_acp_session(&db, target_id, "remote-target").await?;
    insert_acp_session(&db, control_id, "remote-control").await?;

    let revert = SessionRevert {
        message_id: "msg-1".to_owned(),
        part_id: None,
        snapshot: None,
        files: None,
    };

    // Stage then clear: revert column clears, acp_session bindings remain intact.
    bus.publish(SessionEventData::SessionRevertStaged {
        session_id: target_id.to_owned(),
        revert: revert.clone(),
    })
    .await?;
    assert!(
        read_session_revert(&db, target_id).await?.is_some(),
        "staging a revert must populate session_v2.revert"
    );

    bus.publish(SessionEventData::SessionRevertCleared {
        session_id: target_id.to_owned(),
    })
    .await?;
    assert_eq!(
        read_session_revert(&db, target_id).await?,
        None,
        "clearing a revert must reset session_v2.revert to NULL"
    );
    assert_eq!(
        read_acp_remote_session_id(&db, target_id).await?.as_deref(),
        Some("remote-target"),
        "SessionRevertCleared must preserve target acp_session binding"
    );
    assert_eq!(
        read_acp_remote_session_id(&db, control_id)
            .await?
            .as_deref(),
        Some("remote-control"),
        "SessionRevertCleared must not affect unrelated acp_session binding"
    );

    // Stage then commit: revert column clears and only target's acp_session row is deleted.
    bus.publish(SessionEventData::SessionRevertStaged {
        session_id: target_id.to_owned(),
        revert,
    })
    .await?;
    assert!(
        read_session_revert(&db, target_id).await?.is_some(),
        "re-staging a revert must populate session_v2.revert"
    );

    bus.publish(SessionEventData::SessionRevertCommitted {
        session_id: target_id.to_owned(),
        to: "msg-1".to_owned(),
    })
    .await?;
    assert_eq!(
        read_session_revert(&db, target_id).await?,
        None,
        "committing a revert must reset session_v2.revert to NULL"
    );
    assert_eq!(
        read_acp_remote_session_id(&db, target_id).await?,
        None,
        "SessionRevertCommitted must delete target acp_session binding"
    );
    assert_eq!(
        read_acp_remote_session_id(&db, control_id)
            .await?
            .as_deref(),
        Some("remote-control"),
        "SessionRevertCommitted must leave unrelated acp_session bindings untouched"
    );

    Ok(())
}

#[tokio::test]
async fn revert_committed_without_acp_session_row_succeeds() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let bus = EventBus::new(db.clone());

    let session_id = "ses-no-acp";
    create_session(&bus, session_id).await?;
    bus.publish(SessionEventData::SessionRevertStaged {
        session_id: session_id.to_owned(),
        revert: SessionRevert {
            message_id: "msg-1".to_owned(),
            part_id: None,
            snapshot: None,
            files: None,
        },
    })
    .await?;

    bus.publish(SessionEventData::SessionRevertCommitted {
        session_id: session_id.to_owned(),
        to: "msg-1".to_owned(),
    })
    .await?;

    assert_eq!(
        read_session_revert(&db, session_id).await?,
        None,
        "committing a revert without an acp_session row must still clear session_v2.revert"
    );
    assert_eq!(
        read_acp_remote_session_id(&db, session_id).await?,
        None,
        "session without an acp_session row must remain absent after revert commit"
    );

    Ok(())
}
