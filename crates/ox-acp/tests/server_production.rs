use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use agent_client_protocol as acp;
use anyhow::{Context as _, Result, ensure};
use futures_util::Stream;
use ox_acp::{Bridge, serve};
use salvo::conn::Listener as _;
use salvo::http::header::{CONTENT_TYPE, HeaderValue};
use salvo::prelude::{Depot, Json, Request, Response, Router, Server, StatusCode};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::{Notify, mpsc};
use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};

const TEST_TIMEOUT: Duration = Duration::from_secs(5);

struct Gate {
    entered: Notify,
    release: Notify,
}

impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: Notify::new(),
            release: Notify::new(),
        })
    }
}

#[derive(Debug, Clone)]
struct RecordedHttp {
    method: String,
    path: String,
    query: Option<String>,
    directory: Option<String>,
    body: Option<Value>,
}

struct EventBody {
    rx: mpsc::UnboundedReceiver<String>,
}

impl Stream for EventBody {
    type Item = Result<String, std::convert::Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx).map(|item| item.map(Ok))
    }
}

fn sse_frame(value: &Value) -> String {
    format!("data: {value}\n\n")
}

#[derive(Clone)]
enum DeleteMode {
    NoContent,
    PlainText404,
    SessionNotFound404,
}

struct MockConfig {
    models: Value,
    default_model: Value,
    load_message_gate: Option<Arc<Gate>>,
    prompt_gate: Option<Arc<Gate>>,
    prompt_status: StatusCode,
    wait_gate_for: Option<(String, Arc<Gate>)>,
    delete_modes: HashMap<String, DeleteMode>,
    not_found_sessions: Vec<String>,
    auto_interrupt_sse: bool,
}

impl Default for MockConfig {
    fn default() -> Self {
        Self {
            models: json!([]),
            default_model: Value::Null,
            load_message_gate: None,
            prompt_gate: None,
            prompt_status: StatusCode::NO_CONTENT,
            wait_gate_for: None,
            delete_modes: HashMap::new(),
            not_found_sessions: Vec::new(),
            auto_interrupt_sse: true,
        }
    }
}

struct MockState {
    config: MockConfig,
    next_session: AtomicUsize,
    http_log: Mutex<Vec<RecordedHttp>>,
    event_queries: Mutex<Vec<Option<String>>>,
    event_streams: Mutex<Vec<mpsc::UnboundedSender<String>>>,
    event_opened: Notify,
    prompt_admitted: Notify,
    interrupt_received: Notify,
    form_deleted: Notify,
    form_replied: Notify,
    permission_replied: Notify,
    deleted_forms: Mutex<HashMap<String, usize>>,
}

impl MockState {
    fn new(config: MockConfig) -> Arc<Self> {
        Arc::new(Self {
            config,
            next_session: AtomicUsize::new(1),
            http_log: Mutex::new(Vec::new()),
            event_queries: Mutex::new(Vec::new()),
            event_streams: Mutex::new(Vec::new()),
            event_opened: Notify::new(),
            prompt_admitted: Notify::new(),
            interrupt_received: Notify::new(),
            form_deleted: Notify::new(),
            form_replied: Notify::new(),
            permission_replied: Notify::new(),
            deleted_forms: Mutex::new(HashMap::new()),
        })
    }

    fn record(&self, req: &Request, body: Option<Value>) {
        let directory = req
            .headers()
            .get("x-opencode-directory")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        self.http_log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(RecordedHttp {
                method: req.method().as_str().to_owned(),
                path: req.uri().path().to_owned(),
                query: req.uri().query().map(str::to_owned),
                directory,
                body,
            });
    }

