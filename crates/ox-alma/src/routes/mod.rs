//! Alma-compatible HTTP route handlers grouped by domain.

pub mod catalog;
pub mod cron;
pub mod handoff;
pub mod health;
pub mod memories;
pub mod stubs;
pub mod thread_artifacts;
pub mod threads;
pub mod workspaces;

use salvo::http::StatusCode;
use salvo::prelude::*;
use serde_json::json;

use crate::AlmaState;

/// Extract [`AlmaState`] from the request depot, rendering a 500 JSON error on
/// failure so handlers never panic.
pub(crate) fn state<'a>(depot: &'a Depot, res: &mut Response) -> Option<&'a AlmaState> {
    match depot.get_typed::<AlmaState>() {
        Ok(state) => Some(state),
        Err(_) => {
            tracing::error!("ox-alma state missing from depot");
            render_error(
                res,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal server error",
            );
            None
        }
    }
}

/// Render Alma's standard `{ "error": "..." }` error envelope.
pub(crate) fn render_error(res: &mut Response, status: StatusCode, message: impl Into<String>) {
    res.status_code(status);
    res.render(Json(json!({ "error": message.into() })));
}
