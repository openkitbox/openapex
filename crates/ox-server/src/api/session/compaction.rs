use std::convert::Infallible;
use std::fmt;

use salvo::prelude::*;
use serde::Deserialize;
use serde_json::json;

use ox_schema::id;
use ox_schema::inbox::{CompactionPayload, Delivery, Info, Item};

use super::inbox::{AdmitError, AdmitKind, ReconcileError, info_id, reconcile_or_admit};
use super::response::{
    conflict_error, invalid_request, parse_body, session_not_found, unknown_error,
};
use super::session_row::load_session;
use crate::api::{AppState, state};

/// Typed failure returned by [`admit_and_dispatch_compaction`].
#[derive(Debug)]
pub enum CompactionAdmitError {
    /// The target session does not exist.
    SessionNotFound,
    /// The input ID conflicts with an existing durable inbox or message record.
    Conflict(String),
    /// Any unexpected database, event-bus, or runner dispatch failure.
    Other(anyhow::Error),
}

impl fmt::Display for CompactionAdmitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SessionNotFound => f.write_str("Session not found"),
            Self::Conflict(input_id) => write!(
                f,
                "Compaction input ID conflicts with an existing durable record: {input_id}"
            ),
            Self::Other(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for CompactionAdmitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Other(error) => Some(error.as_ref()),
            Self::SessionNotFound | Self::Conflict(_) => None,
        }
    }
}

impl From<anyhow::Error> for CompactionAdmitError {
    fn from(error: anyhow::Error) -> Self {
        Self::Other(error)
    }
}

/// Admit a compaction request through the single authoritative inbox path and
/// wake the runner for `session_id`.
pub async fn admit_and_dispatch_compaction(
    app: &AppState,
    session_id: &str,
    input_id: Option<String>,
    delivery: Delivery,
) -> Result<Info, CompactionAdmitError> {
    if load_session(&app.db, session_id).await?.is_none() {
        return Err(CompactionAdmitError::SessionNotFound);
    }
    let input_id = input_id.unwrap_or_else(|| id::id("msg"));
    let admitted = match reconcile_or_admit(
        &app.db,
        &app.bus,
        session_id,
        &input_id,
        AdmitKind::Compaction,
        delivery,
        || async move {
            Ok::<_, Infallible>(Item::Compaction {
                payload: CompactionPayload {},
                delivery,
            })
        },
    )
    .await
    {
        Ok(outcome) => outcome.into_info(),
        Err(ReconcileError::Admit(AdmitError::Conflict)) => {
            return Err(CompactionAdmitError::Conflict(input_id));
        }
        Err(ReconcileError::Admit(AdmitError::Other(error))) => {
            return Err(CompactionAdmitError::Other(error));
        }
        Err(ReconcileError::Prepare(never)) => match never {},
    };
    // Upstream `execution.wake`: every successful admission wakes the
    // session, including an idempotent replay.
    let admitted_id = info_id(&admitted);
    app.runner
        .dispatch(session_id, admitted_id)
        .await
        .map_err(CompactionAdmitError::Other)?;
    Ok(admitted)
}

// ---------------------------------------------------------------------------
// session.compact — POST /api/session/{sessionID}/compact
// ---------------------------------------------------------------------------

/// Request body of `session.compact`: an optional input id and delivery
/// (upstream defaults delivery to `steer`).
#[derive(Default, Deserialize)]
struct CompactBody {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    delivery: Option<Delivery>,
}

/// Upstream `Session.compact`. Deviation: `SessionRevert.commit` is skipped,
/// ox has no revert.
#[handler] // operation_id: session.compact
pub(crate) async fn compact(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(app) = state(depot, res) else {
        return;
    };
    let Some(session_id) = req.param::<String>("sessionID") else {
        invalid_request(res, "Missing sessionID");
        return;
    };
    let Some(body) = parse_body::<CompactBody>(req, res).await else {
        return;
    };
    let delivery = body.delivery.unwrap_or(Delivery::Steer);
    match admit_and_dispatch_compaction(app, &session_id, body.id, delivery).await {
        Ok(admitted) => res.render(Json(json!({ "data": admitted }))),
        Err(CompactionAdmitError::SessionNotFound) => session_not_found(res, &session_id),
        Err(CompactionAdmitError::Conflict(input_id)) => conflict_error(
            res,
            &format!("Compaction input ID conflicts with an existing durable record: {input_id}"),
            &input_id,
        ),
        Err(CompactionAdmitError::Other(error)) => unknown_error(res, &error),
    }
}