    fn recorded(&self) -> Vec<RecordedHttp> {
        self.http_log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn event_queries(&self) -> Vec<Option<String>> {
        self.event_queries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn broadcast_sse(&self, payload: &Value) {
        let line = sse_frame(payload);
        let mut streams = self
            .event_streams
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        streams.retain(|tx| tx.send(line.clone()).is_ok());
    }

    fn close_all_sse(&self) {
        self.event_streams
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

#[salvo::handler]
async fn create_session(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let state = depot.get_typed::<Arc<MockState>>().expect("mock state");
    state.record(req, None);
    let n = state.next_session.fetch_add(1, Ordering::SeqCst);
    res.render(Json(json!({
        "data": {
            "id": format!("ses_{n}"),
            "location": { "directory": "/work" },
            "agent": null,
            "model": null,
        }
    })));
}

#[salvo::handler]
async fn get_session(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let state = depot.get_typed::<Arc<MockState>>().expect("mock state");
    state.record(req, None);
    let id = req.param::<String>("id").unwrap_or_default();
    if state.config.not_found_sessions.iter().any(|s| s == &id) {
        res.status_code(StatusCode::NOT_FOUND);
        res.render(Json(json!({
            "_tag": "SessionNotFoundError",
            "message": format!("session {id} not found"),
        })));
        return;
    }
    res.render(Json(json!({
        "data": {
            "id": id,
            "location": { "directory": "/work" },
            "agent": null,
            "model": null,
        }
    })));
}

#[salvo::handler]
async fn delete_session(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let state = depot.get_typed::<Arc<MockState>>().expect("mock state");
    state.record(req, None);
    let id = req.param::<String>("id").unwrap_or_default();
    match state
        .config
        .delete_modes
        .get(&id)
        .cloned()
        .unwrap_or(DeleteMode::NoContent)
    {
        DeleteMode::NoContent => {
            res.status_code(StatusCode::NO_CONTENT);
        }
        DeleteMode::PlainText404 => {
            res.status_code(StatusCode::NOT_FOUND);
            res.render("not found plain text");
        }
        DeleteMode::SessionNotFound404 => {
            res.status_code(StatusCode::NOT_FOUND);
            res.render(Json(json!({ "_tag": "SessionNotFoundError" })));
        }
    }
}

#[salvo::handler]
async fn list_messages(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let state = depot.get_typed::<Arc<MockState>>().expect("mock state");
    state.record(req, None);
    if let Some(gate) = &state.config.load_message_gate {
        gate.entered.notify_one();
        gate.release.notified().await;
    }
    res.render(Json(json!({ "data": [], "cursor": null })));
}

#[salvo::handler]
async fn get_agents(res: &mut Response) {
    res.render(Json(json!({ "data": [] })));
}

#[salvo::handler]
async fn get_models(depot: &mut Depot, res: &mut Response) {
    let state = depot.get_typed::<Arc<MockState>>().expect("mock state");
    res.render(Json(json!({ "data": state.config.models })));
}

#[salvo::handler]
async fn get_default_model(depot: &mut Depot, res: &mut Response) {
    let state = depot.get_typed::<Arc<MockState>>().expect("mock state");
    res.render(Json(json!({ "data": state.config.default_model })));
}

#[salvo::handler]
async fn get_commands(res: &mut Response) {
    res.render(Json(json!({ "data": [] })));
}

#[salvo::handler]
async fn event_stream(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let state = depot.get_typed::<Arc<MockState>>().expect("mock state");
    state.record(req, None);
    state
        .event_queries
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(req.uri().query().map(str::to_owned));
    let (tx, rx) = mpsc::unbounded_channel();
    let _ = tx.send(sse_frame(
        &json!({ "type": "server.connected", "data": {} }),
    ));
    state
        .event_streams
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(tx);
    state.event_opened.notify_waiters();
    res.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    res.stream(EventBody { rx });
}

#[salvo::handler]
async fn post_prompt(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let state = depot.get_typed::<Arc<MockState>>().expect("mock state");
    let body = req.parse_json::<Value>().await.ok();
    state.record(req, body);
    if let Some(gate) = &state.config.prompt_gate {
        gate.entered.notify_one();
        gate.release.notified().await;
    }
    state.prompt_admitted.notify_waiters();
    res.status_code(state.config.prompt_status);
    if !state.config.prompt_status.is_success() {
        res.render(Json(json!({ "error": "backend prompt failure" })));
    }
}

#[salvo::handler]
async fn post_interrupt(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let state = depot.get_typed::<Arc<MockState>>().expect("mock state");
    let id = req.param::<String>("id").unwrap_or_default();
    state.record(req, None);
    state.interrupt_received.notify_waiters();
    if state.config.auto_interrupt_sse {
        state.broadcast_sse(&json!({
            "type": "session.execution.interrupted",
            "data": { "sessionID": id },
        }));
    }
    res.status_code(StatusCode::NO_CONTENT);
}

#[salvo::handler]
async fn post_wait(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let state = depot.get_typed::<Arc<MockState>>().expect("mock state");
    let id = req.param::<String>("id").unwrap_or_default();
    state.record(req, None);
    if let Some((target_id, gate)) = &state.config.wait_gate_for
        && target_id == &id
    {
        gate.entered.notify_one();
        gate.release.notified().await;
    }
    res.status_code(StatusCode::NO_CONTENT);
}

#[salvo::handler]
async fn post_permission_reply(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let state = depot.get_typed::<Arc<MockState>>().expect("mock state");
    let body = req.parse_json::<Value>().await.ok();
    state.record(req, body);
    state.permission_replied.notify_waiters();
    res.status_code(StatusCode::NO_CONTENT);
}

#[salvo::handler]
async fn post_form_reply(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let state = depot.get_typed::<Arc<MockState>>().expect("mock state");
    let body = req.parse_json::<Value>().await.ok();
    state.record(req, body);
    state.form_replied.notify_waiters();
    res.status_code(StatusCode::NO_CONTENT);
}

#[salvo::handler]
async fn delete_form(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let state = depot.get_typed::<Arc<MockState>>().expect("mock state");
    let form_id = req.param::<String>("form_id").unwrap_or_default();
    state.record(req, None);
    let count = {
        let mut map = state
            .deleted_forms
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let entry = map.entry(form_id).or_insert(0);
        *entry += 1;
        *entry
    };
    state.form_deleted.notify_waiters();
    // Mirror ox-server: first cancel settles (204), subsequent cancel is 404.
    if count == 1 {
        res.status_code(StatusCode::NO_CONTENT);
    } else {
        res.status_code(StatusCode::NOT_FOUND);
    }
}

struct Harness {
    state: Arc<MockState>,
    io: BufReader<tokio::io::DuplexStream>,
    agent: tokio::task::JoinHandle<Result<()>>,
    server: tokio::task::JoinHandle<()>,
}

impl Harness {
    async fn start(config: MockConfig, client_capabilities: Value) -> Result<Self> {
        let state = MockState::new(config);
        let acceptor = salvo::conn::TcpListener::new("127.0.0.1:0")
            .try_bind()
            .await?;
        let addr = acceptor.local_addr()?;
        let router = Router::with_path("api")
            .hoop(salvo::affix_state::inject(Arc::clone(&state)))
            .push(
                Router::with_path("session").post(create_session).push(
                    Router::with_path("{id}")
                        .get(get_session)
                        .delete(delete_session)
                        .push(Router::with_path("message").get(list_messages))
                        .push(Router::with_path("prompt").post(post_prompt))
                        .push(Router::with_path("interrupt").post(post_interrupt))
                        .push(
                            Router::with_path("permission/{perm_id}/reply")
                                .post(post_permission_reply),
                        )
                        .push(
                            Router::with_path("form/{form_id}")
                                .delete(delete_form)
                                .push(Router::with_path("reply").post(post_form_reply)),
                        ),
                ),
            )
            .push(Router::with_path("experimental/session/{id}/wait").post(post_wait))
            .push(Router::with_path("agent").get(get_agents))
            .push(
                Router::with_path("model")
                    .get(get_models)
                    .push(Router::with_path("default").get(get_default_model)),
            )
            .push(Router::with_path("command").get(get_commands))
            .push(Router::with_path("event").get(event_stream));
        let server = tokio::spawn(Server::new(acceptor).serve(router));

        let http = reqwest::Client::builder().no_proxy().build()?;
        let bridge = Bridge::new(http, format!("http://{addr}"));
        let (agent_stream, client_stream) = tokio::io::duplex(64 * 1024);
        let (read, write) = tokio::io::split(agent_stream);
        let agent = tokio::spawn(serve(
            bridge,
            acp::ByteStreams::new(write.compat_write(), read.compat()),
        ));
        let mut io = BufReader::new(client_stream);

        let init = rpc_request(
            &mut io,
            1,
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": client_capabilities,
            }),
        )
        .await?;
        ensure!(
            init["result"]["protocolVersion"] == 1,
            "unexpected initialize reply: {init}"
        );

        Ok(Self {
            state,
            io,
            agent,
            server,
        })
    }

    async fn new_session(&mut self, id: u64) -> Result<String> {
        let created = rpc_request(
            &mut self.io,
            id,
            "session/new",
            json!({ "cwd": "/work", "mcpServers": [] }),
        )
        .await?;
        let session_id = created["result"]["sessionId"]
            .as_str()
            .context("missing sessionId in session/new reply")?
            .to_owned();
        Ok(session_id)
    }

    async fn shutdown(self) -> Result<()> {
        drop(self.io);
        tokio::time::timeout(TEST_TIMEOUT, self.agent)
            .await
            .context("timed out waiting for ACP agent shutdown")???;
        self.server.abort();
        Ok(())
    }
}

async fn write_message(io: &mut BufReader<tokio::io::DuplexStream>, message: &Value) -> Result<()> {
    io.write_all(format!("{message}\n").as_bytes()).await?;
    io.flush().await?;
    Ok(())
}

async fn read_message(io: &mut BufReader<tokio::io::DuplexStream>) -> Result<Value> {
    let mut line = String::new();
    let read = tokio::time::timeout(TEST_TIMEOUT, io.read_line(&mut line))
        .await
        .context("timed out waiting for ACP wire message")??;
    ensure!(read != 0, "ACP connection closed unexpectedly");
    Ok(serde_json::from_str(&line)?)
}

async fn read_until(
    io: &mut BufReader<tokio::io::DuplexStream>,
    mut predicate: impl FnMut(&Value) -> bool,
) -> Result<Value> {
    tokio::time::timeout(TEST_TIMEOUT, async {
        loop {
            let message = read_message(io).await?;
            if predicate(&message) {
                return Ok(message);
            }
        }
    })
    .await
    .context("timed out waiting for matching ACP wire message")?
}

async fn read_response(io: &mut BufReader<tokio::io::DuplexStream>, id: u64) -> Result<Value> {
    read_until(io, |message| message["id"] == id).await
}

async fn rpc_request(
    io: &mut BufReader<tokio::io::DuplexStream>,
    id: u64,
    method: &str,
    params: Value,
) -> Result<Value> {
    write_message(
        io,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }),
    )
    .await?;
    read_response(io, id).await
}

