//! Bridge from inbound ACP `session/request_permission` callbacks to ox's
//! [`PermissionService`].
//!
//! Only invoked when an ACP provider is configured with
//! `permission_mode = "bridge"`; `auto_allow` (the default) and `deny` settle
//! inside `ox-acp-client` without touching this bridge.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use dashmap::DashMap;
use ox_acp_client::schema::{
    PermissionOptionKind, RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, ToolKind,
};
use ox_acp_client::{PermissionFuture, PermissionHandler, select_by_kind};
use ox_core::config::Config;
use ox_schema::permission::Rule;
use ox_tools::agent::Agent;
use tokio_util::sync::CancellationToken;

use crate::permission::gate::{ExternalAuthorizeParams, ExternalDecision};
use crate::permission::{PermissionService, SourceRef};

/// Active ACP turn metadata used to route an inbound permission callback to
/// the right ox session and cancellation token.
#[derive(Clone)]
pub(crate) struct ActiveAcpTurn {
    pub session_id: String,
    pub assistant_message_id: String,
    pub directory: PathBuf,
    pub config: Arc<Config>,
    pub agent: &'static Agent,
    pub unattended: Option<Vec<Rule>>,
    pub cancellation: CancellationToken,
}

/// RAII guard that removes an active turn registration on drop.
pub(crate) struct TurnRegistration {
    key: String,
    turns: Arc<DashMap<String, ActiveAcpTurn>>,
}

impl Drop for TurnRegistration {
    fn drop(&mut self) {
        self.turns.remove(&self.key);
    }
}

/// Shared permission bridge registered on `ox-acp-client::AcpHub`.
#[derive(Clone, Default)]
pub struct AcpPermissionBridge {
    service: Arc<OnceLock<Arc<PermissionService>>>,
    turns: Arc<DashMap<String, ActiveAcpTurn>>,
}

impl AcpPermissionBridge {
    /// Create an unbound bridge. Call [`Self::attach`] once the runner's
    /// [`PermissionService`] exists.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a bridge bound immediately to `service`.
    #[must_use]
    pub fn with_service(service: Arc<PermissionService>) -> Self {
        let cell = OnceLock::new();
        let _ = cell.set(service);
        Self {
            service: Arc::new(cell),
            turns: Arc::new(DashMap::new()),
        }
    }

    /// Bind `service` if not already bound.
    pub fn attach(&self, service: Arc<PermissionService>) {
        let _ = self.service.set(service);
    }

    /// Register `turn` under `remote_session_id` for the duration of one prompt.
    pub(crate) fn register(
        &self,
        remote_session_id: String,
        turn: ActiveAcpTurn,
    ) -> TurnRegistration {
        self.turns.insert(remote_session_id.clone(), turn);
        TurnRegistration {
            key: remote_session_id,
            turns: Arc::clone(&self.turns),
        }
    }
}

impl PermissionHandler for AcpPermissionBridge {
    fn handle<'a>(
        &'a self,
        provider: &'a str,
        request: RequestPermissionRequest,
    ) -> PermissionFuture<'a> {
        let bridge = self.clone();
        let provider = provider.to_owned();
        Box::pin(async move { bridge.evaluate(&provider, request).await })
    }
}

impl AcpPermissionBridge {
    async fn evaluate(
        &self,
        provider: &str,
        request: RequestPermissionRequest,
    ) -> RequestPermissionResponse {
        let Some(service) = self.service.get() else {
            tracing::warn!(provider, "ACP permission bridge is not attached; rejecting");
            return reject_response(&request);
        };
        let remote_id = request.session_id.0.as_ref();
        let Some(turn) = self.turns.get(remote_id).map(|entry| entry.value().clone()) else {
            tracing::warn!(
                provider,
                remote_session_id = remote_id,
                "ACP permission request arrived with no active ox turn; rejecting"
            );
            return reject_response(&request);
        };

        let tool_call = &request.tool_call;
        let action = map_tool_kind_action(tool_call.fields.kind);
        let tool_name = tool_call
            .fields
            .name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(action);
        let resources = extract_resources(&request);
        let raw_input = tool_call
            .fields
            .raw_input
            .as_ref()
            .map(serde_json::Value::to_string)
            .unwrap_or_else(|| tool_call.fields.title.clone().unwrap_or_default());

        let decision = service
            .authorize_external(ExternalAuthorizeParams {
                config: &turn.config,
                agent: turn.agent,
                session_id: &turn.session_id,
                directory: &turn.directory,
                tool: tool_name,
                action,
                resources: &resources,
                save: &resources,
                raw_input: &raw_input,
                source: Some(SourceRef {
                    message_id: turn.assistant_message_id.clone(),
                    call_id: tool_call.tool_call_id.0.to_string(),
                }),
                unattended: turn.unattended.as_deref(),
                cancellation: &turn.cancellation,
            })
            .await;

        match decision {
            ExternalDecision::AllowOnce => select_by_kind(
                &request,
                &[
                    PermissionOptionKind::AllowOnce,
                    PermissionOptionKind::AllowAlways,
                ],
            ),
            ExternalDecision::AllowAlways => select_by_kind(
                &request,
                &[
                    PermissionOptionKind::AllowAlways,
                    PermissionOptionKind::AllowOnce,
                ],
            ),
            ExternalDecision::Deny(_) => reject_response(&request),
            ExternalDecision::Cancelled => {
                RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled)
            }
        }
    }
}

fn reject_response(request: &RequestPermissionRequest) -> RequestPermissionResponse {
    select_by_kind(
        request,
        &[
            PermissionOptionKind::RejectOnce,
            PermissionOptionKind::RejectAlways,
        ],
    )
}

fn map_tool_kind_action(kind: Option<ToolKind>) -> &'static str {
    match kind {
        Some(ToolKind::Read | ToolKind::Search) => "read",
        Some(ToolKind::Edit | ToolKind::Delete | ToolKind::Move) => "edit",
        Some(ToolKind::Execute) => "shell",
        Some(ToolKind::Fetch) => "webfetch",
        _ => "acp",
    }
}

fn extract_resources(request: &RequestPermissionRequest) -> Vec<String> {
    let mut resources: Vec<String> = Vec::new();
    if let Some(locations) = &request.tool_call.fields.locations {
        for loc in locations {
            let path = loc.path.to_string_lossy().into_owned();
            if !path.is_empty() && !resources.contains(&path) {
                resources.push(path);
            }
        }
    }
    if resources.is_empty()
        && let Some(title) = request.tool_call.fields.title.as_deref()
        && !title.trim().is_empty()
    {
        resources.push(title.trim().to_owned());
    }
    if resources.is_empty() {
        resources.push("*".to_owned());
    }
    resources
}
