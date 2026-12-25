use salvo::prelude::*;
use serde::Deserialize;
use serde_json::{Map, Number, Value, json};

use ox_schema::event::SessionEventData;
use ox_schema::support::ModelRef;
use ox_tools::session_ops::{
    SwitchError, switch_agent as switch_session_agent, switch_model as switch_session_model,
};

use super::response::{invalid_request, no_content, parse_body, session_not_found, unknown_error};
use super::session_row::load_session;
use crate::api::state;

// ---------------------------------------------------------------------------
// session.view — POST /api/session/{sessionID}/view
// ---------------------------------------------------------------------------

#[derive(Default, Deserialize)]
struct ViewBody {
    #[serde(default)]
    idle: Option<Number>,
}

/// Upstream `SessionViewInput.idle` is `f64`, so clients serialize whole-number
/// epoch-millisecond timestamps as JSON floats (for example `1766675723034.0`).
/// Accept both JSON integers and finite integral floats in `i64` range.
fn parse_idle(number: &Number) -> Option<i64> {
    if let Some(value) = number.as_i64() {
        return Some(value);
    }
    let value = number.as_f64()?;
    if !value.is_finite() || value.fract() != 0.0 {
        return None;
    }
    // `i64::MAX as f64` rounds up to 2^63, so `<` guarantees `value as i64`
    // stays strictly within `i64` bounds without saturation.
    if !(i64::MIN as f64..i64::MAX as f64).contains(&value) {
        return None;
    }
    Some(value as i64)
}

#[handler] // operation_id: session.view
pub(crate) async fn view(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(app) = state(depot, res) else {
        return;
    };
    let Some(session_id) = req.param::<String>("sessionID") else {
        invalid_request(res, "Missing sessionID");
        return;
    };
    let Some(body) = parse_body::<ViewBody>(req, res).await else {
        return;
    };
    let Some(idle_number) = body.idle else {
        invalid_request(res, "Missing idle");
        return;
    };
    let Some(idle) = parse_idle(&idle_number) else {
        invalid_request(res, "Invalid idle");
        return;
    };

    let session = match load_session(&app.db, &session_id).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            session_not_found(res, &session_id);
            return;
        }
        Err(error) => {
            unknown_error(res, &error);
            return;
        }
    };

    // Upstream `Session.view`: only publish when the observed idle watermark is
    // new (not before the last idle transition, not already acknowledged).
    let should_publish = match session.time_idle {
        None => false,
        Some(time_idle) => {
            idle <= time_idle
                && session
                    .time_viewed
                    .map(|viewed| viewed < idle)
                    .unwrap_or(true)
        }
    };
    if should_publish
        && let Err(error) = app
            .bus
            .publish(SessionEventData::SessionViewed {
                session_id: session_id.clone(),
                idle,
            })
            .await
    {
        unknown_error(res, &error);
        return;
    }

    no_content(res);
}

// ---------------------------------------------------------------------------
// session.switchAgent — POST /api/session/{sessionID}/agent
// ---------------------------------------------------------------------------

#[derive(Default, Deserialize)]
struct AgentBody {
    #[serde(default)]
    agent: Option<String>,
}

#[handler] // operation_id: session.switchAgent
pub(crate) async fn switch_agent(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(app) = state(depot, res) else {
        return;
    };
    let Some(session_id) = req.param::<String>("sessionID") else {
        invalid_request(res, "Missing sessionID");
        return;
    };
    let Some(body) = parse_body::<AgentBody>(req, res).await else {
        return;
    };
    let Some(agent) = body.agent else {
        invalid_request(res, "Missing agent");
        return;
    };

    match switch_session_agent(&app.db, &app.bus, &session_id, &agent).await {
        Ok(_) => no_content(res),
        Err(SwitchError::UnknownAgent(agent)) => {
            invalid_request(res, &format!("Unknown agent `{agent}`"));
        }
        Err(SwitchError::SessionNotFound(id)) => session_not_found(res, &id),
        Err(SwitchError::Other(error)) => unknown_error(res, &error),
    }
}

// ---------------------------------------------------------------------------
// session.switchModel — POST /api/session/{sessionID}/model
// ---------------------------------------------------------------------------

#[derive(Default, Deserialize)]
struct ModelBody {
    #[serde(default)]
    model: Option<ModelRef>,
}

#[handler] // operation_id: session.switchModel
pub(crate) async fn switch_model(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(app) = state(depot, res) else {
        return;
    };
    let Some(session_id) = req.param::<String>("sessionID") else {
        invalid_request(res, "Missing sessionID");
        return;
    };
    let Some(body) = parse_body::<ModelBody>(req, res).await else {
        return;
    };
    let Some(model) = body.model else {
        invalid_request(res, "Missing model");
        return;
    };

    match switch_session_model(&app.db, &app.bus, &session_id, model).await {
        Ok(_) => no_content(res),
        Err(SwitchError::UnknownAgent(agent)) => {
            invalid_request(res, &format!("Unknown agent `{agent}`"));
        }
        Err(SwitchError::SessionNotFound(id)) => session_not_found(res, &id),
        Err(SwitchError::Other(error)) => unknown_error(res, &error),
    }
}

// ---------------------------------------------------------------------------
// session.active — GET /api/session/active
// ---------------------------------------------------------------------------

#[handler] // operation_id: session.active
pub(crate) async fn active(_req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(app) = state(depot, res) else {
        return;
    };
    // Upstream reports the in-process `SessionExecution.active` set as
    // `{<sessionID>: {type: "running"}}` (`handlers/session.ts` `active`).
    let data: Map<String, Value> = app
        .runner
        .active_sessions()
        .into_iter()
        .map(|id| (id, json!({ "type": "running" })))
        .collect();
    res.render(Json(json!({ "data": data })));
}
