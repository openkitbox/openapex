//! In-process automation host shared by the HTTP layer and the model tools.
//!
//! The host owns running markers, resolves the caller's project/session, and
//! delegates every create/update decision to the pure planner and every
//! mutation to the domain store.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

use anyhow::Result;
use ox_automation::store::AutomationStore;
use ox_automation::types::{Action, Info, Status, Target, Trigger, UnattendedGrant};
use ox_db::Db;
use ox_engine::permission::{PermissionService, automation_resource, automation_resources};
use ox_engine::runner::Live;
use ox_schema::id::now_millis;
use ox_tools::automation::AutomationService;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::automation_plan::{self, Clearable, CreateFields, CreateScope, UpdateFields};

#[cfg(test)]
mod tests;

pub(crate) const DISABLED_MESSAGE: &str =
    "Automations are disabled. Set automations to true in config to enable them.";

/// Typed failures the HTTP edge maps to its wire error shapes.
#[derive(Debug)]
pub(crate) enum HostError {
    Invalid(String),
    Forbidden(String),
    Disabled,
    MissingSession(String),
    NotFound(String),
}

impl HostError {
    pub(crate) fn invalid(message: impl Into<String>) -> anyhow::Error {
        anyhow::Error::new(Self::Invalid(message.into()))
    }

    pub(crate) fn forbidden(message: impl Into<String>) -> anyhow::Error {
        anyhow::Error::new(Self::Forbidden(message.into()))
    }

    pub(crate) fn disabled() -> anyhow::Error {
        anyhow::Error::new(Self::Disabled)
    }

    pub(crate) fn missing_session(session_id: &str) -> anyhow::Error {
        anyhow::Error::new(Self::MissingSession(session_id.to_owned()))
    }

    pub(crate) fn not_found(id: &str) -> anyhow::Error {
        anyhow::Error::new(Self::NotFound(id.to_owned()))
    }
}

impl fmt::Display for HostError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) | Self::Forbidden(message) => formatter.write_str(message),
            Self::Disabled => formatter.write_str(DISABLED_MESSAGE),
            Self::MissingSession(session_id) => {
                write!(formatter, "Session not found: {session_id}")
            }
            Self::NotFound(id) => write!(formatter, "Automation not found: {id}"),
        }
    }
}

impl std::error::Error for HostError {}

/// The session's project and directory, used to scope automation ownership.
pub(crate) struct SessionScope {
    pub(crate) project_id: String,
    pub(crate) directory: String,
}

/// Resolve a session only when it exists; missing sessions fail closed.
pub(crate) async fn session_scope(db: &Db, session_id: &str) -> Result<Option<SessionScope>> {
    let conn = db.acquire().await?;
    let mut statement = conn
        .prepare("SELECT project_id, directory FROM session_v2 WHERE id = ?1")
        .await?;
    let row = ox_db::optional(&mut statement, (session_id,)).await?;
    Ok(match row {
        Some(row) => Some(SessionScope {
            project_id: row.get(0)?,
            directory: row.get(1)?,
        }),
        None => None,
    })
}

/// Whether HTTP or a model-tool invocation is asking for action approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActionScope {
    Http,
    Tool,
}

fn action_kind(action: &Action) -> &'static str {
    match action {
        Action::Prompt { .. } => "prompt",
        Action::Code { .. } => "code",
        Action::Shell { .. } => "shell",
    }
}

/// Validate where a prompt goes and which action types the caller may create
/// or change. HTTP has no interactive listener, so it cannot approve
/// unattended code/shell actions; local tools carry the session's approval.
pub(crate) async fn validate_action_target(
    db: &Db,
    action: &Action,
    project_id: &str,
    has_owner: bool,
    scope: ActionScope,
) -> Result<()> {
    match action {
        Action::Prompt { to, .. } => match to {
            Some(Target::Session { session }) => {
                let Some(target) = session_scope(db, session).await? else {
                    return Err(HostError::missing_session(session));
                };
                if target.project_id != project_id {
                    return Err(HostError::invalid(format!(
                        "Session {session} is in another project"
                    )));
                }
                Ok(())
            }
            Some(Target::Subagent { .. }) | None if !has_owner => Err(HostError::invalid(
                "A prompt action needs `to` when there is no session",
            )),
            Some(Target::Subagent { .. }) | None => Ok(()),
        },
        Action::Code { .. } | Action::Shell { .. } if !has_owner => Err(HostError::invalid(
            format!("A {} action needs a session", action_kind(action)),
        )),
        Action::Code { .. } | Action::Shell { .. } if scope == ActionScope::Http => {
            Err(HostError::forbidden(format!(
                "Unattended {} actions need an interactive permission grant",
                action_kind(action)
            )))
        }
        Action::Code { .. } | Action::Shell { .. } => Ok(()),
    }
}

