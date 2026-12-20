//! In-process automation host shared by the HTTP layer and the model tools.
//!
//! The host owns process-local grants and running markers, resolves the
//! caller's project/session, and delegates every create/update decision to the
//! pure planner and every mutation to the domain store.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::Result;
use ox_automation::action::{Authorizer, Grant, RunTicket};
use ox_automation::store::AutomationStore;
use ox_automation::types::{Action, Info, Status, Target, Trigger};
use ox_db::Db;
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

/// Persist a planned update with the store's status/run_count CAS.
pub(crate) async fn update_stored(
    db: &Db,
    current: &Info,
    fields: UpdateFields,
    default_zone: &str,
    now_ms: i64,
    parse_expires: impl FnOnce(&str, &str, i64) -> Result<i64>,
    interval: impl FnOnce(&str, &Action) -> Result<i64>,
) -> Result<Info> {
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
    let store = AutomationStore::new(db);
    if !store.save(&next, current).await? {
        return Err(HostError::invalid(format!(
            "automation {} changed during update",
            next.id
        )));
    }
    store
        .get(&next.id)
        .await?
        .ok_or_else(|| HostError::not_found(&next.id))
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
// Process-local grants and run markers
// ---------------------------------------------------------------------------

/// What the creating tool call approved for one automation. There is no
/// interactive approval during an unattended run, so an automation created in
/// another process (or before a restart) has no grants and fails closed.
#[derive(Default)]
struct Grants {
    shell: bool,
    execute: bool,
    tools: HashSet<String>,
    sessions: HashSet<String>,
    subagents: HashSet<String>,
}

#[derive(Default)]
pub(crate) struct GrantBook {
    grants: Mutex<HashMap<String, Grants>>,
}

impl GrantBook {
    pub(crate) fn forget(&self, id: &str) {
        self.grants
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(id);
    }
}

impl Authorizer for GrantBook {
    fn allows(&self, ticket: &RunTicket<'_>, grant: Grant<'_>) -> bool {
        let book = self
            .grants
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(grants) = book.get(ticket.id) else {
            return false;
        };
        match grant {
            Grant::Shell => grants.shell,
            Grant::Execute => grants.execute,
            Grant::Tool(name) => grants.execute && grants.tools.contains(name),
            Grant::Subagent(name) => grants.subagents.contains(name),
            Grant::Session(name) => grants.sessions.contains(name),
        }
    }
}

/// The set of automation ids currently executing in this process. An RAII
/// guard keeps the marker until execution settles.
#[derive(Default)]
pub(crate) struct RunningBook {
    running: Mutex<HashSet<String>>,
}

#[must_use = "dropping the guard releases the automation"]
pub(crate) struct RunningGuard {
    book: Arc<RunningBook>,
    id: String,
}

impl RunningBook {
    #[must_use]
    pub(crate) fn contains(&self, id: &str) -> bool {
        self.running
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(id)
    }

    #[must_use = "dropping the guard releases the automation"]
    pub(crate) fn try_begin(self: &Arc<Self>, id: &str) -> Option<RunningGuard> {
        let mut running = self
            .running
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !running.insert(id.to_owned()) {
            return None;
        }
        Some(RunningGuard {
            book: Arc::clone(self),
            id: id.to_owned(),
        })
    }
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.book
            .running
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.id);
    }
}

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
pub(crate) struct AutomationHost {
    db: Db,
    grants: Arc<GrantBook>,
    running: Arc<RunningBook>,
    live: Arc<OnceLock<Arc<Live>>>,
}

impl AutomationHost {
    #[must_use]
    pub(crate) fn new(
        db: Db,
        grants: Arc<GrantBook>,
        running: Arc<RunningBook>,
    ) -> (Arc<Self>, Arc<OnceLock<Arc<Live>>>) {
        let live = Arc::new(OnceLock::new());
        let host = Arc::new(Self {
            db,
            grants,
            running,
            live: Arc::clone(&live),
        });
        (host, live)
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
}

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
            validate_action_target(
                &self.db,
                &info.action,
                &info.project_id,
                true,
                ActionScope::Tool,
            )
            .await?;
            AutomationStore::new(&self.db).insert(&info).await?;
            // Permission to create a record is not approval for an unattended
            // action. This host receives no action-specific approval receipt.
            Ok(self.overlay(&info))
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
            let changed_definition = fields
                .trigger
                .as_ref()
                .is_some_and(|trigger| *trigger != current.trigger)
                || fields
                    .action
                    .as_ref()
                    .is_some_and(|action| *action != current.action);
            if current.session_id.as_deref() != Some(session_id)
                && (needs_approval || changed_definition)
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
            validate_action_target(
                &self.db,
                next_action,
                &current.project_id,
                current.session_id.is_some(),
                ActionScope::Tool,
            )
            .await?;
            let zone = self.default_zone();
            let info = update_stored(
                &self.db,
                &current,
                fields,
                &zone,
                now_millis(),
                automation_plan::parse_tool_expiry,
                automation_plan::tool_interval,
            )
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
            self.grants.forget(id);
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