async fn send_prompt(
    io: &mut BufReader<tokio::io::DuplexStream>,
    id: u64,
    session_id: &str,
) -> Result<()> {
    write_message(
        io,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": "hello" }],
            },
        }),
    )
    .await
}

#[tokio::test]
async fn form_created_with_real_fields_runs_elicitation_and_form_replied_withdraws_dialog()
-> Result<()> {
    // Part 1: client supports form elicitation.
    let mut harness = Harness::start(
        MockConfig::default(),
        json!({ "elicitation": { "form": {} } }),
    )
    .await?;
    let session = harness.new_session(2).await?;

    let admitted = harness.state.prompt_admitted.notified();
    send_prompt(&mut harness.io, 3, &session).await?;
    tokio::time::timeout(TEST_TIMEOUT, admitted)
        .await
        .context("prompt not admitted")?;

    // Emit form.created with real non-empty fields (the exact shape ox-tools emits).
    let replied = harness.state.form_replied.notified();
    harness.state.broadcast_sse(&json!({
        "type": "form.created",
        "data": {
            "form": {
                "id": "frm_1",
                "sessionID": session,
                "title": "Deploy options",
                "fields": [
                    {
                        "type": "string",
                        "key": "env",
                        "title": "Environment",
                        "options": [
                            { "value": "staging", "label": "Staging" },
                            { "value": "prod", "label": "Production" }
                        ]
                    },
                    {
                        "type": "multiselect",
                        "key": "regions",
                        "title": "Regions",
                        "options": [
                            { "value": "us", "label": "US" },
                            { "value": "eu", "label": "EU" }
                        ]
                    },
                    {
                        "type": "boolean",
                        "key": "dry_run",
                        "title": "Dry run",
                        "default": true
                    }
                ]
            }
        }
    }));

    let elicit = read_until(&mut harness.io, |msg| msg["method"] == "elicitation/create").await?;
    let schema = &elicit["params"]["requestedSchema"];
    assert_eq!(schema["properties"]["env"]["oneOf"][0]["const"], "staging");
    assert_eq!(schema["properties"]["regions"]["type"], "array");
    assert_eq!(schema["properties"]["dry_run"]["type"], "boolean");

    write_message(
        &mut harness.io,
        &json!({
            "jsonrpc": "2.0",
            "id": elicit["id"],
            "result": {
                "action": "accept",
                "content": {
                    "env": "staging",
                    "regions": ["us", "eu"],
                    "dry_run": false
                }
            }
        }),
    )
    .await?;
    tokio::time::timeout(TEST_TIMEOUT, replied)
        .await
        .context("backend did not receive form reply")?;

    let recorded = harness.state.recorded();
    let reply = recorded
        .iter()
        .find(|r| {
            r.method == "POST" && r.path == format!("/api/session/{session}/form/frm_1/reply")
        })
        .context("missing form reply POST")?;
    assert_eq!(reply.directory.as_deref(), Some("/work"));
    assert_eq!(
        reply.body,
        Some(json!({
            "answer": {
                "env": "staging",
                "regions": ["us", "eu"],
                "dry_run": false
            }
        }))
    );

    // Emit second form and settle it out-of-band with form.replied -> dialog withdrawn without DELETE.
    harness.state.broadcast_sse(&json!({
        "type": "form.created",
        "data": {
            "form": {
                "id": "frm_2",
                "sessionID": session,
                "title": "External reply",
                "fields": [{ "type": "string", "key": "answer" }]
            }
        }
    }));
    let elicit_2 = read_until(&mut harness.io, |msg| msg["method"] == "elicitation/create").await?;
    let elicit_2_id = elicit_2["id"].clone();

    harness.state.broadcast_sse(&json!({
        "type": "form.replied",
        "data": { "id": "frm_2", "sessionID": session, "answer": { "answer": "done" } }
    }));

    let cancel_msg = read_until(&mut harness.io, |msg| msg["method"] == "$/cancel_request").await?;
    assert_eq!(cancel_msg["params"]["requestId"], elicit_2_id);

    // Emit third form and cancel it out-of-band with form.cancelled -> dialog withdrawn without DELETE.
    harness.state.broadcast_sse(&json!({
        "type": "form.created",
        "data": {
            "form": {
                "id": "frm_3",
                "sessionID": session,
                "title": "External cancel",
                "fields": [{ "type": "string", "key": "answer" }]
            }
        }
    }));
    let elicit_3 = read_until(&mut harness.io, |msg| msg["method"] == "elicitation/create").await?;
    let elicit_3_id = elicit_3["id"].clone();

    harness.state.broadcast_sse(&json!({
        "type": "form.cancelled",
        "data": { "id": "frm_3", "sessionID": session }
    }));

    let cancel_msg_3 =
        read_until(&mut harness.io, |msg| msg["method"] == "$/cancel_request").await?;
    assert_eq!(cancel_msg_3["params"]["requestId"], elicit_3_id);

    harness.state.broadcast_sse(&json!({
        "type": "session.execution.succeeded",
        "durable": { "seq": 5, "aggregateID": session },
        "data": { "sessionID": session }
    }));
    let prompt_resp = read_response(&mut harness.io, 3).await?;
    assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");

    let settled_deletes: Vec<_> = harness
        .state
        .recorded()
        .into_iter()
        .filter(|r| {
            r.method == "DELETE"
                && (r.path.ends_with("/form/frm_2") || r.path.ends_with("/form/frm_3"))
        })
        .collect();
    assert!(
        settled_deletes.is_empty(),
        "form.replied/form.cancelled must withdraw dialog without DELETE: {settled_deletes:?}"
    );
    harness.shutdown().await?;

    // Part 2: client does NOT support elicitation -> auto-cancels form on server.
    let mut unsup = Harness::start(MockConfig::default(), json!({})).await?;
    let session = unsup.new_session(2).await?;
    let admitted = unsup.state.prompt_admitted.notified();
    send_prompt(&mut unsup.io, 3, &session).await?;
    tokio::time::timeout(TEST_TIMEOUT, admitted)
        .await
        .context("unsupported client prompt not admitted")?;

    let deleted = unsup.state.form_deleted.notified();
    unsup.state.broadcast_sse(&json!({
        "type": "form.created",
        "data": {
            "form": {
                "id": "frm_unsup",
                "sessionID": session,
                "title": "Unsupported",
                "fields": [{ "type": "string", "key": "answer" }]
            }
        }
    }));
    tokio::time::timeout(TEST_TIMEOUT, deleted)
        .await
        .context("unsupported client did not DELETE form")?;

    unsup.state.broadcast_sse(&json!({
        "type": "session.execution.succeeded",
        "durable": { "seq": 2, "aggregateID": session },
        "data": { "sessionID": session }
    }));
    let prompt_resp = read_response(&mut unsup.io, 3).await?;
    assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");

    assert!(
        unsup.state.recorded().iter().any(|r| {
            r.method == "DELETE"
                && r.path == format!("/api/session/{session}/form/frm_unsup")
                && r.query.as_deref() == Some("message=cancelled")
        }),
        "expected DELETE with message=cancelled for unsupported form"
    );
    unsup.shutdown().await
}

