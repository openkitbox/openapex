use std::sync::Arc;

use anyhow::Context;
use ox_core::config::Config;
use ox_engine::runner::{Live, ServiceSet, ToolRegistry};
use ox_llm::model_catalog::ModelCatalog;
use ox_tools::automation::AutomationService;

use super::*;
use crate::automation_wiring::{AutomationHost, GrantBook};

async fn host() -> Result<(Db, Arc<AutomationHost>)> {
    host_with_grants(Arc::new(GrantBook::default())).await
}

async fn host_with_grants(grants: Arc<GrantBook>) -> Result<(Db, Arc<AutomationHost>)> {
    let db = Db::open_in_memory().await?;
    db.acquire().await?.execute(
        "INSERT INTO session_v2 (id, project_id, slug, directory, version, time_created, time_updated)
         VALUES ('owner','project','test','/','1',1,1)",
        (),
    ).await?;
    let (host, live) = AutomationHost::new(db.clone(), grants);
    let config = Config {
        automations: true,
        ..Config::default()
    };
    let services = ServiceSet {
        chat: crate::chat_transport(&config)?,
        model_catalog: ModelCatalog::new(&config.llm),
        config: Arc::new(config),
        mcp: Arc::new(ox_mcp::Hub::empty()),
        tools: Arc::new(ToolRegistry::new()),
    };
    live.get_or_init(|| Arc::new(Live::new(services)));
    Ok((db, host))
}

fn request() -> Value {
    json!({
        "name":"report", "trigger":{"type":"at", "at":"2100-01-01T00:00:00Z"},
        "action":{"type":"prompt", "prompt":"report"}, "expires":"2100-01-01T00:00:00Z"
    })
}

