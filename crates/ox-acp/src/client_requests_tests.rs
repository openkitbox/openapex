use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use agent_client_protocol as acp;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    BooleanPropertySchema, ClientCapabilities, ElicitationCapabilities, ElicitationContentValue,
    ElicitationFormCapabilities, ElicitationPropertySchema, EnumOption, MultiSelectItems,
    MultiSelectPropertySchema, StringPropertySchema, TitledMultiSelectItems,
};
use anyhow::{Context as _, Result, ensure};
use ox_schema::permission::Asked;
use salvo::conn::Listener as _;
use salvo::prelude::{Depot, Request, Response, Router, Server, StatusCode};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::oneshot;
use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};
use tokio_util::sync::CancellationToken;

use super::{
    ClientRequests, ElicitationResult, PermissionCall, PermissionResult, build_elicitation_schema,
};

const TEST_TIMEOUT: Duration = Duration::from_secs(5);
const SESSION_ID: &str = "ses_1";
const DIRECTORY: &str = "/work";

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    path: String,
    directory: Option<String>,
    body: Option<Value>,
}

struct MockServerState {
    requests: Mutex<Vec<RecordedRequest>>,
    delete_status: Mutex<StatusCode>,
}

impl MockServerState {
    fn new(delete_status: StatusCode) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            delete_status: Mutex::new(delete_status),
        })
    }

    fn record(&self, req: &Request, body: Option<Value>) {
        let directory = req
            .headers()
            .get("x-opencode-directory")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(RecordedRequest {
                method: req.method().as_str().to_owned(),
                path: req.uri().path().to_owned(),
                directory,
                body,
            });
    }

    fn recorded(&self) -> Vec<RecordedRequest> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set_delete_status(&self, status: StatusCode) {
        *self
            .delete_status
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = status;
    }
}

#[salvo::handler]
async fn handle_post(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let state = depot
        .get_typed::<Arc<MockServerState>>()
        .expect("mock server state");
    let body = req.parse_json::<Value>().await.ok();
    state.record(req, body);
    res.status_code(StatusCode::NO_CONTENT);
}

#[salvo::handler]
async fn handle_delete(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let state = depot
        .get_typed::<Arc<MockServerState>>()
        .expect("mock server state");
    state.record(req, None);
    let status = *state
        .delete_status
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    res.status_code(status);
}

struct MockServer {
    base: String,
    http: reqwest::Client,
    state: Arc<MockServerState>,
    handle: tokio::task::JoinHandle<()>,
}

impl MockServer {
    async fn start(delete_status: StatusCode) -> Result<Self> {
        let state = MockServerState::new(delete_status);
        let acceptor = salvo::conn::TcpListener::new("127.0.0.1:0")
            .try_bind()
            .await?;
        let addr = acceptor.local_addr()?;
        let router = Router::with_path("api/session/{session_id}")
            .hoop(salvo::affix_state::inject(Arc::clone(&state)))
            .push(Router::with_path("permission/{perm_id}/reply").post(handle_post))
            .push(
                Router::with_path("form/{form_id}")
                    .delete(handle_delete)
                    .push(Router::with_path("reply").post(handle_post)),
            );
        let handle = tokio::spawn(Server::new(acceptor).serve(router));
        let http = reqwest::Client::builder().no_proxy().build()?;
        Ok(Self {
            base: format!("http://{addr}"),
            http,
            state,
            handle,
        })
    }

    fn shutdown(self) {
        self.handle.abort();
    }
}

struct DuplexAgent {
    connection: ConnectionTo<acp::Client>,
    client_io: BufReader<tokio::io::DuplexStream>,
    keep_alive: oneshot::Sender<()>,
    agent_task: tokio::task::JoinHandle<Result<(), acp::Error>>,
}

impl DuplexAgent {
    async fn start() -> Result<Self> {
        let (agent_stream, client_stream) = tokio::io::duplex(16 * 1024);
        let (read, write) = tokio::io::split(agent_stream);
        let transport = acp::ByteStreams::new(write.compat_write(), read.compat());
        let (conn_tx, conn_rx) = oneshot::channel();
        let (keep_alive, keep_alive_rx) = oneshot::channel::<()>();
        let agent_task = tokio::spawn(async move {
            acp::Agent
                .v1()
                .name("test-agent")
                .connect_with(transport, async move |connection| {
                    let _ = conn_tx.send(connection);
                    let _ = keep_alive_rx.await;
                    Ok(())
                })
                .await
        });
        let connection = tokio::time::timeout(TEST_TIMEOUT, conn_rx)
            .await
            .context("timed out waiting for duplex ACP connection")??;
        Ok(Self {
            connection,
            client_io: BufReader::new(client_stream),
            keep_alive,
            agent_task,
        })
    }