#[tokio::test]
async fn form_elicitation_cancels_server_form_on_client_disconnect() -> Result<()> {
    let mut harness = Harness::start(
        MockConfig::default(),
        json!({ "elicitation": { "form": {} } }),
    )
    .await?;
    let session = harness.new_session(2).await?;

    let admitted = harness.state.prompt_admitted.notified();
    send_prompt(&mut harness.io, 3, &session).await?;
    tokio::time::timeout(TEST_TIMEOUT, admitted)
        .await
        .context("prompt not admitted")?;

    harness.state.broadcast_sse(&json!({
        "type": "form.created",
        "data": {
            "form": {
                "id": "frm_disconnect",
                "sessionID": session,
                "title": "Answer before disconnect",
                "fields": [{ "type": "string", "key": "answer" }]
            }
        }
    }));
    let elicit = read_until(&mut harness.io, |msg| msg["method"] == "elicitation/create").await?;
    assert_eq!(elicit["method"], "elicitation/create");

    // Drop client duplex transport mid-elicitation; tokio::spawn must survive
    // disconnect and issue fail-closed DELETE /form/frm_disconnect.
    let form_deleted = harness.state.form_deleted.notified();
    let state = Arc::clone(&harness.state);
    drop(harness.io);

    tokio::time::timeout(TEST_TIMEOUT, form_deleted)
        .await
        .context("timed out waiting for fail-closed DELETE after client disconnect")?;
    tokio::time::timeout(TEST_TIMEOUT, harness.agent)
        .await
        .context("timed out waiting for ACP agent exit after disconnect")???;
    harness.server.abort();

    assert!(
        state.recorded().iter().any(|r| {
            r.method == "DELETE"
                && r.path == format!("/api/session/{session}/form/frm_disconnect")
                && r.query.as_deref() == Some("message=cancelled")
        }),
        "expected DELETE /form/frm_disconnect?message=cancelled after client disconnect: {:?}",
        state.recorded()
    );
    Ok(())
}

