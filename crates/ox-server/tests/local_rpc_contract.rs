//! Wire-level contracts of the local NDJSON RPC socket.
//!
//! Every test runs a real `ox_server::run_with` in a re-executed helper process
//! with an isolated HOME, DB, HTTP port and socket directory; the client then
//! speaks NDJSON over the actual unix socket. Nothing in these tests touches
//! the production `~/.ox/run/ox.sock`, `~/.ox/ox.db` or port 14090.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ox_core::config::{
    CandidateConfig, Config, MctxConfig, ModelRouteConfig, Permission, PermissionsConfig,
    ProviderConfig,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::time::timeout;

use ox_server::{ServeOptions, run_with};

const HELPER_HOME: &str = "OX_LOCAL_RPC_CONTRACT_HOME";
const HELPER_PORT: &str = "OX_LOCAL_RPC_CONTRACT_PORT";
const HELPER_SOCKET_DIR: &str = "OX_LOCAL_RPC_CONTRACT_SOCKET_DIR";
const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

const MODEL_LIST: &str = r#"{"data":[{"id":"mock","owned_by":"mock"}]}"#;
const CHAT_CHUNKS: &str = concat!(
    "data: {\"id\":\"chatcmpl-contract\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"mock\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Slow answer.\"},\"finish_reason\":null}]}\n\n",
    "data: {\"id\":\"chatcmpl-contract\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"mock\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    "data: {\"id\":\"chatcmpl-contract\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"mock\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":3,\"total_tokens\":13}}\n\n",
    "data: [DONE]\n\n",
);

/// Real server process plus its isolated home. Dropping it always kills only
/// this child and removes only the directory this test created.
struct ServerFixture {
    home: PathBuf,
    rpc_socket: PathBuf,
    child: Child,
    terminated: bool,
}

