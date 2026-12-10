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

use ox_core::config::{Config, MctxConfig, Permission, PermissionsConfig};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::time::timeout;

use ox_server::{ServeOptions, run_with};

const HELPER_HOME: &str = "OX_RPC_CATALOG_HOME";
const HELPER_PORT: &str = "OX_RPC_CATALOG_PORT";
const HELPER_SOCKET_DIR: &str = "OX_RPC_CATALOG_SOCKET_DIR";

struct Fixture {
    home: PathBuf,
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
    let config = Config {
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

    let catalog = client.call("catalog.list", json!({})).await;
    assert!(
        catalog.get("error").is_none(),
        "catalog.list succeeds after hello: {catalog}"
    );
    let result = catalog["result"].clone();
    assert!(result["models"].is_array(), "models must be an array");
    assert!(result["agents"].is_array(), "agents must be an array");
    assert!(result["providers"].is_array(), "providers must be an array");
    let repeated = client.call("catalog.list", json!({})).await;
    assert_eq!(repeated["result"], result, "catalog.list must be read-only");

    let rejected = client
        .call("catalog.list", json!({ "unexpected": 1 }))
        .await;
    assert_eq!(
        rejected["error"]["code"], -32602,
        "catalog.list rejects unknown params: {rejected}"
    );
}
