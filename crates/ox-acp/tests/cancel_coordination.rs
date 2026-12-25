use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use agent_client_protocol as acp;
use agent_client_protocol::v1::schema::{CloseSessionRequest, SessionId};
use anyhow::{Context as _, Result, bail, ensure};
use futures_util::Stream;
use ox_acp::{Bridge, serve};
use salvo::conn::Listener as _;
use salvo::http::header::{CONTENT_TYPE, HeaderValue};
use salvo::prelude::{Depot, Json, Response, Router, Server, StatusCode};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::{Notify, mpsc};
use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};

const SESSION_ID: &str = "ses_1";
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

#[derive(Default)]
struct MockOptions {
    event_gate: Option<Arc<Gate>>,
    prompt_gate: Option<Arc<Gate>>,
    reconnect_fail_gate: Option<Arc<Gate>>,
    interrupt_fail: bool,
}

struct MockState {
    calls: Mutex<Vec<&'static str>>,
    event_count: AtomicUsize,
    prompt_count: AtomicUsize,
    interrupt_count: AtomicUsize,
    wait_count: AtomicUsize,
    interrupt_fail: AtomicBool,
    event_tx: Mutex<Option<mpsc::UnboundedSender<String>>>,
    prompt_admitted: Notify,
    event_gate: Option<Arc<Gate>>,
    prompt_gate: Option<Arc<Gate>>,
    reconnect_fail_gate: Option<Arc<Gate>>,
}

impl MockState {
    fn new(options: MockOptions) -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            event_count: AtomicUsize::new(0),
            prompt_count: AtomicUsize::new(0),
            interrupt_count: AtomicUsize::new(0),
            wait_count: AtomicUsize::new(0),
            interrupt_fail: AtomicBool::new(options.interrupt_fail),
            event_tx: Mutex::new(None),
            prompt_admitted: Notify::new(),
            event_gate: options.event_gate,
            prompt_gate: options.prompt_gate,
            reconnect_fail_gate: options.reconnect_fail_gate,
        })
    }

    fn close_event_stream(&self) {
        self.event_tx.lock().expect("event sender poisoned").take();
    }

    fn record(&self, endpoint: &'static str) {
        self.calls
            .lock()
            .expect("mock call log poisoned")
            .push(endpoint);
    }

    fn calls(&self) -> Vec<&'static str> {
        self.calls.lock().expect("mock call log poisoned").clone()
    }

    fn prompt_count(&self) -> usize {
        self.prompt_count.load(Ordering::SeqCst)
    }

    fn interrupt_count(&self) -> usize {
        self.interrupt_count.load(Ordering::SeqCst)
    }

    fn wait_count(&self) -> usize {
        self.wait_count.load(Ordering::SeqCst)
    }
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

fn sse_line(value: &Value) -> String {
    format!("data: {value}\n\n")
}

#[salvo::handler]
async fn create_session(res: &mut Response) {
    res.render(Json(json!({
        "data": {
            "id": SESSION_ID,
            "location": { "directory": "/work" },
            "agent": null,
            "model": null,
        }
    })));
}

#[salvo::handler]
async fn empty_list(res: &mut Response) {
    res.render(Json(json!({ "data": [] })));
}

#[salvo::handler]
async fn null_data(res: &mut Response) {
    res.render(Json(json!({ "data": null })));
}

#[salvo::handler]
async fn event_stream(depot: &mut Depot, res: &mut Response) {
    let state = depot.get_typed::<Arc<MockState>>().expect("mock state");
    let call_number = state.event_count.fetch_add(1, Ordering::SeqCst) + 1;
    state.record("event");
    if call_number > 1
        && let Some(gate) = &state.reconnect_fail_gate
    {
        gate.entered.notify_one();
        gate.release.notified().await;
        res.status_code(StatusCode::INTERNAL_SERVER_ERROR);
        res.render(Json(json!({ "error": "reconnect failed" })));
        return;
    }
    if let Some(gate) = &state.event_gate {
        gate.entered.notify_one();
        gate.release.notified().await;
    }
    let (tx, rx) = mpsc::unbounded_channel();
    let _ = tx.send(sse_line(&json!({ "type": "server.connected", "data": {} })));
    *state.event_tx.lock().expect("event sender poisoned") = Some(tx);
    res.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    res.stream(EventBody { rx });
}

#[salvo::handler]
async fn prompt(depot: &mut Depot, res: &mut Response) {
    let state = depot.get_typed::<Arc<MockState>>().expect("mock state");
    state.prompt_count.fetch_add(1, Ordering::SeqCst);
    state.record("prompt");
    if let Some(gate) = &state.prompt_gate {
        gate.entered.notify_one();
        gate.release.notified().await;
    }
    state.prompt_admitted.notify_one();
    res.status_code(StatusCode::NO_CONTENT);
}