impl ServerFixture {
    async fn start(tag: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        let home = dirs::home_dir()
            .expect("home directory")
            .join(".ox")
            .join("tmp")
            .join(format!(
                "local-rpc-contract-{tag}-{}-{unique}",
                std::process::id()
            ));
        let ox_home = home.join(".ox");
        let socket_dir = ox_home.join("run");
        fs::create_dir_all(&socket_dir).expect("create isolated socket directory");
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700))
            .expect("make isolated home private");
        fs::set_permissions(&socket_dir, fs::Permissions::from_mode(0o700))
            .expect("make isolated socket directory private");

        let port = free_port();
        let log_path = home.join("server.log");
        let log = fs::File::create(&log_path).expect("create server log");
        let child = Command::new(std::env::current_exe().expect("test binary path"))
            .arg("--exact")
            .arg("helper_serve")
            .arg("--nocapture")
            .env(HELPER_HOME, &home)
            .env(HELPER_PORT, port.to_string())
            .env(HELPER_SOCKET_DIR, &socket_dir)
            .env("HOME", &home)
            .env("OX_DB_PATH", ox_home.join("ox.db"))
            .env("OX_LISTEN", format!("127.0.0.1:{port}"))
            .env("RUST_LOG", "warn")
            .stdout(Stdio::from(log.try_clone().expect("clone server log")))
            .stderr(Stdio::from(log))
            .spawn()
            .expect("spawn isolated rpc server");
        let mut fixture = Self {
            home,
            rpc_socket: socket_dir.join("ox-rpc.sock"),
            child,
            terminated: false,
        };
        fixture.wait_ready().await;
        fixture
    }

    async fn wait_ready(&mut self) {
        timeout(Duration::from_secs(20), async {
            loop {
                if self.rpc_socket.is_socket_file()
                    && let Ok(stream) = UnixStream::connect(&self.rpc_socket).await
                {
                    drop(stream);
                    return;
                }
                if let Some(status) = self.child.try_wait().expect("child status") {
                    let log = fs::read_to_string(self.home.join("server.log"))
                        .unwrap_or_else(|_| String::from("<no server log>"));
                    panic!("isolated server exited early ({status}): {log}");
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("rpc socket appears within deadline");
    }

    async fn connect(&self) -> RpcClient {
        timeout(Duration::from_secs(10), async {
            loop {
                match UnixStream::connect(&self.rpc_socket).await {
                    Ok(stream) => return RpcClient::new(stream),
                    Err(_) => tokio::time::sleep(Duration::from_millis(25)).await,
                }
            }
        })
        .await
        .expect("client connects to the isolated rpc socket")
    }

    /// SIGTERM is the server's own graceful-shutdown path; it must deliver the
    /// subscription end frame before the socket goes away.
    fn terminate(&mut self) {
        let pid = self.child.id().to_string();
        let status = Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .expect("send SIGTERM to isolated server");
        assert!(status.success(), "kill -TERM failed for isolated server");
        self.terminated = true;
    }

    async fn wait_exit(&mut self) {
        timeout(Duration::from_secs(15), async {
            loop {
                if self.child.try_wait().expect("child status").is_some() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("isolated server exits after SIGTERM");
    }
}

impl Drop for ServerFixture {
    fn drop(&mut self) {
        if !self.terminated {
            let pid = self.child.id().to_string();
            let _ = Command::new("kill").args(["-9", &pid]).status();
        }
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.home);
    }
}

/// `Path::is_socket_file` is not stable; the fixture only needs to know that
/// the path has appeared before attempting a connection.
trait SocketAppeared {
    fn is_socket_file(&self) -> bool;
}

impl SocketAppeared for Path {
    fn is_socket_file(&self) -> bool {
        fs::symlink_metadata(self).is_ok()
    }
}

struct RpcClient {
    stream: UnixStream,
    buffer: Vec<u8>,
    notifications: Vec<Value>,
    next_id: u64,
}

impl RpcClient {
    fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            buffer: Vec::new(),
            notifications: Vec::new(),
            next_id: 0,
        }
    }

    async fn send_raw(&mut self, bytes: &[u8]) {
        timeout(Duration::from_secs(10), self.stream.write_all(bytes))
            .await
            .expect("frame write within deadline")
            .expect("frame written to socket");
        timeout(Duration::from_secs(10), self.stream.flush())
            .await
            .expect("flush within deadline")
            .expect("socket flushed");
    }

    async fn send(&mut self, frame: &Value) {
        let line = format!("{}\n", serde_json::to_string(frame).expect("frame is JSON"));
        self.send_raw(line.as_bytes()).await;
    }

    async fn recv(&mut self) -> Value {
        loop {
            if let Some(index) = self.buffer.iter().position(|byte| *byte == b'\n') {
                let raw: Vec<u8> = self.buffer.drain(..=index).collect();
                let raw = &raw[..raw.len() - 1];
                return serde_json::from_slice(raw).expect("server wrote an NDJSON frame");
            }
            let mut chunk = [0u8; 8192];
            let read = timeout(Duration::from_secs(10), self.stream.read(&mut chunk))
                .await
                .expect("frame arrives within deadline")
                .expect("socket read");
            assert!(read > 0, "rpc socket closed before the expected frame");
            self.buffer.extend_from_slice(&chunk[..read]);
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = format!("r{}", self.next_id);
        self.next_id += 1;
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id.clone(),
            "method": method,
            "params": params,
        });
        self.send(&frame).await;
        loop {
            let message = self.recv().await;
            if message.get("method").is_some() {
                self.notifications.push(message);
                continue;
            }
            assert_eq!(
                message.get("id").and_then(Value::as_str),
                Some(id.as_str()),
                "response id must match the request: {message}"
            );
            return message.get("result").cloned().unwrap_or_else(|| {
                message
                    .get("error")
                    .cloned()
                    .expect("response has result or error")
            });
        }
    }

    /// Consume frames until one matches, including notifications that arrived
    /// while a response was being awaited. A deadline bounds every wait.
    async fn wait_frame(
        &mut self,
        deadline: Instant,
        matches: impl Fn(&Value) -> bool,
    ) -> Option<Value> {
        loop {
            if let Some(index) = self.notifications.iter().position(&matches) {
                return Some(self.notifications.remove(index));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let frame = match timeout(remaining, self.recv()).await {
                Ok(frame) => frame,
                Err(_) => return None,
            };
            if matches(&frame) {
                return Some(frame);
            }
            self.notifications.push(frame);
        }
    }
}

fn free_port() -> u16 {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("probe port");
    probe.local_addr().expect("probe address").port()
}

async fn hello(client: &mut RpcClient, directory: &Path) -> Value {
    let result = client
        .call(
            "hello",
            json!({
                "protocol": "ox-local-rpc",
                "version": 1,
                "client": { "name": "local-rpc-contract", "version": "1" },
                "location": { "directory": directory.to_string_lossy() },
            }),
        )
        .await;
    assert_eq!(result["protocol"], "ox-local-rpc");
    assert_eq!(result["version"], 1);
    result
}

fn submit_params(session_id: &str, message_id: &str, text: &str) -> Value {
    json!({
        "sessionID": session_id,
        "id": message_id,
        "text": text,
        "resume": false,
    })
}

fn is_inbox_event(frame: &Value, session_id: &str, message_id: &str) -> bool {
    frame.get("method").and_then(Value::as_str) == Some("event.emit")
        && frame["params"]["event"]["type"] == "session.inbox.enqueued"
        && frame["params"]["event"]["data"]["sessionID"] == session_id
        && frame["params"]["event"]["data"]["inboxID"] == message_id
}

/// Re-executed server mode. With no helper environment this test is a no-op.
#[tokio::test(flavor = "multi_thread")]
async fn helper_serve() {
    let Ok(home) = std::env::var(HELPER_HOME) else {
        return;
    };
    let home = PathBuf::from(home);
    let port = std::env::var(HELPER_PORT).expect("helper port");
    let socket_dir = PathBuf::from(std::env::var(HELPER_SOCKET_DIR).expect("helper socket dir"));

    let llm = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock LLM");
    let base_url = format!("http://{}", llm.local_addr().expect("mock LLM address"));
    tokio::spawn(mock_llm(llm));

    let mut config = Config {
        db_path: home.join(".ox").join("ox.db"),
        listen: format!("127.0.0.1:{port}"),
        event_heartbeat_ms: 60_000,
        magic_context: MctxConfig {
            enabled: false,
            dreamer_enabled: false,
            ..Default::default()
        },
        permissions: PermissionsConfig {
            default: Permission::Allow,
            ..Default::default()
        },
        ..Default::default()
    };
    config.llm.providers.insert(
        "mock".to_owned(),
        ProviderConfig {
            base_url,
            api_key: None,
            protocol: None,
            limits: Default::default(),
        },
    );
    config.llm.models.insert(
        "mock".to_owned(),
        ModelRouteConfig {
            candidates: vec![CandidateConfig {
                provider: "mock".to_owned(),
                model: "mock".to_owned(),
            }],
        },
    );
    config.llm.default_model = Some("mock".to_owned());

    let options = ServeOptions {
        exit_when_idle: false,
        grace: Duration::from_secs(2),
        socket_path: socket_dir.join("ox.sock"),
        lock_path: socket_dir.join("ox.lock"),
        rpc_socket_path: socket_dir.join("ox-rpc.sock"),
    };
    run_with(config, options)
        .await
        .expect("isolated server serves until SIGTERM");
}

/// Minimal OpenAI-compatible upstream: one slow chat chunk so `request.cancel`
/// has a real in-flight request to race against.
async fn mock_llm(listener: TcpListener) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        tokio::spawn(serve_mock_llm(stream));
    }
}

async fn serve_mock_llm(mut stream: TcpStream) {
    let mut received = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let read = match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(read) => read,
        };
        received.extend_from_slice(&chunk[..read]);
        if let Some(index) = received.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
            break index + 4;
        }
    };
    let headers = String::from_utf8_lossy(&received[..header_end]).into_owned();
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    while received.len() < header_end + content_length {
        let read = match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(read) => read,
        };
        received.extend_from_slice(&chunk[..read]);
    }

    let first_line = headers.lines().next().unwrap_or_default();
    let (content_type, body) = if first_line.starts_with("GET /v1/models") {
        ("application/json", MODEL_LIST)
    } else if first_line.starts_with("POST /v1/chat/completions") {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        ("text/event-stream", CHAT_CHUNKS)
    } else {
        ("text/plain", "not found")
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

#[tokio::test]
async fn frames_pin_error_codes_and_close_behavior() {
    let fixture = ServerFixture::start("frames").await;
    let mut client = fixture.connect().await;
    let directory = fixture.home.clone();
    hello(&mut client, &directory).await;

    client.send_raw(b"{not json\n").await;
    let frame = client.recv().await;
    assert_eq!(frame["jsonrpc"], "2.0");
    assert!(frame["id"].is_null(), "parse errors carry no request id");
    assert_eq!(frame["error"]["code"], -32700);

    client.send_raw(b"[1,2]\n").await;
    let frame = client.recv().await;
    assert_eq!(
        frame["error"]["code"], -32600,
        "batches are invalid requests"
    );

    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "definitely.not.a.method",
            "params": {},
        }))
        .await;
    let frame = client.recv().await;
    assert_eq!(frame["id"], 7, "method errors echo the request id");
    assert_eq!(frame["error"]["code"], -32601);

    let mut oversized = vec![b'x'; MAX_LINE_BYTES + 1];
    oversized.push(b'\n');
    client.send_raw(&oversized).await;
    let _ = timeout(Duration::from_secs(5), client.stream.read(&mut [0u8; 1]))
        .await
        .expect("server responds or closes after an overlong frame")
        .expect("read after overlong frame");
}

