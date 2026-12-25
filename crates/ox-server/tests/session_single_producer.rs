//! Focused regressions for T7 single-producer session write entry points:
//! 1. `switch_agent` & `switch_model` no-op skip + `None -> "default"` variant normalization.
//! 2. `create_child_session` field inheritance/override policies & `create_root_session`.
//! 3. Single inbox admission (`reconcile_or_admit` / `admit_user_prompt`): exact replay,
//!    cross-kind / cross-session / delivered-message / delivery-mismatch conflicts, and
//!    authoritative `time.created` matching DB `session_inbox.time_created`.
//! 4. Import rollback (`cleanup_import` -> `delete_session_tree`) cleaning up session rows,
//!    event logs, and runner state.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ox_core::config::Config;
use ox_core::event_bus::EventBus;
use ox_db::Db;
use ox_llm::chat_completions::EndpointRouter;
use ox_schema::event::SessionEventData;
use ox_schema::inbox::{Delivery, Info, UserPayload};
use ox_schema::permission::{Effect, Rule};
use ox_schema::support::{ModelRef, Prompt, SessionMetadata};
use ox_server::api::AppState;
use ox_server::api::session::{
    AdmitError, RootSessionSpec, admit_user_prompt, create_root_session, delete_session_tree,
    load_message_with_overlays,
};
use ox_server::{build_router, build_state_on_with_bus, runner};
use ox_tools::session_ops::{
    AgentConstraint, ChildMetadataPolicy, ChildModelPolicy, ChildPermissionsPolicy,
    ChildSessionSpec, CreateChildError, SwitchError, SwitchOutcome, create_child_session,
    normalize_model, switch_agent, switch_model,
};
use salvo::http::StatusCode;
use salvo::prelude::*;
use salvo::test::{ResponseExt, TestClient};
use serde_json::{Value, json};
use tokio::time::timeout;

struct Fixture {
    state: AppState,
    router: Arc<Router>,
    directory: String,
    home: PathBuf,
}

