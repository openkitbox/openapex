//! Authoritative session mutation entry points shared by `ox-tools` (`subagent`),
//! `ox-server` (HTTP/RPC/automation), and `ox-alma`.
//!
//! Single-producer boundary for:
//! - Agent and model selection ([`switch_agent`], [`switch_model`], [`normalize_model`])
//! - Child session creation ([`create_child_session`])

use std::fmt;

use ox_core::event_bus::EventBus;
use ox_db::Db;
use ox_schema::event::SessionEventData;
use ox_schema::id;
use ox_schema::permission::Rule;
use ox_schema::support::{LocationRef, ModelRef, SessionMetadata};

use crate::agent::Mode;

/// Normalize a model reference so an absent variant becomes `"default"`,
/// matching `session.get` rendering and keeping events, projections, and
/// `model-switched` transcript entries consistent.
#[must_use]
pub fn normalize_model(mut model: ModelRef) -> ModelRef {
    if model.variant.is_none() {
        model.variant = Some("default".to_owned());
    }
    model
}

/// Outcome of an agent or model switch request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchOutcome {
    /// A durable selection event was published.
    Changed,
    /// The persisted state already matched the request (no event published).
    Unchanged,
}

/// Typed failure for [`switch_agent`] and [`switch_model`].
#[derive(Debug)]
pub enum SwitchError {
    UnknownAgent(String),
    SessionNotFound(String),
    Other(anyhow::Error),
}

impl fmt::Display for SwitchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownAgent(agent) => write!(f, "Unknown agent `{agent}`"),
            Self::SessionNotFound(session_id) => write!(f, "Session not found: {session_id}"),
            Self::Other(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for SwitchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Other(error) => Some(error.as_ref()),
            Self::UnknownAgent(_) | Self::SessionNotFound(_) => None,
        }
    }
}

impl From<anyhow::Error> for SwitchError {
    fn from(error: anyhow::Error) -> Self {
        Self::Other(error)
    }
}

/// Switch a session's selected built-in agent.
///
/// Validates that `agent` is a registered built-in agent, checks the persisted
/// `session_v2` row, returns [`SwitchOutcome::Unchanged`] without publishing
/// when the agent already matches, and otherwise publishes
/// [`SessionEventData::SessionAgentSelected`].
pub async fn switch_agent(
    db: &Db,
    bus: &EventBus,
    session_id: &str,
    agent: &str,
) -> Result<SwitchOutcome, SwitchError> {
    if crate::agent::get(agent).is_none() {
        return Err(SwitchError::UnknownAgent(agent.to_owned()));
    }

    let current: Option<String> = {
        let conn = db.acquire().await?;
        let mut stmt = conn
            .prepare("SELECT agent FROM session_v2 WHERE id = ?1")
            .await
            .map_err(anyhow::Error::from)?;
        let Some(row) = ox_db::optional(&mut stmt, [session_id]).await? else {
            return Err(SwitchError::SessionNotFound(session_id.to_owned()));
        };
        row.get::<Option<String>>(0).map_err(anyhow::Error::from)?
    };

    if current.as_deref() == Some(agent) {
        return Ok(SwitchOutcome::Unchanged);
    }

    bus.publish(SessionEventData::SessionAgentSelected {
        session_id: session_id.to_owned(),
        agent: agent.to_owned(),
        previous: current,
    })
    .await?;

    Ok(SwitchOutcome::Changed)
}