#[tokio::test]
async fn resubmitted_id_and_cancelled_call_do_not_ghost() {
    let fixture = ServerFixture::start("idem").await;
    let mut client = fixture.connect().await;
    let directory = fixture.home.clone();
    hello(&mut client, &directory).await;

    let session_id = "s_idem";
    client
        .call(
            "session.create",
            json!({ "id": session_id, "title": "idempotency" }),
        )
        .await;
    let message_id = "msg_same";
    let first = client
        .call(
            "session.submit",
            submit_params(session_id, message_id, "first"),
        )
        .await;
    assert_eq!(first["id"], message_id);
    let second = client
        .call(
            "session.submit",
            submit_params(session_id, message_id, "second"),
        )
        .await;
    assert_eq!(
        second["id"], message_id,
        "replay returns the stored inbox item"
    );

    let inbox = client
        .call("session.inbox.list", json!({ "sessionID": session_id }))
        .await;
    let items = inbox.as_array().expect("inbox list is an array");
    assert_eq!(
        items.len(),
        1,
        "resubmission must not enqueue a second item"
    );
    assert_eq!(items[0]["id"], message_id);

    let slow_id = "slow_generate";
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": slow_id,
            "method": "session.generate",
            "params": { "sessionID": session_id, "prompt": "Please answer slowly." },
        }))
        .await;
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "method": "request.cancel",
            "params": { "id": slow_id, "reason": "user" },
        }))
        .await;
    // The mock LLM answers after 1.5 s; wait past that so a missing cancel
    // would surface as a real response rather than as an early assertion.
    let deadline = Instant::now() + Duration::from_millis(2500);
    let mut frames = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match timeout(remaining, client.recv()).await {
            Ok(frame) => frames.push(frame),
            Err(_) => break,
        }
    }
    assert!(
        frames
            .iter()
            .all(|frame| frame.get("id").and_then(Value::as_str) != Some(slow_id)),
        "cancelled call must not produce a ghost response: {frames:?}"
    );
    let alive = client
        .call("session.inbox.list", json!({ "sessionID": session_id }))
        .await;
    assert_eq!(
        alive.as_array().expect("inbox list is an array").len(),
        1,
        "the connection remains usable after a cancel"
    );
}

