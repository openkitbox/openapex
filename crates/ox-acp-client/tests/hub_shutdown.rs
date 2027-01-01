//! Focused lifecycle tests for `AcpHub` subprocess reaping and teardown.

#![cfg(unix)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::InitializeResponse;
use ox_acp_client::{AcpHub, TurnLease};
use ox_llm::config::AcpProviderConfig;
use serde_json::{Value, json};

fn temp_dir(label: &str) -> PathBuf {
  static NEXT: AtomicU64 = AtomicU64::new(0);
  let dir = std::env::temp_dir().join("ox-acp-hub-shutdown-tests").join(format!(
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
  std::fs::read_to_string(path).expect("read pid file").trim().parse::<u32>().expect("parse pid")
}

fn fake_agent_config(pid_file: &Path, process_mode: &str) -> AcpProviderConfig {
  let init_result = serde_json::to_string(&InitializeResponse::new(ProtocolVersion::V1)).expect("serialize InitializeResponse");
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
  configs.insert("shared-agent".to_owned(), fake_agent_config(&shared_pid_file, "shared"));
  configs.insert("session-agent".to_owned(), fake_agent_config(&session_pid_file, "per_session"));

  let hub = AcpHub::new(dir.clone(), configs, None);
  let shared_conn = hub.connect("shared-agent", "session-1").await.expect("connect shared-agent");
  let session_conn = hub.connect("session-agent", "session-a").await.expect("connect session-agent");

  let shared_pid = read_pid(&shared_pid_file);
  let session_pid = read_pid(&session_pid_file);
  assert!(pid_exists(shared_pid), "shared child should be running");
  assert!(pid_exists(session_pid), "session child should be running");

  drop(shared_conn);
  drop(session_conn);

  tokio::time::timeout(Duration::from_secs(5), hub.shutdown()).await.expect("hub.shutdown must complete promptly");

  assert!(!pid_exists(shared_pid), "shared child pid {shared_pid} must be killed and reaped after shutdown");
  assert!(!pid_exists(session_pid), "session child pid {session_pid} must be killed and reaped after shutdown");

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
  let err = hub.connect("stalled", "session-1").await.err().expect("stalled agent handshake must time out");
  assert!(err.to_string().contains("timed out"), "unexpected error: {err}");

  let pid = read_pid(&pid_file);
  assert!(!pid_exists(pid), "stalled child pid {pid} must be killed and reaped when startup fails");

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

  let err = hub.connect("closed", "session-1").await.err().expect("connect must fail closed after shutdown");
  assert!(err.to_string().contains("shut down"), "unexpected error: {err}");
  assert!(!pid_file.exists(), "no child process may be spawned after AcpHub::shutdown");

  let _ = std::fs::remove_dir_all(&dir);
}

async fn wait_until(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
  let deadline = tokio::time::Instant::now() + timeout;
  while tokio::time::Instant::now() < deadline {
    if predicate() {
      return true;
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
  predicate()
}

#[tokio::test]
async fn eof_exit_triggers_respawn_on_next_connect() {
  let dir = temp_dir("eof-respawn");
  let pid_file = dir.join("eof.pid");
  let init_result = serde_json::to_string(&InitializeResponse::new(ProtocolVersion::V1)).expect("serialize InitializeResponse");
  let script = r#"
printf '%s\n' "$$" > "$PID_FILE.tmp" && mv "$PID_FILE.tmp" "$PID_FILE"
IFS= read -r line
id=$(printf '%s' "$line" | sed -nE 's/.*"id"[[:space:]]*:[[:space:]]*("[^"]*"|[0-9]+).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$INIT_RESULT"
while [ ! -f "$TRIGGER_DIR/exit.$$" ]; do
    sleep 0.02
done
exit 0
"#;
  let cfg: AcpProviderConfig = serde_json::from_value(json!({
      "command": ["/bin/sh", "-c", script],
      "process_mode": "shared",
      "environment": {
          "PID_FILE": pid_file.display().to_string(),
          "TRIGGER_DIR": dir.display().to_string(),
          "INIT_RESULT": init_result,
      },
      "timeout": {
          "startup": 5000,
          "request": 5000,
      }
  }))
  .expect("deserialize eof AcpProviderConfig");

  let mut configs = BTreeMap::new();
  configs.insert("eof-agent".to_owned(), cfg);

  let hub = AcpHub::new(dir.clone(), configs, None);
  let conn1 = hub.connect("eof-agent", "session-1").await.expect("connect first child");
  let pid1 = read_pid(&pid_file);
  assert!(pid_exists(pid1), "first child must be alive");
  assert!(conn1.is_alive(), "first connection must be alive");

  // Signal the first child to exit cleanly with status 0 (clean stdout EOF).
  std::fs::write(dir.join(format!("exit.{pid1}")), b"bye").expect("write exit trigger");

  assert!(wait_until(Duration::from_secs(5), || !conn1.is_alive()).await, "first connection must report dead after child clean EOF");

  let conn2 = hub.connect("eof-agent", "session-1").await.expect("hub must respawn child after clean EOF");
  let pid2 = read_pid(&pid_file);
  assert_ne!(pid2, pid1, "respawned child must have a new PID");
  assert!(pid_exists(pid2), "respawned child must be alive");
  assert!(conn2.is_alive(), "respawned connection must be alive");

  drop(conn1);
  drop(conn2);
  tokio::time::timeout(Duration::from_secs(5), hub.shutdown()).await.expect("shutdown after respawn");
  assert!(!pid_exists(pid2), "respawned child must be reaped");

  let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn drain_and_shutdown_waits_for_turn_lease_and_rejects_new_connect() {
  let dir = temp_dir("drain-lease");
  let pid_file = dir.join("shared.pid");
  let mut configs = BTreeMap::new();
  configs.insert("shared-agent".to_owned(), fake_agent_config(&pid_file, "shared"));

  let hub = AcpHub::new(dir.clone(), configs, None);
  let conn = hub.connect("shared-agent", "session-1").await.expect("connect shared-agent");
  let pid = read_pid(&pid_file);
  assert!(pid_exists(pid), "shared child must be running");

  let lease1: TurnLease = hub.acquire_turn_lease();
  let lease2: TurnLease = hub.acquire_turn_lease();
  assert_eq!(hub.active_turns(), 2);

  let drain_hub = hub.clone();
  let drain_task = tokio::spawn(async move {
    drain_hub.drain_and_shutdown().await;
  });

  // Wait until draining is observable via a rejected connect call.
  let mut rejected = false;
  let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
  while tokio::time::Instant::now() < deadline {
    match hub.connect("shared-agent", "session-2").await {
      Err(err) if err.to_string().contains("shut down") => {
        rejected = true;
        break;
      }
      Ok(_) => tokio::time::sleep(Duration::from_millis(10)).await,
      Err(other) => panic!("unexpected connect error during drain: {other}"),
    }
  }
  assert!(rejected, "connect must fail closed while hub is draining");
  assert!(!drain_task.is_finished(), "drain_and_shutdown must wait while TurnLease guards are active");
  assert!(pid_exists(pid), "child process must stay alive while TurnLease guards are held");
  assert!(conn.is_alive(), "existing connection must remain alive during drain");

  // Dropping one of two leases must still keep drain waiting.
  drop(lease1);
  assert_eq!(hub.active_turns(), 1);
  tokio::task::yield_now().await;
  assert!(!drain_task.is_finished(), "drain_and_shutdown must keep waiting while one TurnLease remains");
  assert!(pid_exists(pid));

  drop(lease2);
  assert_eq!(hub.active_turns(), 0);

  tokio::time::timeout(Duration::from_secs(5), drain_task)
    .await
    .expect("drain_and_shutdown must finish once lease drops")
    .expect("drain task must not panic");
  assert!(!pid_exists(pid), "child pid {pid} must be reaped after drain_and_shutdown completes");

  let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn release_all_session_processes_reaps_matching_per_session_children() {
  let dir = temp_dir("release-all-session");
  let pid_a1_file = dir.join("a1.pid");
  let pid_b1_file = dir.join("b1.pid");
  let pid_a2_file = dir.join("a2.pid");

  let mut configs = BTreeMap::new();
  configs.insert("agent-a".to_owned(), fake_agent_config(&pid_a1_file, "per_session"));
  configs.insert("agent-b".to_owned(), fake_agent_config(&pid_b1_file, "per_session"));
  // Separate provider for the unrelated session so each child writes its own pid file.
  configs.insert("agent-other".to_owned(), fake_agent_config(&pid_a2_file, "per_session"));

  let hub = AcpHub::new(dir.clone(), configs, None);
  let conn_a1 = hub.connect("agent-a", "sess-target").await.expect("connect agent-a sess-target");
  let conn_b1 = hub.connect("agent-b", "sess-target").await.expect("connect agent-b sess-target");
  let conn_other = hub.connect("agent-other", "sess-keep").await.expect("connect agent-other sess-keep");

  let pid_a1 = read_pid(&pid_a1_file);
  let pid_b1 = read_pid(&pid_b1_file);
  let pid_keep = read_pid(&pid_a2_file);
  assert!(pid_exists(pid_a1));
  assert!(pid_exists(pid_b1));
  assert!(pid_exists(pid_keep));

  drop(conn_a1);
  drop(conn_b1);
  hub.release_all_session_processes("sess-target");

  assert!(
    wait_until(Duration::from_secs(5), || { !pid_exists(pid_a1) && !pid_exists(pid_b1) }).await,
    "all per_session children for sess-target must be reaped"
  );
  assert!(pid_exists(pid_keep), "unrelated session child pid {pid_keep} must remain alive");
  assert!(conn_other.is_alive());

  drop(conn_other);
  tokio::time::timeout(Duration::from_secs(5), hub.shutdown()).await.expect("hub shutdown");
  assert!(!pid_exists(pid_keep));

  let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn concurrent_drain_and_shutdown_both_wait_until_child_is_reaped() {
  let dir = temp_dir("concurrent-shutdown");
  let pid_file = dir.join("shared.pid");
  let mut configs = BTreeMap::new();
  configs.insert("shared-agent".to_owned(), fake_agent_config(&pid_file, "shared"));

  let hub = AcpHub::new(dir.clone(), configs, None);
  let conn = hub.connect("shared-agent", "session-1").await.expect("connect shared-agent");
  let pid = read_pid(&pid_file);
  assert!(pid_exists(pid), "shared child must be running");

  let lease = hub.acquire_turn_lease();
  let drain_hub = hub.clone();
  let drain_task = tokio::spawn(async move {
    drain_hub.drain_and_shutdown().await;
  });

  // Wait until draining is active so `drain_and_shutdown` is parked on `turns_idle`.
  let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
  while tokio::time::Instant::now() < deadline {
    if hub.connect("shared-agent", "session-2").await.is_err() {
      break;
    }
    tokio::time::sleep(Duration::from_millis(10)).await;
  }

  drop(conn);
  // Drop the lease and concurrently race `hub.shutdown()` against `drain_and_shutdown()`.
  drop(lease);
  tokio::time::timeout(Duration::from_secs(5), hub.shutdown()).await.expect("concurrent shutdown must complete promptly");
  assert!(!pid_exists(pid), "child pid {pid} must already be reaped when concurrent shutdown() returns");

  tokio::time::timeout(Duration::from_secs(5), drain_task)
    .await
    .expect("drain_and_shutdown must complete promptly")
    .expect("drain task must not panic");
  assert!(!pid_exists(pid), "child pid {pid} must remain reaped after drain_and_shutdown() returns");

  let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn force_shutdown_does_not_block_on_active_turn_lease_in_drain() {
  let dir = temp_dir("force-shutdown-during-drain");
  let pid_file = dir.join("shared.pid");
  let mut configs = BTreeMap::new();
  configs.insert("shared-agent".to_owned(), fake_agent_config(&pid_file, "shared"));

  let hub = AcpHub::new(dir.clone(), configs, None);
  let conn = hub.connect("shared-agent", "session-1").await.expect("connect shared-agent");
  let pid = read_pid(&pid_file);
  assert!(pid_exists(pid), "shared child must be running");

  let lease = hub.acquire_turn_lease();
  let drain_hub = hub.clone();
  let drain_task = tokio::spawn(async move {
    drain_hub.drain_and_shutdown().await;
  });

  // Wait until `drain_and_shutdown` has entered draining state while lease is still held.
  let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
  while tokio::time::Instant::now() < deadline {
    if hub.connect("shared-agent", "session-2").await.is_err() {
      break;
    }
    tokio::time::sleep(Duration::from_millis(10)).await;
  }

  drop(conn);
  // Direct `shutdown()` must NOT block waiting for `lease` to drop.
  tokio::time::timeout(Duration::from_secs(5), hub.shutdown()).await.expect("force shutdown must not block on active TurnLease");
  assert!(!pid_exists(pid), "child pid {pid} must be reaped by force shutdown while lease is still held");

  drop(lease);
  tokio::time::timeout(Duration::from_secs(5), drain_task)
    .await
    .expect("drain_and_shutdown must finish once lease drops")
    .expect("drain task must not panic");

  let _ = std::fs::remove_dir_all(&dir);
}

fn fake_codex_config(
  pid_file: &Path,
  rpc_log: Option<&Path>,
  models_result: &Value,
  thread_start_result: Option<&Value>,
) -> AcpProviderConfig {
  let init_result = serde_json::to_string(&json!({
    "userAgent": "codex-fake/1.0",
    "codexHome": "/tmp",
    "platformFamily": "unix",
    "platformOs": "macos",
  }))
  .expect("serialize fake codex initialize result");
  let models_json = serde_json::to_string(models_result).expect("serialize fake codex model/list result");
  let thread_start_json =
    thread_start_result.map(|value| serde_json::to_string(value).expect("serialize fake codex thread/start result")).unwrap_or_default();
  let script = r#"
printf '%s\n' "$$" > "$PID_FILE.tmp" && mv "$PID_FILE.tmp" "$PID_FILE"
while IFS= read -r line; do
  if [ -n "${RPC_LOG:-}" ]; then
    printf '%s\n' "$line" >> "$RPC_LOG"
  fi
  method=$(printf '%s' "$line" | sed -nE 's/.*"method"[[:space:]]*:[[:space:]]*"([^"]+)".*/\1/p')
  id=$(printf '%s' "$line" | sed -nE 's/.*"id"[[:space:]]*:[[:space:]]*("[^"]*"|[0-9]+).*/\1/p')
  case "$method" in
    initialize)
      printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$INIT_RESULT"
      ;;
    initialized)
      ;;
    model/list)
      printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$MODELS_RESULT"
      ;;
    thread/start)
      printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$THREAD_START_RESULT"
      ;;
    thread/unsubscribe)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"status":"unsubscribed"}}\n' "$id"
      ;;
    *)
      if [ -n "$id" ]; then
        printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"Method not found"}}\n' "$id"
      fi
      ;;
  esac
