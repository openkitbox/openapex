use std::sync::Arc;

use anyhow::Context;
use ox_core::config::Config;
use ox_db::Db;
use ox_engine::runner::{Live, ServiceSet, ToolRegistry};
use ox_llm::model_catalog::ModelCatalog;
use ox_tools::automation::AutomationService;

use super::*;
use crate::automation_host::{AutomationHost, RunningBook};

async fn host() -> Result<(Db, Arc<AutomationHost>)> {
    host_with_grants(true).await
}

async fn host_without_grants() -> Result<(Db, Arc<AutomationHost>)> {
    host_with_grants(false).await
}

async fn host_with_grants(seed_grants: bool) -> Result<(Db, Arc<AutomationHost>)> {
    let db = Db::open_in_memory().await?;
    db.acquire().await?.execute(
            "INSERT OR IGNORE INTO session_v2 (id, project_id, slug, directory, version, time_created, time_updated)
             VALUES ('owner','project','test','/','1',1,1)",
            (),
        )
        .await?;
    let (host, live, permissions) =
        AutomationHost::new(db.clone(), Arc::new(RunningBook::default()));
    let config = Config {
        automations: true,
        ..Config::default()
    };
    let services = ServiceSet {
        chat: crate::chat_transport(&config)?,
        model_catalog: ModelCatalog::new(&config.llm),
        config: Arc::new(config),
        mcp: Arc::new(ox_mcp::Hub::empty()),
        acp: Arc::new(ox_acp_client::AcpHub::empty(std::path::PathBuf::from("/"))),
        tools: Arc::new(ToolRegistry::new()),
        embedder: None,
    };
    live.get_or_init(|| Arc::new(Live::new(services)));
    let permission_service = Arc::new(ox_engine::permission::PermissionService::new(
        db.clone(),
        ox_core::event_bus::EventBus::new(db.clone()),
        tokio_util::sync::CancellationToken::new(),
    ));
    let _ = permissions.set(Arc::clone(&permission_service));
    if seed_grants {
        for operation in ["create", "update"] {
            for kind in ["prompt", "code", "shell"] {
                let resource = ox_engine::permission::extract::automation_resource(
                    operation,
                    kind,
                    Some("owner"),
                );
                permission_service
                    .saved()
                    .save("project", &format!("automation_{operation}"), &[resource])
                    .await?;
            }
        }
        for operation in ["create", "update"] {
            for tool in ["read", "grep"] {
                let resource = format!("automation/{operation}/code/owner/tool/{tool}");
                permission_service
                    .saved()
                    .save("project", &format!("automation_{operation}"), &[resource])
                    .await?;
            }
        }
    }
    Ok((db, host))
}

fn request() -> Value {
    json!({
        "name":"report", "trigger":{"type":"at", "at":"2100-01-01T00:00:00Z"},
        "action":{"type":"prompt", "prompt":"report"}, "expires":"2100-01-01T00:00:00Z"
    })
}

fn http_create(body: CreateBody, project_id: &str, zone: &str, now: i64) -> Result<Info> {
    automation_plan::create_info(
        CreateFields {
            name: body.name,
            trigger: body.trigger,
            action: body.action,
            expires: body.expires,
            timeout: body.timeout.map(TimeoutChange::Set),
            state: body.state,
        },
        CreateScope {
            project_id,
            session_id: body.session_id.as_deref(),
            directory: "/",
            zone,
            now_ms: now,
        },
        automation_plan::parse_http_time,
        automation_plan::http_interval,
    )
}

