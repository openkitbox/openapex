use anyhow::Result;
use ox_automation::store::AutomationStore;
use ox_automation::types::{Action, Info, Target};
use ox_db::Db;
use serde_json::{Value, json};

fn automation(id: &str, to: &Value) -> Result<Info> {
    Ok(serde_json::from_value(json!({
        "id": id, "name": "report", "projectID": "project", "directory": "/",
        "trigger": {"type": "every", "every": "30m"}, "tz": "UTC",
        "action": {"type": "prompt", "prompt": "report", "to": to},
        "status": "active", "runCount": 0, "time": {"created": 1, "updated": 1}
    }))?)
}

#[tokio::test]
async fn prompt_targets_round_trip_through_the_store_and_list() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let store = AutomationStore::new(&db);
    let mut expected = Vec::new();
    for (id, to) in [
        ("a", json!({"session":"s"})),
        ("b", json!({"subagent":"general"})),
    ] {
        let info = automation(id, &to)?;
        info.action.validate()?;
        store.insert(&info).await?;
        assert_eq!(store.get(id).await?.as_ref(), Some(&info));
        assert_eq!(serde_json::to_value(&info)?["action"]["to"], to);
        expected.push(info);
    }
    assert_eq!(store.list("project").await?, expected);
    Ok(())
}

#[tokio::test]
async fn legacy_tags_are_read_only_by_the_store() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let store = AutomationStore::new(&db);
    let mut expected = Vec::new();
    for (id, tag, to) in [
        ("a", "Session", json!({"session":"s"})),
        ("b", "Subagent", json!({"subagent":"general"})),
    ] {
        let info = automation(id, &to)?;
        store.insert(&info).await?;
        let legacy = json!({"type":"prompt", "prompt":"report", "to":{(tag):to}}).to_string();
        assert!(serde_json::from_str::<Action>(&legacy).is_err(), "{legacy}");
        db.acquire()
            .await?
            .execute(
                "UPDATE automation SET action = ?1 WHERE id = ?2",
                (legacy, id),
            )
            .await?;
        expected.push(info);
    }
    assert_eq!(store.list("project").await?, expected);
    Ok(())
}

#[tokio::test]
async fn legacy_omitted_prompt_target_reads_as_the_owner_session() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let store = AutomationStore::new(&db);
    let mut info = automation("a", &json!({"session": "s"}))?;
    info.session_id = Some("s".to_owned());
    store.insert(&info).await?;
    db.acquire()
        .await?
        .execute(
            "UPDATE automation SET action = ?1 WHERE id = ?2",
            (r#"{"type":"prompt","prompt":"report"}"#, "a"),
        )
        .await?;
    let loaded = store.get("a").await?.expect("stored row");
    assert_eq!(
        loaded.action,
        Action::Prompt {
            prompt: "report".to_owned(),
            to: Some(Target::Session {
                session: "s".to_owned(),
            }),
        }
    );
    assert_eq!(
        serde_json::to_value(&loaded)?["action"]["to"],
        json!({"session": "s"})
    );
    Ok(())
}

#[test]
fn prompt_target_requires_exactly_one_field() {
    for to in [
        json!({}),
        json!(["s"]),
        json!({"session":"s", "subagent":"general"}),
        json!({"session":"s", "subagent":null}),
        json!({"session":"s", "unknown":"other"}),
    ] {
        assert!(automation("a", &to).is_err(), "accepted {to}");
    }
}