    async fn read_message(&mut self) -> Result<Value> {
        let mut line = String::new();
        let read = tokio::time::timeout(TEST_TIMEOUT, self.client_io.read_line(&mut line))
            .await
            .context("timed out waiting for ACP wire message")??;
        ensure!(read != 0, "ACP duplex stream closed unexpectedly");
        Ok(serde_json::from_str(&line)?)
    }

    async fn write_message(&mut self, message: &Value) -> Result<()> {
        self.client_io
            .write_all(format!("{message}\n").as_bytes())
            .await?;
        self.client_io.flush().await?;
        Ok(())
    }

    async fn shutdown(self) -> Result<()> {
        let _ = self.keep_alive.send(());
        drop(self.client_io);
        let _ = tokio::time::timeout(TEST_TIMEOUT, self.agent_task)
            .await
            .context("timed out shutting down duplex ACP agent")?;
        Ok(())
    }
}

fn sample_asked(id: &str) -> Asked {
    serde_json::from_value(json!({
        "id": id,
        "sessionID": SESSION_ID,
        "action": "bash",
        "resources": ["/work/script.sh"],
        "message": "Run script",
    }))
    .expect("valid Asked fixture")
}

fn form_capabilities() -> ClientCapabilities {
    ClientCapabilities::new()
        .elicitation(ElicitationCapabilities::new().form(ElicitationFormCapabilities::new()))
}

#[test]
fn schema_falls_back_to_required_answer_when_fields_missing_empty_or_malformed() {
    let expected = build_elicitation_schema(&json!({ "id": "frm_1", "sessionID": SESSION_ID }));
    assert_eq!(expected.properties.len(), 1);
    assert_eq!(
        expected.properties.get("answer"),
        Some(&ElicitationPropertySchema::String(
            StringPropertySchema::new()
        ))
    );
    assert_eq!(
        expected.required.as_deref(),
        Some(&["answer".to_owned()][..])
    );

    let empty = build_elicitation_schema(&json!({ "fields": [] }));
    assert_eq!(empty, expected, "empty fields array must fall back");

    let malformed = build_elicitation_schema(&json!({
        "fields": [
            { "type": "string" },
            { "type": "string", "key": "" },
            "not-an-object"
        ]
    }));
    assert_eq!(
        malformed, expected,
        "fields without valid keys must fall back"
    );
}

#[test]
fn schema_maps_string_free_text_single_select_and_custom_options() {
    let form = json!({
        "fields": [
            {
                "type": "string",
                "key": "note",
                "title": "Notes",
                "description": "Optional context",
                "required": false
            },
            {
                "type": "string",
                "key": "runtime",
                "title": "Runtime",
                "description": "Pick one runtime",
                "options": [
                    { "value": "tokio", "label": "Tokio", "description": "Async runtime" },
                    { "value": "smol", "label": "Smol" }
                ]
            },
            {
                "type": "string",
                "key": "framework",
                "title": "Framework",
                "description": "Pick or enter custom",
                "custom": true,
                "options": [
                    { "value": "salvo", "label": "Salvo", "description": "Fast web" },
                    { "value": "axum", "label": "axum" }
                ]
            }
        ]
    });

    let schema = build_elicitation_schema(&form);
    assert_eq!(
        schema.required.as_deref(),
        Some(&["runtime".to_owned(), "framework".to_owned()][..])
    );

    assert_eq!(
        schema.properties.get("note"),
        Some(&ElicitationPropertySchema::String(
            StringPropertySchema::new()
                .title("Notes")
                .description("Optional context")
        ))
    );

    assert_eq!(
        schema.properties.get("runtime"),
        Some(&ElicitationPropertySchema::String(
            StringPropertySchema::new()
                .title("Runtime")
                .description("Pick one runtime")
                .one_of(vec![
                    EnumOption::new("tokio", "Tokio").description("Async runtime"),
                    EnumOption::new("smol", "Smol"),
                ])
        ))
    );

    let Some(ElicitationPropertySchema::String(framework)) = schema.properties.get("framework")
    else {
        panic!("expected string schema for custom string field");
    };
    assert_eq!(framework.title.as_deref(), Some("Framework"));
    assert_eq!(framework.one_of, None, "custom string must not lock oneOf");
    let desc = framework
        .description
        .as_deref()
        .expect("custom string should carry option hints");
    assert!(
        desc.starts_with("Pick or enter custom\nOptions: "),
        "unexpected custom description: {desc}"
    );
    assert!(desc.contains("Salvo [salvo] (Fast web)"), "desc: {desc}");
    assert!(desc.contains("axum"), "desc: {desc}");
}