#[tokio::test]
async fn expiry_is_inclusive_on_creation_for_both_paths() -> Result<()> {
    let (_db, host) = host().await?;
    for (expiry, accepted) in [
        ("2099-12-31T23:59:59.999Z", false),
        ("2100-01-01T00:00:00Z", true),
        ("2100-01-01T00:00:00.001Z", true),
    ] {
        let mut input = request();
        input["expires"] = json!(expiry);
        let tool = host.create("owner", &input).await;
        input["sessionID"] = json!("owner");
        let body: CreateBody = serde_json::from_value(input)?;
        let http = http_create(body, "project", "UTC", 0);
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
async fn unattended_high_risk_creation_requires_a_persisted_permission_receipt() -> Result<()> {
    let (_db, host) = host_without_grants().await?;
    let error = host
        .create(
            "owner",
            &json!({
                "name": "shell",
                "trigger": {"type":"at", "at":"2100-01-01T00:00:00Z"},
                "action": {"type":"shell", "command":"true"}
            }),
        )
        .await
        .expect_err("shell automation must not receive an implicit grant");
    assert!(error.to_string().to_lowercase().contains("permission"));
    Ok(())
}

#[tokio::test]
async fn code_creation_requires_a_receipt_for_each_scanned_tool() -> Result<()> {
    let (db, host) = host().await?;
    db.acquire()
        .await?
        .execute(
            "DELETE FROM permission_saved WHERE resource = 'automation/create/code/owner/tool/read'",
            (),
        )
        .await?;
    let error = host
        .create(
            "owner",
            &json!({
                "name": "code",
                "trigger": {"type":"at", "at":"2100-01-01T00:00:00Z"},
                "action": {"type":"code","code":"tools.read({path: \"README.md\"});"}
            }),
        )
        .await
        .expect_err("code automation must require each scanned tool receipt");
    assert!(error.to_string().contains("tool/read"));
    Ok(())
}
#[tokio::test]
async fn update_requires_a_new_persisted_receipt_when_the_action_changes() -> Result<()> {
    let (db, host) = host().await?;
    let created = host
        .create(
            "owner",
            &json!({
                "name": "prompt",
                "trigger": {"type":"at", "at":"2100-01-01T00:00:00Z"},
                "action": {"type":"prompt", "prompt":"report"}
            }),
        )
        .await?;
    let id = created["id"].as_str().context("missing id")?.to_owned();
    db.acquire()
        .await?
        .execute(
            "DELETE FROM permission_saved WHERE project_id = 'project'",
            (),
        )
        .await?;
    let error = host
        .update(
            "owner",
            &json!({
                "id": id,
                "action": {"type":"shell", "command":"true"}
            }),
        )
        .await
        .expect_err("changed action must require a new persisted receipt");
    assert!(error.to_string().to_lowercase().contains("permission"));
    Ok(())
}

#[tokio::test]
async fn trigger_only_update_retains_grant_without_a_new_receipt() -> Result<()> {
    let (db, host) = host().await?;
    let created = host
        .create(
            "owner",
            &json!({
                "name": "shell",
                "trigger": {"type":"every", "every":"30m"},
                "action": {"type":"shell", "command":"true"}
            }),
        )
        .await?;
    let id = created["id"].as_str().context("missing id")?.to_owned();
    let before = AutomationStore::new(&db)
        .get(&id)
        .await?
        .context("missing row before update")?;
    let grant = before.grant.clone().context("missing creation grant")?;

    db.acquire()
        .await?
        .execute(
            "DELETE FROM permission_saved WHERE project_id = 'project'",
            (),
        )
        .await?;

    let updated = host
        .update(
            "owner",
            &json!({
                "id": id,
                "trigger": {"type":"every", "every":"45m"}
            }),
        )
        .await?;
    assert_eq!(updated["trigger"]["every"], "45m");

    let after = AutomationStore::new(&db)
        .get(&id)
        .await?
        .context("missing row after update")?;
    assert_eq!(after.grant, Some(grant));
    Ok(())
}

#[tokio::test]
async fn a_requested_action_is_persisted_with_its_grant() -> Result<()> {
    let (db, host) = host().await?;
    let created = host
        .create(
            "owner",
            &json!({
                "name": "shell",
                "trigger": {"type":"at", "at":"2100-01-01T00:00:00Z"},
                "action": {"type":"shell", "command":"true"}
            }),
        )
        .await?;
    let id = created["id"].as_str().context("missing id")?;
    let stored = AutomationStore::new(&db)
        .get(id)
        .await?
        .context("missing row")?;
    assert_eq!(stored.grant.as_ref().map(|grant| grant.shell), Some(true));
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
        let body: CreateBody = serde_json::from_value(input)?;
        let http = http_create(body, "project", "UTC", row.time.created)?;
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

async fn host_with_config(
    automations: bool,
    running: Arc<RunningBook>,
) -> Result<(Db, Arc<AutomationHost>)> {
    let db = Db::open_in_memory().await?;
    db.acquire().await?.execute(
            "INSERT OR IGNORE INTO session_v2 (id, project_id, slug, directory, version, time_created, time_updated)
             VALUES ('owner','project','test','/','1',1,1)",
            (),
        )
        .await?;
    let (host, live, permissions) = AutomationHost::new(db.clone(), running);
    let config = Config {
        automations,
        ..Config::default()
    };
    let services = ServiceSet {
        chat: crate::chat_transport(&config)?,
        model_catalog: ModelCatalog::new(&config.llm),
        config: Arc::new(config),
        mcp: Arc::new(ox_mcp::Hub::empty()),
        acp: Arc::new(ox_acp_client::AcpHub::empty(std::path::PathBuf::from("/"))),
        tools: Arc::new(ToolRegistry::new()),
        embedder: None,
    };
    live.get_or_init(|| Arc::new(Live::new(services)));
    let permission_service = Arc::new(ox_engine::permission::PermissionService::new(
        db.clone(),
        ox_core::event_bus::EventBus::new(db.clone()),
        tokio_util::sync::CancellationToken::new(),
    ));
    let _ = permissions.set(Arc::clone(&permission_service));
    for kind in ["prompt", "code", "shell"] {
        let resource =
            ox_engine::permission::extract::automation_resource("create", kind, Some("owner"));
        permission_service
            .saved()
            .save("project", "automation_create", &[resource])
            .await?;
    }
    Ok((db, host))
}

#[tokio::test]
async fn create_persists_timeout_state_and_directory_shape() -> Result<()> {
    let (db, host) = host().await?;
    let created = host
        .create(
            "owner",
            &json!({
                "name": "check",
                "trigger": {"type":"every","every":"30m"},
                "action": {"type":"code","code":"return null"},
                "timeout": "10 minutes",
                "state": {"count": 3}
            }),
        )
        .await?;
    assert_eq!(created["timeout"], "10 minutes");
    assert_eq!(created["state"], json!({"count": 3}));
    assert_eq!(created["directory"], "/");
    assert!(
        created.get("running").is_none(),
        "idle automation must omit running"
    );
    let id = created["id"].as_str().context("missing id")?;
    let stored = AutomationStore::new(&db)
        .get(id)
        .await?
        .context("missing row")?;
    assert_eq!(stored.timeout.as_deref(), Some("10 minutes"));
    assert_eq!(stored.state, Some(json!({"count": 3})));

    let body: CreateBody = serde_json::from_value(json!({
        "name": "http",
        "trigger": {"type":"every","every":"30m"},
        "action": {"type":"prompt","prompt":"go","to":{"session":"owner"}},
        "directory": "/tmp",
        "sessionID": "owner",
        "timeout": "not-a-duration"
    }))?;
    let error = http_create(body, "project", "UTC", 0).expect_err("prompt timeout must fail");
    assert_eq!(
        error.to_string(),
        "timeout is only allowed for code and shell actions"
    );

    let mut empty = request();
    empty["name"] = json!("  ");
    assert_eq!(
        http_create(serde_json::from_value(empty)?, "project", "UTC", 0)
            .expect_err("blank name")
            .to_string(),
        "name must not be empty"
    );

    let mut event = request();
    event["trigger"] = json!({"type":"event","server":"srv","event":"evt"});
    let event = http_create(serde_json::from_value(event)?, "project", "UTC", 0)?;
    assert_eq!(event.next_due_at, None);
    assert_eq!(event.status, Status::Active);
    Ok(())
}

#[tokio::test]
async fn update_merges_fields_and_preserves_identity() -> Result<()> {
    let (db, host) = host().await?;
    let created = host
        .create(
            "owner",
            &json!({
                "name": "old",
                "trigger": {"type":"every","every":"30m"},
                "action": {"type":"code","code":"return null"},
                "expires": "2100-01-01T00:00:00Z",
                "timeout": "10 minutes",
                "state": {"old": true}
            }),
        )
        .await?;
    let id = created["id"].as_str().context("missing id")?.to_owned();
    let updated = host
        .update(
            "owner",
            &json!({
                "id": id,
                "name": "new",
                "expires": false,
                "timeout": false,
                "state": null
            }),
        )
        .await?;
    assert_eq!(updated["id"], id);
    assert_eq!(updated["name"], "new");
    assert_eq!(updated["sessionID"], "owner");
    assert_eq!(updated["runCount"], 0);
    assert!(updated.get("expires").is_none(), "false clears expires");
    assert!(updated.get("timeout").is_none(), "false clears timeout");
    assert!(updated.get("state").is_none(), "null clears state");
    assert_eq!(updated["trigger"], created["trigger"]);

    let kept = host
        .update("owner", &json!({"id": id, "state": {"kept": 1}}))
        .await?;
    assert_eq!(kept["state"], json!({"kept": 1}));
    let untouched = host
        .update("owner", &json!({"id": id, "name": "again"}))
        .await?;
    assert_eq!(untouched["state"], json!({"kept": 1}));
    let stored = AutomationStore::new(&db)
        .get(&id)
        .await?
        .context("missing row")?;
    assert_eq!(stored.expires_at, None);
    assert_eq!(stored.timeout, None);
    Ok(())
}

#[tokio::test]
async fn update_follows_done_paused_and_revival_rules() -> Result<()> {
    let (db, host) = host().await?;
    let store = AutomationStore::new(&db);
    let created = host
        .create(
            "owner",
            &json!({
                "name": "repeat",
                "trigger": {"type":"every","every":"30m"},
                "action": {"type":"prompt","prompt":"report"}
            }),
        )
        .await?;
    let id = created["id"].as_str().context("missing id")?.to_owned();
    assert!(store.set_status(&id, Status::Done, 1, 0).await?);
    let revived = host
        .update(
            "owner",
            &json!({"id": id, "expires": "2100-01-01T00:00:00Z"}),
        )
        .await?;
    assert_eq!(revived["status"], "active");
    assert!(revived["nextDueAt"].as_i64().is_some());

    let paused = host.pause("owner", &id).await?;
    assert_eq!(paused["status"], "paused");
    let due = paused["nextDueAt"].as_i64().context("paused due")?;
    let still_paused = host
        .update(
            "owner",
            &json!({
                "id": id,
                "trigger": {"type":"every","every":"45m"},
                "expires": "2100-01-01T00:00:00Z"
            }),
        )
        .await?;
    assert_eq!(still_paused["status"], "paused");
    assert_ne!(still_paused["nextDueAt"].as_i64(), Some(due));

    let at = host
        .create(
            "owner",
            &json!({
                "name": "once",
                "trigger": {"type":"at","at":"2100-01-01T00:00:00Z"},
                "action": {"type":"prompt","prompt":"report"}
            }),
        )
        .await?;
    let at_id = at["id"].as_str().context("missing at id")?.to_owned();
    assert!(store.set_status(&at_id, Status::Done, 2, 0).await?);
    let still_done = host
        .update(
            "owner",
            &json!({"id": at_id, "expires": "2100-01-01T01:00:00Z"}),
        )
        .await?;
    assert_eq!(still_done["status"], "done");

    let watch = automation_plan::create_info(
        CreateFields {
            name: "watch".to_owned(),
            trigger: Trigger::Event {
                server: "srv".to_owned(),
                event: "evt".to_owned(),
                args: None,
            },
            action: Action::Prompt {
                prompt: "report".to_owned(),
                to: Some(ox_automation::types::Target::Session {
                    session: "owner".to_owned(),
                }),
            },
            expires: None,
            timeout: None,
            state: None,
        },
        CreateScope {
            project_id: "project",
            session_id: Some("owner"),
            directory: "/",
            zone: "UTC",
            now_ms: id::now_millis(),
        },
        automation_plan::parse_tool_expiry,
        automation_plan::tool_interval,
    )?;
    let watch_id = watch.id.clone();
    store.insert(&watch).await?;
    let retained_watch = host
        .update(
            "owner",
            &json!({"id": watch_id, "expires": "2100-01-01T00:00:00Z"}),
        )
        .await?;
    assert_eq!(retained_watch["trigger"]["type"], "event");
    assert!(retained_watch.get("nextDueAt").is_none());
    Ok(())
}

#[tokio::test]
async fn tool_rejects_new_event_triggers_and_timer_to_event_updates() -> Result<()> {
    let (_db, host) = host().await?;
    let create_error = host
        .create(
            "owner",
            &json!({
                "name": "watch",
                "trigger": {"type":"event","server":"srv","event":"evt"},
                "action": {"type":"prompt","prompt":"report"}
            }),
        )
        .await
        .expect_err("new event triggers must be tool-rejected");
    assert_eq!(
        create_error.to_string(),
        "Create an event automation from a tool call in a local session"
    );

    let timer = host.create("owner", &request()).await?;
    let timer_id = timer["id"].as_str().context("missing timer id")?;
    let update_error = host
        .update(
            "owner",
            &json!({
                "id": timer_id,
                "trigger": {"type":"event","server":"srv","event":"evt"}
            }),
        )
        .await
        .expect_err("timer to event updates must be tool-rejected");
    assert_eq!(
        update_error.to_string(),
        "Create or update an event automation from a tool call in a local session"
    );
    Ok(())
}

#[tokio::test]
async fn update_rejects_expires_first_and_prompt_timeout_switch() -> Result<()> {
    let (db, host) = host().await?;
    let _ = db;
    let created = host
        .create(
            "owner",
            &json!({
                "name": "check",
                "trigger": {"type":"every","every":"30m"},
                "action": {"type":"code","code":"return null"},
                "timeout": "10 minutes"
            }),
        )
        .await?;
    let id = created["id"].as_str().context("missing id")?.to_owned();
    let expired = host
        .update(
            "owner",
            &json!({
                "id": id,
                "trigger": {"type":"every","every":"2h"},
                "expires": "not-a-time"
            }),
        )
        .await
        .expect_err("invalid expiry");
    assert!(expired.to_string().contains("invalid"), "{expired}");
    let first = host
        .update(
            "owner",
            &json!({
                "id": id,
                "expires": "2000-01-01T00:00:00Z"
            }),
        )
        .await
        .expect_err("expiry after next run");
    assert_eq!(
        first.to_string(),
        "The automation expires before it first runs"
    );

    let switched = host
        .update(
            "owner",
            &json!({
                "id": id,
                "action": {"type":"prompt","prompt":"report"}
            }),
        )
        .await
        .expect_err("prompt switch keeps timeout");
    assert_eq!(
        switched.to_string(),
        "timeout is only allowed for code and shell actions; pass timeout: false when switching to prompt"
    );
    let cleared = host
        .update(
            "owner",
            &json!({
                "id": id,
                "action": {"type":"code","code":"return null"},
                "timeout": "soon"
            }),
        )
        .await
        .expect_err("invalid timeout");
    assert_eq!(
        cleared.to_string(),
        "Invalid timeout: soon. Use a positive duration like \"10 minutes\", or omit for no limit."
    );
    let prompt_timeout = host
        .create(
            "owner",
            &json!({
                "name": "prompt",
                "trigger": {"type":"every","every":"30m"},
                "action": {"type":"prompt","prompt":"report"},
                "timeout": "5m"
            }),
        )
        .await
        .expect_err("prompt timeout");
    assert_eq!(
        prompt_timeout.to_string(),
        "timeout is only allowed for code and shell actions"
    );
    Ok(())
}

#[tokio::test]
async fn update_is_owner_scoped_for_actions_and_reports_disabled_state() -> Result<()> {
    let (db, host) = host().await?;
    db.acquire().await?.execute(
        "INSERT INTO session_v2 (id, project_id, slug, directory, version, time_created, time_updated)
         VALUES ('other','project','test','/','1',1,1)",
        (),
    ).await?;
    let created = host
        .create(
            "owner",
            &json!({
                "name": "check",
                "trigger": {"type":"every","every":"30m"},
                "action": {"type":"prompt","prompt":"report"}
            }),
        )
        .await?;
    let id = created["id"].as_str().context("missing id")?.to_owned();
    let denied = host
        .update(
            "other",
            &json!({
                "id": id,
                "trigger": {"type":"event","server":"srv","event":"evt"}
            }),
        )
        .await
        .expect_err("non-owner cannot change trigger");
    assert_eq!(
        denied.to_string(),
        "Update this automation from its owning session (owner) to approve the action or trigger"
    );
    let renamed = host
        .update("other", &json!({"id": id, "name": "renamed"}))
        .await?;
    assert_eq!(renamed["name"], "renamed");

    let disabled_running = Arc::new(RunningBook::default());
    let (_disabled_db, disabled) = host_with_config(false, Arc::clone(&disabled_running)).await?;
    let error = disabled
        .create("owner", &request())
        .await
        .expect_err("disabled");
    assert_eq!(
        error.downcast_ref::<HostError>().map(ToString::to_string),
        Some(crate::automation_host::DISABLED_MESSAGE.to_owned())
    );
    let error = disabled.list("owner").await.expect_err("disabled list");
    assert!(matches!(
        error.downcast_ref::<HostError>(),
        Some(HostError::Disabled)
    ));

    let missing = host
        .create("missing", &request())
        .await
        .expect_err("missing session");
    assert!(matches!(
        missing.downcast_ref::<HostError>(),
        Some(HostError::MissingSession(id)) if id == "missing"
    ));
    Ok(())
}

#[tokio::test]
async fn running_overlay_and_list_shape_are_shared() -> Result<()> {
    let running = Arc::new(RunningBook::default());
    let (_db, host) = host_with_config(true, Arc::clone(&running)).await?;
    let created = host
        .create(
            "owner",
            &json!({
                "name": "check",
                "trigger": {"type":"every","every":"30m"},
                "action": {"type":"prompt","prompt":"report"},
                "timeout": null
            }),
        )
        .await
        .expect_err("null timeout must be rejected");
    assert!(created.to_string().contains("string or false"), "{created}");
    let created = host
        .create(
            "owner",
            &json!({
                "name": "check",
                "trigger": {"type":"every","every":"30m"},
                "action": {"type":"prompt","prompt":"report"}
            }),
        )
        .await?;
    let id = created["id"].as_str().context("missing id")?.to_owned();
    let _guard = running.try_begin(&id).context("begin running")?;
    assert!(running.try_begin(&id).is_none(), "exclusive run marker");
    let listed = host.list("owner").await?;
    assert!(listed.get("now").is_some());
    let rows = listed["automations"]
        .as_array()
        .context("automations array")?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["running"], true);
    assert!(host.delete("owner", "aut_none").await.is_err());
    Ok(())
}

#[tokio::test]
async fn update_during_run_preserves_new_schedule_and_state() -> Result<()> {
    use ox_automation::store::FinishResult;

    let (db, host) = host().await?;
    let store = AutomationStore::new(&db);
    let created = host
        .create(
            "owner",
            &json!({
                "name": "check",
                "trigger": {"type":"every","every":"30m"},
                "action": {"type":"code","code":"return null"},
                "timeout": "10 minutes"
            }),
        )
        .await?;
    let id = created["id"].as_str().context("missing id")?.to_owned();
    let claimed_run = store
        .claim_manual(&id, 10, 0)
        .await?
        .context("manual claim")?;
    let updated = host
        .update(
            "owner",
            &json!({
                "id": id,
                "trigger": {"type":"every","every":"60m"},
                "timeout": "20 minutes",
                "state": {"new": true}
            }),
        )
        .await?;
    assert_eq!(updated["runCount"], 1);
    let new_due = updated["nextDueAt"].as_i64().context("new due")?;
    let completion = ox_automation::store::Completion {
        id: &id,
        run_count: claimed_run.run_count,
        status: Status::Active,
        next_due_at: claimed_run.next_due_at,
        retry_at: None,
        outcome: ox_automation::types::Outcome::Fired,
        output: Some("old output".to_owned()),
        state: Some(json!({"old": true})),
        now_ms: 20,
        count_failure: true,
        trigger: &claimed_run.trigger,
        state_snapshot: claimed_run.state.as_ref(),
        expires_snapshot: claimed_run.expires_at,
        fence: None,
    };
    assert_eq!(store.finish(&completion).await?, FinishResult::Applied);
    let fresh = store.get(&id).await?.context("missing fresh row")?;
    assert_eq!(fresh.trigger, updated_trigger(&updated));
    assert_eq!(fresh.state, Some(json!({"new": true})));
    assert_eq!(fresh.next_due_at, Some(new_due));
    assert_eq!(fresh.timeout.as_deref(), Some("20 minutes"));
    assert_eq!(
        fresh.last_outcome,
        Some(ox_automation::types::Outcome::Fired)
    );
    assert_eq!(fresh.last_output.as_deref(), Some("old output"));

    let replay = ox_automation::store::Completion {
        status: Status::Done,
        next_due_at: Some(1),
        outcome: ox_automation::types::Outcome::Failed,
        output: Some("stale".to_owned()),
        state: Some(json!({"stale": true})),
        ..completion
    };
    let _ = store.finish(&replay).await?;
    let after_replay = store.get(&id).await?.context("missing row after replay")?;
    assert_eq!(after_replay.trigger, updated_trigger(&updated));
    assert_eq!(after_replay.state, Some(json!({"new": true})));
    assert_eq!(after_replay.next_due_at, Some(new_due));
    assert_eq!(after_replay.status, Status::Active);
    Ok(())
}

#[tokio::test]
async fn http_and_tool_share_duration_parser_with_http_unit_and_minimum_rules() -> Result<()> {
    let (db, host) = host().await?;
    for (every, expected_ms) in [
        ("5 minutes", 300_000_i64),
        ("1.5h", 5_400_000_i64),
        ("1w", 604_800_000_i64),
    ] {
        let mut input = json!({
            "name": "check",
            "trigger": {"type": "every", "every": every},
            "action": {"type": "prompt", "prompt": "report"}
        });
        let created = host.create("owner", &input).await?;
        let id = created["id"].as_str().context("missing created id")?;
        let row = AutomationStore::new(&db)
            .get(id)
            .await?
            .context("not persisted")?;
        input["sessionID"] = json!("owner");
        let body: CreateBody = serde_json::from_value(input)?;
        let http = http_create(body, "project", "UTC", row.time.created)?;
        assert_eq!(row.next_due_at, Some(row.time.created + expected_ms));
        assert_eq!(http.next_due_at, Some(row.time.created + expected_ms));
    }

    let bare_http: CreateBody = serde_json::from_value(json!({
        "name": "bare",
        "trigger": {"type": "every", "every": "1800000"},
        "action": {"type": "prompt", "prompt": "report"},
        "sessionID": "owner"
    }))?;
    assert_eq!(
        http_create(bare_http, "project", "UTC", 0)
            .expect_err("HTTP must require a unit")
            .to_string(),
        "Invalid duration: 1800000"
    );

    let short_http: CreateBody = serde_json::from_value(json!({
        "name": "short",
        "trigger": {"type": "every", "every": "30 seconds"},
        "action": {"type": "prompt", "prompt": "report"},
        "sessionID": "owner"
    }))?;
    assert_eq!(
        http_create(short_http, "project", "UTC", 0)
            .expect_err("HTTP prompt minimum must remain enforced")
            .to_string(),
        "trigger.every is below the 60000ms minimum"
    );
    Ok(())
}

fn updated_trigger(value: &Value) -> Trigger {
    serde_json::from_value(value["trigger"].clone()).expect("trigger json")
}
