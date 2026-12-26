//! Automation HTTP endpoints (`experimental.automation.*`).
//!
//! The caller's requested directory is the project scope and is echoed in
//! every envelope. A host that never sees an interactive permission prompt
//! must reject shell/code and event watches rather than granting them by
//! default; those are created through the tools in a local session.

use std::fmt;
use std::path::Path;

use anyhow::Result;
use ox_automation::store::AutomationStore;
use ox_automation::types::{Action, Info, Status, TimeoutChange, Trigger};
use ox_schema::id;
use salvo::http::StatusCode;
use salvo::prelude::*;
use serde::Deserialize;
use serde_json::{Value, json};

use super::compat::{directory_of, envelope};
use super::state;
use crate::automation_host::{
    ActionScope, HostError, RunningBook, change_status, session_scope, update_stored,
    validate_action_target,
};
use crate::automation_plan::{self, CreateFields, CreateScope, UpdateFields};
use crate::project::resolve_project;

#[cfg(test)]
mod tests;

/// Mount the eight upstream automation routes under `/api/experimental`.
pub(crate) fn mount(api: Router) -> Router {
    api.push(
        Router::with_path("experimental/automation")
            .get(list)
            .post(create)
            .push(
                Router::with_path("{id}")
                    .get(get)
                    .patch(update)
                    .delete(delete)
                    .push(Router::with_path("pause").post(pause))
                    .push(Router::with_path("resume").post(resume))
                    .push(Router::with_path("run").post(run)),
            ),
    )
}

/// Adapted from `packages/core/src/plugin/command/automation.txt` (4d5965762)
/// for direct tool calls and distinct listing and change responses.
pub(crate) const AUTOMATION_COMMAND_PROMPT: &str = "Manage this project's automations.\n\n\
Request: $ARGUMENTS\n\n\
Call the automation tools directly. For an empty request or a listing, call `automation_list` only. \
Show each automation's name, trigger, status and next run if known. Say if the list is empty.\n\n\
To make changes, use `automation_create`, `automation_update`, `automation_pause`, `automation_resume` or `automation_delete`. \
Find IDs with `automation_list`. Report what changed and the next run, if any, in one line.";

/// Public snapshot in upstream wire spelling. The domain type spells the
/// expiry `expiresAt`; upstream's `Automation.Info` exposes it as `expires`.
#[must_use]
pub fn info_to_value(info: &Info) -> Value {
    let mut value = serde_json::to_value(info).unwrap_or_else(|_| json!({}));
    if let Some(map) = value.as_object_mut()
        && let Some(expires) = map.remove("expiresAt")
    {
        map.insert("expires".to_owned(), expires);
    }
    value
}

/// Overlay the process-local running marker; false is omitted on the wire.
pub(crate) fn info_to_value_running(info: &Info, running: &RunningBook) -> Value {
    let mut value = info_to_value(info);
    if running.contains(&info.id)
        && let Some(map) = value.as_object_mut()
    {
        map.insert("running".to_owned(), Value::Bool(true));
    }
    value
}

/// The tool host port reports the same disabled shape as HTTP.
#[must_use]
pub fn disabled_error() -> Value {
    json!({
        "_tag": "ForbiddenError",
        "message": crate::automation_host::DISABLED_MESSAGE,
    })
}

fn enabled(app: &crate::api::AppState) -> bool {
    app.services().config.automations
}

fn api_error(res: &mut Response, status: StatusCode, tag: &str, message: &str) {
    res.status_code(status);
    res.render(Json(json!({ "_tag": tag, "message": message })));
}

fn disabled(res: &mut Response) {
    res.status_code(StatusCode::FORBIDDEN);
    res.render(Json(disabled_error()));
}

fn invalid(res: &mut Response, message: &str) {
    api_error(res, StatusCode::BAD_REQUEST, "InvalidRequestError", message);
}

fn invalid_automation(res: &mut Response, message: &str) {
    res.status_code(StatusCode::BAD_REQUEST);
    res.render(Json(json!({
        "_tag": "InvalidRequestError",
        "message": message,
        "kind": "automation",
    })));
}