#[test]
fn schema_maps_multiselect_titled_and_custom_fallback() {
    let form = json!({
        "fields": [
            {
                "type": "multiselect",
                "key": "targets",
                "title": "Targets",
                "description": "Select targets",
                "options": [
                    { "value": "linux", "label": "Linux", "description": "x86_64" },
                    { "value": "macos", "label": "macOS" }
                ]
            },
            {
                "type": "multiselect",
                "key": "tags",
                "title": "Tags",
                "custom": true,
                "options": [
                    { "value": "fast", "label": "fast" },
                    { "value": "safe", "label": "Safe" }
                ]
            },
            {
                "type": "multiselect",
                "key": "empty_multi",
                "title": "Empty",
                "options": []
            }
        ]
    });

    let schema = build_elicitation_schema(&form);
    let expected_multi = MultiSelectPropertySchema::titled(vec![
        EnumOption::new("linux", "Linux").description("x86_64"),
        EnumOption::new("macos", "macOS"),
    ])
    .title("Targets")
    .description("Select targets");
    assert_eq!(
        schema.properties.get("targets"),
        Some(&ElicitationPropertySchema::Array(expected_multi))
    );
    if let Some(ElicitationPropertySchema::Array(array_schema)) = schema.properties.get("targets") {
        assert_eq!(
            array_schema.items,
            MultiSelectItems::Titled(TitledMultiSelectItems::new(vec![
                EnumOption::new("linux", "Linux").description("x86_64"),
                EnumOption::new("macos", "macOS"),
            ]))
        );
    }

    let Some(ElicitationPropertySchema::String(tags)) = schema.properties.get("tags") else {
        panic!("expected string fallback for custom multiselect");
    };
    assert_eq!(tags.title.as_deref(), Some("Tags"));
    let desc = tags
        .description
        .as_deref()
        .expect("custom multiselect should list option hints");
    assert!(desc.contains("Options:"), "desc: {desc}");
    assert!(desc.contains("fast"), "desc: {desc}");
    assert!(desc.contains("Safe [safe]"), "desc: {desc}");

    assert_eq!(
        schema.properties.get("empty_multi"),
        Some(&ElicitationPropertySchema::String(
            StringPropertySchema::new().title("Empty")
        ))
    );
}

#[test]
fn schema_maps_boolean_unknown_type_and_mixed_multi_field_form() {
    let form = json!({
        "fields": [
            {
                "type": "boolean",
                "key": "confirm",
                "title": "Confirm deploy",
                "description": "Proceed with rollout?",
                "default": true,
                "required": false
            },
            {
                "type": "custom_future_type",
                "key": "mystery",
                "title": "Mystery",
                "description": "Fallback text"
            },
            {
                "type": "string",
                "key": "env",
                "options": [{ "value": "prod", "label": "Production" }]
            }
        ]
    });

    let schema = build_elicitation_schema(&form);
    assert_eq!(
        schema.properties.get("confirm"),
        Some(&ElicitationPropertySchema::Boolean(
            BooleanPropertySchema::new()
                .title("Confirm deploy")
                .description("Proceed with rollout?")
                .default_value(true)
        ))
    );
    assert_eq!(
        schema.properties.get("mystery"),
        Some(&ElicitationPropertySchema::String(
            StringPropertySchema::new()
                .title("Mystery")
                .description("Fallback text")
        ))
    );
    assert_eq!(
        schema.properties.get("env"),
        Some(&ElicitationPropertySchema::String(
            StringPropertySchema::new().one_of(vec![EnumOption::new("prod", "Production")])
        ))
    );
    assert_eq!(
        schema.required.as_deref(),
        Some(&["mystery".to_owned(), "env".to_owned()][..])
    );
}

