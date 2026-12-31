//! Synchronous runtime gate transitions driven by delivered inbox items.
//!
//! Single consumer of structured review metadata produced by `ox-tools`:
//! review completions never block the drain loop or open modal forms, and
//! never re-parse rendered text.

use serde_json::Value;

use ox_schema::inbox::Item;
use ox_tools::agent;
use ox_tools::agent::Mode;
use ox_tools::contract::ToolRegistry;
use ox_tools::review::ReviewReport;

use crate::runner::drain::DrainCtx;

/// Apply synchronous [`ScopeGate`](ox_tools::scope::ScopeGate) transitions for
/// one delivered non-control inbox item.
pub(crate) fn observe(ctx: &DrainCtx, item: &Item) {
    observe_with(&ctx.tools, &ctx.session_id, ctx.agent.mode, item);
}

fn observe_with(tools: &ToolRegistry, session_id: &str, mode: Mode, item: &Item) {
    match item {
        Item::User { .. } => {
            if mode == Mode::Primary {
                tools.reset_scope_gate(session_id);
            }
        }
        Item::Synthetic { payload, .. } => {
            let Some(metadata) = payload.metadata.as_ref() else {
                return;
            };
            if metadata.get("source").and_then(Value::as_str) != Some("subagent") {
                return;
            }
            if metadata.get("state").and_then(Value::as_str) != Some("completed") {
                return;
            }
            if !metadata
                .get("agent")
                .and_then(Value::as_str)
                .is_some_and(agent::is_review_agent)
            {
                return;
            }
            let Some(child_id) = metadata
                .get("childID")
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty())
            else {
                return;
            };
            let report = ReviewReport::from_metadata(metadata);
            tools.apply_review_outcome(session_id, child_id, report.as_ref());
        }
        Item::Compaction { .. } | Item::Move { .. } => {}
    }
}

#[cfg(test)]
mod tests;