#[salvo::handler]
async fn interrupt(depot: &mut Depot, res: &mut Response) {
    let state = depot.get_typed::<Arc<MockState>>().expect("mock state");
    state.interrupt_count.fetch_add(1, Ordering::SeqCst);
    state.record("interrupt");
    if state.interrupt_fail.load(Ordering::SeqCst) {
        res.status_code(StatusCode::INTERNAL_SERVER_ERROR);
        res.render(Json(json!({ "error": "interrupt rejected" })));
        return;
    }
    if let Some(tx) = state
        .event_tx
        .lock()
        .expect("event sender poisoned")
        .as_ref()
    {
        let _ = tx.send(sse_line(&json!({
            "type": "session.execution.interrupted",
            "data": { "sessionID": SESSION_ID },
        })));
    }
    res.status_code(StatusCode::NO_CONTENT);
}

#[salvo::handler]
async fn wait_session(depot: &mut Depot, res: &mut Response) {
    let state = depot.get_typed::<Arc<MockState>>().expect("mock state");
    state.wait_count.fetch_add(1, Ordering::SeqCst);
    state.record("wait");
    res.status_code(StatusCode::NO_CONTENT);
}

struct Harness {
    state: Arc<MockState>,
    bridge: Bridge,
    io: BufReader<tokio::io::DuplexStream>,
    agent: tokio::task::JoinHandle<Result<()>>,
    server: tokio::task::JoinHandle<()>,
}