#[tokio::test]
async fn slow_load_and_close_do_not_block_other_session_cancel_or_permission() -> Result<()> {
    let load_gate = Gate::new();
    let wait_gate = Gate::new();
    let mut harness = Harness::start(
        MockConfig {
            load_message_gate: Some(Arc::clone(&load_gate)),
            wait_gate_for: Some(("ses_1".to_owned(), Arc::clone(&wait_gate))),
            ..MockConfig::default()
        },
        json!({}),
    )
    .await?;

    let ses_1 = harness.new_session(2).await?;
    let ses_2 = harness.new_session(3).await?;
    assert_eq!(ses_1, "ses_1");
    assert_eq!(ses_2, "ses_2");

    // Start an active prompt on ses_2.
    let admitted = harness.state.prompt_admitted.notified();
    send_prompt(&mut harness.io, 10, &ses_2).await?;
    tokio::time::timeout(TEST_TIMEOUT, admitted)
        .await
        .context("ses_2 prompt not admitted")?;

    // Start a slow session/load on ses_1 that blocks inside GET /message.
    write_message(
        &mut harness.io,
        &json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "session/load",
            "params": {
                "sessionId": ses_1,
                "cwd": "/work",
                "mcpServers": [],
            },
        }),
    )
    .await?;
    tokio::time::timeout(TEST_TIMEOUT, load_gate.entered.notified())
        .await
        .context("ses_1 load_session did not enter slow message replay")?;

    // While ses_1 load_session is blocked, ses_2 permission roundtrip must succeed.
    let perm_replied = harness.state.permission_replied.notified();
    harness.state.broadcast_sse(&json!({
        "type": "permission.asked",
        "data": {
            "id": "perm_ses2",
            "sessionID": ses_2,
            "action": "bash",
            "resources": ["/work/run.sh"],
            "message": "Run script"
        }
    }));
    let perm_req = read_until(&mut harness.io, |msg| {
        msg["method"] == "session/request_permission"
    })
    .await?;
    write_message(
        &mut harness.io,
        &json!({
            "jsonrpc": "2.0",
            "id": perm_req["id"],
            "result": {
                "outcome": {
                    "outcome": "selected",
                    "optionId": "once"
                }
            }
        }),
    )
    .await?;
    tokio::time::timeout(TEST_TIMEOUT, perm_replied)
        .await
        .context("ses_2 permission reply was blocked by slow ses_1 load_session")?;

    // Still while ses_1 load_session is blocked, ses_2 session/cancel must settle promptly.
    write_message(
        &mut harness.io,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": { "sessionId": ses_2 },
        }),
    )
    .await?;
    let ses_2_prompt = read_response(&mut harness.io, 10).await?;
    assert_eq!(ses_2_prompt["result"]["stopReason"], "cancelled");

    // Release ses_1 load_session and verify it finishes cleanly.
    load_gate.release.notify_one();
    let load_resp = read_response(&mut harness.io, 11).await?;
    assert!(
        load_resp["result"].is_object(),
        "unexpected load_session reply: {load_resp}"
    );

    // Now start a slow session/close on ses_1 that blocks inside POST /wait,
    // pipelined immediately with a session/prompt on ses_1 (must fail closed
    // because detach is reserved synchronously on the dispatch loop).
    let pipelined = format!(
        "{}\n{}\n",
        json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "session/close",
            "params": { "sessionId": ses_1 },
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "session/prompt",
            "params": {
                "sessionId": ses_1,
                "prompt": [{ "type": "text", "text": "after close" }],
            },
        }),
    );
    harness.io.write_all(pipelined.as_bytes()).await?;
    harness.io.flush().await?;

    tokio::time::timeout(TEST_TIMEOUT, wait_gate.entered.notified())
        .await
        .context("ses_1 close_session did not enter slow /wait")?;

    // Pipelined prompt on closing ses_1 must be rejected immediately.
    let closing_prompt = read_response(&mut harness.io, 13).await?;
    assert!(
        closing_prompt["error"].is_object(),
        "pipelined prompt during close must be rejected: {closing_prompt}"
    );

    // While ses_1 close_session is blocked on /wait, idle session/cancel on ses_2
    // must still reach the backend promptly.
    let interrupt = harness.state.interrupt_received.notified();
    write_message(
        &mut harness.io,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": { "sessionId": ses_2 },
        }),
    )
    .await?;
    tokio::time::timeout(TEST_TIMEOUT, interrupt)
        .await
        .context("ses_2 idle cancel was blocked by slow ses_1 close_session")?;

    wait_gate.release.notify_one();
    let close_resp = read_response(&mut harness.io, 12).await?;
    assert!(
        close_resp["result"].is_object(),
        "unexpected close_session reply: {close_resp}"
    );

    harness.shutdown().await
}

#[tokio::test]
async fn stdio_disconnect_interrupts_active_remote_turn() -> Result<()> {
    let mut harness = Harness::start(
        MockConfig {
            auto_interrupt_sse: false,
            ..MockConfig::default()
        },
        json!({}),
    )
    .await?;
    let session = harness.new_session(2).await?;

    let admitted = harness.state.prompt_admitted.notified();
    send_prompt(&mut harness.io, 3, &session).await?;
    tokio::time::timeout(TEST_TIMEOUT, admitted)
        .await
        .context("prompt was not admitted")?;

    let interrupt = harness.state.interrupt_received.notified();
    let state = Arc::clone(&harness.state);
    drop(harness.io);

    tokio::time::timeout(TEST_TIMEOUT, interrupt)
        .await
        .context("Bridge::shutdown did not send /interrupt after stdio disconnect")?;
    tokio::time::timeout(TEST_TIMEOUT, harness.agent)
        .await
        .context("timed out waiting for ACP agent exit")???;
    harness.server.abort();

    let interrupts: Vec<_> = state
        .recorded()
        .into_iter()
        .filter(|r| r.method == "POST" && r.path == format!("/api/session/{session}/interrupt"))
        .collect();
    assert_eq!(
        interrupts.len(),
        1,
        "expected exactly one disconnect /interrupt: {interrupts:?}"
    );
    Ok(())
}

#[tokio::test]
async fn sse_reconnect_replays_from_initial_zero_cursor_and_recovers_terminal() -> Result<()> {
    let mut harness = Harness::start(MockConfig::default(), json!({})).await?;
    let session = harness.new_session(2).await?;

    // Turn 1: drop initial SSE stream BEFORE any durable frame arrives.
    // Reconnect must query ?session=<id>&after=0 and recover terminal event.
    let admitted = harness.state.prompt_admitted.notified();
    send_prompt(&mut harness.io, 3, &session).await?;
    tokio::time::timeout(TEST_TIMEOUT, admitted)
        .await
        .context("turn 1 prompt not admitted")?;

    let reconnected = harness.state.event_opened.notified();
    harness.state.close_all_sse();
    tokio::time::timeout(TEST_TIMEOUT, reconnected)
        .await
        .context("turn 1 SSE did not reconnect")?;

    let queries = harness.state.event_queries();
    assert_eq!(
        queries.last().and_then(Option::as_deref),
        Some(format!("session={session}&after=0").as_str()),
        "expected reconnect with after=0 cursor: {queries:?}"
    );

    harness.state.broadcast_sse(&json!({
        "type": "session.execution.succeeded",
        "durable": { "seq": 7, "aggregateID": session },
        "data": { "sessionID": session }
    }));
    let turn_1 = read_response(&mut harness.io, 3).await?;
    assert_eq!(turn_1["result"]["stopReason"], "end_turn");

    // Turn 2: drop SSE stream before any durable frame -> reconnect must use persisted after=7.
    let admitted_2 = harness.state.prompt_admitted.notified();
    send_prompt(&mut harness.io, 4, &session).await?;
    tokio::time::timeout(TEST_TIMEOUT, admitted_2)
        .await
        .context("turn 2 prompt not admitted")?;

    let reconnected_2 = harness.state.event_opened.notified();
    harness.state.close_all_sse();
    tokio::time::timeout(TEST_TIMEOUT, reconnected_2)
        .await
        .context("turn 2 SSE did not reconnect")?;

    let queries = harness.state.event_queries();
    assert_eq!(
        queries.last().and_then(Option::as_deref),
        Some(format!("session={session}&after=7").as_str()),
        "expected turn 2 reconnect with persisted after=7 cursor: {queries:?}"
    );

    harness.state.broadcast_sse(&json!({
        "type": "session.execution.succeeded",
        "durable": { "seq": 12, "aggregateID": session },
        "data": { "sessionID": session }
    }));
    let turn_2 = read_response(&mut harness.io, 4).await?;
    assert_eq!(turn_2["result"]["stopReason"], "end_turn");

    harness.shutdown().await
}

