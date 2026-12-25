//! Alma cron job endpoints (`/api/cron`, `/api/cron/jobs/*`) backed strictly by
//! `ox_automation::store::AutomationStore` and `ox_server::api::automation`.

use salvo::http::StatusCode;
use salvo::prelude::*;
use serde::Serialize;
use serde_json::{Map, Value, json};

use ox_automation::store::AutomationStore;
use ox_automation::types::{Action, Info, Status, Trigger};
use ox_server::api::automation::{
    AutomationOpError, delete_automation, is_automation_running, run_automation_now,
    set_automation_status,
};

use super::{render_error, state};
use crate::types::iso_from_millis;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CronJobRecord {
    id: String,
    name: String,
    schedule_type: &'static str,
    schedule: String,
    execution_mode: &'static str,
    payload: Value,
    enabled: bool,
    created_at: String,
    updated_at: String,
    last_run_at: Option<String>,
    last_run_result: Option<String>,
    run_count: u64,
    next_run_at: Option<String>,
    running: bool,
}

#[must_use]
fn parse_timeout_seconds(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(secs);
    }
    if let Some(val) = trimmed
        .strip_suffix("ms")
        .and_then(|s| s.parse::<u64>().ok())
    {
        return Some(val / 1000);
    }
    if let Some(val) = trimmed
        .strip_suffix('s')
        .and_then(|s| s.parse::<u64>().ok())
    {
        return Some(val);
    }
    if let Some(val) = trimmed
        .strip_suffix('m')
        .and_then(|s| s.parse::<u64>().ok())
    {
        return Some(val * 60);
    }
    if let Some(val) = trimmed
        .strip_suffix('h')
        .and_then(|s| s.parse::<u64>().ok())
    {
        return Some(val * 3600);
    }
    None
}

#[must_use]
fn cron_job_from_info(info: &Info, running: bool) -> CronJobRecord {
    let (schedule_type, schedule) = match &info.trigger {
        Trigger::At { at, .. } => {
            let formatted = at
                .trim()
                .parse::<i64>()
                .map_or_else(|_| at.clone(), iso_from_millis);
            ("at", formatted)
        }
        Trigger::Every { every, .. } => ("every", every.clone()),
        Trigger::Cron { cron, .. } => ("cron", cron.clone()),
        Trigger::Event { .. } => (
            "event",
            serde_json::to_string(&info.trigger).unwrap_or_default(),
        ),
    };

    let execution_mode = if info.session_id.is_some() {
        "main"
    } else {
        "isolated"
    };

    let mut payload = Map::new();
    match &info.action {
        Action::Prompt { prompt, .. } => {
            payload.insert("agentTurn".to_owned(), json!(prompt));
        }
        Action::Shell { command } => {
            payload.insert("systemEvent".to_owned(), json!(command));
        }
        Action::Code { code, .. } => {
            payload.insert("systemEvent".to_owned(), json!(code));
        }
    }
    if let Some(session_id) = &info.session_id {
        payload.insert("threadId".to_owned(), json!(session_id));
    }
    if !info.tz.is_empty() {
        payload.insert("timezone".to_owned(), json!(info.tz));
    }
    if let Some(timeout_secs) = info.timeout.as_deref().and_then(parse_timeout_seconds) {
        payload.insert("timeoutSeconds".to_owned(), json!(timeout_secs));
    }

    let last_run_result = info
        .last_output
        .clone()
        .or_else(|| info.last_outcome.map(|outcome| outcome.as_str().to_owned()));

    CronJobRecord {
        id: info.id.clone(),
        name: info.name.clone(),
        schedule_type,
        schedule,
        execution_mode,
        payload: Value::Object(payload),
        enabled: info.status == Status::Active,
        created_at: iso_from_millis(info.time.created),
        updated_at: iso_from_millis(info.time.updated),
        last_run_at: info.last_run_at.map(iso_from_millis),
        last_run_result,
        run_count: info.run_count,
        next_run_at: info.next_due_at.map(iso_from_millis),
        running,
    }
}

fn render_automation_error(res: &mut Response, error: AutomationOpError) {
    match error {
        AutomationOpError::Disabled | AutomationOpError::Forbidden(_) => {
            render_error(res, StatusCode::FORBIDDEN, error.to_string());
        }
        AutomationOpError::NotFound(_) | AutomationOpError::MissingSession(_) => {
            render_error(res, StatusCode::NOT_FOUND, error.to_string());
        }
        AutomationOpError::Invalid(ref message)
            if message.to_ascii_lowercase().contains("already running") =>
        {
            render_error(res, StatusCode::CONFLICT, message.clone());
        }
        AutomationOpError::Invalid(message) => {
            render_error(res, StatusCode::BAD_REQUEST, message);
        }
        AutomationOpError::Other(err) => {
            render_error(res, StatusCode::INTERNAL_SERVER_ERROR, err.to_string());
        }
    }
}

/// `GET /api/cron/jobs` and `GET /api/cron`
#[handler]
pub async fn list_jobs(depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let jobs = match AutomationStore::new(&alma.app.db).list_all().await {
        Ok(items) => items,
        Err(error) => {
            render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
            return;
        }
    };
    let records: Vec<CronJobRecord> = jobs
        .iter()
        .map(|info| cron_job_from_info(info, is_automation_running(&alma.app, &info.id)))
        .collect();
    res.render(Json(records));
}

/// `POST /api/cron/jobs/{id}/toggle`
#[handler]
pub async fn toggle_job(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let Some(id) = req.param::<String>("id") else {
        render_error(res, StatusCode::BAD_REQUEST, "missing job id");
        return;
    };
    let current = match AutomationStore::new(&alma.app.db).get(&id).await {
        Ok(Some(info)) => info,
        Ok(None) => {
            render_error(
                res,
                StatusCode::NOT_FOUND,
                format!("Cron job not found: {id}"),
            );
            return;
        }
        Err(error) => {
            render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
            return;
        }
    };
    let next_status = if current.status == Status::Active {
        Status::Paused
    } else {
        Status::Active
    };
    match set_automation_status(&alma.app, &id, next_status).await {
        Ok(updated) => {
            let running = is_automation_running(&alma.app, &updated.id);
            res.render(Json(cron_job_from_info(&updated, running)));
        }
        Err(error) => render_automation_error(res, error),
    }
}

/// `POST /api/cron/jobs/{id}/run`
#[handler]
pub async fn run_job(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let Some(id) = req.param::<String>("id") else {
        render_error(res, StatusCode::BAD_REQUEST, "missing job id");
        return;
    };
    match run_automation_now(&alma.app, &id).await {
        Ok(updated) => {
            let running = is_automation_running(&alma.app, &updated.id);
            res.render(Json(cron_job_from_info(&updated, running)));
        }
        Err(error) => render_automation_error(res, error),
    }
}

/// `DELETE /api/cron/jobs/{id}`
#[handler]
pub async fn delete_job(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let Some(id) = req.param::<String>("id") else {
        render_error(res, StatusCode::BAD_REQUEST, "missing job id");
        return;
    };
    match delete_automation(&alma.app, &id).await {
        Ok(()) => {
            res.status_code(StatusCode::NO_CONTENT);
        }
        Err(error) => render_automation_error(res, error),
    }
}