impl Fixture {
    async fn new() -> Self {
        let home = std::env::temp_dir().join(format!(
            "ox-session-single-producer-{}",
            ox_schema::id::id("t")
        ));
        let work = home.join("work");
        std::fs::create_dir_all(&work).expect("create isolated work directory");
        let directory = work
            .canonicalize()
            .unwrap_or_else(|_| work.clone())
            .display()
            .to_string();
        let mut config = Config {
            automations: false,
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

async fn count_events(db: &Db, aggregate_id: &str) -> i64 {
    let conn = db.acquire().await.expect("db conn");
    let mut stmt = conn
        .prepare("SELECT COUNT(*) FROM event WHERE aggregate_id = ?1")
        .await
        .expect("prepare event count");
    ox_db::optional(&mut stmt, [aggregate_id])
        .await
        .expect("query event count")
        .expect("count row")
        .get::<i64>(0)
        .expect("i64 count")
}

#[tokio::test(flavor = "multi_thread")]
async fn switch_agent_and_model_noop_skip_and_normalize_variant() {
    let fixture = Fixture::new().await;
    let created = create_root_session(
        &fixture.state,
        RootSessionSpec {
            session_id: Some("ses_switch".to_owned()),
            directory: Some(fixture.directory.clone()),
            title: Some("switch test".to_owned()),
            ..RootSessionSpec::default()
        },
    )
    .await
    .expect("create root session");
    let sid = &created.session_id;

    // normalize_model maps None -> Some("default") and leaves explicit variants intact.
    let normalized = normalize_model(ModelRef {
        provider_id: "anthropic".to_owned(),
        id: "claude-sonnet".to_owned(),
        variant: None,
    });
    assert_eq!(normalized.variant.as_deref(), Some("default"));
    let explicit = normalize_model(ModelRef {
        provider_id: "anthropic".to_owned(),
        id: "claude-sonnet".to_owned(),
        variant: Some("high".to_owned()),
    });
    assert_eq!(explicit.variant.as_deref(), Some("high"));

    // Unknown agent and unknown session return typed errors.
    assert!(matches!(
        switch_agent(&fixture.state.db, &fixture.state.bus, sid, "nonexistent").await,
        Err(SwitchError::UnknownAgent(_))
    ));
    assert!(matches!(
        switch_agent(&fixture.state.db, &fixture.state.bus, "ses_missing", "apex").await,
        Err(SwitchError::SessionNotFound(_))
    ));
    assert!(matches!(
        switch_model(
            &fixture.state.db,
            &fixture.state.bus,
            "ses_missing",
            normalized.clone(),
        )
        .await,
        Err(SwitchError::SessionNotFound(_))
    ));

    // Agent switch: first call changes, repeat is a no-op with zero extra events.
    let before = count_events(&fixture.state.db, sid).await;
    assert_eq!(
        switch_agent(&fixture.state.db, &fixture.state.bus, sid, "explore")
            .await
            .expect("first agent switch"),
        SwitchOutcome::Changed
    );
    let after_first = count_events(&fixture.state.db, sid).await;
    assert_eq!(after_first, before + 1);
    assert_eq!(
        switch_agent(&fixture.state.db, &fixture.state.bus, sid, "explore")
            .await
            .expect("repeat agent switch"),
        SwitchOutcome::Unchanged
    );
    assert_eq!(
        count_events(&fixture.state.db, sid).await,
        after_first,
        "unchanged agent switch must not publish a duplicate event"
    );

    // Model switch: None variant normalizes to "default"; switching again with
    // explicit Some("default") is a no-op skip.
    let raw_model = ModelRef {
        provider_id: "openai".to_owned(),
        id: "gpt-5".to_owned(),
        variant: None,
    };
    assert_eq!(
        switch_model(
            &fixture.state.db,
            &fixture.state.bus,
            sid,
            raw_model.clone(),
        )
        .await
        .expect("first model switch"),
        SwitchOutcome::Changed
    );
    let after_model = count_events(&fixture.state.db, sid).await;
    assert_eq!(after_model, after_first + 1);

    // Persisted model column carries concrete variant = "default".
    let persisted_model: String = {
        let conn = fixture.state.db.acquire().await.expect("db conn");
        let mut stmt = conn
            .prepare("SELECT model FROM session_v2 WHERE id = ?1")
            .await
            .expect("prepare model select");
        ox_db::optional(&mut stmt, [sid.as_str()])
            .await
            .expect("query model")
            .expect("session row")
            .get::<Option<String>>(0)
            .expect("model column")
            .expect("model must be set")
    };
    let parsed: ModelRef = serde_json::from_str(&persisted_model).expect("parse persisted model");
    assert_eq!(parsed.variant.as_deref(), Some("default"));

    // Repeating via HTTP with explicit variant "default" skips publishing.
    let resp = TestClient::post(fixture.url(&format!("/api/session/{sid}/model")))
        .json(&json!({
            "model": {
                "providerID": "openai",
                "id": "gpt-5",
                "variant": "default"
            }
        }))
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(resp.status_code, Some(StatusCode::NO_CONTENT));
    assert_eq!(
        count_events(&fixture.state.db, sid).await,
        after_model,
        "HTTP switchModel with matching normalized variant must be a no-op"
    );

    // Switching to a distinct variant publishes and carries normalized previous variant.
    assert_eq!(
        switch_model(
            &fixture.state.db,
            &fixture.state.bus,
            sid,
            ModelRef {
                provider_id: "openai".to_owned(),
                id: "gpt-5".to_owned(),
                variant: Some("high".to_owned()),
            },
        )
        .await
        .expect("variant switch"),
        SwitchOutcome::Changed
    );
    assert_eq!(count_events(&fixture.state.db, sid).await, after_model + 1);

    fixture.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn create_child_session_enforces_policies_and_constraints() {
    let fixture = Fixture::new().await;
    let mut parent_meta = SessionMetadata::new();
    parent_meta.insert("origin".to_owned(), json!("parent"));
    let parent_perms = vec![Rule {
        action: "read".to_owned(),
        resource: "*".to_owned(),
        effect: Effect::Allow,
    }];
    let parent_model = ModelRef {
        provider_id: "anthropic".to_owned(),
        id: "claude-sonnet".to_owned(),
        variant: Some("default".to_owned()),
    };

    let parent = create_root_session(
        &fixture.state,
        RootSessionSpec {
            session_id: Some("ses_parent".to_owned()),
            directory: Some(fixture.directory.clone()),
            title: Some("parent".to_owned()),
            agent: Some("apex".to_owned()),
            model: Some(parent_model.clone()),
            metadata: Some(parent_meta.clone()),
            permissions: Some(parent_perms.clone()),
            ..RootSessionSpec::default()
        },
    )
    .await
    .expect("create parent");

    // SubagentOnly rejects primary agents (`apex`) and unknown agents.
    let err = create_child_session(
        &fixture.state.db,
        &fixture.state.bus,
        ChildSessionSpec {
            parent_id: parent.session_id.clone(),
            session_id: None,
            project_override: None,
            title: Some("bad agent".to_owned()),
            agent: Some("apex".to_owned()),
            agent_constraint: AgentConstraint::SubagentOnly,
            model_policy: ChildModelPolicy::Explicit(None),
            metadata_policy: ChildMetadataPolicy::HostDefault,
            permissions_policy: ChildPermissionsPolicy::None,
            version: "test".to_owned(),
        },
    )
    .await
    .expect_err("SubagentOnly must reject primary agent");
    assert!(matches!(err, CreateChildError::AgentNotSubagent(ref id) if id == "apex"));

    let err = create_child_session(
        &fixture.state.db,
        &fixture.state.bus,
        ChildSessionSpec {
            parent_id: "ses_missing_parent".to_owned(),
            session_id: None,
            project_override: None,
            title: None,
            agent: Some("explore".to_owned()),
            agent_constraint: AgentConstraint::SubagentOnly,
            model_policy: ChildModelPolicy::Explicit(None),
            metadata_policy: ChildMetadataPolicy::HostDefault,
            permissions_policy: ChildPermissionsPolicy::None,
            version: "test".to_owned(),
        },
    )
    .await
    .expect_err("missing parent must fail");
    assert!(matches!(err, CreateChildError::ParentNotFound(_)));

    // Subagent-style child: inherits parent model, gets HostDefault metadata (`{}`), None permissions.
    let sub_child = create_child_session(
        &fixture.state.db,
        &fixture.state.bus,
        ChildSessionSpec {
            parent_id: parent.session_id.clone(),
            session_id: Some("ses_sub_child".to_owned()),
            project_override: None,
            title: Some("explore child".to_owned()),
            agent: Some("explore".to_owned()),
            agent_constraint: AgentConstraint::SubagentOnly,
            model_policy: ChildModelPolicy::ExplicitOrInheritParent(None),
            metadata_policy: ChildMetadataPolicy::HostDefault,
            permissions_policy: ChildPermissionsPolicy::None,
            version: "test".to_owned(),
        },
    )
    .await
    .expect("create subagent child");
    assert_eq!(sub_child.session_id, "ses_sub_child");
    assert_eq!(sub_child.project_id, parent.project_id);

    // HTTP-style child: explicit model (None stays None), inherits parent metadata & permissions.
    let http_child = create_child_session(
        &fixture.state.db,
        &fixture.state.bus,
        ChildSessionSpec {
            parent_id: parent.session_id.clone(),
            session_id: Some("ses_http_child".to_owned()),
            project_override: Some((parent.project_id.clone(), Some("sub".to_owned()))),
            title: Some("http child".to_owned()),
            agent: Some("apex".to_owned()),
            agent_constraint: AgentConstraint::AnyBuiltIn,
            model_policy: ChildModelPolicy::Explicit(None),
            metadata_policy: ChildMetadataPolicy::ExplicitOrInherit(None),
            permissions_policy: ChildPermissionsPolicy::ExplicitOrInherit(None),
            version: "test".to_owned(),
        },
    )
    .await
    .expect("create http child");
    assert_eq!(http_child.session_id, "ses_http_child");

    let conn = fixture.state.db.acquire().await.expect("db conn");
    let mut stmt = conn
        .prepare(
            "SELECT parent_id, model, metadata, permission, path FROM session_v2 WHERE id = ?1",
        )
        .await
        .expect("prepare child select");

    let sub_row = ox_db::optional(&mut stmt, ["ses_sub_child"])
        .await
        .expect("query sub child")
        .expect("sub child row");
    assert_eq!(
        sub_row
            .get::<Option<String>>(0)
            .expect("parent_id")
            .as_deref(),
        Some("ses_parent")
    );
    let sub_model: ModelRef = serde_json::from_str(
        &sub_row
            .get::<Option<String>>(1)
            .expect("model")
            .expect("inherited model"),
    )
    .expect("parse sub model");
    assert_eq!(sub_model, parent_model);
    assert_eq!(
        sub_row
            .get::<Option<String>>(2)
            .expect("metadata")
            .as_deref(),
        Some("{}")
    );
    assert_eq!(sub_row.get::<Option<String>>(3).expect("permission"), None);

    let http_row = ox_db::optional(&mut stmt, ["ses_http_child"])
        .await
        .expect("query http child")
        .expect("http child row");
    assert_eq!(http_row.get::<Option<String>>(1).expect("model"), None);
    let http_meta: SessionMetadata = serde_json::from_str(
        &http_row
            .get::<Option<String>>(2)
            .expect("metadata")
            .expect("inherited metadata"),
    )
    .expect("parse http metadata");
    assert_eq!(http_meta, parent_meta);
    let http_perms: Vec<Rule> = serde_json::from_str(
        &http_row
            .get::<Option<String>>(3)
            .expect("permission")
            .expect("inherited permission"),
    )
    .expect("parse http perms");
    assert_eq!(http_perms, parent_perms);
    assert_eq!(
        http_row.get::<Option<String>>(4).expect("path").as_deref(),
        Some("sub")
    );

    drop(stmt);
    drop(conn);
    fixture.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn inbox_admission_replays_conflicts_and_preserves_exact_created_timestamp() {
    let fixture = Fixture::new().await;
    let s1 = create_root_session(
        &fixture.state,
        RootSessionSpec {
            session_id: Some("ses_inbox_a".to_owned()),
            directory: Some(fixture.directory.clone()),
            ..RootSessionSpec::default()
        },
    )
    .await
    .expect("create session A");
    let s2 = create_root_session(
        &fixture.state,
        RootSessionSpec {
            session_id: Some("ses_inbox_b".to_owned()),
            directory: Some(fixture.directory.clone()),
            ..RootSessionSpec::default()
        },
    )
    .await
    .expect("create session B");

    // 1. Fresh user prompt admission (resume=false keeps it in session_inbox).
    let mut first =
        TestClient::post(fixture.url(&format!("/api/session/{}/prompt", s1.session_id)))
            .json(&json!({
                "id": "msg_user_1",
                "text": "hello",
                "delivery": "queue",
                "resume": false
            }))
            .send(Arc::clone(&fixture.router))
            .await;
    assert_eq!(first.status_code, Some(StatusCode::OK));
    let first_body: Value = first.take_json().await.expect("first prompt json");
    let returned_created = first_body["data"]["time"]["created"]
        .as_i64()
        .expect("time.created");

    // Returned time.created must match DB session_inbox.time_created exactly.
    let db_created: i64 = {
        let conn = fixture.state.db.acquire().await.expect("db conn");
        let mut stmt = conn
            .prepare("SELECT time_created FROM session_inbox WHERE id = ?1")
            .await
            .expect("prepare time_created");
        ox_db::optional(&mut stmt, ["msg_user_1"])
            .await
            .expect("query inbox")
            .expect("inbox row")
            .get::<i64>(0)
            .expect("i64 created")
    };
    assert_eq!(
        returned_created, db_created,
        "admitted response time.created must equal DB session_inbox.time_created exactly"
    );

    // 2. Exact replay returns stored item AND skips lazy preparation (even with a bogus skill).
    let mut replay =
        TestClient::post(fixture.url(&format!("/api/session/{}/prompt", s1.session_id)))
            .json(&json!({
                "id": "msg_user_1",
                "text": "different text ignored on replay",
                "skills": [{ "id": "nonexistent_skill_that_would_404_if_prepared" }],
                "delivery": "queue",
                "resume": false
            }))
            .send(Arc::clone(&fixture.router))
            .await;
    assert_eq!(replay.status_code, Some(StatusCode::OK));
    let replay_body: Value = replay.take_json().await.expect("replay json");
    assert_eq!(replay_body["data"]["time"]["created"], db_created);
    assert_eq!(replay_body["data"]["payload"]["text"], "hello");

    // 3. Delivery mismatch -> 409 Conflict.
    let delivery_conflict =
        TestClient::post(fixture.url(&format!("/api/session/{}/prompt", s1.session_id)))
            .json(&json!({
                "id": "msg_user_1",
                "text": "hello",
                "delivery": "steer",
                "resume": false
            }))
            .send(Arc::clone(&fixture.router))
            .await;
    assert_eq!(delivery_conflict.status_code, Some(StatusCode::CONFLICT));

    // 4. Cross-kind collision (synthetic and compaction reusing user inbox id) -> 409 Conflict.
    let synth_conflict =
        TestClient::post(fixture.url(&format!("/api/session/{}/synthetic", s1.session_id)))
            .json(&json!({
                "id": "msg_user_1",
                "text": "synth",
                "delivery": "queue",
                "resume": false
            }))
            .send(Arc::clone(&fixture.router))
            .await;
    assert_eq!(synth_conflict.status_code, Some(StatusCode::CONFLICT));

    let compact_conflict =
        TestClient::post(fixture.url(&format!("/api/session/{}/compact", s1.session_id)))
            .json(&json!({
                "id": "msg_user_1",
                "delivery": "queue"
            }))
            .send(Arc::clone(&fixture.router))
            .await;
    assert_eq!(compact_conflict.status_code, Some(StatusCode::CONFLICT));

    // 5. Cross-session collision -> 409 Conflict.
    let cross_session =
        TestClient::post(fixture.url(&format!("/api/session/{}/prompt", s2.session_id)))
            .json(&json!({
                "id": "msg_user_1",
                "text": "hello",
                "delivery": "queue",
                "resume": false
            }))
            .send(Arc::clone(&fixture.router))
            .await;
    assert_eq!(cross_session.status_code, Some(StatusCode::CONFLICT));

    // 6. Synthetic admission also records exact DB time.created.
    let mut synth_ok =
        TestClient::post(fixture.url(&format!("/api/session/{}/synthetic", s1.session_id)))
            .json(&json!({
                "id": "msg_synth_1",
                "text": "note",
                "delivery": "queue",
                "resume": false
            }))
            .send(Arc::clone(&fixture.router))
            .await;
    assert_eq!(synth_ok.status_code, Some(StatusCode::OK));
    let synth_body: Value = synth_ok.take_json().await.expect("synth json");
    let synth_db_created: i64 = {
        let conn = fixture.state.db.acquire().await.expect("db conn");
        let mut stmt = conn
            .prepare("SELECT time_created FROM session_inbox WHERE id = ?1")
            .await
            .expect("prepare synth created");
        ox_db::optional(&mut stmt, ["msg_synth_1"])
            .await
            .expect("query synth")
            .expect("synth row")
            .get::<i64>(0)
            .expect("i64 synth created")
    };
    assert_eq!(
        synth_body["data"]["time"]["created"].as_i64(),
        Some(synth_db_created)
    );

    // 7. Already-delivered session_message -> 409 Conflict across prompt, synthetic, compact, and admit_user_prompt.
    fixture
        .state
        .bus
        .publish(SessionEventData::InboxDelivered {
            session_id: s1.session_id.clone(),
            inbox_id: "msg_user_1".to_owned(),
        })
        .await
        .expect("deliver msg_user_1");

    let loaded_msg = load_message_with_overlays(
        &fixture.state.db,
        &fixture.state.services().tools.live_tool_metadata,
        &s1.session_id,
        "msg_user_1",
    )
    .await
    .expect("load delivered message")
    .expect("delivered message must exist");
    assert_eq!(loaded_msg.id(), "msg_user_1");

    let delivered_prompt =
        TestClient::post(fixture.url(&format!("/api/session/{}/prompt", s1.session_id)))
            .json(&json!({
                "id": "msg_user_1",
                "text": "hello",
                "delivery": "queue",
                "resume": false
            }))
            .send(Arc::clone(&fixture.router))
            .await;
    assert_eq!(delivered_prompt.status_code, Some(StatusCode::CONFLICT));

    let delivered_synth =
        TestClient::post(fixture.url(&format!("/api/session/{}/synthetic", s1.session_id)))
            .json(&json!({
                "id": "msg_user_1",
                "text": "hello",
                "delivery": "queue",
                "resume": false
            }))
            .send(Arc::clone(&fixture.router))
            .await;
    assert_eq!(delivered_synth.status_code, Some(StatusCode::CONFLICT));

    let delivered_compact =
        TestClient::post(fixture.url(&format!("/api/session/{}/compact", s1.session_id)))
            .json(&json!({
                "id": "msg_user_1",
                "delivery": "queue"
            }))
            .send(Arc::clone(&fixture.router))
            .await;
    assert_eq!(delivered_compact.status_code, Some(StatusCode::CONFLICT));

    let api_conflict = admit_user_prompt(
        &fixture.state,
        &s1.session_id,
        "msg_user_1",
        Delivery::Queue,
        UserPayload {
            prompt: Prompt {
                text: "hello".to_owned(),
                files: None,
                agents: None,
                skills: None,
            },
            metadata: None,
        },
    )
    .await;
    assert!(matches!(api_conflict, Err(AdmitError::Conflict)));

    // 8. Public `admit_user_prompt` returns exact DB timestamp on fresh admit and replays idempotently.
    let info = admit_user_prompt(
        &fixture.state,
        &s2.session_id,
        "msg_direct_1",
        Delivery::Steer,
        UserPayload {
            prompt: Prompt {
                text: "direct".to_owned(),
                files: None,
                agents: None,
                skills: None,
            },
            metadata: None,
        },
    )
    .await
    .expect("direct admit");
    let direct_db_created: i64 = {
        let conn = fixture.state.db.acquire().await.expect("db conn");
        let mut stmt = conn
            .prepare("SELECT time_created FROM session_inbox WHERE id = ?1")
            .await
            .expect("prepare direct created");
        ox_db::optional(&mut stmt, ["msg_direct_1"])
            .await
            .expect("query direct")
            .expect("direct row")
            .get::<i64>(0)
            .expect("i64 direct created")
    };
    let Info::User { time, .. } = &info else {
        panic!("expected User info, got {info:?}");
    };
    assert_eq!(time.created, direct_db_created);

    let replayed = admit_user_prompt(
        &fixture.state,
        &s2.session_id,
        "msg_direct_1",
        Delivery::Steer,
        UserPayload {
            prompt: Prompt {
                text: "ignored".to_owned(),
                files: None,
                agents: None,
                skills: None,
            },
            metadata: None,
        },
    )
    .await
    .expect("direct replay");
    assert_eq!(replayed, info);

    fixture.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn import_rollback_and_delete_session_tree_clean_session_events_and_runner() {
    let fixture = Fixture::new().await;

    // 1. Trigger a real failed import (duplicate message ID causes `insert_rows`
    // to fail after `SessionCreated` committed), exercising `cleanup_import`
    // -> `delete_session_tree`.
    let rollback_id = "ses_import_rollback";
    let import_resp = TestClient::post(fixture.url("/api/experimental/session/import"))
        .json(&json!({
            "info": {
                "id": rollback_id,
                "title": "will fail"
            },
            "location": {
                "directory": fixture.directory
            },
            "messages": [
                {
                    "type": "system",
                    "id": "dup_msg_id",
                    "time": { "created": 100 },
                    "text": "first"
                },
                {
                    "type": "system",
                    "id": "dup_msg_id",
                    "time": { "created": 200 },
                    "text": "duplicate primary key"
                }
            ]
        }))
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(
        import_resp.status_code,
        Some(StatusCode::INTERNAL_SERVER_ERROR)
    );

    {
        let conn = fixture.state.db.acquire().await.expect("db conn");
        let mut s_stmt = conn
            .prepare("SELECT id FROM session_v2 WHERE id = ?1")
            .await
            .expect("prepare session check");
        assert!(
            ox_db::optional(&mut s_stmt, [rollback_id])
                .await
                .expect("query session")
                .is_none(),
            "failed import must roll back session_v2 row"
        );
        let mut seq_stmt = conn
            .prepare("SELECT seq FROM event_sequence WHERE aggregate_id = ?1")
            .await
            .expect("prepare seq check");
        assert!(
            ox_db::optional(&mut seq_stmt, [rollback_id])
                .await
                .expect("query seq")
                .is_none(),
            "failed import must purge event_sequence watermark"
        );
    }
    assert_eq!(
        count_events(&fixture.state.db, rollback_id).await,
        0,
        "failed import must purge durable event rows"
    );
    assert!(!fixture.state.runner.is_active(rollback_id));

    // 2. Direct `delete_session_tree` cleans up parent + child session rows, event logs, and runner state.
    let parent = create_root_session(
        &fixture.state,
        RootSessionSpec {
            session_id: Some("ses_tree_root".to_owned()),
            directory: Some(fixture.directory.clone()),
            ..RootSessionSpec::default()
        },
    )
    .await
    .expect("create tree root");
    let child = create_child_session(
        &fixture.state.db,
        &fixture.state.bus,
        ChildSessionSpec {
            parent_id: parent.session_id.clone(),
            session_id: Some("ses_tree_child".to_owned()),
            project_override: None,
            title: Some("child".to_owned()),
            agent: Some("explore".to_owned()),
            agent_constraint: AgentConstraint::SubagentOnly,
            model_policy: ChildModelPolicy::Explicit(None),
            metadata_policy: ChildMetadataPolicy::HostDefault,
            permissions_policy: ChildPermissionsPolicy::None,
            version: "test".to_owned(),
        },
    )
    .await
    .expect("create tree child");

    assert!(count_events(&fixture.state.db, &parent.session_id).await > 0);
    assert!(count_events(&fixture.state.db, &child.session_id).await > 0);

    {
        let conn = fixture.state.db.acquire().await.expect("db conn");
        for id in [&parent.session_id, &child.session_id] {
            let key = ox_schema::support::tool_view_relief_key(id);
            conn.execute(
                "INSERT INTO kv (key, value, time_created, time_updated) VALUES (?1, ?2, 1, 1)",
                (key.as_str(), r#"{"version":1,"entries":{}}"#),
            )
            .await
            .expect("insert tool_view_relief kv row");
        }
    }

    delete_session_tree(&fixture.state, &parent.session_id)
        .await
        .expect("delete session tree");

    for id in [&parent.session_id, &child.session_id] {
        let conn = fixture.state.db.acquire().await.expect("db conn");
        let mut stmt = conn
            .prepare("SELECT id FROM session_v2 WHERE id = ?1")
            .await
            .expect("prepare session check");
        assert!(
            ox_db::optional(&mut stmt, [id.as_str()])
                .await
                .expect("query session")
                .is_none(),
            "session {id} must be deleted"
        );
        let relief_key = ox_schema::support::tool_view_relief_key(id);
        let mut kv_stmt = conn
            .prepare("SELECT key FROM kv WHERE key = ?1")
            .await
            .expect("prepare tool_view_relief kv check");
        assert!(
            ox_db::optional(&mut kv_stmt, [relief_key.as_str()])
                .await
                .expect("query tool_view_relief kv")
                .is_none(),
            "tool_view_relief kv row for {id} must be deleted"
        );
        assert_eq!(
            count_events(&fixture.state.db, id).await,
            0,
            "events for {id} must be purged"
        );
        assert!(!fixture.state.runner.is_active(id));
    }

    fixture.finish().await;
}