impl Harness {
    async fn start(options: MockOptions) -> Result<Self> {
        let state = MockState::new(options);
        let acceptor = salvo::conn::TcpListener::new("127.0.0.1:0")
            .try_bind()
            .await?;
        let addr = acceptor.local_addr()?;
        let router = Router::with_path("api")
            .hoop(salvo::affix_state::inject(Arc::clone(&state)))
            .push(
                Router::with_path("session").post(create_session).push(
                    Router::with_path(SESSION_ID)
                        .push(Router::with_path("prompt").post(prompt))
                        .push(Router::with_path("interrupt").post(interrupt)),
                ),
            )
            .push(Router::with_path("experimental/session").push(
                Router::with_path(SESSION_ID).push(Router::with_path("wait").post(wait_session)),
            ))
            .push(Router::with_path("agent").get(empty_list))
            .push(
                Router::with_path("model")
                    .get(empty_list)
                    .push(Router::with_path("default").get(null_data)),
            )
            .push(Router::with_path("command").get(empty_list))
            .push(Router::with_path("event").get(event_stream));
        let server = tokio::spawn(Server::new(acceptor).serve(router));

        let http = reqwest::Client::builder().no_proxy().build()?;
        let bridge = Bridge::new(http, format!("http://{addr}"));
        let (agent_stream, client_stream) = tokio::io::duplex(8192);
        let (read, write) = tokio::io::split(agent_stream);
        let agent = tokio::spawn(serve(
            bridge.clone(),
            acp::ByteStreams::new(write.compat_write(), read.compat()),
        ));
        let mut io = BufReader::new(client_stream);

        let init = rpc_request(&mut io, 1, "initialize", json!({ "protocolVersion": 1 })).await?;
        ensure!(
            init["result"]["protocolVersion"] == 1,
            "unexpected initialize reply: {init}"
        );

        let created = rpc_request(
            &mut io,
            2,
            "session/new",
            json!({ "cwd": "/work", "mcpServers": [] }),
        )
        .await?;
        ensure!(
            created["result"]["sessionId"] == SESSION_ID,
            "unexpected session/new reply: {created}"
        );

        Ok(Self {
            state,
            bridge,
            io,
            agent,
            server,
        })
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

async fn read_response(io: &mut BufReader<tokio::io::DuplexStream>, id: u64) -> Result<Value> {
    tokio::time::timeout(TEST_TIMEOUT, async {
        loop {
            let mut line = String::new();
            let read = io.read_line(&mut line).await?;
            ensure!(read != 0, "ACP connection closed before response id {id}");
            let message: Value = serde_json::from_str(&line)?;
            if message["id"] == id {
                return Ok(message);
            }
        }
    })
    .await
    .with_context(|| format!("timed out waiting for ACP response id {id}"))?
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

async fn send_prompt(io: &mut BufReader<tokio::io::DuplexStream>, id: u64) -> Result<()> {
    write_message(
        io,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/prompt",
            "params": {
                "sessionId": SESSION_ID,
                "prompt": [{ "type": "text", "text": "hello" }],
            },
        }),
    )
    .await
}

#[tokio::test]
async fn active_turn_cancel_sends_single_interrupt() -> Result<()> {
    let mut harness = Harness::start(MockOptions::default()).await?;
    send_prompt(&mut harness.io, 3).await?;
    tokio::time::timeout(TEST_TIMEOUT, harness.state.prompt_admitted.notified())
        .await
        .context("prompt was not admitted")?;

    harness.bridge.cancel(&SessionId::new(SESSION_ID)).await;

    let response = read_response(&mut harness.io, 3).await?;
    assert_eq!(
        response["result"]["stopReason"], "cancelled",
        "unexpected prompt response: {response}"
    );
    assert_eq!(harness.state.interrupt_count(), 1);
    assert_eq!(harness.state.calls(), vec!["event", "prompt", "interrupt"]);

    harness.shutdown().await
}

#[tokio::test]
async fn pre_admission_cancel_skips_prompt_and_interrupt() -> Result<()> {
    let event_gate = Gate::new();
    let mut harness = Harness::start(MockOptions {
        event_gate: Some(Arc::clone(&event_gate)),
        ..MockOptions::default()
    })
    .await?;
    send_prompt(&mut harness.io, 3).await?;
    tokio::time::timeout(TEST_TIMEOUT, event_gate.entered.notified())
        .await
        .context("event stream open did not start")?;

    harness.bridge.cancel(&SessionId::new(SESSION_ID)).await;
    event_gate.release.notify_one();

    let response = read_response(&mut harness.io, 3).await?;
    assert_eq!(
        response["result"]["stopReason"], "cancelled",
        "unexpected prompt response: {response}"
    );
    assert_eq!(harness.state.prompt_count(), 0);
    assert_eq!(harness.state.interrupt_count(), 0);

    harness.shutdown().await
}

#[tokio::test]
async fn cancel_during_prompt_admission_sends_single_post_admission_interrupt() -> Result<()> {
    let prompt_gate = Gate::new();
    let mut harness = Harness::start(MockOptions {
        prompt_gate: Some(Arc::clone(&prompt_gate)),
        ..MockOptions::default()
    })
    .await?;
    send_prompt(&mut harness.io, 3).await?;
    tokio::time::timeout(TEST_TIMEOUT, prompt_gate.entered.notified())
        .await
        .context("prompt admission did not start")?;

    harness.bridge.cancel(&SessionId::new(SESSION_ID)).await;
    assert_eq!(
        harness.state.interrupt_count(),
        0,
        "cancel must wait for prompt admission before posting /interrupt"
    );
    prompt_gate.release.notify_one();

    let response = read_response(&mut harness.io, 3).await?;
    assert_eq!(
        response["result"]["stopReason"], "cancelled",
        "unexpected prompt response: {response}"
    );
    assert_eq!(harness.state.interrupt_count(), 1);
    assert_eq!(harness.state.calls(), vec!["event", "prompt", "interrupt"]);

    harness.shutdown().await
}

#[tokio::test]
async fn close_session_during_active_turn_sends_single_interrupt_before_wait() -> Result<()> {
    let mut harness = Harness::start(MockOptions::default()).await?;
    send_prompt(&mut harness.io, 3).await?;
    tokio::time::timeout(TEST_TIMEOUT, harness.state.prompt_admitted.notified())
        .await
        .context("prompt was not admitted")?;

    harness
        .bridge
        .close_session(CloseSessionRequest::new(SESSION_ID))
        .await
        .map_err(|error| anyhow::anyhow!("close_session failed: {error}"))?;

    let response = read_response(&mut harness.io, 3).await?;
    assert_eq!(
        response["result"]["stopReason"], "cancelled",
        "unexpected prompt response: {response}"
    );
    assert_eq!(harness.state.interrupt_count(), 1);
    assert_eq!(harness.state.wait_count(), 1);
    assert_eq!(
        harness.state.calls(),
        vec!["event", "prompt", "interrupt", "wait"]
    );

    harness.shutdown().await
}

#[tokio::test]
async fn idle_cancel_sends_single_out_of_band_interrupt() -> Result<()> {
    let harness = Harness::start(MockOptions::default()).await?;

    harness.bridge.cancel(&SessionId::new(SESSION_ID)).await;

    assert_eq!(harness.state.interrupt_count(), 1);
    assert_eq!(harness.state.calls(), vec!["interrupt"]);

    harness.shutdown().await
}

#[tokio::test]
async fn close_session_propagates_interrupt_failure_and_skips_wait() -> Result<()> {
    let mut harness = Harness::start(MockOptions {
        interrupt_fail: true,
        ..MockOptions::default()
    })
    .await?;
    send_prompt(&mut harness.io, 3).await?;
    tokio::time::timeout(TEST_TIMEOUT, harness.state.prompt_admitted.notified())
        .await
        .context("prompt was not admitted")?;

    let close_result = harness
        .bridge
        .close_session(CloseSessionRequest::new(SESSION_ID))
        .await;
    assert!(
        close_result.is_err(),
        "close_session must fail closed when active-turn /interrupt fails"
    );

    let prompt_response = read_response(&mut harness.io, 3).await?;
    assert!(
        prompt_response["error"].is_object(),
        "expected prompt error after /interrupt failure: {prompt_response}"
    );
    assert_eq!(harness.state.interrupt_count(), 1);
    assert_eq!(harness.state.wait_count(), 0);
    assert_eq!(harness.state.calls(), vec!["event", "prompt", "interrupt"]);

    // Link remains registered after fail-closed close_link so retry succeeds.
    harness.state.interrupt_fail.store(false, Ordering::SeqCst);
    harness
        .bridge
        .close_session(CloseSessionRequest::new(SESSION_ID))
        .await
        .map_err(|error| anyhow::anyhow!("close_session retry failed: {error}"))?;
    assert_eq!(harness.state.interrupt_count(), 2);
    assert_eq!(harness.state.wait_count(), 1);
    assert_eq!(
        harness.state.calls(),
        vec!["event", "prompt", "interrupt", "interrupt", "wait"]
    );

    harness.shutdown().await
}

#[tokio::test]
async fn close_session_after_post_admission_stream_error_sends_single_interrupt_before_wait()
-> Result<()> {
    let reconnect_fail_gate = Gate::new();
    let mut harness = Harness::start(MockOptions {
        reconnect_fail_gate: Some(Arc::clone(&reconnect_fail_gate)),
        ..MockOptions::default()
    })
    .await?;
    send_prompt(&mut harness.io, 3).await?;
    tokio::time::timeout(TEST_TIMEOUT, harness.state.prompt_admitted.notified())
        .await
        .context("prompt was not admitted")?;

    // Drop the SSE stream so drive_turn suspends in reconnect stream::open
    // while TurnState is still Admitted and before wait_cancel runs.
    harness.state.close_event_stream();
    tokio::time::timeout(TEST_TIMEOUT, reconnect_fail_gate.entered.notified())
        .await
        .context("event stream reconnect did not start")?;

    {
        let close_fut = harness
            .bridge
            .close_session(CloseSessionRequest::new(SESSION_ID));
        tokio::pin!(close_fut);
        tokio::select! {
            biased;
            result = &mut close_fut => {
                bail!("close_session completed before active turn finished: {result:?}");
            }
            () = std::future::ready(()) => {}
        }

        // Fail the reconnect so drive_turn exits post-admission without sending /interrupt.
        reconnect_fail_gate.release.notify_one();

        close_fut
            .await
            .map_err(|error| anyhow::anyhow!("close_session failed: {error}"))?;
    }

    let prompt_response = read_response(&mut harness.io, 3).await?;
    assert!(
        prompt_response["error"].is_object(),
        "expected prompt error after stream failure: {prompt_response}"
    );
    assert_eq!(harness.state.interrupt_count(), 1);
    assert_eq!(harness.state.wait_count(), 1);
    assert_eq!(
        harness.state.calls(),
        vec!["event", "prompt", "event", "interrupt", "wait"]
    );

    harness.shutdown().await
}

#[tokio::test]
async fn pipelined_prompt_and_cancel_coordinates_without_idle_interrupt() -> Result<()> {
    let mut harness = Harness::start(MockOptions::default()).await?;

    let pipelined = format!(
        "{}\n{}\n",
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": {
                "sessionId": SESSION_ID,
                "prompt": [{ "type": "text", "text": "hello" }],
            },
        }),
        json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": { "sessionId": SESSION_ID },
        }),
    );
    harness.io.write_all(pipelined.as_bytes()).await?;
    harness.io.flush().await?;

    let response = read_response(&mut harness.io, 3).await?;
    assert_eq!(
        response["result"]["stopReason"], "cancelled",
        "unexpected pipelined prompt response: {response}"
    );

    let calls = harness.state.calls();
    assert_ne!(
        calls.first().copied(),
        Some("interrupt"),
        "pipelined cancel must never fire an uncoordinated Idle /interrupt before /prompt: {calls:?}"
    );
    if harness.state.prompt_count() == 0 {
        assert_eq!(harness.state.interrupt_count(), 0, "calls: {calls:?}");
    } else {
        assert_eq!(harness.state.prompt_count(), 1, "calls: {calls:?}");
        assert_eq!(harness.state.interrupt_count(), 1, "calls: {calls:?}");
        assert_eq!(calls, vec!["event", "prompt", "interrupt"]);
    }

    harness.shutdown().await
}