#[test]
fn registries_cancel_in_place_deduplicate_and_recover_from_poisoned_locks() {
    let requests = ClientRequests::default();

    let token = requests
        .begin_permission("perm_1")
        .expect("first permission registration succeeds");
    assert!(
        requests.begin_permission("perm_1").is_none(),
        "duplicate permission id must be rejected"
    );
    assert!(requests.cancel_permission("perm_1"));
    assert!(
        token.is_cancelled(),
        "cancel_permission must cancel stored token in place"
    );
    assert!(
        requests.begin_permission("perm_1").is_none(),
        "entry must remain registered until finish_permission"
    );
    requests.finish_permission("perm_1");
    assert!(!requests.cancel_permission("perm_1"));
    assert!(requests.begin_permission("perm_1").is_some());

    assert!(requests.begin_form("frm_1"));
    assert!(!requests.begin_form("frm_1"));
    let form_token = requests.form_token("frm_1");
    assert!(!form_token.is_cancelled());
    assert!(requests.cancel_form("frm_1"));
    assert!(form_token.is_cancelled());
    assert!(!requests.begin_form("frm_1"));
    requests.finish_form("frm_1");
    assert!(!requests.cancel_form("frm_1"));
    assert!(requests.begin_form("frm_1"));

    // Poison every internal mutex and verify operations still recover cleanly.
    let cap_lock = Arc::clone(&requests.capabilities);
    let perm_lock = Arc::clone(&requests.pending_permissions);
    let form_lock = Arc::clone(&requests.pending_forms);
    let _ = std::thread::spawn(move || {
        let _c = cap_lock.lock();
        let _p = perm_lock.lock();
        let _f = form_lock.lock();
        panic!("intentional poison");
    })
    .join();

    requests.set_capabilities(form_capabilities());
    assert!(requests.supports_form_elicitation());
    assert!(requests.begin_permission("perm_after_poison").is_some());
    assert!(requests.cancel_permission("perm_after_poison"));
    requests.finish_permission("perm_after_poison");
    assert!(requests.begin_form("frm_after_poison"));
    assert!(requests.cancel_form("frm_after_poison"));
    requests.finish_form("frm_after_poison");
}

#[tokio::test]
async fn request_permission_pre_settled_skips_acp_and_server_reject() -> Result<()> {
    let server = MockServer::start(StatusCode::NO_CONTENT).await?;
    let duplex = DuplexAgent::start().await?;
    let requests = ClientRequests::default();
    let asked = sample_asked("perm_pre");

    let settled = requests
        .begin_permission(&asked.id)
        .expect("begin_permission succeeds");
    assert!(requests.cancel_permission(&asked.id));

    let cancellation = requests.request_token();
    let result = requests
        .request_permission(
            &server.http,
            &server.base,
            PermissionCall {
                asked: &asked,
                client_session: SESSION_ID,
                connection: &duplex.connection,
                cancellation: &cancellation,
                directory: DIRECTORY,
                settled: &settled,
            },
        )
        .await
        .map_err(|error| anyhow::anyhow!("request_permission failed: {error}"))?;
    requests.finish_permission(&asked.id);

    assert_eq!(result, PermissionResult::Cancelled);
    assert!(
        server.state.recorded().is_empty(),
        "pre-settled permission must not POST reject: {:?}",
        server.state.recorded()
    );

    duplex.shutdown().await?;
    server.shutdown();
    Ok(())
}

#[tokio::test]
async fn request_permission_mid_flight_settled_cancels_acp_without_server_reject() -> Result<()> {
    let server = MockServer::start(StatusCode::NO_CONTENT).await?;
    let mut duplex = DuplexAgent::start().await?;
    let requests = ClientRequests::default();
    let asked = sample_asked("perm_mid");
    let settled = requests
        .begin_permission(&asked.id)
        .expect("begin_permission succeeds");
    let cancellation = requests.request_token();

    let task = {
        let requests = requests.clone();
        let http = server.http.clone();
        let base = server.base.clone();
        let asked = asked.clone();
        let connection = duplex.connection.clone();
        let settled = settled.clone();
        tokio::spawn(async move {
            let outcome = requests
                .request_permission(
                    &http,
                    &base,
                    PermissionCall {
                        asked: &asked,
                        client_session: SESSION_ID,
                        connection: &connection,
                        cancellation: &cancellation,
                        directory: DIRECTORY,
                        settled: &settled,
                    },
                )
                .await;
            requests.finish_permission(&asked.id);
            outcome
        })
    };

    let wire_request = duplex.read_message().await?;
    assert_eq!(wire_request["method"], "session/request_permission");
    let request_id = wire_request["id"].clone();

    assert!(requests.cancel_permission(&asked.id));

    let cancel_msg = duplex.read_message().await?;
    assert_eq!(cancel_msg["method"], "$/cancel_request");
    assert_eq!(cancel_msg["params"]["requestId"], request_id);

    let outcome = tokio::time::timeout(TEST_TIMEOUT, task)
        .await
        .context("timed out waiting for permission task")??
        .map_err(|error| anyhow::anyhow!("request_permission failed: {error}"))?;
    assert_eq!(outcome, PermissionResult::Cancelled);
    assert!(
        server.state.recorded().is_empty(),
        "settled permission must not POST reject: {:?}",
        server.state.recorded()
    );

    duplex.shutdown().await?;
    server.shutdown();
    Ok(())
}

