use ox_mcp::Hub;

use super::ToolRegistry;

#[test]
fn catalog_lists_only_scriptable_names_in_registry_order() {
    let mut tools = ToolRegistry::with_builtins();
    assert_eq!(Hub::empty().instructions_block(&tools), None);
    tools.register_todowrite();
    let mut visible = tools.only(&["read", "shell", "execute", "question", "todowrite", "grep"]);
    assert_eq!(
        super::code_mode_catalog(&visible).as_deref(),
        Some("- grep\n- read")
    );
    visible.remove("read");
    assert_eq!(
        super::code_mode_catalog(&visible).as_deref(),
        Some("- grep")
    );
    visible.remove("execute");
    assert_eq!(super::code_mode_catalog(&visible), None);
    assert_eq!(
        super::code_mode_catalog(&tools.only(&["execute", "shell"])),
        None
    );
}

#[test]
fn execute_describes_the_json_argument_and_where_to_find_parameters() {
    let tools = ToolRegistry::with_builtins();
    let tool = tools.get("execute").expect("built-in execute");
    let description = tool.definition().function.description;
    for required in [
        "JSON object",
        "`code`",
        "plain JavaScript",
        "schema",
        "Code Mode catalog",
    ] {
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
    let visible = tools.only(&["team_docs_find", "automation_find", "execute", "read"]);
    let direct = visible.without(&["execute"]);
    let hidden = tools.only(&["execute", "read"]);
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
    assert!(!block.contains("execute"), "{block}");
    assert_eq!(direct_block.as_deref(), Some(block.as_str()));
    assert_eq!(hidden_block, None);
    assert_eq!(super::code_mode_catalog(&direct), None);
    assert_eq!(
        super::code_mode_catalog(&visible).as_deref(),
        Some("- read\n- team_docs_find")
    );
    assert_eq!(super::code_mode_catalog(&hidden).as_deref(), Some("- read"));
}
