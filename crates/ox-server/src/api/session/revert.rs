//! Session revert endpoints, ported from upstream
//! `SessionRevert.stage`/`clear`/`commit`
//! (`packages/core/src/session/revert.ts`):
//!
//! - `POST /api/session/{sessionID}/revert/stage` — stage a revert to just
//!   before `{messageID}`; responds `{ data: Session.Revert }`.
//! - `DELETE /api/session/{sessionID}/revert` — cancel a staged revert.
//! - `POST /api/session/{sessionID}/revert/commit` — confirm a staged revert.
//!
//! The handlers only check existence and busyness and map errors; the file
//! orchestration lives in `ox_engine::runner::revert`.

use salvo::http::StatusCode;
use salvo::prelude::*;
use serde::Deserialize;
use serde_json::json;

use ox_engine::runner::revert::{self, RevertError};
use ox_schema::event::SessionRevert;

use super::response::{
    invalid_request, message_not_found, no_content, parse_body, session_not_found, unknown_error,
};
use super::session_row::load_session;
use crate::api::state;

/// Request body of `session.revert.stage`: the boundary message and whether
/// files participate (`files: false` stages a conversation-only revert).
#[derive(Clone, Default, Deserialize)]
struct StageBody {
    #[serde(rename = "messageID", default)]
    message_id: Option<String>,
    #[serde(default)]
    files: Option<bool>,
}

/// 409 `SessionBusyError` (protocol/src/errors.ts).
fn session_busy(res: &mut Response, session_id: &str) {
    res.status_code(StatusCode::CONFLICT);
    res.render(Json(json!({
        "_tag": "SessionBusyError",
        "sessionID": session_id,
        "message": format!("Session is busy: {session_id}"),
    })));
}

/// Load the session row or render the not-found/unknown error. `None` means
/// the response was already written.
async fn require_session(
    app: &crate::api::AppState,
    res: &mut Response,
    session_id: &str,
) -> Option<super::session_row::SessionRow> {
    match load_session(&app.db, session_id).await {
        Ok(Some(row)) => Some(row),
        Ok(None) => {
            session_not_found(res, session_id);
            None
        }
        Err(error) => {
            unknown_error(res, &error);
            None
        }
    }
}

fn prior_revert(row: &super::session_row::SessionRow) -> Option<SessionRevert> {
    let raw = row.revert.as_deref()?;
    match serde_json::from_str(raw) {
        Ok(revert) => Some(revert),
        Err(error) => {
            tracing::warn!(session = %row.id, error = %error, "staged revert column does not decode; treating as none");
            None
        }
    }
}

fn map_revert_error(
    res: &mut Response,
    session_id: &str,
    error: RevertError,
    message_id: Option<&str>,
) {
    match error {
        RevertError::MessageNotFound(message_id) => message_not_found(res, session_id, &message_id),
        RevertError::Invalid(message) => invalid_request(res, &message),
        RevertError::Other(message) => {
            let _ = message_id;
            unknown_error(res, &anyhow::anyhow!("{message}"))
        }
    }
}

/// Upstream `SessionRevert.stage`.
#[handler] // operation_id: session.revert.stage
pub(crate) async fn stage(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(app) = state(depot, res) else {
        return;
    };
    let Some(session_id) = req.param::<String>("sessionID") else {
        invalid_request(res, "Missing sessionID");
        return;
    };
    let Some(body) = parse_body::<StageBody>(req, res).await else {
        return;
    };
    let Some(message_id) = body.message_id else {
        invalid_request(res, "Missing messageID");
        return;
    };
    let Some(row) = require_session(app, res, &session_id).await else {
        return;
    };
    if app.runner.is_active(&session_id) {
        session_busy(res, &session_id);
        return;
    }
    let directory = std::path::PathBuf::from(&row.directory);
    let Some(store) = ox_engine::snapshot::store_for(&directory).await else {
        unknown_error(
            res,
            &anyhow::anyhow!(
                "snapshots unavailable outside a git worktree: {}",
                row.directory
            ),
        );
        return;
    };
    let prior = prior_revert(&row);
    match revert::stage(revert::StageRequest {
        db: &app.db,
        bus: &app.bus,
        store: &store,
        directory: &directory,
        session_id: &session_id,
        message_id: &message_id,
        include_files: body.files.unwrap_or(true),
        prior: prior.as_ref(),
    })
    .await
    {
        Ok(staged) => {
            res.render(Json(
                json!({ "data": serde_json::to_value(&staged).unwrap_or(serde_json::Value::Null) }),
            ));
        }
        Err(error) => map_revert_error(res, &session_id, error, Some(&message_id)),
    }
}

/// Upstream `SessionRevert.clear`.
#[handler] // operation_id: session.revert.clear
pub(crate) async fn clear(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(app) = state(depot, res) else {
        return;
    };
    let Some(session_id) = req.param::<String>("sessionID") else {
        invalid_request(res, "Missing sessionID");
        return;
    };
    let Some(row) = require_session(app, res, &session_id).await else {
        return;
    };
    if app.runner.is_active(&session_id) {
        session_busy(res, &session_id);
        return;
    }
    let prior = prior_revert(&row);
    if prior.is_none() {
        no_content(res);
        return;
    }
    let directory = std::path::PathBuf::from(&row.directory);
    let Some(store) = ox_engine::snapshot::store_for(&directory).await else {
        unknown_error(
            res,
            &anyhow::anyhow!(
                "snapshots unavailable outside a git worktree: {}",
                row.directory
            ),
        );
        return;
    };
    match revert::clear(&app.bus, &store, &session_id, prior.as_ref()).await {
        Ok(()) => no_content(res),
        Err(error) => map_revert_error(res, &session_id, error, None),
    }
}

/// Upstream `SessionRevert.commit`.
#[handler] // operation_id: session.revert.commit
pub(crate) async fn commit(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(app) = state(depot, res) else {
        return;
    };
    let Some(session_id) = req.param::<String>("sessionID") else {
        invalid_request(res, "Missing sessionID");
        return;
    };
    let Some(row) = require_session(app, res, &session_id).await else {
        return;
    };
    if app.runner.is_active(&session_id) {
        session_busy(res, &session_id);
        return;
    }
    match revert::commit(&app.bus, &session_id, prior_revert(&row).as_ref()).await {
        Ok(()) => no_content(res),
        Err(error) => map_revert_error(res, &session_id, error, None),
    }
}