#[tokio::test]
async fn request_permission_turn_cancellation_posts_reject() -> Result<()> {
    let server = MockServer::start(StatusCode::NO_CONTENT).await?;
    let mut duplex = DuplexAgent::start().await?;
    let requests = ClientRequests::default();
    let asked = sample_asked("perm_cancel");
    let settled = requests
        .begin_permission(&asked.id)
        .expect("begin_permission succeeds");
    let cancellation = requests.request_token();

    let task = {
        let requests = requests.clone();
        let http = server.http.clone();
        let base = server.base.clone();
        let asked = asked.clone();
        let connection = duplex.connection.clone();
        let cancellation = cancellation.clone();
        tokio::spawn(async move {
            let outcome = requests
                .request_permission(
                    &http,
                    &base,
                    PermissionCall {
                        asked: &asked,
                        client_session: SESSION_ID,
                        connection: &connection,
                        cancellation: &cancellation,
                        directory: DIRECTORY,
                        settled: &settled,
                    },
                )
                .await;
            requests.finish_permission(&asked.id);
            outcome
        })
    };

    let wire_request = duplex.read_message().await?;
    assert_eq!(wire_request["method"], "session/request_permission");
    let request_id = wire_request["id"].clone();

    cancellation.cancel();

    let cancel_msg = duplex.read_message().await?;
    assert_eq!(cancel_msg["method"], "$/cancel_request");
    assert_eq!(cancel_msg["params"]["requestId"], request_id);

    let outcome = tokio::time::timeout(TEST_TIMEOUT, task)
        .await
        .context("timed out waiting for cancelled permission task")??
        .map_err(|error| anyhow::anyhow!("request_permission failed: {error}"))?;
    assert_eq!(outcome, PermissionResult::Cancelled);

    let recorded = server.state.recorded();
    assert_eq!(
        recorded.len(),
        1,
        "expected single reject POST: {recorded:?}"
    );
    assert_eq!(recorded[0].method, "POST");
    assert_eq!(
        recorded[0].path,
        format!("/api/session/{SESSION_ID}/permission/perm_cancel/reply")
    );
    assert_eq!(recorded[0].directory.as_deref(), Some(DIRECTORY));
    assert_eq!(recorded[0].body, Some(json!({ "decision": "reject" })));

    duplex.shutdown().await?;
    server.shutdown();
    Ok(())
}