/// Switch a session's selected model.
///
/// Normalizes both the requested model and the persisted model via
/// [`normalize_model`], returns [`SwitchOutcome::Unchanged`] without publishing
/// when provider, model id, and normalized variant already match, and otherwise
/// publishes [`SessionEventData::SessionModelSelected`].
pub async fn switch_model(
    db: &Db,
    bus: &EventBus,
    session_id: &str,
    model: ModelRef,
) -> Result<SwitchOutcome, SwitchError> {
    let raw_current: Option<String> = {
        let conn = db.acquire().await?;
        let mut stmt = conn
            .prepare("SELECT model FROM session_v2 WHERE id = ?1")
            .await
            .map_err(anyhow::Error::from)?;
        let Some(row) = ox_db::optional(&mut stmt, [session_id]).await? else {
            return Err(SwitchError::SessionNotFound(session_id.to_owned()));
        };
        row.get::<Option<String>>(0).map_err(anyhow::Error::from)?
    };

    let model = normalize_model(model);
    let previous = raw_current
        .as_deref()
        .and_then(|raw| serde_json::from_str::<ModelRef>(raw).ok())
        .map(normalize_model);

    if previous.as_ref() == Some(&model) {
        return Ok(SwitchOutcome::Unchanged);
    }

    bus.publish(SessionEventData::SessionModelSelected {
        session_id: session_id.to_owned(),
        model,
        previous,
    })
    .await?;

    Ok(SwitchOutcome::Changed)
}

/// Validation constraint applied to an explicit `agent` on [`ChildSessionSpec`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentConstraint {
    /// Any registered built-in agent (HTTP `session.create`).
    AnyBuiltIn,
    /// Only agents whose mode is [`Mode::Subagent`] (`subagent` tool, automations).
    SubagentOnly,
}

/// How a child session resolves its initial model.
#[derive(Debug, Clone, PartialEq)]
pub enum ChildModelPolicy {
    /// Use the explicit model as given (`None` leaves model unset).
    Explicit(Option<ModelRef>),
    /// Use the explicit model when provided, otherwise inherit the parent's model.
    ExplicitOrInheritParent(Option<ModelRef>),
}

/// How a child session resolves its initial metadata.
#[derive(Debug, Clone, PartialEq)]
pub enum ChildMetadataPolicy {
    /// Use explicit metadata when provided, otherwise inherit the parent's metadata.
    ExplicitOrInherit(Option<SessionMetadata>),
    /// Always initialize an empty host-owned metadata map (`{}`).
    HostDefault,
}

/// How a child session resolves its initial permission rules.
#[derive(Debug, Clone, PartialEq)]
pub enum ChildPermissionsPolicy {
    /// Use explicit permission rules when provided, otherwise inherit the parent's rules.
    ExplicitOrInherit(Option<Vec<Rule>>),
    /// Leave child permissions unset (`None`).
    None,
}

/// Specification for creating a child session under an existing parent session.
#[derive(Debug, Clone)]
pub struct ChildSessionSpec {
    pub parent_id: String,
    pub session_id: Option<String>,
    /// Optional `(project_id, subpath)` override when the caller already
    /// re-resolved the parent's directory against the project table.
    pub project_override: Option<(String, Option<String>)>,
    pub title: Option<String>,
    pub agent: Option<String>,
    pub agent_constraint: AgentConstraint,
    pub model_policy: ChildModelPolicy,
    pub metadata_policy: ChildMetadataPolicy,
    pub permissions_policy: ChildPermissionsPolicy,
    pub version: String,
}

/// Identity returned after [`create_child_session`] commits `SessionCreated`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildSessionCreated {
    pub session_id: String,
    pub project_id: String,
}

/// Typed failure for [`create_child_session`].
#[derive(Debug)]
pub enum CreateChildError {
    ParentNotFound(String),
    UnknownAgent(String),
    AgentNotSubagent(String),
    Other(anyhow::Error),
}

impl fmt::Display for CreateChildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ParentNotFound(parent_id) => write!(f, "Unknown parent session: {parent_id}"),
            Self::UnknownAgent(agent) => write!(f, "Unknown agent `{agent}`"),
            Self::AgentNotSubagent(agent) => {
                write!(f, "Agent `{agent}` cannot run as a subagent")
            }
            Self::Other(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for CreateChildError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Other(error) => Some(error.as_ref()),
            Self::ParentNotFound(_) | Self::UnknownAgent(_) | Self::AgentNotSubagent(_) => None,
        }
    }
}