fn forbidden(res: &mut Response, message: &str) {
    api_error(res, StatusCode::FORBIDDEN, "ForbiddenError", message);
}

fn not_found(res: &mut Response, id: &str) {
    res.status_code(StatusCode::NOT_FOUND);
    res.render(Json(json!({
        "_tag": "AutomationNotFoundError",
        "automationID": id,
        "message": format!("Automation not found: {id}"),
    })));
}

fn internal(res: &mut Response, error: &anyhow::Error) {
    api_error(
        res,
        StatusCode::INTERNAL_SERVER_ERROR,
        "InternalServerError",
        &error.to_string(),
    );
}

/// Typed failure returned by public automation operations.
#[derive(Debug)]
pub enum AutomationOpError {
    /// Automations are disabled in server configuration.
    Disabled,
    /// No automation with this id exists (or it cannot transition).
    NotFound(String),
    /// The requested operation is invalid for the automation's current state.
    Invalid(String),
    /// The operation is forbidden in this scope.
    Forbidden(String),
    /// A session referenced by the automation does not exist.
    MissingSession(String),
    /// Any unexpected database or runtime failure.
    Other(anyhow::Error),
}

impl fmt::Display for AutomationOpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disabled => f.write_str(crate::automation_host::DISABLED_MESSAGE),
            Self::NotFound(id) => write!(f, "Automation not found: {id}"),
            Self::Invalid(message) | Self::Forbidden(message) => f.write_str(message),
            Self::MissingSession(session_id) => write!(f, "Session not found: {session_id}"),
            Self::Other(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for AutomationOpError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Other(error) => Some(error.as_ref()),
            Self::Disabled
            | Self::NotFound(_)
            | Self::Invalid(_)
            | Self::Forbidden(_)
            | Self::MissingSession(_) => None,
        }
    }
}

impl From<anyhow::Error> for AutomationOpError {
    fn from(error: anyhow::Error) -> Self {
        match error.downcast::<HostError>() {
            Ok(HostError::Disabled) => Self::Disabled,
            Ok(HostError::NotFound(id)) => Self::NotFound(id),
            Ok(HostError::Invalid(message)) => Self::Invalid(message),
            Ok(HostError::Forbidden(message)) => Self::Forbidden(message),
            Ok(HostError::MissingSession(session_id)) => Self::MissingSession(session_id),
            Err(other) => Self::Other(other),
        }
    }
}

/// Return whether the automation `id` is currently running in this process.
#[must_use]
pub fn is_automation_running(app: &crate::api::AppState, id: &str) -> bool {
    app.automation_running.contains(id)
}

/// Pause or resume an automation through the single guarded status transition path.
pub async fn set_automation_status(
    app: &crate::api::AppState,
    id: &str,
    status: Status,
) -> std::result::Result<Info, AutomationOpError> {
    if !enabled(app) {
        return Err(AutomationOpError::Disabled);
    }
    let Some(info) = AutomationStore::new(&app.db).get(id).await? else {
        return Err(AutomationOpError::NotFound(id.to_owned()));
    };
    change_status(&app.db, &info, status)
        .await?
        .ok_or_else(|| AutomationOpError::NotFound(id.to_owned()))
}

/// Run an active timer automation immediately through the authoritative manual-run path.
pub async fn run_automation_now(
    app: &crate::api::AppState,
    id: &str,
) -> std::result::Result<Info, AutomationOpError> {
    if !enabled(app) {
        return Err(AutomationOpError::Disabled);
    }
    let Some(info) = AutomationStore::new(&app.db).get(id).await? else {
        return Err(AutomationOpError::NotFound(id.to_owned()));
    };
    crate::automation_wiring::run_now(app, &info.project_id, id)
        .await
        .map_err(AutomationOpError::from)
}

