//! Focused lifecycle tests for `AcpHub` subprocess reaping and teardown.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::InitializeResponse;
use ox_acp_client::AcpHub;
use ox_llm::config::AcpProviderConfig;
use serde_json::json;

fn temp_dir(label: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir()
        .join("ox-acp-hub-shutdown-tests")
        .join(format!(
            "{}-{}-{}",
            label,
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
    std::fs::create_dir_all(&dir).expect("create test temp dir");
    dir
}

fn pid_exists(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn read_pid(path: &Path) -> u32 {
    std::fs::read_to_string(path)
        .expect("read pid file")
        .trim()
        .parse::<u32>()
        .expect("parse pid")
}

fn fake_agent_config(pid_file: &Path, process_mode: &str) -> AcpProviderConfig {
    let init_result = serde_json::to_string(&InitializeResponse::new(ProtocolVersion::V1))
        .expect("serialize InitializeResponse");
    let script = r#"
printf '%s\n' "$$" > "$PID_FILE.tmp" && mv "$PID_FILE.tmp" "$PID_FILE"
printf 'fake acp agent stderr ready\n' >&2
IFS= read -r line
id=$(printf '%s' "$line" | sed -nE 's/.*"id"[[:space:]]*:[[:space:]]*("[^"]*"|[0-9]+).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$INIT_RESULT"
exec /bin/sleep 60
"#;
    serde_json::from_value(json!({
        "command": ["/bin/sh", "-c", script],
        "process_mode": process_mode,
        "environment": {
            "PID_FILE": pid_file.display().to_string(),
            "INIT_RESULT": init_result,
        },
        "timeout": {
            "startup": 5000,
            "request": 5000,
        }
    }))
    .expect("deserialize AcpProviderConfig")
}

#[tokio::test]
async fn shutdown_kills_and_reaps_shared_and_per_session_subprocesses() {
    let dir = temp_dir("shutdown");
    let shared_pid_file = dir.join("shared.pid");
    let session_pid_file = dir.join("session.pid");

    let mut configs = BTreeMap::new();
    configs.insert(
        "shared-agent".to_owned(),
        fake_agent_config(&shared_pid_file, "shared"),
    );
    configs.insert(
        "session-agent".to_owned(),
        fake_agent_config(&session_pid_file, "per_session"),
    );

    let hub = AcpHub::new(dir.clone(), configs, None);
    let shared_conn = hub
        .connect("shared-agent", "session-1")
        .await
        .expect("connect shared-agent");
    let session_conn = hub
        .connect("session-agent", "session-a")
        .await
        .expect("connect session-agent");

    let shared_pid = read_pid(&shared_pid_file);
    let session_pid = read_pid(&session_pid_file);
    assert!(pid_exists(shared_pid), "shared child should be running");
    assert!(pid_exists(session_pid), "session child should be running");

    drop(shared_conn);
    drop(session_conn);

    tokio::time::timeout(Duration::from_secs(5), hub.shutdown())
        .await
        .expect("hub.shutdown must complete promptly");

    assert!(
        !pid_exists(shared_pid),
        "shared child pid {shared_pid} must be killed and reaped after shutdown"
    );
    assert!(
        !pid_exists(session_pid),
        "session child pid {session_pid} must be killed and reaped after shutdown"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn connect_reaps_child_when_handshake_times_out() {
    let dir = temp_dir("timeout");
    let pid_file = dir.join("stalled.pid");
    let script = r#"
printf '%s\n' "$$" > "$PID_FILE.tmp" && mv "$PID_FILE.tmp" "$PID_FILE"
printf 'stalled agent stderr\n' >&2
exec /bin/sleep 60
"#;
    let cfg: AcpProviderConfig = serde_json::from_value(json!({
        "command": ["/bin/sh", "-c", script],
        "process_mode": "shared",
        "environment": {
            "PID_FILE": pid_file.display().to_string(),
        },
        "timeout": {
            "startup": 500,
            "request": 500,
        }
    }))
    .expect("deserialize stalled AcpProviderConfig");

    let mut configs = BTreeMap::new();
    configs.insert("stalled".to_owned(), cfg);

    let hub = AcpHub::new(dir.clone(), configs, None);
    let err = hub
        .connect("stalled", "session-1")
        .await
        .err()
        .expect("stalled agent handshake must time out");
    assert!(
        err.to_string().contains("timed out"),
        "unexpected error: {err}"
    );

    let pid = read_pid(&pid_file);
    assert!(
        !pid_exists(pid),
        "stalled child pid {pid} must be killed and reaped when startup fails"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn connect_fails_closed_after_shutdown_without_spawning_child() {
    let dir = temp_dir("closed");
    let pid_file = dir.join("closed.pid");
    let script = r#"
printf '%s\n' "$$" > "$PID_FILE.tmp" && mv "$PID_FILE.tmp" "$PID_FILE"
exec /bin/sleep 60
"#;
    let cfg: AcpProviderConfig = serde_json::from_value(json!({
        "command": ["/bin/sh", "-c", script],
        "process_mode": "shared",
        "environment": {
            "PID_FILE": pid_file.display().to_string(),
        },
        "timeout": {
            "startup": 2000,
            "request": 2000,
        }
    }))
    .expect("deserialize closed AcpProviderConfig");

    let mut configs = BTreeMap::new();
    configs.insert("closed".to_owned(), cfg);

    let hub = AcpHub::new(dir.clone(), configs, None);
    hub.shutdown().await;

    let err = hub
        .connect("closed", "session-1")
        .await
        .err()
        .expect("connect must fail closed after shutdown");
    assert!(
        err.to_string().contains("shut down"),
        "unexpected error: {err}"
    );
    assert!(
        !pid_file.exists(),
        "no child process may be spawned after AcpHub::shutdown"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