#[tokio::test]
async fn request_elicitation_with_fields_posts_answer() -> Result<()> {
    let server = MockServer::start(StatusCode::NO_CONTENT).await?;
    let mut duplex = DuplexAgent::start().await?;
    let requests = ClientRequests::default();
    requests.set_capabilities(form_capabilities());

    let form = json!({
        "id": "frm_accept",
        "sessionID": SESSION_ID,
        "title": "Configure release",
        "fields": [
            {
                "type": "string",
                "key": "channel",
                "title": "Channel",
                "options": [
                    { "value": "stable", "label": "Stable" },
                    { "value": "beta", "label": "Beta" }
                ]
            },
            {
                "type": "multiselect",
                "key": "targets",
                "title": "Targets",
                "options": [
                    { "value": "linux", "label": "Linux" },
                    { "value": "macos", "label": "macOS" }
                ]
            },
            {
                "type": "boolean",
                "key": "publish",
                "title": "Publish",
                "default": false
            }
        ]
    });

    assert!(requests.begin_form("frm_accept"));
    let cancellation = requests.request_token();
    let task = {
        let requests = requests.clone();
        let http = server.http.clone();
        let base = server.base.clone();
        let form = form.clone();
        let connection = duplex.connection.clone();
        tokio::spawn(async move {
            let outcome = requests
                .request_elicitation(&http, &base, &form, &connection, &cancellation, DIRECTORY)
                .await;
            requests.finish_form("frm_accept");
            outcome
        })
    };

    let wire_request = duplex.read_message().await?;
    assert_eq!(wire_request["method"], "elicitation/create");
    let schema = &wire_request["params"]["requestedSchema"];
    assert_eq!(schema["properties"]["channel"]["type"], "string");
    assert_eq!(
        schema["properties"]["channel"]["oneOf"][0]["const"],
        "stable"
    );
    assert_eq!(schema["properties"]["targets"]["type"], "array");
    assert_eq!(
        schema["properties"]["targets"]["items"]["anyOf"][1]["const"],
        "macos"
    );
    assert_eq!(schema["properties"]["publish"]["type"], "boolean");
    assert_eq!(schema["properties"]["publish"]["default"], false);

    duplex
        .write_message(&json!({
            "jsonrpc": "2.0",
            "id": wire_request["id"],
            "result": {
                "action": "accept",
                "content": {
                    "channel": "stable",
                    "targets": ["linux", "macos"],
                    "publish": true
                }
            }
        }))
        .await?;

    let outcome = tokio::time::timeout(TEST_TIMEOUT, task)
        .await
        .context("timed out waiting for elicitation task")??
        .map_err(|error| anyhow::anyhow!("request_elicitation failed: {error}"))?;
    let mut expected_content = BTreeMap::new();
    expected_content.insert(
        "channel".to_owned(),
        ElicitationContentValue::String("stable".to_owned()),
    );
    expected_content.insert(
        "targets".to_owned(),
        ElicitationContentValue::StringArray(vec!["linux".to_owned(), "macos".to_owned()]),
    );
    expected_content.insert("publish".to_owned(), ElicitationContentValue::Boolean(true));
    assert_eq!(outcome, ElicitationResult::Accepted(expected_content));

    let recorded = server.state.recorded();
    assert_eq!(
        recorded.len(),
        1,
        "expected single form reply: {recorded:?}"
    );
    assert_eq!(recorded[0].method, "POST");
    assert_eq!(
        recorded[0].path,
        format!("/api/session/{SESSION_ID}/form/frm_accept/reply")
    );
    assert_eq!(recorded[0].directory.as_deref(), Some(DIRECTORY));
    assert_eq!(
        recorded[0].body,
        Some(json!({
            "answer": {
                "channel": "stable",
                "targets": ["linux", "macos"],
                "publish": true
            }
        }))
    );

    duplex.shutdown().await?;
    server.shutdown();
    Ok(())
}

#[tokio::test]
async fn request_elicitation_cancel_form_withdraws_without_duplicate_delete() -> Result<()> {
    let server = MockServer::start(StatusCode::NO_CONTENT).await?;
    let mut duplex = DuplexAgent::start().await?;
    let requests = ClientRequests::default();
    requests.set_capabilities(form_capabilities());

    // 1. Cancelled before request_elicitation begins.
    let pre_form = json!({
        "id": "frm_pre",
        "sessionID": SESSION_ID,
        "title": "Pre-cancelled",
        "fields": [{ "type": "string", "key": "answer" }]
    });
    assert!(requests.begin_form("frm_pre"));
    assert!(requests.cancel_form("frm_pre"));
    let pre_outcome = requests
        .request_elicitation(
            &server.http,
            &server.base,
            &pre_form,
            &duplex.connection,
            &CancellationToken::new(),
            DIRECTORY,
        )
        .await
        .map_err(|error| anyhow::anyhow!("pre-cancelled elicitation failed: {error}"))?;
    requests.finish_form("frm_pre");
    assert_eq!(pre_outcome, ElicitationResult::Cancelled);
    assert!(
        server.state.recorded().is_empty(),
        "pre-settled form must not DELETE: {:?}",
        server.state.recorded()
    );

    // 2. Cancelled mid-flight via form.replied / form.cancelled.
    let mid_form = json!({
        "id": "frm_mid",
        "sessionID": SESSION_ID,
        "title": "Mid-flight",
        "fields": [{ "type": "string", "key": "answer" }]
    });
    assert!(requests.begin_form("frm_mid"));
    let task = {
        let requests = requests.clone();
        let http = server.http.clone();
        let base = server.base.clone();
        let form = mid_form.clone();
        let connection = duplex.connection.clone();
        tokio::spawn(async move {
            let outcome = requests
                .request_elicitation(
                    &http,
                    &base,
                    &form,
                    &connection,
                    &CancellationToken::new(),
                    DIRECTORY,
                )
                .await;
            requests.finish_form("frm_mid");
            outcome
        })
    };

    let wire_request = duplex.read_message().await?;
    assert_eq!(wire_request["method"], "elicitation/create");
    let request_id = wire_request["id"].clone();

    assert!(requests.cancel_form("frm_mid"));

    let cancel_msg = duplex.read_message().await?;
    assert_eq!(cancel_msg["method"], "$/cancel_request");
    assert_eq!(cancel_msg["params"]["requestId"], request_id);

    let mid_outcome = tokio::time::timeout(TEST_TIMEOUT, task)
        .await
        .context("timed out waiting for cancelled elicitation task")??
        .map_err(|error| anyhow::anyhow!("mid-flight elicitation failed: {error}"))?;
    assert_eq!(mid_outcome, ElicitationResult::Cancelled);
    assert!(
        server.state.recorded().is_empty(),
        "settled form must not DELETE: {:?}",
        server.state.recorded()
    );

    duplex.shutdown().await?;
    server.shutdown();
    Ok(())
}

