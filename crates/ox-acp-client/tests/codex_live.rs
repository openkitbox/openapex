//! Local Codex app-server smoke coverage.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use ox_acp_client::AcpHub;
use ox_llm::config::AcpProviderConfig;

#[tokio::test]
#[ignore = "requires the locally installed codex CLI"]
async fn codex_app_server_starts_thread_with_developer_instructions() {
  let config: AcpProviderConfig = serde_json::from_value(serde_json::json!({
      "command": ["codex", "app-server", "--stdio"],
      "timeout": { "startup": 30_000, "request": 30_000 },
      "environment": BTreeMap::<String, String>::new(),
  }))
  .expect("Codex provider config");
  let mut providers = BTreeMap::new();
  providers.insert("codex".to_owned(), config);
  let hub = AcpHub::new_with_codex(PathBuf::from("/tmp"), providers, ["codex".to_owned()].into_iter().collect(), None);
  let conn = hub.connect("codex", "codex-live-test").await.expect("Codex app-server connection");
  let setup = conn
    .new_session(PathBuf::from("/tmp"), Some("OX_CODEX_INJECTION_SMOKE".to_owned()), Vec::new(), Duration::from_secs(30))
    .await
    .expect("Codex thread/start");
  assert!(!setup.session_id.0.is_empty());
  assert!(setup.config_options.as_ref().is_some_and(|options| !options.is_empty()), "Codex model/list should produce an ACP model option");
  conn.close_session(setup.session_id.0.to_string(), Duration::from_secs(10)).await.expect("Codex session close");
  hub.shutdown().await;
}

#[tokio::test]
#[ignore = "requires the locally installed codex CLI and an authenticated model"]
async fn codex_app_server_prompt_streams_through_acp_adapter() {
  let config: AcpProviderConfig = serde_json::from_value(serde_json::json!({
      "command": ["codex", "app-server", "--stdio"],
      "timeout": { "startup": 30_000, "request": 120_000 },
  }))
  .expect("Codex provider config");
  let mut providers = BTreeMap::new();
  providers.insert("codex".to_owned(), config);
  let hub = AcpHub::new_with_codex(PathBuf::from("/tmp"), providers, ["codex".to_owned()].into_iter().collect(), None);
  let conn = hub.connect("codex", "codex-live-prompt").await.expect("Codex app-server connection");
  let setup = conn
    .new_session(
      PathBuf::from("/tmp"),
      Some("Reply with the exact token OX_CODEX_INJECTED when asked.".to_owned()),
      Vec::new(),
      Duration::from_secs(30),
    )
    .await
    .expect("Codex thread/start");
  let mut updates = conn.subscribe(setup.session_id.0.as_ref());
  let response = conn
    .prompt(
      setup.session_id.0.to_string(),
      vec![agent_client_protocol::v1::schema::ContentBlock::Text(agent_client_protocol::v1::schema::TextContent::new(
        "What exact token should you reply with?",
      ))],
    )
    .await
    .expect("Codex turn/start");
  assert_eq!(response.response.stop_reason, agent_client_protocol::v1::schema::StopReason::EndTurn);
  let mut text = String::new();
  while let Ok(Some(update)) = tokio::time::timeout(Duration::from_millis(100), updates.recv()).await {
    if let agent_client_protocol::v1::schema::SessionUpdate::AgentMessageChunk(chunk) = update
      && let agent_client_protocol::v1::schema::ContentBlock::Text(chunk) = chunk.content
    {
      text.push_str(&chunk.text);
    }
  }
  assert!(text.contains("OX_CODEX_INJECTED"), "Codex reply was {text:?}");
  hub.shutdown().await;
}