#[tokio::test]
async fn after_cursor_reconnect_and_shutdown_end_report_last_seq() {
    let mut fixture = ServerFixture::start("cursor").await;
    let mut client = fixture.connect().await;
    let directory = fixture.home.clone();
    hello(&mut client, &directory).await;

    let session_id = "s_cursor";
    client
        .call(
            "session.create",
            json!({ "id": session_id, "title": "cursor" }),
        )
        .await;
    let subscription = client
        .call("event.subscribe", json!({ "session": session_id }))
        .await;
    assert_eq!(subscription["replayed"], 0, "a new session has no replay");
    let subscription_id = subscription["subscriptionID"]
        .as_str()
        .expect("subscription id")
        .to_owned();
    let mut last_seq = subscription["latestSeq"].as_i64().expect("latestSeq");

    client
        .call(
            "session.submit",
            submit_params(session_id, "msg_1", "first"),
        )
        .await;
    client
        .call(
            "session.submit",
            submit_params(session_id, "msg_2", "second"),
        )
        .await;

    let deadline = Instant::now() + Duration::from_secs(10);
    for message_id in ["msg_1", "msg_2"] {
        let frame = client
            .wait_frame(deadline, |frame| {
                is_inbox_event(frame, session_id, message_id)
            })
            .await
            .unwrap_or_else(|| panic!("event.emit for {message_id} within deadline"));
        let seq = frame["params"]["seq"].as_i64().expect("event seq");
        last_seq = last_seq.max(seq);
    }

    client
        .call(
            "event.unsubscribe",
            json!({ "subscriptionID": subscription_id }),
        )
        .await;
    let resumed = client
        .call(
            "event.subscribe",
            json!({ "session": session_id, "after": last_seq }),
        )
        .await;
    assert_eq!(
        resumed["replayed"], 0,
        "after cursor must not replay delivered events"
    );
    assert_eq!(
        resumed["latestSeq"], 0,
        "latestSeq reports the last replayed seq, not the DB watermark; a fully consumed cursor replays nothing"
    );

    client
        .call(
            "session.submit",
            submit_params(session_id, "msg_3", "third"),
        )
        .await;
    let frame = client
        .wait_frame(Instant::now() + Duration::from_secs(10), |frame| {
            is_inbox_event(frame, session_id, "msg_3")
        })
        .await
        .expect("the resumed subscription receives the new event");
    let third_seq = frame["params"]["seq"].as_i64().expect("event seq");
    assert!(third_seq > last_seq, "live events advance the cursor");

    fixture.terminate();
    let ended = client
        .wait_frame(Instant::now() + Duration::from_secs(15), |frame| {
            frame.get("method").and_then(Value::as_str) == Some("event.subscription.ended")
        })
        .await
        .expect("graceful shutdown ends the subscription");
    assert_eq!(
        ended["params"]["subscriptionID"], resumed["subscriptionID"],
        "end notification belongs to the resumed subscription"
    );
    assert_eq!(ended["params"]["reason"], "shutdown");
    assert!(
        ended["params"]["lastSeq"].as_i64().expect("end lastSeq") >= third_seq,
        "lastSeq includes the last delivered durable event"
    );
    fixture.wait_exit().await;
}

