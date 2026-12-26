//! Wire-shape regressions for the eight experimental automation HTTP routes.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ox_core::config::Config;
use ox_core::event_bus::EventBus;
use ox_db::Db;
use ox_llm::chat_completions::EndpointRouter;
use ox_schema::id::now_millis;
use salvo::http::StatusCode;
use salvo::prelude::*;
use salvo::test::{ResponseExt, TestClient};
use serde_json::{Value, json};
use tokio::time::timeout;

use ox_server::api::AppState;
use ox_server::{build_router, build_state_on_with_bus, runner};

struct Fixture {
    state: AppState,
    router: Arc<Router>,
    directory: String,
    home: PathBuf,
}

impl Fixture {
    async fn new(automations: bool) -> Self {
        let home =
            std::env::temp_dir().join(format!("ox-automation-wire-{}", ox_schema::id::id("t")));
        let work = home.join("work");
        std::fs::create_dir_all(&work).expect("create isolated work directory");
        let directory = work
            .canonicalize()
            .unwrap_or_else(|_| work.clone())
            .display()
            .to_string();
        let mut config = Config {
            automations,
            event_heartbeat_ms: 60_000,
            ..Config::default()
        };
        config.magic_context.enabled = false;
        config.magic_context.dreamer_enabled = false;
        let db = Db::open_in_memory().await.expect("in-memory database");
        let bus = EventBus::new(db.clone());
        let chat = Arc::new(EndpointRouter::from_config(&config.llm).expect("empty chat router"))
            as Arc<dyn runner::Chat>;
        let state = build_state_on_with_bus(
            config,
            chat,
            runner::ToolRegistry::with_builtins(),
            db,
            bus,
            home.join("global"),
        )
        .await
        .expect("test state");
        let router = Arc::new(build_router(state.clone()));
        Self {
            state,
            router,
            directory,
            home,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://localhost{path}")
    }

    async fn create_session(&self, id: &str) {
        let response = TestClient::post(self.url("/api/session"))
            .query("location[directory]", &self.directory)
            .json(&json!({ "id": id, "title": "automation wire" }))
            .send(Arc::clone(&self.router))
            .await;
        assert_eq!(
            response.status_code,
            Some(StatusCode::OK),
            "session {id} must be created"
        );
        let project_id = ox_server::project::resolve_project(
            &self.state.db,
            std::path::Path::new(&self.directory),
        )
        .await
        .expect("resolve session project")
        .id;
        self.state
            .permissions
            .saved()
            .save(
                &project_id,
                "automation_create",
                &["automation/create/prompt/owner".to_owned()],
            )
            .await
            .expect("save automation prompt receipt");
        self.state
            .permissions
            .saved()
            .save(
                &project_id,
                "automation_update",
                &["automation/update/prompt/owner".to_owned()],
            )
            .await
            .expect("save automation update receipt");
    }

    async fn finish(self) {
        self.state.runtime.stop().cancel();
        let _ = timeout(
            Duration::from_secs(10),
            self.state.runtime.shutdown(&self.state),
        )
        .await;
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn automation_http_routes_cover_create_list_update_run_and_errors() {
    let fixture = Fixture::new(true).await;
    fixture.create_session("owner").await;

    let mut response = TestClient::post(fixture.url("/api/experimental/automation"))
        .query("location[directory]", &fixture.directory)
        .json(&json!({
            "name": "loop",
            "trigger": {"type":"every","every":"30m"},
            "action": {"type":"prompt","prompt":"report"},
            "sessionID": "owner",
            "directory": fixture.directory,
            "expires": "2100-01-01T00:00:00Z",
            "state": {"v": 1}
        }))
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(response.status_code, Some(StatusCode::OK));
    let created: Value = response.take_json().await.expect("create JSON");
    let id = created["data"]["id"]
        .as_str()
        .expect("created id")
        .to_owned();
    let project_id = created["data"]["projectID"]
        .as_str()
        .expect("created project")
        .to_owned();
    assert_eq!(created["data"]["name"], "loop");
    assert_eq!(
        created["data"]["action"]["to"],
        json!({"session": "owner"}),
        "an omitted prompt target is materialized on the wire"
    );
    assert_eq!(created["data"]["state"], json!({"v": 1}));
    assert!(created["data"]["expires"].is_number());
    assert!(created["data"].get("running").is_none());
    let stored = ox_automation::store::AutomationStore::new(&fixture.state.db)
        .get(&id)
        .await
        .expect("read created automation")
        .expect("created automation row");
    assert!(
        stored.grant.is_some(),
        "HTTP prompt creation must persist a grant"
    );

    let mut response = TestClient::get(fixture.url("/api/experimental/automation"))
        .query("location[directory]", &fixture.directory)
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(response.status_code, Some(StatusCode::OK));
    let list: Value = response.take_json().await.expect("list JSON");
    let rows = list["data"].as_array().expect("HTTP list data is an array");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], id);
    assert_eq!(rows[0]["action"]["to"], json!({"session": "owner"}));
    assert_eq!(
        rows[0]["timeout"],
        Value::Null,
        "absent timeout is null in JSON value access"
    );

    let mut response =
        TestClient::patch(fixture.url(&format!("/api/experimental/automation/{id}")))
            .query("location[directory]", &fixture.directory)
            .json(&json!({
                "name": "renamed",
                "expires": false,
                "state": null,
                "timeout": false
            }))
            .send(Arc::clone(&fixture.router))
            .await;
    assert_eq!(response.status_code, Some(StatusCode::OK));
    let updated: Value = response.take_json().await.expect("update JSON");
    assert_eq!(updated["data"]["name"], "renamed");
    assert!(updated["data"].get("expires").is_none());
    assert!(updated["data"].get("state").is_none());

    let mut response =
        TestClient::patch(fixture.url(&format!("/api/experimental/automation/{id}")))
            .query("location[directory]", &fixture.directory)
            .json(&json!({
                "trigger": {"type":"event","server":"srv","event":"evt"}
            }))
            .send(Arc::clone(&fixture.router))
            .await;
    assert_eq!(response.status_code, Some(StatusCode::BAD_REQUEST));
    let body: Value = response.take_json().await.expect("event rejection");
    assert_eq!(
        body["message"],
        "Create or update an event automation from a tool call in a local session"
    );

    let response = TestClient::patch(fixture.url(&format!("/api/experimental/automation/{id}")))
        .query("location[directory]", &fixture.directory)
        .json(&json!({ "unknown": true }))
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(response.status_code, Some(StatusCode::BAD_REQUEST));

    let mut response = TestClient::patch(fixture.url("/api/experimental/automation/missing"))
        .query("location[directory]", &fixture.directory)
        .json(&json!({ "name": "x" }))
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(response.status_code, Some(StatusCode::NOT_FOUND));
    let missing: Value = response.take_json().await.expect("missing JSON");
    assert_eq!(missing["_tag"], "AutomationNotFoundError");

    let schedule_before = updated["data"]["nextDueAt"].as_i64();
    let mut response =
        TestClient::post(fixture.url(&format!("/api/experimental/automation/{id}/run")))
            .query("location[directory]", &fixture.directory)
            .send(Arc::clone(&fixture.router))
            .await;
    assert_eq!(response.status_code, Some(StatusCode::OK));
    let ran: Value = response.take_json().await.expect("run JSON");
    assert_eq!(ran["data"]["runCount"], 1);
    assert!(ran["data"]["lastRunAt"].is_number());
    assert_eq!(ran["data"]["nextDueAt"].as_i64(), schedule_before);
    assert!(ran["data"].get("running").is_none());

    let response =
        TestClient::post(fixture.url(&format!("/api/experimental/automation/{id}/pause")))
            .query("location[directory]", &fixture.directory)
            .send(Arc::clone(&fixture.router))
            .await;
    assert_eq!(response.status_code, Some(StatusCode::OK));
    let mut response =
        TestClient::post(fixture.url(&format!("/api/experimental/automation/{id}/run")))
            .query("location[directory]", &fixture.directory)
            .send(Arc::clone(&fixture.router))
            .await;
    assert_eq!(response.status_code, Some(StatusCode::BAD_REQUEST));
    let paused: Value = response.take_json().await.expect("paused run JSON");
    assert_eq!(paused["message"], "Resume the automation before running it");
    assert_eq!(paused["kind"], "automation");

    let event = ox_automation::types::Info {
        id: "aut_event".to_owned(),
        name: "watch".to_owned(),
        project_id: project_id.clone(),
        session_id: Some("owner".to_owned()),
        directory: fixture.directory.clone(),
        trigger: ox_automation::types::Trigger::Event {
            server: "srv".to_owned(),
            event: "evt".to_owned(),
            args: None,
        },
        tz: "UTC".to_owned(),
        action: ox_automation::types::Action::Prompt {
            prompt: "report".to_owned(),
            to: None,
        },
        expires_at: None,
        status: ox_automation::types::Status::Active,
        next_due_at: None,
        run_count: 0,
        last_run_at: None,
        last_outcome: None,
        last_output: None,
        timeout: None,
        running: None,
        grant: None,
        state: None,
        time: ox_automation::types::TimeInfo {
            created: now_millis(),
            updated: now_millis(),
        },
    };
    ox_automation::store::AutomationStore::new(&fixture.state.db)
        .insert(&event)
        .await
        .expect("insert event automation");
    let mut response = TestClient::post(fixture.url("/api/experimental/automation/aut_event/run"))
        .query("location[directory]", &fixture.directory)
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(response.status_code, Some(StatusCode::BAD_REQUEST));
    let event_error: Value = response.take_json().await.expect("event run JSON");
    assert_eq!(
        event_error["message"],
        "An event automation runs only when its event arrives"
    );

    fixture.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn automation_http_create_validates_directory_limits_and_disabled_config() {
    let fixture = Fixture::new(true).await;
    fixture.create_session("owner").await;

    let mut response = TestClient::post(fixture.url("/api/experimental/automation"))
        .query("location[directory]", &fixture.directory)
        .json(&json!({
            "name": "relative",
            "trigger": {"type":"every","every":"30m"},
            "action": {"type":"prompt","prompt":"report","to":{"session":"owner"}},
            "sessionID": "owner",
            "directory": "relative/path"
        }))
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(response.status_code, Some(StatusCode::BAD_REQUEST));
    let relative: Value = response.take_json().await.expect("relative JSON");
    assert_eq!(
        relative["message"],
        "Directory must be an absolute path: relative/path"
    );

    let mut response = TestClient::post(fixture.url("/api/experimental/automation"))
        .query("location[directory]", &fixture.directory)
        .json(&json!({
            "name": "shell",
            "trigger": {"type":"every","every":"30m"},
            "action": {"type":"shell","command":"true"},
            "sessionID": "owner",
            "directory": fixture.directory,
            "timeout": "10 minutes"
        }))
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(response.status_code, Some(StatusCode::FORBIDDEN));
    let forbidden: Value = response.take_json().await.expect("forbidden JSON");
    assert_eq!(forbidden["_tag"], "ForbiddenError");
    assert_eq!(
        forbidden["message"],
        "Unattended shell actions need an interactive permission grant"
    );

    let mut response = TestClient::post(fixture.url("/api/experimental/automation"))
        .query("location[directory]", &fixture.directory)
        .json(&json!({
            "name": "shell",
            "trigger": {"type":"every","every":"30m"},
            "action": {"type":"shell","command":"true"},
            "directory": fixture.directory
        }))
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(response.status_code, Some(StatusCode::BAD_REQUEST));
    let no_session: Value = response.take_json().await.expect("no session JSON");
    assert_eq!(no_session["message"], "A shell action needs a session");
    assert_eq!(no_session["kind"], "automation");

    let mut response = TestClient::post(fixture.url("/api/experimental/automation"))
        .query("location[directory]", &fixture.directory)
        .json(&json!({
            "name": "prompt",
            "trigger": {"type":"every","every":"30m"},
            "action": {"type":"prompt","prompt":"report","to":{"session":"owner"}},
            "sessionID": "owner",
            "directory": fixture.directory,
            "timeout": "10 minutes"
        }))
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(response.status_code, Some(StatusCode::BAD_REQUEST));
    let prompt_timeout: Value = response.take_json().await.expect("prompt timeout JSON");
    assert_eq!(
        prompt_timeout["message"],
        "timeout is only allowed for code and shell actions"
    );
    fixture.finish().await;

    let disabled = Fixture::new(false).await;
    let mut response = TestClient::get(disabled.url("/api/experimental/automation"))
        .query("location[directory]", &disabled.directory)
        .send(Arc::clone(&disabled.router))
        .await;
    assert_eq!(response.status_code, Some(StatusCode::FORBIDDEN));
    let body: Value = response.take_json().await.expect("disabled JSON");
    assert_eq!(body["_tag"], "ForbiddenError");
    assert_eq!(
        body["message"],
        "Automations are disabled. Set automations to true in config to enable them."
    );
    disabled.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn automation_http_patch_allows_unchanged_tool_code_actions() {
    let fixture = Fixture::new(true).await;
    fixture.create_session("owner").await;

    let mut response = TestClient::post(fixture.url("/api/experimental/automation"))
        .query("location[directory]", &fixture.directory)
        .json(&json!({
            "name": "seed",
            "trigger": {"type":"every", "every":"30m"},
            "action": {"type":"prompt", "prompt":"report", "to":{"session":"owner"}},
            "sessionID": "owner",
            "directory": fixture.directory
        }))
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(response.status_code, Some(StatusCode::OK));
    let seed: Value = response.take_json().await.expect("seed JSON");
    let project_id = seed["data"]["projectID"]
        .as_str()
        .expect("seed project id")
        .to_owned();

    let now = now_millis();
    let automation: ox_automation::types::Info = serde_json::from_value(json!({
        "id": "aut_code",
        "name": "tool-code",
        "projectID": project_id,
        "sessionID": "owner",
        "directory": fixture.directory,
        "trigger": {"type":"every", "every":"30m"},
        "tz": "UTC",
        "action": {"type":"code", "code":"return null"},
        "status": "active",
        "nextDueAt": now + 1_800_000,
        "runCount": 0,
        "timeout": "10 minutes",
        "time": {"created": now, "updated": now}
    }))
    .expect("code automation info");
    ox_automation::store::AutomationStore::new(&fixture.state.db)
        .insert(&automation)
        .await
        .expect("insert tool-created automation");

    let mut response = TestClient::patch(fixture.url("/api/experimental/automation/aut_code"))
        .query("location[directory]", &fixture.directory)
        .json(&json!({
            "name": "renamed",
            "timeout": "20 minutes",
            "expires": "2100-01-01T00:00:00Z"
        }))
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(
        response.status_code,
        Some(StatusCode::OK),
        "renaming must not reauthorize an unchanged code action"
    );
    let patched: Value = response.take_json().await.expect("patched JSON");
    assert_eq!(patched["data"]["name"], "renamed");
    assert_eq!(patched["data"]["timeout"], "20 minutes");
    assert!(patched["data"]["expires"].is_number());

    let response = TestClient::patch(fixture.url("/api/experimental/automation/aut_code"))
        .query("location[directory]", &fixture.directory)
        .json(&json!({
            "name": "still-tool-code",
            "trigger": {"type":"every", "every":"30m"},
            "action": {"type":"code", "code":"return null"}
        }))
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(
        response.status_code,
        Some(StatusCode::OK),
        "supplying the same trigger and action is unchanged"
    );

    let mut response = TestClient::patch(fixture.url("/api/experimental/automation/aut_code"))
        .query("location[directory]", &fixture.directory)
        .json(&json!({"action": {"type":"code", "code":"return 1"}}))
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(
        response.status_code,
        Some(StatusCode::BAD_REQUEST),
        "changed code action must be rejected by HTTP"
    );
    let changed: Value = response.take_json().await.expect("changed action JSON");
    assert_eq!(
        changed["message"],
        "HTTP automation updates cannot change the unattended action"
    );

    let mut response = TestClient::patch(fixture.url("/api/experimental/automation/aut_code"))
        .query("location[directory]", &fixture.directory)
        .json(&json!({"trigger": {"type":"every", "every":"45m"}}))
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(
        response.status_code,
        Some(StatusCode::OK),
        "replacing the trigger keeps the existing unattended action"
    );
    let replaced: Value = response.take_json().await.expect("replaced trigger JSON");
    assert_eq!(replaced["data"]["timeout"], "20 minutes");

    fixture.finish().await;
}