#[tokio::test]
async fn settle_form_cancel_treats_404_and_409_as_ok_and_client_error_fails_closed() -> Result<()> {
    let server = MockServer::start(StatusCode::NOT_FOUND).await?;
    let mut duplex = DuplexAgent::start().await?;
    let form = json!({
        "id": "frm_cleanup",
        "sessionID": SESSION_ID,
        "title": "Cleanup",
        "fields": [{ "type": "string", "key": "answer" }]
    });

    ClientRequests::settle_form_for_task(&server.http, &server.base, &form, DIRECTORY)
        .await
        .map_err(|error| anyhow::anyhow!("404 delete should succeed: {error}"))?;

    server.state.set_delete_status(StatusCode::CONFLICT);
    ClientRequests::settle_form_for_task(&server.http, &server.base, &form, DIRECTORY)
        .await
        .map_err(|error| anyhow::anyhow!("409 delete should succeed: {error}"))?;

    server
        .state
        .set_delete_status(StatusCode::INTERNAL_SERVER_ERROR);
    let err = ClientRequests::settle_form_for_task(&server.http, &server.base, &form, DIRECTORY)
        .await
        .expect_err("500 delete must fail");
    assert!(
        err.to_string().contains("500")
            || err
                .data
                .as_ref()
                .and_then(Value::as_str)
                .is_some_and(|text| text.contains("500")),
        "unexpected error: {err:?}"
    );

    // Client JSON-RPC error during elicitation must fail closed with DELETE.
    server.state.set_delete_status(StatusCode::NO_CONTENT);
    let requests = ClientRequests::default();
    requests.set_capabilities(form_capabilities());
    let err_form = json!({
        "id": "frm_err",
        "sessionID": SESSION_ID,
        "title": "Will fail",
        "fields": [{ "type": "string", "key": "answer" }]
    });
    let task = {
        let requests = requests.clone();
        let http = server.http.clone();
        let base = server.base.clone();
        let form = err_form.clone();
        let connection = duplex.connection.clone();
        tokio::spawn(async move {
            requests
                .request_elicitation(
                    &http,
                    &base,
                    &form,
                    &connection,
                    &CancellationToken::new(),
                    DIRECTORY,
                )
                .await
        })
    };

    let wire_request = duplex.read_message().await?;
    assert_eq!(wire_request["method"], "elicitation/create");
    duplex
        .write_message(&json!({
            "jsonrpc": "2.0",
            "id": wire_request["id"],
            "error": {
                "code": -32000,
                "message": "dialog failed"
            }
        }))
        .await?;

    let outcome = tokio::time::timeout(TEST_TIMEOUT, task)
        .await
        .context("timed out waiting for failed elicitation task")??;
    assert!(outcome.is_err(), "client error must propagate");

    let recorded = server.state.recorded();
    let deletes: Vec<&RecordedRequest> = recorded
        .iter()
        .filter(|req| req.method == "DELETE" && req.path.ends_with("/form/frm_err"))
        .collect();
    assert_eq!(deletes.len(), 1, "expected fail-closed DELETE for frm_err");

    duplex.shutdown().await?;
    server.shutdown();
    Ok(())
}