#[tokio::test]
async fn requests_before_hello_are_invalid_and_notifications_are_ignored() {
    let fixture = ServerFixture::start("handshake").await;
    let mut client = fixture.connect().await;
    let directory = fixture.home.clone();

    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": "pre_handshake_subscribe",
            "method": "event.subscribe",
            "params": { "session": "s_handshake" },
        }))
        .await;
    let rejected = client
        .wait_frame(Instant::now() + Duration::from_secs(10), |frame| {
            frame.get("id").and_then(Value::as_str) == Some("pre_handshake_subscribe")
        })
        .await
        .expect("pre-handshake request gets a response");
    assert_eq!(
        rejected["error"]["code"], -32600,
        "only hello is callable before the handshake: {rejected}"
    );

    client
        .send(&json!({
            "jsonrpc": "2.0",
            "method": "request.cancel",
            "params": { "id": "pre_handshake_subscribe", "reason": "user" },
        }))
        .await;
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": "handshake",
            "method": "hello",
            "params": {
                "protocol": "ox-local-rpc",
                "version": 1,
                "client": { "name": "local-rpc-contract", "version": "1" },
                "location": { "directory": directory.to_string_lossy() },
            },
        }))
        .await;
    let first = client.recv().await;
    assert_eq!(
        first["id"], "handshake",
        "a pre-handshake notification must not emit a frame: {first}"
    );
    assert!(first.get("error").is_none(), "hello succeeds: {first}");

    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": "repeated",
            "method": "hello",
            "params": {
                "protocol": "ox-local-rpc",
                "version": 1,
                "client": { "name": "local-rpc-contract", "version": "1" },
                "location": { "directory": directory.to_string_lossy() },
            },
        }))
        .await;
    let response = client
        .wait_frame(Instant::now() + Duration::from_secs(10), |frame| {
            frame.get("id").and_then(Value::as_str) == Some("repeated")
        })
        .await
        .expect("repeated hello gets a response");
    assert_eq!(
        response["error"]["code"], -32600,
        "hello may not repeat: {response}"
    );
}