/// Validate an existing automation's owning session before an update.
pub(crate) async fn validate_owner_session(db: &Db, info: &Info) -> Result<()> {
    let Some(owner) = info.session_id.as_deref() else {
        return Ok(());
    };
    let Some(scope) = session_scope(db, owner).await? else {
        return Err(HostError::missing_session(owner));
    };
    if scope.project_id != info.project_id {
        return Err(HostError::invalid(format!(
            "Session {owner} is in another project"
        )));
    }
    Ok(())
}

pub(crate) struct UpdateRequest<'a> {
    pub db: &'a Db,
    pub current: &'a Info,
    pub fields: UpdateFields,
    pub default_zone: &'a str,
    pub now_ms: i64,
    pub parse_expires: fn(&str, &str, i64) -> Result<i64>,
    pub interval: fn(&str, &Action) -> Result<i64>,
    pub grant: Option<&'a UnattendedGrant>,
}

/// Persist a planned update with the store's status/run_count CAS.
pub(crate) async fn update_stored(request: UpdateRequest<'_>) -> Result<Info> {
    let UpdateRequest {
        db,
        current,
        fields,
        default_zone,
        now_ms,
        parse_expires,
        interval,
        grant,
    } = request;
    validate_owner_session(db, current).await?;
    let next = automation_plan::apply_update(
        current,
        fields,
        default_zone,
        now_ms,
        parse_expires,
        interval,
    )
    .map_err(|error| HostError::invalid(error.to_string()))?;
    let mut next = next;
    next.grant = grant.cloned();
    let store = AutomationStore::new(db);
    if !store
        .save_with_grant(&next, current, next.grant.as_ref())
        .await?
    {
        return Err(HostError::invalid(format!(
            "automation {} changed during update",
            next.id
        )));
    }
    let stored = store
        .get(&next.id)
        .await?
        .ok_or_else(|| HostError::not_found(&next.id))?;
    Ok(stored)
}

/// Guarded status change shared by HTTP pause/resume and the tool host.
pub(crate) async fn change_status(db: &Db, info: &Info, status: Status) -> Result<Option<Info>> {
    let store = AutomationStore::new(db);
    if !store
        .set_status(&info.id, status, now_millis(), info.run_count)
        .await?
    {
        return Ok(None);
    }
    store.get(&info.id).await
}

// ---------------------------------------------------------------------------
// Run markers
// ---------------------------------------------------------------------------

pub(crate) use ox_automation::running::RunningBook;

// ---------------------------------------------------------------------------
// Tool host
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolCreateInput {
    name: String,
    trigger: Trigger,
    action: Action,
    #[serde(default)]
    expires: Option<String>,
    #[serde(default, deserialize_with = "automation_plan::deserialize_clearable")]
    timeout: Option<Clearable>,
    #[serde(default)]
    state: Option<Value>,
}

/// Host half of the automation tools. The caller's session determines the
/// project; a row from another project is never returned or changed.
type LiveCell = Arc<OnceLock<Arc<Live>>>;
type PermissionCell = Arc<OnceLock<Arc<PermissionService>>>;

pub(crate) struct AutomationHost {
    db: Db,
    running: Arc<RunningBook>,
    live: LiveCell,
    permissions: PermissionCell,
}

impl AutomationHost {
    #[must_use]
    pub(crate) fn new(db: Db, running: Arc<RunningBook>) -> (Arc<Self>, LiveCell, PermissionCell) {
        let live = Arc::new(OnceLock::new());
        let permissions = Arc::new(OnceLock::new());
        let host = Arc::new(Self {
            db,
            running,
            live: Arc::clone(&live),
            permissions: Arc::clone(&permissions),
        });
        (host, live, permissions)
    }