#[tokio::test]
async fn unknown_session_and_http_404_return_resource_not_found_32002() -> Result<()> {
    let mut delete_modes = HashMap::new();
    delete_modes.insert("ses_1".to_owned(), DeleteMode::PlainText404);
    delete_modes.insert("ses_gone".to_owned(), DeleteMode::SessionNotFound404);
    let mut harness = Harness::start(
        MockConfig {
            delete_modes,
            not_found_sessions: vec!["ses_404".to_owned()],
            ..MockConfig::default()
        },
        json!({}),
    )
    .await?;

    // 1. Unknown local session -> -32002 RESOURCE_NOT_FOUND.
    let unknown_prompt = rpc_request(
        &mut harness.io,
        2,
        "session/prompt",
        json!({
            "sessionId": "ses_missing",
            "prompt": [{ "type": "text", "text": "hi" }],
        }),
    )
    .await?;
    assert_eq!(
        unknown_prompt["error"]["code"], -32002,
        "unknown local session must return -32002: {unknown_prompt}"
    );

    // 2. Backend HTTP 404 on session/resume -> -32002 RESOURCE_NOT_FOUND.
    let missing_resume = rpc_request(
        &mut harness.io,
        3,
        "session/resume",
        json!({
            "sessionId": "ses_404",
            "cwd": "/work",
            "mcpServers": [],
        }),
    )
    .await?;
    assert_eq!(
        missing_resume["error"]["code"], -32002,
        "backend 404 must return -32002: {missing_resume}"
    );

    // 3. Linked session delete with non-JSON 404 -> -32002 (never -32603) AND passes directory header.
    let ses_1 = harness.new_session(4).await?;
    let deleted_plain = rpc_request(
        &mut harness.io,
        5,
        "session/delete",
        json!({ "sessionId": ses_1 }),
    )
    .await?;
    assert_eq!(
        deleted_plain["error"]["code"], -32002,
        "non-JSON 404 on delete must return -32002: {deleted_plain}"
    );
    let delete_req = harness
        .state
        .recorded()
        .into_iter()
        .find(|r| r.method == "DELETE" && r.path == format!("/api/session/{ses_1}"))
        .context("missing DELETE request for ses_1")?;
    assert_eq!(
        delete_req.directory.as_deref(),
        Some("/work"),
        "delete_session must forward x-opencode-directory when linked"
    );

    // 4. Delete returning JSON SessionNotFoundError 404 is idempotent success.
    let deleted_idempotent = rpc_request(
        &mut harness.io,
        6,
        "session/delete",
        json!({ "sessionId": "ses_gone" }),
    )
    .await?;
    assert!(
        deleted_idempotent["result"].is_object(),
        "SessionNotFoundError 404 on delete must succeed idempotently: {deleted_idempotent}"
    );

    harness.shutdown().await
}

#[tokio::test]
async fn step_ended_and_usage_updated_emit_acp_usage_update() -> Result<()> {
    let mut harness = Harness::start(
        MockConfig {
            models: json!([
                {
                    "providerID": "anthropic",
                    "id": "claude-sonnet",
                    "name": "Claude Sonnet",
                    "variants": [],
                    "enabled": true,
                    "limit": { "context": 200_000 }
                }
            ]),
            default_model: json!({
                "providerID": "anthropic",
                "id": "claude-sonnet"
            }),
            ..MockConfig::default()
        },
        json!({}),
    )
    .await?;
    let session = harness.new_session(2).await?;

    let admitted = harness.state.prompt_admitted.notified();
    send_prompt(&mut harness.io, 3, &session).await?;
    tokio::time::timeout(TEST_TIMEOUT, admitted)
        .await
        .context("prompt not admitted")?;

    harness.state.broadcast_sse(&json!({
        "type": "session.step.ended",
        "durable": { "seq": 2, "aggregateID": session },
        "data": {
            "sessionID": session,
            "tokens": {
                "input": 1000,
                "cache": { "read": 2500, "write": 500 }
            }
        }
    }));
    harness.state.broadcast_sse(&json!({
        "type": "session.usage.updated",
        "data": {
            "sessionID": session,
            "cost": 0.042,
            "tokens": { "input": 1000 }
        }
    }));
    harness.state.broadcast_sse(&json!({
        "type": "session.execution.succeeded",
        "durable": { "seq": 3, "aggregateID": session },
        "data": { "sessionID": session }
    }));

    let mut usage_updates = Vec::new();
    let prompt_resp = tokio::time::timeout(TEST_TIMEOUT, async {
        loop {
            let msg = read_message(&mut harness.io).await?;
            if msg["method"] == "session/update"
                && msg["params"]["update"]["sessionUpdate"] == "usage_update"
            {
                usage_updates.push(msg["params"]["update"].clone());
            } else if msg["id"] == 3 {
                return Ok::<Value, anyhow::Error>(msg);
            }
        }
    })
    .await
    .context("timed out waiting for usage updates and prompt completion")??;

    assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");
    assert_eq!(
        usage_updates.len(),
        2,
        "expected step.ended and usage.updated to emit two usage_update frames: {usage_updates:?}"
    );
    assert_eq!(usage_updates[0]["used"], 4000);
    assert_eq!(usage_updates[0]["size"], 200_000);
    assert!(usage_updates[0]["cost"].is_null());

    assert_eq!(usage_updates[1]["used"], 4000);
    assert_eq!(usage_updates[1]["size"], 200_000);
    assert_eq!(usage_updates[1]["cost"]["amount"], 0.042);
    assert_eq!(usage_updates[1]["cost"]["currency"], "USD");

    harness.shutdown().await
}

