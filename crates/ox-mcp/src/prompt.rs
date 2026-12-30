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
