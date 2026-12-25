//! Wire-level registration of the RPC-native catalog method.
//!
//! The fixture re-executes this test binary with an isolated HOME, DB, HTTP
//! port and socket directory. It never touches the production server or its
//! socket. Catalog payload shape is covered by the bridge unit test; this file
//! pins the method's visibility on the real NDJSON wire.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ox_core::config::{Config, MctxConfig, Permission, PermissionsConfig, ProviderConfig};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::time::timeout;

use ox_server::api::event::REBUILD_READ_METHODS;
use ox_server::{ServeOptions, run_with};

const HELPER_HOME: &str = "OX_RPC_CATALOG_HOME";
const HELPER_PORT: &str = "OX_RPC_CATALOG_PORT";
const HELPER_SOCKET_DIR: &str = "OX_RPC_CATALOG_SOCKET_DIR";

const MOCK_MODELS: &str = concat!(
    r#"{"data":["#,
    r#"{"id":"mock-chat","owned_by":"mock","type":"chat","name":"Mock Chat","#,
    r#""context_length":128000,"max_input_tokens":100000,"max_output_tokens":8192,"#,
    r#""input_modalities":["text","image"],"output_modalities":["text"],"#,
    r#""temperature":true,"reasoning":true,"#,
    r#""supported_reasoning_levels":[{"effort":"low"},{"effort":"high"}]},"#,
    r#"{"id":"mock-text","owned_by":"mock","type":"text"},"#,
    r#"{"id":"mock-embed","owned_by":"mock","type":"embedding"},"#,
    r#"{"id":"mock-image","owned_by":"mock","type":"image"}"#,
    r#"]}"#,
);

struct Fixture {
    home: PathBuf,
    port: u16,
    socket: PathBuf,
    child: Child,
}