done
"#;
  let mut env = serde_json::Map::new();
  env.insert("PID_FILE".to_owned(), json!(pid_file.display().to_string()));
  env.insert("INIT_RESULT".to_owned(), json!(init_result));
  env.insert("MODELS_RESULT".to_owned(), json!(models_json));
  if !thread_start_json.is_empty() {
    env.insert("THREAD_START_RESULT".to_owned(), json!(thread_start_json));
  }
  if let Some(log_path) = rpc_log {
    env.insert("RPC_LOG".to_owned(), json!(log_path.display().to_string()));
  }
  serde_json::from_value(json!({
      "command": ["/bin/sh", "-c", script],
      "process_mode": "shared",
      "environment": env,
      "timeout": {
          "startup": 5000,
          "request": 5000,
      }
  }))
  .expect("deserialize fake codex AcpProviderConfig")
}

#[tokio::test]
async fn codex_crash_marks_connection_dead_and_hub_respawns() {
  let dir = temp_dir("codex-crash-respawn");
  let pid_file = dir.join("codex.pid");
  let models_result = json!({
    "data": [
      {
        "id": "gpt-5-codex",
        "displayName": "GPT-5 Codex",
        "isDefault": true,
        "defaultReasoningEffort": "medium",
        "supportedReasoningEfforts": [
          { "reasoningEffort": "medium" }
        ]
      }
    ],
    "nextCursor": null
  });

  let mut configs = BTreeMap::new();
  configs.insert("codex".to_owned(), fake_codex_config(&pid_file, None, &models_result, None));
  let codex_providers = BTreeSet::from(["codex".to_owned()]);

  let hub = AcpHub::new_with_codex(dir.clone(), configs, codex_providers, None);
  let conn1 = hub.connect("codex", "sess-1").await.expect("connect first codex child");
  assert!(conn1.is_alive(), "first codex connection must be alive");
  let pid1 = read_pid(&pid_file);
  assert!(pid_exists(pid1), "first codex child pid {pid1} must be running");

  let kill_status = Command::new("kill")
    .args(["-9", &pid1.to_string()])
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .status()
    .expect("invoke kill -9 on codex child");
  assert!(kill_status.success(), "kill -9 on codex child pid {pid1} must succeed");

  assert!(wait_until(Duration::from_secs(5), || !conn1.is_alive()).await, "codex connection must report dead after child crash");

  let conn2 = hub.connect("codex", "sess-2").await.expect("hub must respawn codex child after crash");
  assert!(conn2.is_alive(), "respawned codex connection must be alive");
  let pid2 = read_pid(&pid_file);
  assert_ne!(pid2, pid1, "respawned codex child must have a new PID");
  assert!(pid_exists(pid2), "respawned codex child pid {pid2} must be running");

  drop(conn1);
  drop(conn2);
  tokio::time::timeout(Duration::from_secs(5), hub.shutdown()).await.expect("hub.shutdown must complete promptly after codex respawn");
  assert!(!pid_exists(pid2), "respawned codex child pid {pid2} must be reaped after shutdown");

  let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn codex_probe_provider_models_discovers_per_model_efforts_and_unsubscribes_thread() {
  let dir = temp_dir("codex-probe-models");
  let pid_file = dir.join("codex.pid");
  let rpc_log = dir.join("rpc.log");
  let models_result = json!({
    "data": [
      {
        "id": "gpt-5-codex",
        "displayName": "GPT-5 Codex",
        "isDefault": true,
        "defaultReasoningEffort": "low",
        "supportedReasoningEfforts": [
          { "reasoningEffort": "low" },
          { "reasoningEffort": "high" }
        ]
      },
      {
        "id": "o4-mini-codex",
        "displayName": "o4-mini Codex",
        "isDefault": false,
        "defaultReasoningEffort": "medium",
        "supportedReasoningEfforts": [
          { "reasoningEffort": "medium" }
        ]
      },
      {
        "id": "gpt-4.1-mini",
        "displayName": "GPT-4.1 Mini",
        "isDefault": false,
        "supportedReasoningEfforts": []
      }
    ],
    "nextCursor": null
  });
  let thread_start_result = json!({
    "thread": { "id": "thr-probe-1" },
    "model": "gpt-5-codex",
    "reasoningEffort": "low"
  });

  let mut configs = BTreeMap::new();
  configs.insert("codex".to_owned(), fake_codex_config(&pid_file, Some(&rpc_log), &models_result, Some(&thread_start_result)));
  let codex_providers = BTreeSet::from(["codex".to_owned()]);

  let hub = AcpHub::new_with_codex(dir.clone(), configs, codex_providers, None);
  let models = hub.probe_provider_models("codex").await.expect("probe codex models");

  assert_eq!(models.len(), 3, "expected all 3 models from model/list, got {models:?}");

  let by_id: BTreeMap<&str, (bool, Vec<&str>)> = models
    .iter()
    .map(|entry| {
      let levels: Vec<&str> = entry.supported_reasoning_levels.iter().map(|level| level.effort.as_str()).collect();
      (entry.id.as_str(), (entry.reasoning, levels))
    })
    .collect();
  assert_eq!(by_id.get("gpt-5-codex"), Some(&(true, vec!["low", "high"])), "default model must carry its own supported efforts");
  assert_eq!(by_id.get("o4-mini-codex"), Some(&(true, vec!["medium"])), "non-default reasoning model must carry its own supported efforts");
  assert_eq!(by_id.get("gpt-4.1-mini"), Some(&(false, Vec::new())), "non-reasoning model must have empty supported efforts");

  let discovered = hub.discovered_config("codex").expect("discovered config must be recorded for codex");
  assert!(discovered.per_model_reasoning_known, "per_model_reasoning_known must be true for codex discovery");

  let unsubscribed = wait_until(Duration::from_secs(5), || {
    let Ok(contents) = std::fs::read_to_string(&rpc_log) else {
      return false;
    };
    contents.lines().any(|line| {
      serde_json::from_str::<Value>(line).is_ok_and(|msg| {
        msg.get("method").and_then(Value::as_str) == Some("thread/unsubscribe")
          && msg.pointer("/params/threadId").and_then(Value::as_str) == Some("thr-probe-1")
      })
    })
  })
  .await;
  assert!(unsubscribed, "fake codex subprocess must receive thread/unsubscribe for thr-probe-1");

  let pid = read_pid(&pid_file);
  assert!(pid_exists(pid), "shared codex child pid {pid} should be running before shutdown");

  tokio::time::timeout(Duration::from_secs(5), hub.shutdown()).await.expect("hub.shutdown must complete promptly after codex probe");
  assert!(!pid_exists(pid), "codex child pid {pid} must be reaped after shutdown");

  let _ = std::fs::remove_dir_all(&dir);
}