/// Delete an automation and forget its process-local action grants.
pub async fn delete_automation(
    app: &crate::api::AppState,
    id: &str,
) -> std::result::Result<(), AutomationOpError> {
    if !enabled(app) {
        return Err(AutomationOpError::Disabled);
    }
    if AutomationStore::new(&app.db).delete(id).await? {
        Ok(())
    } else {
        Err(AutomationOpError::NotFound(id.to_owned()))
    }
}

fn map_op_error(res: &mut Response, error: AutomationOpError) {
    match error {
        AutomationOpError::Disabled => disabled(res),
        AutomationOpError::NotFound(id) => not_found(res, &id),
        AutomationOpError::Invalid(message) => invalid_automation(res, &message),
        AutomationOpError::Forbidden(message) => forbidden(res, &message),
        AutomationOpError::MissingSession(session_id) => {
            crate::api::session::session_not_found(res, &session_id);
        }
        AutomationOpError::Other(error) => internal(res, &error),
    }
}

fn map_host_error(res: &mut Response, error: &anyhow::Error) {
    match error.downcast_ref::<HostError>() {
        Some(HostError::Invalid(message)) => invalid_automation(res, message),
        Some(HostError::Forbidden(message)) => forbidden(res, message),
        Some(HostError::Disabled) => disabled(res),
        Some(HostError::MissingSession(session_id)) => {
            crate::api::session::session_not_found(res, session_id);
        }
        Some(HostError::NotFound(id)) => not_found(res, id),
        None => internal(res, error),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    name: String,
    trigger: Trigger,
    action: Action,
    #[serde(default)]
    expires: Option<String>,
    #[serde(default)]
    timeout: Option<String>,
    #[serde(default)]
    state: Option<Value>,
    #[serde(default)]
    directory: Option<String>,
    #[serde(default, rename = "sessionID")]
    session_id: Option<String>,
}

#[handler] // operation_id: experimental.automation.create
pub(crate) async fn create(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(app) = state(depot, res) else { return };
    if !enabled(app) {
        disabled(res);
        return;
    }
    let Ok(body) = req.parse_json::<CreateBody>().await else {
        invalid(res, "Invalid request body");
        return;
    };
    let directory = match body.directory.as_deref() {
        Some(directory) => directory.to_owned(),
        None => directory_of(req),
    };
    if !Path::new(&directory).is_absolute() {
        invalid_automation(
            res,
            &format!("Directory must be an absolute path: {directory}"),
        );
        return;
    }
    let project = match resolve_project(&app.db, Path::new(&directory)).await {
        Ok(project) => project,
        Err(_) => {
            invalid_automation(res, &format!("Directory does not exist: {directory}"));
            return;
        }
    };
    let owner = match body.session_id.as_deref() {
        Some(session_id) => match session_scope(&app.db, session_id).await {
            Ok(Some(scope)) if scope.project_id == project.id => Some(session_id.to_owned()),
            Ok(Some(_)) => {
                invalid_automation(res, &format!("Session {session_id} is in another project"));
                return;
            }
            Ok(None) => {
                crate::api::session::session_not_found(res, session_id);
                return;
            }
            Err(error) => {
                internal(res, &error);
                return;
            }
        },
        None => None,
    };
    if matches!(body.trigger, Trigger::Event { .. }) {
        invalid_automation(
            res,
            "Create an event automation from a tool call in a local session",
        );
        return;
    }
    let zone = body
        .trigger
        .tz()
        .map(str::to_owned)
        .or_else(|| app.services().config.timezone.clone())
        .unwrap_or_else(|| "UTC".to_owned());
    let fields = CreateFields {
        name: body.name,
        trigger: body.trigger,
        action: body.action,
        expires: body.expires,
        timeout: body.timeout.map(TimeoutChange::Set),
        state: body.state,
    };
    let now = id::now_millis();
    let info = match automation_plan::create_info(
        fields,
        CreateScope {
            project_id: &project.id,
            session_id: owner.as_deref(),
            directory: &directory,
            zone: &zone,
            now_ms: now,
        },
        automation_plan::parse_http_time,
        automation_plan::http_interval,
    ) {
        Ok(info) => info,
        Err(error) => {
            invalid_automation(res, &error.to_string());
            return;
        }
    };
    if let Err(error) = validate_action_target(
        &app.db,
        &info.action,
        &project.id,
        info.session_id.is_some(),
        ActionScope::Http,
    )
    .await
    {
        map_host_error(res, &error);
        return;
    }
    if !matches!(info.action, Action::Prompt { .. }) {
        invalid_automation(res, "HTTP automation creation only supports prompt actions");
        return;
    }
    let Some(owner_session) = info.session_id.as_deref() else {
        invalid_automation(
            res,
            "A prompt action needs a session for HTTP automation creation",
        );
        return;
    };
    let stored = match app
        .automation_host
        .persist_created(&info, owner_session)
        .await
    {
        Ok(stored) => stored,
        Err(error) => {
            map_host_error(res, &error);
            return;
        }
    };
    res.render(Json(envelope(
        &directory,
        info_to_value_running(&stored, &app.automation_running),
    )));
}

#[handler] // operation_id: experimental.automation.list
pub(crate) async fn list(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(app) = state(depot, res) else { return };
    if !enabled(app) {
        disabled(res);
        return;
    }
    let directory = directory_of(req);
    if !Path::new(&directory).is_absolute() {
        invalid_automation(
            res,
            &format!("Directory must be an absolute path: {directory}"),
        );
        return;
    }
    let project = match resolve_project(&app.db, Path::new(&directory)).await {
        Ok(project) => project,
        Err(_) => {
            invalid_automation(res, &format!("Directory does not exist: {directory}"));
            return;
        }
    };
    let items = match AutomationStore::new(&app.db).list(&project.id).await {
        Ok(items) => items,
        Err(error) => {
            internal(res, &error);
            return;
        }
    };
    let data: Vec<Value> = items
        .iter()
        .map(|info| info_to_value_running(info, &app.automation_running))
        .collect();
    res.render(Json(envelope(&directory, Value::Array(data))));
}

#[handler] // operation_id: experimental.automation.update
pub(crate) async fn update(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(app) = state(depot, res) else { return };
    if !enabled(app) {
        disabled(res);
        return;
    }
    let directory = directory_of(req);
    let Some(id) = req.param::<String>("id") else {
        invalid(res, "Missing automation id");
        return;
    };
    let Ok(mut fields) = req.parse_json::<UpdateFields>().await else {
        invalid(res, "Invalid request body");
        return;
    };
    let current = match scoped_info(app, &id, &directory).await {
        Ok(Some(info)) => info,
        Ok(None) => {
            not_found(res, &id);
            return;
        }
        Err(error) => {
            map_host_error(res, &error);
            return;
        }
    };
    fields.action = fields
        .action
        .map(|action| action.with_default_target(current.session_id.as_deref()));
    if matches!(fields.trigger, Some(Trigger::Event { .. }))
        && !matches!(current.trigger, Trigger::Event { .. })
    {
        invalid_automation(
            res,
            "Create or update an event automation from a tool call in a local session",
        );
        return;
    }
    let action_changed = fields
        .action
        .as_ref()
        .is_some_and(|action| *action != current.action);
    let action = fields.action.as_ref().unwrap_or(&current.action);
    if action_changed {
        invalid_automation(
            res,
            "HTTP automation updates cannot change the unattended action",
        );
        return;
    }
    let must_validate_target = matches!(action, Action::Prompt { .. });
    if must_validate_target
        && let Err(error) = validate_action_target(
            &app.db,
            action,
            &current.project_id,
            current.session_id.is_some(),
            ActionScope::Http,
        )
        .await
    {
        map_host_error(res, &error);
        return;
    }
    let zone = app
        .services()
        .config
        .timezone
        .clone()
        .unwrap_or_else(|| "UTC".to_owned());
    match update_stored(crate::automation_host::UpdateRequest {
        db: &app.db,
        current: &current,
        fields,
        default_zone: &zone,
        now_ms: id::now_millis(),
        parse_expires: automation_plan::parse_http_time,
        interval: automation_plan::http_interval,
        grant: current.grant.as_ref(),
    })
    .await
    {
        Ok(info) => res.render(Json(envelope(
            &directory,
            info_to_value_running(&info, &app.automation_running),
        ))),
        Err(error) => map_host_error(res, &error),
    }
}

/// Load an id only when it belongs to the requested directory's project.
async fn scoped_info(
    app: &crate::api::AppState,
    id: &str,
    directory: &str,
) -> Result<Option<Info>> {
    if !Path::new(directory).is_absolute() {
        return Err(HostError::invalid(format!(
            "Directory must be an absolute path: {directory}"
        )));
    }
    let store = AutomationStore::new(&app.db);
    let Some(info) = store.get(id).await? else {
        return Ok(None);
    };
    let project = resolve_project(&app.db, Path::new(directory))
        .await
        .map_err(|_| HostError::invalid(format!("Directory does not exist: {directory}")))?;
    if info.project_id != project.id {
        return Ok(None);
    }
    Ok(Some(info))
}

#[handler] // operation_id: experimental.automation.get
pub(crate) async fn get(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(app) = state(depot, res) else { return };
    if !enabled(app) {
        disabled(res);
        return;
    }
    let directory = directory_of(req);
    let Some(id) = req.param::<String>("id") else {
        invalid(res, "Missing automation id");
        return;
    };
    match scoped_info(app, &id, &directory).await {
        Ok(Some(info)) => res.render(Json(envelope(
            &directory,
            info_to_value_running(&info, &app.automation_running),
        ))),
        Ok(None) => not_found(res, &id),
        Err(error) => map_host_error(res, &error),
    }
}

async fn set_status(req: &mut Request, depot: &mut Depot, res: &mut Response, status: Status) {
    let Some(app) = state(depot, res) else { return };
    if !enabled(app) {
        disabled(res);
        return;
    }
    let directory = directory_of(req);
    let Some(id) = req.param::<String>("id") else {
        invalid(res, "Missing automation id");
        return;
    };
    match scoped_info(app, &id, &directory).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            not_found(res, &id);
            return;
        }
        Err(error) => {
            map_host_error(res, &error);
            return;
        }
    }
    match set_automation_status(app, &id, status).await {
        Ok(updated) => res.render(Json(envelope(
            &directory,
            info_to_value_running(&updated, &app.automation_running),
        ))),
        Err(error) => map_op_error(res, error),
    }
}

