//! End-to-end contract for the authenticated remote WebSocket JSON-RPC listener.
//!
//! The helper is re-executed with an isolated HOME so this test never touches a
//! managed service, database, unix socket, or registration owned by another
//! process. The client uses a small raw WebSocket implementation to keep this
//! integration test independent of production client APIs.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use ox_core::config::{Config, MctxConfig, Permission, PermissionsConfig};
use ox_server::service::{ServiceConfig, service_paths_for};
use ox_server::{ServeOptions, run_service, run_with};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

const HELPER_HOME: &str = "OX_REMOTE_RPC_CONTRACT_HOME";
const HELPER_HTTP_PORT: &str = "OX_REMOTE_RPC_CONTRACT_HTTP_PORT";
const HELPER_RPC_PORT: &str = "OX_REMOTE_RPC_CONTRACT_RPC_PORT";
const HELPER_MODE: &str = "OX_REMOTE_RPC_CONTRACT_MODE";
const PASSWORD: &str = "remote-contract-password";
const MISSING_PASSWORD_MODE: &str = "missing-password";
const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
static FIXTURE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    home: PathBuf,
    child: Child,
    http_port: u16,
    rpc_port: u16,
    terminated: bool,
}

impl Fixture {
    fn spawn(mode: &str) -> Self {
        let unique = format!(
            "{}-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos(),
            FIXTURE_SEQUENCE.fetch_add(1, Ordering::Relaxed),
        );
        let home = dirs::home_dir()
            .expect("home directory")
            .join(".ox")
            .join("tmp")
            .join(format!(
                "remote-rpc-contract-{}-{unique}",
                std::process::id()
            ));
        let ox_home = home.join(".ox");
        fs::create_dir_all(ox_home.join("run")).expect("create isolated ox home");
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700))
            .expect("make isolated home private");
        fs::set_permissions(ox_home.join("run"), fs::Permissions::from_mode(0o700))
            .expect("make isolated run directory private");

        let http_port = free_port();
        let rpc_port = free_port();
        let log_path = home.join("server.log");
        let log = fs::File::create(&log_path).expect("create server log");
        let child = Command::new(std::env::current_exe().expect("test binary path"))
            .arg("--exact")
            .arg("helper_serve")
            .arg("--nocapture")
            .env(HELPER_HOME, &home)
            .env(HELPER_HTTP_PORT, http_port.to_string())
            .env(HELPER_RPC_PORT, rpc_port.to_string())
            .env(HELPER_MODE, mode)
            .env("HOME", &home)
            .env("OX_DB_PATH", ox_home.join("ox.db"))
            .env("RUST_LOG", "warn")
            .stdout(Stdio::from(log.try_clone().expect("clone server log")))
            .stderr(Stdio::from(log))
            .spawn()
            .expect("spawn isolated remote RPC server");
        Self {
            home,
            child,
            http_port,
            rpc_port,
            terminated: false,
        }
    }

    async fn start() -> Self {
        let mut fixture = Self::spawn("serve");
        fixture.wait_ready().await;
        fixture
    }

    async fn wait_ready(&mut self) {
        timeout(Duration::from_secs(20), async {
            loop {
                if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", self.rpc_port)).await {
                    let _ = stream.shutdown().await;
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
        .expect("remote RPC listener appears within deadline");
    }
    fn terminate(&mut self) {
        let status = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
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

    async fn wait_startup_failure(&mut self) {
        self.wait_exit().await;
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if !self.terminated {
            let _ = Command::new("kill")
                .args(["-9", &self.child.id().to_string()])
                .status();
        }
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.home);
    }
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("probe port");
    listener.local_addr().expect("probe address").port()
}

/// Re-executed managed-service server. With no helper environment this test is
/// intentionally a no-op when Cargo runs all integration test functions.
#[tokio::test(flavor = "multi_thread")]
async fn helper_serve() {
    let Ok(home) = std::env::var(HELPER_HOME) else {
        return;
    };
    let home = PathBuf::from(home);
    let http_port = std::env::var(HELPER_HTTP_PORT).expect("helper HTTP port");
    let rpc_port = std::env::var(HELPER_RPC_PORT).expect("helper RPC port");
    let mode = std::env::var(HELPER_MODE).expect("helper mode");
    let mut config = Config {
        db_path: home.join(".ox").join("ox.db"),
        listen: format!("127.0.0.1:{http_port}"),
        remote_rpc_listen: Some(format!("127.0.0.1:{rpc_port}")),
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
    config.llm.default_model = None;
    if mode == MISSING_PASSWORD_MODE {
        let socket_dir = home.join(".ox").join("run");
        let options = ServeOptions {
            exit_when_idle: false,
            grace: Duration::from_secs(1),
            socket_path: socket_dir.join("ox.sock"),
            lock_path: socket_dir.join("ox.lock"),
            rpc_socket_path: socket_dir.join("ox-rpc.sock"),
        };
        let result = run_with(config, options).await;
        match result {
            Ok(()) => panic!("remote RPC without a service password must fail startup"),
            Err(error) => {
                fs::write(home.join("startup-failure"), error.to_string())
                    .expect("record expected startup failure");
            }
        }
        return;
    }
    let service_config = ServiceConfig {
        hostname: "127.0.0.1".to_owned(),
        port: http_port.parse().expect("HTTP port is numeric"),
        password: PASSWORD.to_owned(),
    };
    let registration = service_paths_for(&home.join(".ox")).registration_path;
    run_service(config, service_config, registration, None)
        .await
        .expect("isolated managed service runs until terminated");
}

struct WsClient {
    stream: TcpStream,
    next_id: u64,
}

impl WsClient {
    async fn connect(port: u16, password: Option<&str>) -> Result<Self, String> {
        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .map_err(|error| error.to_string())?;
        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        let authorization = password.map_or(String::new(), |password| {
            let encoded =
                base64::engine::general_purpose::STANDARD.encode(format!("opencode:{password}"));
            format!("Authorization: Basic {encoded}\r\n")
        });
        let request = format!(
            "GET /rpc HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n{authorization}\r\n"
        );
        stream
            .write_all(request.as_bytes())
            .await
            .map_err(|error| error.to_string())?;
        let response = read_http_headers(&mut stream).await?;
        if !response.starts_with("HTTP/1.1 101") {
            return Err(response);
        }
        Ok(Self { stream, next_id: 1 })
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send_text(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .await;
        loop {
            let frame = self.recv_text().await;
            if frame.get("id") == Some(&json!(id)) {
                return frame;
            }
        }
    }

    async fn send_text(&mut self, value: &Value) {
        let payload = serde_json::to_vec(value).expect("JSON frame");
        self.send_frame(0x1, &payload).await;
    }

    async fn send_binary(&mut self, payload: &[u8]) {
        self.send_frame(0x2, payload).await;
    }

    async fn send_oversized_text(&mut self) {
        let payload = vec![b'a'; MAX_MESSAGE_BYTES + 1];
        self.send_frame(0x1, &payload).await;
    }

    async fn send_frame(&mut self, opcode: u8, payload: &[u8]) {
        let mask = [0x12, 0x34, 0x56, 0x78];
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | opcode);
        match payload.len() {
            length @ 0..=125 => frame.push(0x80 | length as u8),
            length @ 126..=65_535 => {
                frame.push(0x80 | 126);
                frame.extend_from_slice(&(length as u16).to_be_bytes());
            }
            length => {
                frame.push(0x80 | 127);
                frame.extend_from_slice(&(length as u64).to_be_bytes());
            }
        }
        frame.extend_from_slice(&mask);
        frame.extend(
            payload
                .iter()
                .enumerate()
                .map(|(index, byte)| byte ^ mask[index % mask.len()]),
        );
        let _ = self.stream.write_all(&frame).await;
    }

    async fn recv_frame(&mut self) -> Option<(u8, Vec<u8>)> {
        let mut header = [0u8; 2];
        if self.stream.read_exact(&mut header).await.is_err() {
            return None;
        }
        let opcode = header[0] & 0x0f;
        let masked = header[1] & 0x80 != 0;
        let mut length = (header[1] & 0x7f) as u64;
        if length == 126 {
            let mut bytes = [0u8; 2];
            self.stream
                .read_exact(&mut bytes)
                .await
                .expect("16-bit length");
            length = u16::from_be_bytes(bytes) as u64;
        } else if length == 127 {
            let mut bytes = [0u8; 8];
            self.stream
                .read_exact(&mut bytes)
                .await
                .expect("64-bit length");
            length = u64::from_be_bytes(bytes);
        }
        let mut mask = [0u8; 4];
        if masked {
            self.stream
                .read_exact(&mut mask)
                .await
                .expect("server mask");
        }
        let mut payload = vec![0u8; usize::try_from(length).expect("bounded frame")];
        self.stream
            .read_exact(&mut payload)
            .await
            .expect("frame payload");
        if masked {
            for (index, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[index % mask.len()];
            }
        }
        Some((opcode, payload))
    }

    async fn recv_text(&mut self) -> Value {
        let (opcode, payload) = self.recv_frame().await.expect("server response frame");
        assert_eq!(opcode, 1, "server sends text JSON-RPC frames");
        serde_json::from_slice(&payload).expect("server text frame is JSON")
    }

    async fn recv_close(&mut self) {
        let frame = timeout(Duration::from_secs(2), self.recv_frame())
            .await
            .expect("server closes malformed WebSocket input within deadline");
        match frame {
            None => {}
            Some((8, _)) => {}
            Some((1, payload)) => {
                let response: Value =
                    serde_json::from_slice(&payload).expect("server error frame is JSON");
                assert_eq!(response["error"]["code"], -32600);
                let close = timeout(Duration::from_secs(2), self.recv_frame())
                    .await
                    .expect("server closes after error frame");
                assert!(close.is_none() || close.expect("frame checked").0 == 8);
            }
            Some((opcode, _)) => {
                panic!("server must close with close or invalid-request error, got opcode {opcode}")
            }
        }
    }

    async fn recv_subscription_ended(&mut self, subscription_id: &str) {
        timeout(Duration::from_secs(5), async {
            loop {
                let Some((opcode, payload)) = self.recv_frame().await else {
                    panic!("server closed before subscription end frame");
                };
                if opcode != 1 {
                    continue;
                }
                let frame: Value = serde_json::from_slice(&payload).expect("server frame is JSON");
                if frame["method"] == "event.subscription.ended"
                    && frame["params"]["subscriptionID"] == subscription_id
                {
                    assert_eq!(frame["params"]["reason"], "shutdown");
                    return;
                }
            }
        })
        .await
        .expect("shutdown delivers subscription end frame");
    }

    async fn recv_error(&mut self, code: i64) {
        let response = self.recv_text().await;
        assert_eq!(response["error"]["code"], code);
    }
}

async fn read_http_headers(stream: &mut TcpStream) -> Result<String, String> {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 512];
    loop {
        let read = stream
            .read(&mut chunk)
            .await
            .map_err(|error| error.to_string())?;
        if read == 0 {
            return Err(String::from_utf8_lossy(&bytes).into_owned());
        }
        bytes.extend_from_slice(&chunk[..read]);
        if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
            return Ok(String::from_utf8_lossy(&bytes).into_owned());
        }
    }
}

#[tokio::test]
async fn remote_rpc_rejects_binary_malformed_and_pre_hello_frames() {
    let fixture = Fixture::start().await;

    let mut binary = WsClient::connect(fixture.rpc_port, Some(PASSWORD))
        .await
        .expect("binary test upgrades to WebSocket");
    binary.send_binary(b"not JSON").await;
    binary.recv_close().await;

    let mut malformed = WsClient::connect(fixture.rpc_port, Some(PASSWORD))
        .await
        .expect("malformed test upgrades to WebSocket");
    malformed.send_frame(0x1, b"{").await;
    malformed.recv_error(-32700).await;
    malformed
        .stream
        .shutdown()
        .await
        .expect("close malformed test");

    let mut before_hello = WsClient::connect(fixture.rpc_port, Some(PASSWORD))
        .await
        .expect("pre-hello test upgrades to WebSocket");
    before_hello
        .send_text(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session.list",
            "params": {},
        }))
        .await;
    before_hello.recv_error(-32600).await;
    before_hello
        .stream
        .shutdown()
        .await
        .expect("close pre-hello test");

    let mut oversized = WsClient::connect(fixture.rpc_port, Some(PASSWORD))
        .await
        .expect("oversized test upgrades to WebSocket");
    oversized.send_oversized_text().await;
    oversized.recv_close().await;

    let mut ordinary_http = TcpStream::connect(("127.0.0.1", fixture.http_port))
        .await
        .expect("ordinary HTTP listener");
    ordinary_http.write_all(
        b"GET /rpc HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic b3BlbmNvZGU6cmVtb3RlLWNvbnRyYWN0LXBhc3N3b3Jk\r\nConnection: close\r\n\r\n",
    )
        .await
        .expect("request ordinary HTTP /rpc");
    let ordinary_response = read_http_headers(&mut ordinary_http)
        .await
        .expect("ordinary HTTP /rpc response");
    assert!(
        ordinary_response.starts_with("HTTP/1.1 404"),
        "{ordinary_response}"
    );
}

