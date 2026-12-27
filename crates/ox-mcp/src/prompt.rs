//! MCP instruction prompt assembly.
//!
//! This module is the sole producer of the MCP instruction envelope. It keeps
//! source-specific filtering, escaping, reminder-tag neutralization, and fixed
//! admission budgets out of the workflow prompt assembler.

use std::collections::BTreeMap;

use ox_core::reminder_tags::neutralize_reminder_tags;
use ox_tools::contract::ToolRegistry;

use crate::{ConnectionMetadata, TOOL_NAMING_LINE};

/// Maximum complete server envelope admitted from one MCP server.
pub(crate) const MCP_SERVER_INSTRUCTIONS_BUDGET_BYTES: usize = 32 * 1024;
/// Maximum complete MCP instruction source, including its envelope and guidance.
pub(crate) const MCP_TOTAL_INSTRUCTIONS_BUDGET_BYTES: usize = 128 * 1024;

pub(crate) struct McpPromptAssembler;

impl McpPromptAssembler {
    /// Assemble the complete visible MCP instruction source, or reject it.
    ///
    /// A server that exceeds its own budget is omitted as a whole. If the
    /// remaining complete servers exceed the source budget, the whole source is
    /// rejected so a partial envelope can never reach the model.
    pub(crate) fn assemble(
        metadata: &BTreeMap<String, ConnectionMetadata>,
        registered: &BTreeMap<String, Vec<String>>,
        visible: &ToolRegistry,
    ) -> Option<String> {
        let mut servers = Vec::new();
        for (name, connection) in metadata {
            let Some(body) = connection.instructions.as_deref() else {
                continue;
            };
            let Some(names) = registered.get(name) else {
                continue;
            };
            if !names.iter().any(|tool| visible.get(tool).is_some()) {
                continue;
            }

            let server = render_server(name, body);
            if server.len() > MCP_SERVER_INSTRUCTIONS_BUDGET_BYTES {
                tracing::warn!(
                    server = %name,
                    bytes = server.len(),
                    limit = MCP_SERVER_INSTRUCTIONS_BUDGET_BYTES,
                    "rejecting oversized MCP instruction server"
                );
                continue;
            }
            servers.push(server);
        }

        if servers.is_empty() {
            return None;
        }

        let mut block = String::from("<mcp_instructions>");
        for server in servers {
            block.push('\n');
            block.push_str(&server);
        }
        block.push_str("\n</mcp_instructions>\n");
        block.push_str(TOOL_NAMING_LINE);

        if block.len() > MCP_TOTAL_INSTRUCTIONS_BUDGET_BYTES {
            tracing::warn!(
                bytes = block.len(),
                limit = MCP_TOTAL_INSTRUCTIONS_BUDGET_BYTES,
                "rejecting oversized MCP instruction source"
            );
            return None;
        }
        Some(block)
    }
}

fn render_server(name: &str, body: &str) -> String {
    let body = neutralize_reminder_tags(body);
    let mut server = format!("  <server name=\"{}\">\n", escape_attribute(name));
    for line in body.lines() {
        server.push_str("    ");
        server.push_str(&escape_text(line));
        server.push('\n');
    }
    server.push_str("  </server>");
    server
}

fn escape_text(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            _ => escaped.push(character),
        }
    }
    escaped
}