#[tokio::test]
async fn subscriptions_without_after_are_live_only_and_negative_after_is_rejected() {
    let fixture = ServerFixture::start("live-only").await;
    let mut client = fixture.connect().await;
    let directory = fixture.home.clone();
    hello(&mut client, &directory).await;

    let session_id = "s_live_only";
    client
        .call(
            "session.create",
            json!({ "id": session_id, "title": "live only" }),
        )
        .await;

    // Establish a durable event and observe it before subscribing again, so
    // the no-after subscription has something it must not replay.
    let seeding = client
        .call(
            "event.subscribe",
            json!({ "session": session_id, "after": 0 }),
        )
        .await;
    let seed_subscription = seeding["subscriptionID"]
        .as_str()
        .expect("seeding subscription id")
        .to_owned();
    client
        .call(
            "session.submit",
            submit_params(session_id, "msg_seed", "seed"),
        )
        .await;
    let seeded = client
        .wait_frame(Instant::now() + Duration::from_secs(10), |frame| {
            is_inbox_event(frame, session_id, "msg_seed")
        })
        .await
        .expect("the seeded durable event is observable");
    let seed_seq = seeded["params"]["seq"].as_i64().expect("seeded seq");
    client
        .call(
            "event.unsubscribe",
            json!({ "subscriptionID": seed_subscription }),
        )
        .await;

    let subscription = client
        .call("event.subscribe", json!({ "session": session_id }))
        .await;
    assert_eq!(
        subscription["replayed"], 0,
        "no after means live-only, even with durable events in the log"
    );
    assert_eq!(
        subscription["latestSeq"], 0,
        "a live-only subscription replays no seq"
    );

    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": "bad_after",
            "method": "event.subscribe",
            "params": { "session": session_id, "after": -2 },
        }))
        .await;
    let bad = client
        .wait_frame(Instant::now() + Duration::from_secs(10), |frame| {
            frame.get("id").and_then(Value::as_str) == Some("bad_after")
        })
        .await
        .expect("invalid after gets a response");
    assert_eq!(bad["error"]["code"], -32602, "invalid after: {bad}");
    assert_eq!(bad["error"]["data"]["field"], "params.after");

    client
        .call(
            "session.submit",
            submit_params(session_id, "msg_live", "live"),
        )
        .await;
    let live = client
        .wait_frame(Instant::now() + Duration::from_secs(10), |frame| {
            is_inbox_event(frame, session_id, "msg_live")
        })
        .await
        .expect("a live-only subscription still receives live events");
    assert!(
        live["params"]["seq"].as_i64().expect("live seq") > seed_seq,
        "the live event advances beyond the seeded durable event"
    );
}