#[tokio::test]
async fn remote_rpc_missing_service_password_fails_listener_startup() {
    let mut fixture = Fixture::spawn(MISSING_PASSWORD_MODE);
    fixture.wait_startup_failure().await;
    let recorded = fs::read_to_string(fixture.home.join("startup-failure"))
        .expect("helper records missing-password startup failure");
    assert!(
        recorded.contains("remote_rpc_listen requires service_password"),
        "unexpected startup failure: {recorded}"
    );
}
#[tokio::test]
async fn remote_rpc_shutdown_ends_subscriptions_before_connection_cleanup() {
    let mut fixture = Fixture::start().await;
    let mut client = WsClient::connect(fixture.rpc_port, Some(PASSWORD))
        .await
        .expect("shutdown test upgrades to WebSocket");
    let directory = fixture.home.to_string_lossy().into_owned();
    let hello = client
        .call(
            "hello",
            json!({
                "protocol": "ox-local-rpc",
                "version": 1,
                "client": {"name": "remote-rpc-shutdown", "version": "1"},
                "location": {"directory": directory},
            }),
        )
        .await;
    assert!(hello["result"].is_object(), "hello response: {hello}");
    let subscription = client
        .call("event.subscribe", json!({"session": "shutdown-session"}))
        .await;
    let subscription_id = subscription["result"]["subscriptionID"]
        .as_str()
        .expect("subscription id")
        .to_owned();

    fixture.terminate();
    client.recv_subscription_ended(&subscription_id).await;
    fixture.wait_exit().await;
}