#[tokio::test]
async fn stalled_post_prompt_interrupted_promptly_by_close_session() -> Result<()> {
    let prompt_gate = Gate::new();
    let mut harness = Harness::start(
        MockConfig {
            prompt_gate: Some(Arc::clone(&prompt_gate)),
            auto_interrupt_sse: false,
            ..MockConfig::default()
        },
        json!({}),
    )
    .await?;
    let session = harness.new_session(2).await?;

    send_prompt(&mut harness.io, 3, &session).await?;
    tokio::time::timeout(TEST_TIMEOUT, prompt_gate.entered.notified())
        .await
        .context("POST /prompt did not enter gate")?;

    // Send session/close while POST /prompt is stalled; it must NOT wait for the
    // 30s CONTROL_REQUEST_TIMEOUT and must fail closed with /interrupt + /wait.
    write_message(
        &mut harness.io,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "session/close",
            "params": { "sessionId": session },
        }),
    )
    .await?;

    let mut prompt_resp = None;
    let mut close_resp = None;
    tokio::time::timeout(TEST_TIMEOUT, async {
        while prompt_resp.is_none() || close_resp.is_none() {
            let msg = read_message(&mut harness.io).await?;
            if msg["id"] == 3 {
                prompt_resp = Some(msg);
            } else if msg["id"] == 4 {
                close_resp = Some(msg);
            }
        }
        Ok::<(), anyhow::Error>(())
    })
    .await
    .context("session/close stalled while POST /prompt was in flight")??;

    let prompt_resp = prompt_resp.expect("prompt response received");
    let close_resp = close_resp.expect("close response received");
    assert_eq!(
        prompt_resp["result"]["stopReason"], "cancelled",
        "stalled prompt detached by close should cancel cleanly: {prompt_resp}"
    );
    assert!(
        close_resp["result"].is_object(),
        "close_session must succeed promptly: {close_resp}"
    );

    let recorded = harness.state.recorded();
    let interrupt_idx = recorded
        .iter()
        .position(|r| r.method == "POST" && r.path == format!("/api/session/{session}/interrupt"))
        .context("missing fail-closed /interrupt after stalled POST /prompt")?;
    let wait_idx = recorded
        .iter()
        .position(|r| {
            r.method == "POST" && r.path == format!("/api/experimental/session/{session}/wait")
        })
        .context("missing /wait after fail-closed /interrupt")?;
    assert!(
        interrupt_idx < wait_idx,
        "/interrupt must precede /wait: {recorded:?}"
    );

    prompt_gate.release.notify_one();
    harness.shutdown().await
}

#[tokio::test]
async fn post_prompt_uncertain_500_fails_closed_for_close_shutdown_and_delegated_cancel()
-> Result<()> {
    // Part A: HTTP 500 without cancel -> TurnState::Admitted so both session/close
    // and stdio disconnect (Bridge::shutdown) issue /interrupt; HTTP 400 (Rejected)
    // stays PreAdmission and skips disconnect /interrupt.
    let mut harness = Harness::start(
        MockConfig {
            prompt_status: StatusCode::INTERNAL_SERVER_ERROR,
            auto_interrupt_sse: false,
            ..MockConfig::default()
        },
        json!({}),
    )
    .await?;
    let ses_close = harness.new_session(2).await?;
    let ses_disconnect = harness.new_session(3).await?;

    let err_close = rpc_request(
        &mut harness.io,
        4,
        "session/prompt",
        json!({
            "sessionId": ses_close,
            "prompt": [{ "type": "text", "text": "boom 1" }],
        }),
    )
    .await?;
    assert!(
        err_close["error"].is_object(),
        "500 prompt must return error: {err_close}"
    );

    let close_resp = rpc_request(
        &mut harness.io,
        5,
        "session/close",
        json!({ "sessionId": ses_close }),
    )
    .await?;
    assert!(
        close_resp["result"].is_object(),
        "close_session after 500 prompt must succeed: {close_resp}"
    );
    let recorded = harness.state.recorded();
    assert!(
        recorded.iter().any(|r| {
            r.method == "POST" && r.path == format!("/api/session/{ses_close}/interrupt")
        }),
        "session/close after 500 prompt must send /interrupt: {recorded:?}"
    );
    assert!(
        recorded.iter().any(|r| {
            r.method == "POST" && r.path == format!("/api/experimental/session/{ses_close}/wait")
        }),
        "session/close after 500 prompt must send /wait: {recorded:?}"
    );

    // Second session gets 500 prompt and disconnects WITHOUT session/close:
    // Bridge::shutdown must still send /interrupt because turn state is Admitted.
    let err_disconnect = rpc_request(
        &mut harness.io,
        6,
        "session/prompt",
        json!({
            "sessionId": ses_disconnect,
            "prompt": [{ "type": "text", "text": "boom 2" }],
        }),
    )
    .await?;
    assert!(
        err_disconnect["error"].is_object(),
        "500 prompt must return error: {err_disconnect}"
    );

    let interrupt_wait = harness.state.interrupt_received.notified();
    let state = Arc::clone(&harness.state);
    drop(harness.io);
    tokio::time::timeout(TEST_TIMEOUT, interrupt_wait)
        .await
        .context("Bridge::shutdown did not send /interrupt for uncertain 500 turn")?;
    tokio::time::timeout(TEST_TIMEOUT, harness.agent)
        .await
        .context("timed out waiting for ACP agent exit")???;
    harness.server.abort();
    assert!(
        state.recorded().iter().any(|r| {
            r.method == "POST" && r.path == format!("/api/session/{ses_disconnect}/interrupt")
        }),
        "Bridge::shutdown must interrupt uncertain 500 turn: {:?}",
        state.recorded()
    );

    // Part B: Delegated session/cancel during in-flight POST /prompt that fails with
    // HTTP 500 must still send /interrupt even when session/close is NOT called.
    let prompt_gate = Gate::new();
    let mut delegated = Harness::start(
        MockConfig {
            prompt_gate: Some(Arc::clone(&prompt_gate)),
            prompt_status: StatusCode::INTERNAL_SERVER_ERROR,
            auto_interrupt_sse: false,
            ..MockConfig::default()
        },
        json!({}),
    )
    .await?;
    let session = delegated.new_session(2).await?;

    send_prompt(&mut delegated.io, 3, &session).await?;
    tokio::time::timeout(TEST_TIMEOUT, prompt_gate.entered.notified())
        .await
        .context("POST /prompt did not enter gate")?;

    // Send session/cancel while POST /prompt is in flight, then fence dispatch order
    // with a subsequent session/new so turn.cancelled is guaranteed set before release.
    write_message(
        &mut delegated.io,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": { "sessionId": session },
        }),
    )
    .await?;
    let _fence = delegated.new_session(4).await?;

    assert!(
        !delegated
            .state
            .recorded()
            .iter()
            .any(|r| r.method == "POST" && r.path == format!("/api/session/{session}/interrupt")),
        "delegated cancel must wait for POST /prompt outcome before interrupting"
    );

    let interrupt_wait = delegated.state.interrupt_received.notified();
    prompt_gate.release.notify_one();

    let prompt_err = read_response(&mut delegated.io, 3).await?;
    assert!(
        prompt_err["error"].is_object(),
        "500 prompt must still surface backend error: {prompt_err}"
    );
    tokio::time::timeout(TEST_TIMEOUT, interrupt_wait)
        .await
        .context("delegated session/cancel did not send /interrupt after 500 POST /prompt")?;

    let interrupts: Vec<_> = delegated
        .state
        .recorded()
        .into_iter()
        .filter(|r| r.method == "POST" && r.path == format!("/api/session/{session}/interrupt"))
        .collect();
    assert_eq!(
        interrupts.len(),
        1,
        "expected single delegated /interrupt on uncertain 500 prompt: {interrupts:?}"
    );

    delegated.shutdown().await
}

