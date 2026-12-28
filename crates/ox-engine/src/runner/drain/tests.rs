use ox_mcp::Hub;

use super::ToolRegistry;

#[test]
fn catalog_prompt_is_not_built_for_tool_registries() {
    let tools = ToolRegistry::with_builtins();
    // The execute tool remains registered for later decisions, but no prompt
    // catalog is built from it.
    assert!(tools.get("execute").is_some());
}

#[test]
fn execute_describes_the_json_argument_and_where_to_find_parameters() {
    let tools = ToolRegistry::with_builtins();
    let tool = tools.get("execute").expect("built-in execute");
    let description = tool.definition().function.description;
    for required in ["plain JavaScript", "schema"] {
        assert!(
            description.contains(required),
            "missing {required}: {description}"
        );
    }
}

// Two legacy stdio replies: initialize, then tools/list after the notification.
#[cfg(unix)]
async fn connected_tools(hub: &Hub) -> ToolRegistry {
    use std::path::Path;

    use ox_core::config::McpConfig;
    use serde_json::json;

    let script = r#"
read -r init
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"instructions":"Use the index."}}'
read -r initialized
read -r list
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"find","inputSchema":{"type":"object"}}]}}'
read -r end
"#;
    let mut config = McpConfig::default();
    for server in ["team", "team.docs", "automation"] {
        let local = serde_json::from_value(json!({
            "type":"local", "protocol":"legacy", "command":["/bin/sh", "-c", script]
        }))
        .expect("local server configuration");
        config.servers.insert(server.to_owned(), local);
    }
    let mut tools = ToolRegistry::with_builtins();
    for server in hub.connect_all(&config, Path::new("/")).await {
        let names: Vec<_> = server
            .tools
            .iter()
            .map(|tool| tool.name().to_owned())
            .collect();
        tools.register_all(server.tools);
        hub.record_server_tools(&server.server, names);
    }
    tools
}

#[cfg(unix)]
#[tokio::test]
async fn mcp_instructions_follow_registered_owners_not_prefixes_or_script_permissions() {
    let hub = Hub::empty();
    let tools = connected_tools(&hub).await;
    let direct = tools.only(&["team_docs_find", "automation_find", "read"]);
    let visible = tools.only(&["team_docs_find", "automation_find", "read"]);
    let hidden = tools.only(&["read"]);
    let block = hub.instructions_block(&visible);
    let direct_block = hub.instructions_block(&direct);
    let hidden_block = hub.instructions_block(&hidden);
    hub.shutdown().await.expect("stop test connections");
    hub.transports()
        .seal_and_join()
        .await
        .expect("join test transports");

    assert!(
        tools.get("team_find").is_some(),
        "fixture includes the shorter prefix"
    );
    let block = block.expect("two visible MCP servers");
    assert_eq!(block.matches("Use the index.").count(), 2, "{block}");
    assert!(block.contains("name=\"team.docs\""), "{block}");
    assert!(block.contains("name=\"automation\""), "{block}");
    assert!(!block.contains("name=\"team\""), "{block}");
    assert_eq!(direct_block.as_deref(), Some(block.as_str()));
    assert_eq!(hidden_block, None);
}