#[tokio::test]
async fn expiry_is_inclusive_on_creation_for_both_paths() -> Result<()> {
    let (db, host) = host().await?;
    for (expiry, accepted) in [
        ("2099-12-31T23:59:59.999Z", false),
        ("2100-01-01T00:00:00Z", true),
        ("2100-01-01T00:00:00.001Z", true),
    ] {
        let mut input = request();
        input["expires"] = json!(expiry);
        let tool = host.create("owner", &input).await;
        input["sessionID"] = json!("owner");
        let body = serde_json::from_value(input)?;
        let http = build_info(&db, body, "/", "project", "UTC", 0).await;
        assert_eq!(tool.is_ok(), accepted, "tool: {expiry}");
        assert_eq!(http.is_ok(), accepted, "HTTP: {expiry}");
        if accepted {
            let created = tool?;
            assert_eq!(created["expires"], info_to_value(&http?)["expires"]);
            assert!(created["expires"].is_number() && created.get("expiresAt").is_none());
        } else {
            assert_eq!(
                tool.expect_err("expired").to_string(),
                http.expect_err("expired").to_string()
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn status_changes_report_persisted_snapshots_and_reject_done() -> Result<()> {
    let (db, host) = host().await?;
    let store = AutomationStore::new(&db);
    let created = host.create("owner", &request()).await?;
    let id = created["id"].as_str().context("missing id")?;
    for (previous, status, time) in [
        (Status::Active, Status::Paused, 1),
        (Status::Paused, Status::Active, 2),
    ] {
        assert!(store.set_status(id, previous, time, 0).await?);
        let result = if status == Status::Paused {
            host.pause("owner", id).await?
        } else {
            host.resume("owner", id).await?
        };
        let row = store.get(id).await?.context("missing row")?;
        assert_eq!(row.status, status);
        assert_eq!(result, info_to_value(&row));
        assert!(row.time.updated > time, "must not save the stale snapshot");
    }
    assert!(store.set_status(id, Status::Done, 3, 0).await?);
    assert!(host.pause("owner", id).await.is_err());
    assert!(host.resume("owner", id).await.is_err());
    assert_eq!(
        store.get(id).await?.context("missing row")?.status,
        Status::Done
    );
    Ok(())
}

#[tokio::test]
async fn delete_is_project_scoped_and_waits_for_the_writer() -> Result<()> {
    use std::time::Duration;

    let (db, host) = host().await?;
    db.acquire_write().await?.execute(
        "INSERT INTO session_v2 (id, project_id, slug, directory, version, time_created, time_updated)
         VALUES ('other','foreign','test','/','1',1,1)",
        (),
    ).await?;
    let store = AutomationStore::new(&db);
    let created = host.create("owner", &request()).await?;
    let id = created["id"].as_str().context("missing id")?;
    let denied = host.delete("other", id).await.expect_err("wrong project");
    assert_eq!(
        denied.to_string(),
        format!("automation {id} does not exist in this project")
    );
    assert!(
        store.get(id).await?.is_some(),
        "foreign delete removed the row"
    );

    let tx = db.begin().await?;
    // Shorten the driver's lock window only on the spare test connection.
    db.acquire()
        .await?
        .busy_timeout(Duration::from_millis(10))?;
    let mut removal = host.delete("owner", id);
    if let Ok(result) = tokio::time::timeout(Duration::from_millis(200), &mut removal).await {
        panic!("delete should have queued behind the writer: {result:?}");
    }
    tx.rollback().await?;
    let result = tokio::time::timeout(Duration::from_secs(2), removal).await??;
    assert_eq!(result, json!({"id": id, "removed": true}));
    assert!(store.get(id).await?.is_none(), "delete left the row behind");
    assert!(!store.delete(id).await?, "a repeated delete must miss");
    assert!(host.delete("owner", id).await.is_err(), "removed twice");
    Ok(())
}

#[tokio::test]
async fn a_requested_action_is_not_an_approval() -> Result<()> {
    use ox_automation::action::{Authorizer, Grant, RunTicket};

    let book = Arc::new(GrantBook::default());
    let (_db, host) = host_with_grants(Arc::clone(&book)).await?;
    for (action, grant) in [
        (json!({"type":"shell", "command":"true"}), Grant::Shell),
        (json!({"type":"code", "code":"return null"}), Grant::Execute),
        (
            json!({"type":"prompt", "prompt":"report"}),
            Grant::Session("owner"),
        ),
    ] {
        let mut input = request();
        input["action"] = action;
        let created = host.create("owner", &input).await?;
        let ticket = RunTicket {
            id: created["id"].as_str().context("missing id")?,
            run_count: 1,
        };
        assert!(!book.allows(&ticket, grant), "implicit grant: {grant:?}");
    }
    Ok(())
}

#[tokio::test]
async fn tool_persists_the_same_first_due_as_http() -> Result<()> {
    let (db, host) = host().await?;
    for trigger in [
        json!({"type":"at", "at":"2100-01-01T00:00:00Z"}),
        json!({"type":"every", "every":"30m"}),
        json!({"type":"every", "every":"1800000"}),
        json!({"type":"cron", "cron":"0 9 * * *", "tz":"UTC"}),
    ] {
        let mut input = json!({
            "name":"check", "trigger":trigger, "action":{"type":"prompt", "prompt":"report"}
        });
        let created = host.create("owner", &input).await?;
        let id = created["id"].as_str().context("missing created id")?;
        let row = AutomationStore::new(&db)
            .get(id)
            .await?
            .context("not persisted")?;
        // Bare milliseconds are a tool spelling; HTTP requires a unit.
        if trigger["every"] == "1800000" {
            input["trigger"]["every"] = json!("1800000ms");
        }
        input["sessionID"] = json!("owner");
        let body = serde_json::from_value(input)?;
        let http = build_info(&db, body, "/", "project", "UTC", row.time.created).await?;
        let due = http
            .next_due_at
            .context("HTTP creation must schedule a timer")?;
        assert_eq!(row.next_due_at, Some(due), "{trigger}");
        assert_eq!(created["nextDueAt"], due, "{trigger}");
        match row.trigger {
            Trigger::At { .. } => assert_eq!(due, 4_102_444_800_000, "{trigger}"),
            Trigger::Every { .. } => assert_eq!(due, row.time.created + 1_800_000, "{trigger}"),
            _ => assert!(due > row.time.created, "{trigger}"),
        }
    }
    Ok(())
}
