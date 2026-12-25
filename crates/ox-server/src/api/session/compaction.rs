use std::convert::Infallible;

use salvo::prelude::*;
use serde::Deserialize;
use serde_json::json;

use ox_schema::id;
use ox_schema::inbox::{CompactionPayload, Delivery, Item};

use super::inbox::{AdmitError, AdmitKind, ReconcileError, info_id, reconcile_or_admit};
use super::response::{
    conflict_error, invalid_request, parse_body, session_not_found, unknown_error,
};
use super::session_row::load_session;
use crate::api::state;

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
    match load_session(&app.db, &session_id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            session_not_found(res, &session_id);
            return;
        }
        Err(error) => {
            unknown_error(res, &error);
            return;
        }
    }
    let input_id = body.id.unwrap_or_else(|| id::id("msg"));
    let delivery = body.delivery.unwrap_or(Delivery::Steer);
    let admitted = match reconcile_or_admit(
        &app.db,
        &app.bus,
        &session_id,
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
            conflict_error(
                res,
                &format!(
                    "Compaction input ID conflicts with an existing durable record: {input_id}"
                ),
                &input_id,
            );
            return;
        }
        Err(ReconcileError::Admit(AdmitError::Other(error))) => {
            unknown_error(res, &error);
            return;
        }
        Err(ReconcileError::Prepare(never)) => match never {},
    };
    // Upstream `execution.wake`: every successful admission wakes the
    // session, including an idempotent replay.
    let admitted_id = info_id(&admitted);
    if let Err(error) = app.runner.dispatch(&session_id, admitted_id).await {
        unknown_error(res, &error);
        return;
    }
    res.render(Json(json!({ "data": admitted })));
}