    fn enabled(&self) -> bool {
        self.live
            .get()
            .is_some_and(|live| live.current().config.automations)
    }

    fn ensure_enabled(&self) -> Result<()> {
        if self.enabled() {
            Ok(())
        } else {
            Err(HostError::disabled())
        }
    }

    fn default_zone(&self) -> String {
        self.live
            .get()
            .and_then(|live| live.current().config.timezone.clone())
            .unwrap_or_else(|| "UTC".to_owned())
    }

    async fn session_project(&self, session_id: &str) -> Result<SessionScope> {
        session_scope(&self.db, session_id)
            .await?
            .ok_or_else(|| HostError::missing_session(session_id))
    }

    async fn scoped_info(&self, session_id: &str, id: &str) -> Result<Option<Info>> {
        let scope = self.session_project(session_id).await?;
        let Some(info) = AutomationStore::new(&self.db).get(id).await? else {
            return Ok(None);
        };
        Ok((info.project_id == scope.project_id).then_some(info))
    }

    fn overlay(&self, info: &Info) -> Value {
        crate::api::info_to_value_running(info, &self.running)
    }

    fn permission_service(&self) -> Result<&PermissionService> {
        self.permissions
            .get()
            .map(Arc::as_ref)
            .ok_or_else(|| HostError::forbidden("Permission service is unavailable"))
    }

    async fn require_saved_allow(
        &self,
        project_id: &str,
        operation: &str,
        action: &Action,
        owner_session: &str,
    ) -> Result<()> {
        require_saved_allow(
            self.permission_service()?,
            project_id,
            operation,
            action,
            owner_session,
        )
        .await
    }

    /// Persist a new unattended definition and its authorization receipt as one
    /// host-owned operation shared by the tool and HTTP create paths.
    pub(crate) async fn persist_created(&self, info: &Info, owner_session: &str) -> Result<Info> {
        self.require_saved_allow(&info.project_id, "create", &info.action, owner_session)
            .await?;
        let owner_agent = session_agent(&self.db, owner_session).await?;
        let grant = grant_for_action(info, owner_session, &owner_agent)?;
        let store = AutomationStore::new(&self.db);
        store.insert_with_grant(info, Some(&grant)).await?;
        store
            .get(&info.id)
            .await?
            .ok_or_else(|| HostError::not_found(&info.id))
    }
}

pub(crate) async fn require_saved_allow(
    permission_service: &PermissionService,
    project_id: &str,
    operation: &str,
    action: &Action,
    owner_session: &str,
) -> Result<()> {
    let (kind, target) = match action {
        Action::Shell { .. } => ("shell", None::<&str>),
        Action::Code { .. } => ("code", None::<&str>),
        Action::Prompt {
            to: Some(Target::Session { session }),
            ..
        } => ("prompt", Some(session.as_str())),
        Action::Prompt {
            to: Some(Target::Subagent { subagent }),
            ..
        } => ("prompt", Some(subagent.as_str())),
        Action::Prompt { to: None, .. } => {
            return Err(HostError::invalid("prompt action has no resolved target"));
        }
    };
    let target = target.or(Some(owner_session));
    let resources = match action {
        Action::Code { code, .. } => automation_resources(operation, kind, target, Some(code))
            .map_err(|error| HostError::invalid(error.to_string()))?,
        _ => vec![automation_resource(operation, kind, target)],
    };
    for resource in resources {
        if !permission_service
            .has_saved_allow(project_id, &format!("automation_{operation}"), &resource)
            .await?
        {
            return Err(HostError::forbidden(format!(
                "Permission receipt required for automation {operation} {kind}: {resource}"
            )));
        }
    }
    Ok(())
}

pub(crate) async fn session_agent(db: &Db, session_id: &str) -> Result<String> {
    let conn = db.acquire().await?;
    let mut statement = conn
        .prepare("SELECT agent FROM session_v2 WHERE id = ?1")
        .await?;
    let row = ox_db::optional(&mut statement, [session_id])
        .await?
        .ok_or_else(|| HostError::missing_session(session_id))?;
    let agent: Option<String> = row.get(0)?;
    Ok(agent.unwrap_or_else(|| ox_tools::agent::DEFAULT_AGENT.to_owned()))
}

