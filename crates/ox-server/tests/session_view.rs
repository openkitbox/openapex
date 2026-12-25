//! Regression tests for `POST /api/session/{sessionID}/view` wire parsing.
//!
//! Upstream `opencode-api-types::SessionViewInput` types `idle` as `f64`, so
//! clients serialize whole-number epoch-millisecond timestamps as JSON floats
//! (for example `{"idle": 1766675723034.0}`).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ox_core::config::Config;
use ox_core::event_bus::EventBus;
use ox_db::Db;
use ox_llm::chat_completions::EndpointRouter;
use ox_schema::event::SessionEventData;
use ox_server::api::AppState;
use ox_server::api::session::{RootSessionSpec, create_root_session};
use ox_server::{build_router, build_state_on_with_bus, runner};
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
        let home = std::env::temp_dir().join(format!("ox-session-view-{}", ox_schema::id::id("t")));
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

    async fn create_idle_session(&self) -> (String, i64) {
        let created = create_root_session(
            &self.state,
            RootSessionSpec {
                directory: Some(self.directory.clone()),
                title: Some("view test".to_owned()),
                ..RootSessionSpec::default()
            },
        )
        .await
        .expect("create root session");
        let session_id = created.session_id;
        self.state
            .bus
            .publish(SessionEventData::ExecutionStarted {
                session_id: session_id.clone(),
            })
            .await
            .expect("publish execution started");
        let idle = self
            .state
            .bus
            .publish_with_created(SessionEventData::ExecutionSucceeded {
                session_id: session_id.clone(),
            })
            .await
            .expect("publish execution succeeded");
        (session_id, idle)
    }

    async fn get_session(&self, session_id: &str) -> Value {
        let mut response = TestClient::get(self.url(&format!("/api/session/{session_id}")))
            .send(Arc::clone(&self.router))
            .await;
        assert_eq!(
            response.status_code,
            Some(StatusCode::OK),
            "GET /api/session/{session_id} should succeed"
        );
        response
            .take_json::<Value>()
            .await
            .expect("session response JSON")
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

#[tokio::test]
async fn session_view_accepts_integral_float_and_integer_idle_and_rejects_fractional() {
    let fixture = Fixture::new().await;
    let (session_id, idle) = fixture.create_idle_session().await;

    let before = fixture.get_session(&session_id).await;
    assert_eq!(
        before.pointer("/data/time/idle").and_then(Value::as_i64),
        Some(idle),
        "idle watermark should be projected before view"
    );
    assert_eq!(
        before.pointer("/data/time/viewed"),
        None,
        "time.viewed should start unset"
    );

    // Fractional float must fail closed with 400 InvalidRequestError.
    let fractional = TestClient::post(fixture.url(&format!("/api/session/{session_id}/view")))
        .json(&json!({ "idle": (idle as f64) + 0.5 }))
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(
        fractional.status_code,
        Some(StatusCode::BAD_REQUEST),
        "fractional idle timestamp must be rejected"
    );

    // Upstream `SessionViewInput { idle: f64 }` sends whole-number floats (`1766675723034.0`).
    let float_body = format!(r#"{{"idle":{idle}.0}}"#);
    let float_response = TestClient::post(fixture.url(&format!("/api/session/{session_id}/view")))
        .add_header("content-type", "application/json", true)
        .body(float_body)
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(
        float_response.status_code,
        Some(StatusCode::NO_CONTENT),
        "integral float idle timestamp must be accepted"
    );

    let after_float = fixture.get_session(&session_id).await;
    assert_eq!(
        after_float
            .pointer("/data/time/viewed")
            .and_then(Value::as_i64),
        Some(idle),
        "time.viewed should be projected after float idle view"
    );

    // Integer idle remains accepted and idempotent.
    let int_response = TestClient::post(fixture.url(&format!("/api/session/{session_id}/view")))
        .json(&json!({ "idle": idle }))
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(
        int_response.status_code,
        Some(StatusCode::NO_CONTENT),
        "integer idle timestamp must remain accepted"
    );

    // Missing idle still returns 400.
    let missing = TestClient::post(fixture.url(&format!("/api/session/{session_id}/view")))
        .json(&json!({}))
        .send(Arc::clone(&fixture.router))
        .await;
    assert_eq!(
        missing.status_code,
        Some(StatusCode::BAD_REQUEST),
        "missing idle must be rejected"
    );

    fixture.finish().await;
}