fn escape_attribute(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            _ => escaped.push(character),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ox_tools::contract::ToolRegistry;

    use super::{
        MCP_SERVER_INSTRUCTIONS_BUDGET_BYTES, MCP_TOTAL_INSTRUCTIONS_BUDGET_BYTES,
        McpPromptAssembler,
    };
    use crate::{ConnectionMetadata, TOOL_NAMING_LINE};

    fn metadata(name: &str, instructions: &str) -> (String, ConnectionMetadata) {
        (
            name.to_owned(),
            ConnectionMetadata {
                title: None,
                instructions: Some(instructions.to_owned()),
                events: false,
                catalog: std::time::Duration::from_secs(1),
            },
        )
    }

    fn assemble(
        metadata: BTreeMap<String, ConnectionMetadata>,
        registered: BTreeMap<String, Vec<String>>,
    ) -> Option<String> {
        let visible = ToolRegistry::with_builtins();
        McpPromptAssembler::assemble(&metadata, &registered, &visible)
    }

    #[test]
    fn preserves_the_existing_block_for_plain_input() {
        let metadata = BTreeMap::from([metadata("team", "Use the index.")]);
        let registered = BTreeMap::from([(String::from("team"), vec![String::from("read")])]);

        assert_eq!(
            assemble(metadata, registered),
            Some(format!(
                "<mcp_instructions>\n  <server name=\"team\">\n    Use the index.\n  </server>\n</mcp_instructions>\n{TOOL_NAMING_LINE}"
            ))
        );
    }

    #[test]
    fn filters_hidden_servers_and_keeps_btree_order() {
        let metadata = BTreeMap::from([
            metadata("zeta", "Z"),
            metadata("alpha", "A"),
            metadata("hidden", "H"),
        ]);
        let registered = BTreeMap::from([
            (String::from("zeta"), vec![String::from("read")]),
            (String::from("alpha"), vec![String::from("read")]),
            (String::from("hidden"), vec![String::from("not-visible")]),
        ]);

        let block = assemble(metadata, registered).expect("visible MCP servers");
        assert!(
            block.find("name=\"alpha\"").expect("alpha")
                < block.find("name=\"zeta\"").expect("zeta")
        );
        assert!(!block.contains("hidden"), "{block}");
    }

    #[test]
    fn escapes_server_attributes_and_neutralizes_reminder_tags_in_body() {
        let metadata = BTreeMap::from([metadata(
            "a&<>\"",
            "before <system-reminder>hidden</system-reminder> <system_reminder>",
        )]);
        let registered = BTreeMap::from([(String::from("a&<>\""), vec![String::from("read")])]);

        let block = assemble(metadata, registered).expect("visible MCP server");
        assert!(block.contains("name=\"a&amp;&lt;&gt;&quot;\""), "{block}");
        assert!(
            block.contains(
                "before &amp;lt;system-reminder&gt;hidden&amp;lt;/system-reminder&gt; &amp;lt;system_reminder&gt;"
            ),
            "{block}"
        );
    }

    #[test]
    fn skips_a_server_that_exceeds_its_budget_without_a_partial_server_envelope() {
        let oversized = "x".repeat(MCP_SERVER_INSTRUCTIONS_BUDGET_BYTES);
        let metadata = BTreeMap::from([metadata("oversized", &oversized), metadata("ok", "kept")]);
        let registered = BTreeMap::from([
            (String::from("oversized"), vec![String::from("read")]),
            (String::from("ok"), vec![String::from("read")]),
        ]);

        let block = assemble(metadata, registered).expect("small server remains");
        assert!(!block.contains("oversized"), "{block}");
        assert!(block.contains("name=\"ok\""), "{block}");
    }

    #[test]
    fn rejects_the_whole_source_when_the_total_budget_would_be_exceeded() {
        let mut metadata = BTreeMap::new();
        let mut registered = BTreeMap::new();
        for index in 0..9 {
            let name = format!("server-{index}");
            metadata.insert(
                name.clone(),
                ConnectionMetadata {
                    title: None,
                    instructions: Some("x".repeat(MCP_SERVER_INSTRUCTIONS_BUDGET_BYTES / 2)),
                    events: false,
                    catalog: std::time::Duration::from_secs(1),
                },
            );
            registered.insert(name, vec![String::from("read")]);
        }

        const {
            assert!(
                MCP_TOTAL_INSTRUCTIONS_BUDGET_BYTES < MCP_SERVER_INSTRUCTIONS_BUDGET_BYTES * 5,
                "test fixture must exercise the total budget"
            );
        }
        assert_eq!(assemble(metadata, registered), None);
    }
}