pub(crate) fn grant_for_action(
    info: &Info,
    owner_session: &str,
    owner_agent: &str,
) -> Result<UnattendedGrant> {
    let mut grant = UnattendedGrant {
        version: UnattendedGrant::VERSION,
        owner_session: owner_session.to_owned(),
        owner_agent: owner_agent.to_owned(),
        shell: false,
        execute: false,
        tools: Vec::new(),
        sessions: Vec::new(),
        subagents: Vec::new(),
    };
    match &info.action {
        Action::Shell { .. } => grant.shell = true,
        Action::Code { code, .. } => {
            grant.execute = true;
            let scanned = ox_codemode::scan::scan(code)
                .map_err(|error| HostError::invalid(format!("code rejected by scan: {error}")))?;
            grant.tools.extend(scanned.tools);
        }
        Action::Prompt {
            to: Some(Target::Session { session }),
            ..
        } => grant.sessions.push(session.clone()),
        Action::Prompt {
            to: Some(Target::Subagent { subagent }),
            ..
        } => grant.subagents.push(subagent.clone()),
        Action::Prompt { to: None, .. } => {
            return Err(HostError::invalid("prompt action has no resolved target"));
        }
    }
    grant.validate(owner_session, owner_agent)?;
    Ok(grant)
}

/// Persisted grant owner identity is the effective agent used by the session,
/// so child sessions cannot later be reinterpreted as primary agents.
impl AutomationService for AutomationHost {
    fn create<'a>(
        &'a self,
        session_id: &'a str,
        input: &'a Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>> {
        Box::pin(async move {
            self.ensure_enabled()?;
            let input: ToolCreateInput = serde_json::from_value(input.clone())
                .map_err(|error| HostError::invalid(error.to_string()))?;
            let scope = self.session_project(session_id).await?;
            let zone = input
                .trigger
                .tz()
                .map(str::to_owned)
                .unwrap_or_else(|| self.default_zone());
            let fields = CreateFields {
                name: input.name,
                trigger: input.trigger,
                action: input.action,
                expires: input.expires,
                timeout: input.timeout.map(Clearable::timeout_change),
                state: input.state,
            };
            let now = now_millis();
            let info = automation_plan::create_info(
                fields,
                CreateScope {
                    project_id: &scope.project_id,
                    session_id: Some(session_id),
                    directory: &scope.directory,
                    zone: &zone,
                    now_ms: now,
                },
                automation_plan::parse_tool_expiry,
                automation_plan::tool_interval,
            )
            .map_err(|error| HostError::invalid(error.to_string()))?;
            if matches!(info.trigger, Trigger::Event { .. }) {
                return Err(HostError::invalid(
                    "Create an event automation from a tool call in a local session",
                ));
            }
            validate_action_target(
                &self.db,
                &info.action,
                &info.project_id,
                true,
                ActionScope::Tool,
            )
            .await?;
            let stored = self.persist_created(&info, session_id).await?;
            Ok(self.overlay(&stored))
        })
    }

    fn update<'a>(
        &'a self,
        session_id: &'a str,
        input: &'a Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>> {
        Box::pin(async move {
            self.ensure_enabled()?;
            let Some(object) = input.as_object() else {
                return Err(HostError::invalid("Invalid request body"));
            };
            let Some(id) = object
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty())
            else {
                return Err(HostError::invalid("automation id is required"));
            };
            let mut changes = input.clone();
            if let Some(object) = changes.as_object_mut() {
                object.remove("id");
            }
            let mut fields: UpdateFields = serde_json::from_value(changes)
                .map_err(|error| HostError::invalid(error.to_string()))?;
            let scope = self.session_project(session_id).await?;
            let current = AutomationStore::new(&self.db)
                .get(id)
                .await?
                .filter(|info| info.project_id == scope.project_id)
                .ok_or_else(|| HostError::not_found(id))?;
            fields.action = fields
                .action
                .map(|action| action.with_default_target(current.session_id.as_deref()));
            let next_trigger = fields.trigger.as_ref().unwrap_or(&current.trigger);
            let next_action = fields.action.as_ref().unwrap_or(&current.action);
            let needs_approval = matches!(next_trigger, Trigger::Event { .. })
                || !matches!(
                    next_action,
                    Action::Prompt {
                        to: None | Some(Target::Session { .. }),
                        ..
                    }
                );
            let trigger_changed = fields
                .trigger
                .as_ref()
                .is_some_and(|trigger| *trigger != current.trigger);
            let action_changed = fields
                .action
                .as_ref()
                .is_some_and(|action| *action != current.action);
            if current.session_id.as_deref() != Some(session_id)
                && (needs_approval || trigger_changed || action_changed)
            {
                let message = match current.session_id.as_deref() {
                    Some(owner) => format!(
                        "Update this automation from its owning session ({owner}) to approve the action or trigger"
                    ),
                    None => "Update this automation from its owning session to approve the action or trigger"
                        .to_owned(),
                };
                return Err(HostError::invalid(message));
            }
            if matches!(next_trigger, Trigger::Event { .. })
                && !matches!(current.trigger, Trigger::Event { .. })
            {
                return Err(HostError::invalid(
                    "Create or update an event automation from a tool call in a local session",
                ));
            }
            validate_action_target(
                &self.db,
                next_action,
                &current.project_id,
                current.session_id.is_some(),
                ActionScope::Tool,
            )
            .await?;
            let zone = self.default_zone();
            let owner_session = current.session_id.as_deref().unwrap_or(session_id);
            let owner_agent = session_agent(&self.db, owner_session).await?;
            if action_changed {
                self.require_saved_allow(&current.project_id, "update", next_action, owner_session)
                    .await?;
            }
            let next_grant = if action_changed {
                Some(grant_for_action(
                    &Info {
                        action: next_action.clone(),
                        ..current.clone()
                    },
                    owner_session,
                    owner_agent.as_str(),
                )?)
            } else {
                current.grant.clone()
            };
            let info = update_stored(UpdateRequest {
                db: &self.db,
                current: &current,
                fields,
                default_zone: &zone,
                now_ms: now_millis(),
                parse_expires: automation_plan::parse_tool_expiry,
                interval: automation_plan::tool_interval,
                grant: next_grant.as_ref(),
            })
            .await?;
            Ok(self.overlay(&info))
        })
    }

    fn list<'a>(
        &'a self,
        session_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>> {
        Box::pin(async move {
            self.ensure_enabled()?;
            let scope = self.session_project(session_id).await?;
            let rows = AutomationStore::new(&self.db)
                .list(&scope.project_id)
                .await?;
            let items: Vec<Value> = rows.iter().map(|info| self.overlay(info)).collect();
            Ok(json!({
                "now": now_millis(),
                "automations": items,
            }))
        })
    }

    fn pause<'a>(
        &'a self,
        session_id: &'a str,
        id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>> {
        let status = Status::Paused;
        Box::pin(async move { self.set_status(session_id, id, status).await })
    }

    fn resume<'a>(
        &'a self,
        session_id: &'a str,
        id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>> {
        let status = Status::Active;
        Box::pin(async move { self.set_status(session_id, id, status).await })
    }

    fn delete<'a>(
        &'a self,
        session_id: &'a str,
        id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>> {
        Box::pin(async move {
            self.ensure_enabled()?;
            if self.scoped_info(session_id, id).await?.is_none() {
                return Err(HostError::invalid(format!(
                    "automation {id} does not exist in this project"
                )));
            }
            if !AutomationStore::new(&self.db).delete(id).await? {
                return Err(HostError::invalid(format!(
                    "automation {id} could not be removed"
                )));
            }
            Ok(json!({ "id": id, "removed": true }))
        })
    }
}

impl AutomationHost {
    async fn set_status(&self, session_id: &str, id: &str, status: Status) -> Result<Value> {
        self.ensure_enabled()?;
        let info = self.scoped_info(session_id, id).await?.ok_or_else(|| {
            HostError::invalid(format!("automation {id} does not exist in this project"))
        })?;
        let updated = change_status(&self.db, &info, status)
            .await?
            .ok_or_else(|| {
                HostError::invalid(format!(
                    "automation {id} is done, changed or no longer exists"
                ))
            })?;
        Ok(self.overlay(&updated))
    }
}