#[tokio::test]
async fn request_permission_settled_beats_simultaneous_turn_cancellation() -> Result<()> {
    let server = MockServer::start(StatusCode::NO_CONTENT).await?;
    let mut duplex = DuplexAgent::start().await?;
    let requests = ClientRequests::default();

    for iteration in 0..20 {
        let perm_id = format!("perm_race_{iteration}");
        let asked = sample_asked(&perm_id);
        let settled = requests
            .begin_permission(&asked.id)
            .expect("begin_permission succeeds");
        let cancellation = requests.request_token();

        let task = {
            let requests = requests.clone();
            let http = server.http.clone();
            let base = server.base.clone();
            let asked = asked.clone();
            let connection = duplex.connection.clone();
            let cancellation = cancellation.clone();
            tokio::spawn(async move {
                let outcome = requests
                    .request_permission(
                        &http,
                        &base,
                        PermissionCall {
                            asked: &asked,
                            client_session: SESSION_ID,
                            connection: &connection,
                            cancellation: &cancellation,
                            directory: DIRECTORY,
                            settled: &settled,
                        },
                    )
                    .await;
                requests.finish_permission(&asked.id);
                outcome
            })
        };

        let wire_request = duplex.read_message().await?;
        assert_eq!(wire_request["method"], "session/request_permission");
        let request_id = wire_request["id"].clone();

        // Cancel both tokens before yielding so both select! arms are ready
        // simultaneously on the next poll of the spawned task.
        cancellation.cancel();
        assert!(requests.cancel_permission(&asked.id));

        let cancel_msg = duplex.read_message().await?;
        assert_eq!(cancel_msg["method"], "$/cancel_request");
        assert_eq!(cancel_msg["params"]["requestId"], request_id);

        let outcome = tokio::time::timeout(TEST_TIMEOUT, task)
            .await
            .context("timed out waiting for permission race task")??
            .map_err(|error| anyhow::anyhow!("request_permission failed: {error}"))?;
        assert_eq!(outcome, PermissionResult::Cancelled);
    }

    assert!(
        server.state.recorded().is_empty(),
        "settled permission must never emit reject even when cancellation is simultaneously ready: {:?}",
        server.state.recorded()
    );

    duplex.shutdown().await?;
    server.shutdown();
    Ok(())
}

#[tokio::test]
async fn request_elicitation_settled_beats_simultaneous_turn_cancellation() -> Result<()> {
    let server = MockServer::start(StatusCode::NO_CONTENT).await?;
    let mut duplex = DuplexAgent::start().await?;
    let requests = ClientRequests::default();
    requests.set_capabilities(form_capabilities());

    for iteration in 0..20 {
        let form_id = format!("frm_race_{iteration}");
        let form = json!({
            "id": form_id,
            "sessionID": SESSION_ID,
            "title": "Race",
            "fields": [{ "type": "string", "key": "answer" }]
        });
        assert!(requests.begin_form(&form_id));
        let cancellation = requests.request_token();

        let task = {
            let requests = requests.clone();
            let http = server.http.clone();
            let base = server.base.clone();
            let form = form.clone();
            let form_id = form_id.clone();
            let connection = duplex.connection.clone();
            let cancellation = cancellation.clone();
            tokio::spawn(async move {
                let outcome = requests
                    .request_elicitation(&http, &base, &form, &connection, &cancellation, DIRECTORY)
                    .await;
                requests.finish_form(&form_id);
                outcome
            })
        };

        let wire_request = duplex.read_message().await?;
        assert_eq!(wire_request["method"], "elicitation/create");
        let request_id = wire_request["id"].clone();

        // Cancel both tokens before yielding so both select! arms are ready
        // simultaneously on the next poll of the spawned task.
        cancellation.cancel();
        assert!(requests.cancel_form(&form_id));

        let cancel_msg = duplex.read_message().await?;
        assert_eq!(cancel_msg["method"], "$/cancel_request");
        assert_eq!(cancel_msg["params"]["requestId"], request_id);

        let outcome = tokio::time::timeout(TEST_TIMEOUT, task)
            .await
            .context("timed out waiting for elicitation race task")??
            .map_err(|error| anyhow::anyhow!("request_elicitation failed: {error}"))?;
        assert_eq!(outcome, ElicitationResult::Cancelled);
    }

    assert!(
        server.state.recorded().is_empty(),
        "settled form must never emit DELETE even when cancellation is simultaneously ready: {:?}",
        server.state.recorded()
    );

    duplex.shutdown().await?;
    server.shutdown();
    Ok(())
}