impl From<anyhow::Error> for CreateChildError {
    fn from(error: anyhow::Error) -> Self {
        Self::Other(error)
    }
}

struct ParentRow {
    project_id: String,
    directory: String,
    workspace_id: Option<String>,
    path: Option<String>,
    model: Option<ModelRef>,
    metadata: Option<SessionMetadata>,
    permissions: Option<Vec<Rule>>,
}

async fn load_parent_row(db: &Db, parent_id: &str) -> anyhow::Result<Option<ParentRow>> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare(
            "SELECT project_id, directory, workspace_id, path, model, metadata, permission \
             FROM session_v2 WHERE id = ?1",
        )
        .await?;
    let Some(row) = ox_db::optional(&mut stmt, [parent_id]).await? else {
        return Ok(None);
    };
    let model = row
        .get::<Option<String>>(4)?
        .as_deref()
        .and_then(|raw| serde_json::from_str::<ModelRef>(raw).ok());
    let metadata = row
        .get::<Option<String>>(5)?
        .as_deref()
        .and_then(|raw| serde_json::from_str::<SessionMetadata>(raw).ok());
    let permissions = row
        .get::<Option<String>>(6)?
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Vec<Rule>>(raw).ok());
    Ok(Some(ParentRow {
        project_id: row.get::<String>(0)?,
        directory: row.get::<String>(1)?,
        workspace_id: row.get::<Option<String>>(2)?,
        path: row.get::<Option<String>>(3)?,
        model,
        metadata,
        permissions,
    }))
}

/// Create a child session under `spec.parent_id` via a single authoritative
/// `SessionEventData::SessionCreated` publication.
pub async fn create_child_session(
    db: &Db,
    bus: &EventBus,
    spec: ChildSessionSpec,
) -> Result<ChildSessionCreated, CreateChildError> {
    if let Some(agent_id) = spec.agent.as_deref() {
        let Some(record) = crate::agent::get(agent_id) else {
            return Err(CreateChildError::UnknownAgent(agent_id.to_owned()));
        };
        if spec.agent_constraint == AgentConstraint::SubagentOnly && record.mode != Mode::Subagent {
            return Err(CreateChildError::AgentNotSubagent(agent_id.to_owned()));
        }
    }

    let Some(parent) = load_parent_row(db, &spec.parent_id).await? else {
        return Err(CreateChildError::ParentNotFound(spec.parent_id));
    };

    let (project_id, subpath) = spec
        .project_override
        .unwrap_or((parent.project_id, parent.path));
    let session_id = spec.session_id.unwrap_or_else(|| id::id("ses"));
    let model = match spec.model_policy {
        ChildModelPolicy::Explicit(model) => model,
        ChildModelPolicy::ExplicitOrInheritParent(model) => model.or(parent.model),
    };
    let metadata = match spec.metadata_policy {
        ChildMetadataPolicy::ExplicitOrInherit(metadata) => metadata.or(parent.metadata),
        ChildMetadataPolicy::HostDefault => Some(SessionMetadata::default()),
    };
    let permissions = match spec.permissions_policy {
        ChildPermissionsPolicy::ExplicitOrInherit(permissions) => {
            permissions.or(parent.permissions)
        }
        ChildPermissionsPolicy::None => None,
    };

    bus.publish(SessionEventData::SessionCreated {
        session_id: session_id.clone(),
        project_id: project_id.clone(),
        location: LocationRef {
            directory: parent.directory,
            workspace_id: parent.workspace_id,
        },
        subpath,
        parent_id: Some(spec.parent_id),
        slug: ox_schema::slug::create(),
        title: spec.title,
        agent: spec.agent,
        model,
        metadata,
        permissions,
        version: spec.version,
    })
    .await?;

    Ok(ChildSessionCreated {
        session_id,
        project_id,
    })
}