#[handler] // operation_id: experimental.automation.pause
pub(crate) async fn pause(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    set_status(req, depot, res, Status::Paused).await;
}

#[handler] // operation_id: experimental.automation.resume
pub(crate) async fn resume(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    set_status(req, depot, res, Status::Active).await;
}

#[handler] // operation_id: experimental.automation.run
pub(crate) async fn run(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(app) = state(depot, res) else { return };
    if !enabled(app) {
        disabled(res);
        return;
    }
    let directory = directory_of(req);
    let Some(id) = req.param::<String>("id") else {
        invalid(res, "Missing automation id");
        return;
    };
    match scoped_info(app, &id, &directory).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            not_found(res, &id);
            return;
        }
        Err(error) => {
            map_host_error(res, &error);
            return;
        }
    }
    match run_automation_now(app, &id).await {
        Ok(info) => res.render(Json(envelope(
            &directory,
            info_to_value_running(&info, &app.automation_running),
        ))),
        Err(error) => map_op_error(res, error),
    }
}

#[handler] // operation_id: experimental.automation.delete
pub(crate) async fn delete(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(app) = state(depot, res) else { return };
    if !enabled(app) {
        disabled(res);
        return;
    }
    let directory = directory_of(req);
    let Some(id) = req.param::<String>("id") else {
        invalid(res, "Missing automation id");
        return;
    };
    match scoped_info(app, &id, &directory).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            not_found(res, &id);
            return;
        }
        Err(error) => {
            map_host_error(res, &error);
            return;
        }
    }
    match delete_automation(app, &id).await {
        Ok(()) => {
            res.status_code(StatusCode::NO_CONTENT);
        }
        Err(error) => map_op_error(res, error),
    }
}