#[tokio::test]
async fn remote_rpc_requires_basic_auth_and_runs_shared_contract() {
    let mut fixture = Fixture::start().await;
    let unauthorized = match WsClient::connect(fixture.rpc_port, Some("wrong-password")).await {
        Ok(_) => panic!("wrong Basic credential must be rejected before upgrade"),
        Err(error) => error,
    };
    assert!(unauthorized.starts_with("HTTP/1.1 401"), "{unauthorized}");

    let mut client = WsClient::connect(fixture.rpc_port, Some(PASSWORD))
        .await
        .expect("correct Basic credential upgrades to WebSocket");
    let directory = fixture.home.to_string_lossy().into_owned();
    let hello = client
        .call(
            "hello",
            json!({
                "protocol": "ox-local-rpc",
                "version": 1,
                "client": {"name": "remote-rpc-contract", "version": "1"},
                "location": {"directory": directory},
            }),
        )
        .await;
    assert_eq!(hello["result"]["protocol"], "ox-local-rpc");
    assert_eq!(hello["result"]["location"]["directory"], directory);

    let duplicate_hello = client
        .call(
            "hello",
            json!({
                "protocol": "ox-local-rpc",
                "version": 1,
                "client": {"name": "remote-rpc-contract", "version": "1"},
                "location": {"directory": directory},
            }),
        )
        .await;
    assert_eq!(duplicate_hello["error"]["code"], -32600);

    let created = client
        .call(
            "session.create",
            json!({"id": "remote-session", "title": "remote"}),
        )
        .await;
    assert!(
        created["result"].is_object(),
        "session.create response: {created}"
    );

    let listed = client.call("session.list", json!({})).await;
    assert!(
        listed["result"]["data"].is_array(),
        "session.list response: {listed}"
    );

    let subscription = client
        .call("event.subscribe", json!({"session": "remote-session"}))
        .await;
    assert!(subscription["result"]["subscriptionID"].is_string());
    assert_eq!(subscription["result"]["replayed"], 0);

    fixture.terminate();
    let subscription_id = subscription["result"]["subscriptionID"]
        .as_str()
        .expect("subscription id")
        .to_owned();
    client.recv_subscription_ended(&subscription_id).await;
    fixture.wait_exit().await;

    // A fresh server process proves reconnect cleanup does not leave the
    // previous listener or subscription state behind.
    let fresh = Fixture::start().await;
    let mut reconnected = WsClient::connect(fresh.rpc_port, Some(PASSWORD))
        .await
        .expect("reconnect with the same managed credential");
    let resumed_hello = reconnected
        .call(
            "hello",
            json!({
                "protocol": "ox-local-rpc",
                "version": 1,
                "client": {"name": "remote-rpc-contract", "version": "1"},
                "location": {"directory": directory},
            }),
        )
        .await;
    assert!(resumed_hello["result"].is_object());
    let resumed = reconnected
        .call(
            "event.subscribe",
            json!({"session": "remote-session", "after": -1}),
        )
        .await;
    assert_eq!(resumed["result"]["replayed"], 0);
}
