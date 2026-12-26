//! The tool permission gate adapter: one authorization call per tool execution.
//!
//! Pending requests, replies and saved approvals are owned by
//! [`crate::permission::PermissionService`], which is shared with the HTTP
//! layer. This adapter only carries the per-turn facts (config generation,
//! agent rules and the unattended marker) into that service.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use ox_core::config::Config;
use ox_schema::permission::Rule;
use ox_tools::contract::{ExecuteHost, NestedCallContext, ToolContext};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::permission::PermissionService;
use crate::permission::gate::AuthorizeParams;
pub use crate::permission::{Decision, SourceRef};

/// Everything one authorization needs, cloned out of the drain context so the
/// check runs inside the spawned tool task.
#[derive(Clone)]
pub(crate) struct Gate {
    pub service: Arc<PermissionService>,
    pub config: Arc<Config>,
    pub agent: &'static ox_tools::agent::Agent,
    /// `Some` only for an automation turn: no pending request is created.
    pub unattended: Option<Vec<Rule>>,
    pub source: Option<SourceRef>,
}

impl Gate {
    pub(crate) async fn authorize(
        &self,
        session_id: &str,
        directory: &Path,
        tool: &str,
        input: &Value,
        is_mcp: bool,
        cancellation: &CancellationToken,
    ) -> Decision {
        self.service
            .authorize(AuthorizeParams {
                config: &self.config,
                agent: self.agent,
                session_id,
                directory,
                tool,
                input,
                source: self.source.clone(),
                unattended: self.unattended.as_deref(),
                is_mcp,
                owner_session: Some(session_id),
                cancellation,
            })
            .await
    }
}

/// The engine half of the `execute` host. Every nested call takes the same
/// [`Gate::authorize`] path as a top-level call; the server composes progress
/// around this handle without owning any permission state.
pub(crate) struct NestedToolRunner {
    db: ox_db::Db,
    permissions: Arc<PermissionService>,
    live: Arc<super::Live>,
}

impl NestedToolRunner {
    pub(crate) fn new(
        db: ox_db::Db,
        permissions: Arc<PermissionService>,
        live: Arc<super::Live>,
    ) -> Self {
        Self {
            db,
            permissions,
            live,
        }
    }
}

impl ExecuteHost for NestedToolRunner {
    fn run_nested<'a>(
        &'a self,
        ctx: NestedCallContext<'a>,
        path: &'a str,
        input: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>> {
        Box::pin(async move {
            if ctx.cancellation.is_cancelled() {
                return Err("Tool execution interrupted".to_owned());
            }
            let input: Value = if input.trim().is_empty() {
                Value::Object(serde_json::Map::new())
            } else {
                serde_json::from_str(input)
                    .map_err(|error| format!("Nested tool input is not valid JSON: {error}"))?
            };
            let services = self.live.current();
            let agent = super::session_agent(&self.db, ctx.session_id).await;
            let registry = services.tools_for(agent);
            let Some(tool) = registry.get(path) else {
                return Err(format!("Tool is not available for this request: {path}"));
            };
            // The nested call is its own identity, so a permission ask and
            // any tool seeing `call_id` never confuse it with the parent.
            let call_id = loop {
                let candidate = ox_schema::id::id("call");
                if candidate != ctx.parent_call_id {
                    break candidate;
                }
            };
            let gate = Gate {
                service: Arc::clone(&self.permissions),
                config: Arc::clone(&services.config),
                agent,
                unattended: None,
                source: Some(SourceRef {
                    message_id: ctx.assistant_message_id.to_owned(),
                    call_id: call_id.clone(),
                }),
            };
            let is_mcp = services.mcp.has_tool(path);
            if let Decision::Deny(reason) = gate
                .authorize(
                    ctx.session_id,
                    ctx.directory,
                    path,
                    &input,
                    is_mcp,
                    &ctx.cancellation,
                )
                .await
            {
                return Err(reason);
            }
            if ctx.cancellation.is_cancelled() {
                return Err("Tool execution interrupted".to_owned());
            }
            let output = tool
                .execute(
                    ToolContext {
                        session_id: ctx.session_id.to_owned(),
                        directory: ctx.directory.to_path_buf(),
                        assistant_message_id: ctx.assistant_message_id.to_owned(),
                        call_id,
                        cancellation: ctx.cancellation,
                        registry,
                    },
                    input,
                )
                .await;
            match output.error {
                Some(error) => Err(error),
                None => Ok(tool_output_text(output.content)),
            }
        })
    }

    fn publish_progress(
        &self,
        _session_id: &str,
        _assistant_message_id: &str,
        _call_id: &str,
        _metadata: Value,
    ) {
        // The server's composing host owns progress; this adapter only
        // authorizes and executes.
    }
}

/// A tool output's model-facing text: strings verbatim, anything else as
/// compact JSON. Shared with the top-level tool task so nested and top-level
/// calls render content the same way.
pub(crate) fn tool_output_text(value: Value) -> String {
    match value {
        Value::String(text) => text,
        other => other.to_string(),
    }
}