impl Fixture {
    async fn start(tag: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        let home = dirs::home_dir()
            .expect("home directory")
            .join(".ox")
            .join("tmp")
            .join(format!("rpc-catalog-{tag}-{}-{unique}", std::process::id()));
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
            port,
            socket: socket_dir.join("ox-rpc.sock"),
            child,
        };
        fixture.wait_ready().await;
        fixture
    }

    async fn wait_ready(&mut self) {
        timeout(Duration::from_secs(20), async {
            loop {
                if fs::symlink_metadata(&self.socket).is_ok()
                    && let Ok(stream) = UnixStream::connect(&self.socket).await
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

    async fn connect(&self) -> Client {
        timeout(Duration::from_secs(10), async {
            loop {
                match UnixStream::connect(&self.socket).await {
                    Ok(stream) => return Client::new(stream),
                    Err(_) => tokio::time::sleep(Duration::from_millis(25)).await,
                }
            }
        })
        .await
        .expect("client connects to the isolated rpc socket")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let pid = self.child.id().to_string();
        let _ = Command::new("kill").args(["-9", &pid]).status();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.home);
    }
}

fn free_port() -> u16 {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("probe port");
    probe.local_addr().expect("probe address").port()
}

struct Client {
    stream: UnixStream,
    buffer: Vec<u8>,
    next_id: u64,
}

impl Client {
    fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            buffer: Vec::new(),
            next_id: 0,
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = format!("r{}", self.next_id);
        self.next_id += 1;
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let line = format!("{frame}\n");
        timeout(
            Duration::from_secs(10),
            self.stream.write_all(line.as_bytes()),
        )
        .await
        .expect("frame write within deadline")
        .expect("frame written to socket");
        timeout(Duration::from_secs(10), self.stream.flush())
            .await
            .expect("flush within deadline")
            .expect("socket flushed");
        let deadline = Instant::now() + Duration::from_secs(10);
        let frame = self.recv(deadline).await;
        assert_eq!(
            frame.get("id").and_then(Value::as_str),
            Some(id.as_str()),
            "response id must match the request: {frame}"
        );
        frame
    }

    async fn recv(&mut self, deadline: Instant) -> Value {
        loop {
            if let Some(index) = self.buffer.iter().position(|byte| *byte == b'\n') {
                let raw: Vec<u8> = self.buffer.drain(..=index).collect();
                return serde_json::from_slice(&raw[..raw.len() - 1])
                    .expect("server wrote an NDJSON frame");
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "no frame before deadline");
            let mut chunk = [0u8; 8192];
            let read = timeout(remaining, self.stream.read(&mut chunk))
                .await
                .expect("frame arrives within deadline")
                .expect("socket read");
            assert!(read > 0, "rpc socket closed before the expected frame");
            self.buffer.extend_from_slice(&chunk[..read]);
        }
    }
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
    let options = ServeOptions {
        exit_when_idle: false,
        grace: Duration::from_secs(2),
        socket_path: socket_dir.join("ox.sock"),
        lock_path: socket_dir.join("ox.lock"),
        rpc_socket_path: socket_dir.join("ox-rpc.sock"),
    };
    run_with(config, options)
        .await
        .expect("isolated server serves until killed");
}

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
    let headers = String::from_utf8_lossy(&received[..header_end]);
    let first_line = headers.lines().next().unwrap_or_default();
    let (status, content_type, body) = if first_line.starts_with("GET /v1/models") {
        ("200 OK", "application/json", MOCK_MODELS)
    } else {
        ("404 Not Found", "text/plain", "not found")
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn http_get_json(port: u16, path: &str) -> Value {
    let mut stream = timeout(
        Duration::from_secs(10),
        TcpStream::connect(("127.0.0.1", port)),
    )
    .await
    .expect("connect to HTTP listener")
    .expect("TCP connect");
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    timeout(
        Duration::from_secs(10),
        stream.write_all(request.as_bytes()),
    )
    .await
    .expect("HTTP write within deadline")
    .expect("HTTP write");
    let mut raw = Vec::new();
    timeout(Duration::from_secs(10), stream.read_to_end(&mut raw))
        .await
        .expect("HTTP read within deadline")
        .expect("HTTP read");
    let header_end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("HTTP response header boundary");
    let headers = String::from_utf8_lossy(&raw[..header_end]);
    assert!(
        headers.starts_with("HTTP/1.1 200") || headers.starts_with("HTTP/1.0 200"),
        "expected 200 OK for {path}, got: {headers}"
    );
    let body = &raw[header_end + 4..];
    let decoded = if headers
        .lines()
        .any(|line| line.eq_ignore_ascii_case("transfer-encoding: chunked"))
    {
        decode_chunked(body)
    } else {
        body.to_vec()
    };
    serde_json::from_slice(&decoded).expect("HTTP response is valid JSON")
}

fn decode_chunked(mut rest: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(crlf) = rest.windows(2).position(|window| window == b"\r\n") {
        let size_str = std::str::from_utf8(&rest[..crlf])
            .expect("chunk size is utf-8")
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_str, 16).expect("hex chunk size");
        rest = &rest[crlf + 2..];
        if size == 0 {
            break;
        }
        out.extend_from_slice(&rest[..size]);
        rest = &rest[size + 2..];
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_catalog_list_is_advertised_and_handshake_gated() {
    let fixture = Fixture::start("wire").await;
    let directory = fixture.home.join("project");
    fs::create_dir_all(&directory).expect("create hello directory");
    let mut client = fixture.connect().await;

    let early = client.call("catalog.list", json!({})).await;
    assert_eq!(
        early["error"]["code"], -32600,
        "catalog.list is rejected before hello: {early}"
    );

    let hello = client
        .call(
            "hello",
            json!({
                "protocol": "ox-local-rpc",
                "version": 1,
                "client": { "name": "rpc-catalog", "version": "1" },
                "location": { "directory": directory.to_string_lossy() },
            }),
        )
        .await;
    assert!(hello.get("error").is_none(), "hello succeeds: {hello}");
    let methods = hello["result"]["capabilities"]["methods"]
        .as_array()
        .expect("hello advertises methods");
    assert!(
        methods
            .iter()
            .any(|method| method.as_str() == Some("catalog.list")),
        "catalog.list must be advertised to local clients: {methods:?}"
    );
    for required in REBUILD_READ_METHODS {
        assert!(
            methods
                .iter()
                .any(|method| method.as_str() == Some(*required)),
            "rebuild read method `{required}` must be advertised in hello: {methods:?}"
        );
    }

    let catalog = client.call("catalog.list", json!({})).await;
    assert!(
        catalog.get("error").is_none(),
        "catalog.list succeeds after hello: {catalog}"
    );
    let result = catalog["result"].clone();
    let models = result["models"]
        .as_array()
        .expect("models must be an array");
    let model_ids: Vec<&str> = models
        .iter()
        .filter_map(|model| model["id"].as_str())
        .collect();
    assert_eq!(
        model_ids,
        vec!["mock-chat", "mock-text"],
        "catalog.list must filter out non-chat/text models (embedding/image): {models:?}"
    );
    assert!(result["agents"].is_array(), "agents must be an array");
    assert!(result["providers"].is_array(), "providers must be an array");
    let repeated = client.call("catalog.list", json!({})).await;
    assert_eq!(repeated["result"], result, "catalog.list must be read-only");

    // Verify the non-chat embedding model is genuinely loaded in the catalog,
    // and that default HTTP catalog endpoints match RPC catalog.list identically.
    let http_embed = http_get_json(fixture.port, "/api/model?types=embedding").await;
    let embed_ids: Vec<&str> = http_embed["data"]
        .as_array()
        .expect("embedding models array")
        .iter()
        .filter_map(|model| model["id"].as_str())
        .collect();
    assert_eq!(
        embed_ids,
        vec!["mock-embed"],
        "embedding model must be present in the underlying catalog"
    );

    let http_models = http_get_json(fixture.port, "/api/model").await;
    assert_eq!(
        result["models"], http_models["data"],
        "RPC catalog.list models must match HTTP GET /api/model"
    );
    let http_providers = http_get_json(fixture.port, "/api/provider").await;
    assert_eq!(
        result["providers"], http_providers["data"],
        "RPC catalog.list providers must match HTTP GET /api/provider"
    );
    let http_agents = http_get_json(fixture.port, "/api/agent").await;
    assert_eq!(
        result["agents"], http_agents["data"],
        "RPC catalog.list agents must match HTTP GET /api/agent"
    );

    let rejected = client
        .call("catalog.list", json!({ "unexpected": 1 }))
        .await;
    assert_eq!(
        rejected["error"]["code"], -32602,
        "catalog.list rejects unknown params: {rejected}"
    );

    // Verify `session.message.get` is callable over RPC and matches
    // `session.message.list`.
    let session_id = "s_rebuild_get";
    let created = client
        .call(
            "session.create",
            json!({ "id": session_id, "title": "rebuild get" }),
        )
        .await;
    assert!(
        created.get("error").is_none(),
        "session.create succeeds: {created}"
    );
    let agent_id = result["agents"]
        .as_array()
        .and_then(|agents| agents.first())
        .and_then(|agent| agent["id"].as_str())
        .expect("at least one built-in agent");
    let switched = client
        .call(
            "session.agent",
            json!({ "sessionID": session_id, "agent": agent_id }),
        )
        .await;
    assert!(
        switched.get("error").is_none(),
        "session.agent succeeds: {switched}"
    );

    let listed = client
        .call("session.message.list", json!({ "sessionID": session_id }))
        .await;
    assert!(
        listed.get("error").is_none(),
        "session.message.list succeeds: {listed}"
    );
    let listed_message = listed["result"]["data"]
        .as_array()
        .and_then(|messages| messages.first())
        .cloned()
        .expect("agent switch produces a durable message");
    let message_id = listed_message["id"]
        .as_str()
        .expect("listed message carries id");

    let fetched = client
        .call(
            "session.message.get",
            json!({ "sessionID": session_id, "messageID": message_id }),
        )
        .await;
    assert!(
        fetched.get("error").is_none(),
        "session.message.get succeeds: {fetched}"
    );
    assert_eq!(
        fetched["result"], listed_message,
        "session.message.get must return the same message as session.message.list"
    );

    let missing = client
        .call(
            "session.message.get",
            json!({ "sessionID": session_id, "messageID": "msg_missing" }),
        )
        .await;
    assert_eq!(
        missing["error"]["code"], -32001,
        "missing message maps to SessionNotFound rather than MethodNotFound: {missing}"
    );

    let bad_params = client
        .call(
            "session.message.get",
            json!({ "sessionID": session_id, "messageID": message_id, "extra": true }),
        )
        .await;
    assert_eq!(
        bad_params["error"]["code"], -32602,
        "session.message.get rejects unknown params: {bad_params}"
    );
}