#[tokio::test]
async fn sse_reconnect_backoff_responds_promptly_to_cancel() -> Result<()> {
    let mut harness = Harness::start(
        MockConfig {
            auto_interrupt_sse: false,
            ..MockConfig::default()
        },
        json!({}),
    )
    .await?;
    let session = harness.new_session(2).await?;

    let admitted = harness.state.prompt_admitted.notified();
    send_prompt(&mut harness.io, 3, &session).await?;
    tokio::time::timeout(TEST_TIMEOUT, admitted)
        .await
        .context("prompt not admitted")?;

    // Exercise attempt 1 (100ms) and attempt 2 (300ms) reconnect backoffs.
    let reconnect_1 = harness.state.event_opened.notified();
    harness.state.close_all_sse();
    tokio::time::timeout(TEST_TIMEOUT, reconnect_1)
        .await
        .context("reconnect #1 did not open")?;

    let reconnect_2 = harness.state.event_opened.notified();
    harness.state.close_all_sse();
    tokio::time::timeout(TEST_TIMEOUT, reconnect_2)
        .await
        .context("reconnect #2 did not open")?;

    // Trigger attempt 3 (1s backoff) and immediately send session/cancel;
    // cancel must interrupt promptly during backoff without waiting the full 1s.
    let interrupt_wait = harness.state.interrupt_received.notified();
    let reconnect_3 = harness.state.event_opened.notified();
    harness.state.close_all_sse();

    let started = std::time::Instant::now();
    write_message(
        &mut harness.io,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": { "sessionId": session },
        }),
    )
    .await?;

    tokio::time::timeout(Duration::from_millis(500), interrupt_wait)
        .await
        .context("cancel during 1s SSE reconnect backoff did not send /interrupt promptly")?;
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "cancel waited too long during 1s backoff: {:?}",
        started.elapsed()
    );

    tokio::time::timeout(TEST_TIMEOUT, reconnect_3)
        .await
        .context("reconnect #3 did not open after cancel during backoff")?;
    harness.state.broadcast_sse(&json!({
        "type": "session.execution.interrupted",
        "durable": { "seq": 4, "aggregateID": session },
        "data": { "sessionID": session }
    }));

    let prompt_resp = read_response(&mut harness.io, 3).await?;
    assert_eq!(prompt_resp["result"]["stopReason"], "cancelled");

    harness.shutdown().await
}

#[tokio::test]
async fn concurrent_load_and_prompt_on_same_session_fail_closed_without_corrupting_state()
-> Result<()> {
    let load_gate = Gate::new();
    let mut harness = Harness::start(
        MockConfig {
            load_message_gate: Some(Arc::clone(&load_gate)),
            ..MockConfig::default()
        },
        json!({}),
    )
    .await?;

    // Part 1: session/prompt arriving while a slow session/load is in flight on the
    // same provisional session must fail closed without posting /prompt or corrupting
    // the in-flight load.
    write_message(
        &mut harness.io,
        &json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "session/load",
            "params": {
                "sessionId": "ses_restore_guard",
                "cwd": "/work",
                "mcpServers": [],
            },
        }),
    )
    .await?;
    tokio::time::timeout(TEST_TIMEOUT, load_gate.entered.notified())
        .await
        .context("session/load did not enter slow message replay")?;

    let prompt_during_load = rpc_request(
        &mut harness.io,
        11,
        "session/prompt",
        json!({
            "sessionId": "ses_restore_guard",
            "prompt": [{ "type": "text", "text": "too early" }],
        }),
    )
    .await?;
    assert!(
        prompt_during_load["error"].is_object(),
        "prompt during in-flight session/load must fail closed: {prompt_during_load}"
    );
    assert!(
        !harness
            .state
            .recorded()
            .iter()
            .any(|r| { r.method == "POST" && r.path == "/api/session/ses_restore_guard/prompt" }),
        "rejected prompt during load must not hit backend /prompt"
    );

    load_gate.release.notify_one();
    let load_resp = read_response(&mut harness.io, 10).await?;
    assert!(
        load_resp["result"].is_object(),
        "session/load must succeed after rejecting concurrent prompt: {load_resp}"
    );

    // Part 2: session/load arriving while a prompt turn is active on the same session
    // must fail closed immediately without entering message replay or corrupting the turn.
    let admitted = harness.state.prompt_admitted.notified();
    send_prompt(&mut harness.io, 12, "ses_restore_guard").await?;
    tokio::time::timeout(TEST_TIMEOUT, admitted)
        .await
        .context("active prompt on loaded session was not admitted")?;

    let load_during_turn = rpc_request(
        &mut harness.io,
        13,
        "session/load",
        json!({
            "sessionId": "ses_restore_guard",
            "cwd": "/work",
            "mcpServers": [],
        }),
    )
    .await?;
    assert!(
        load_during_turn["error"].is_object(),
        "session/load during active turn must fail closed: {load_during_turn}"
    );

    // Active turn must still finish cleanly.
    harness.state.broadcast_sse(&json!({
        "type": "session.execution.succeeded",
        "durable": { "seq": 3, "aggregateID": "ses_restore_guard" },
        "data": { "sessionID": "ses_restore_guard" }
    }));
    let turn_resp = read_response(&mut harness.io, 12).await?;
    assert_eq!(
        turn_resp["result"]["stopReason"], "end_turn",
        "active turn must settle cleanly after rejected concurrent load: {turn_resp}"
    );

    harness.shutdown().await
}
