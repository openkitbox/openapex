//! HTTP control plane for the background memory consolidation loop (`Dreamer`).
//!
//! - `GET  /api/memory/dream/status` — live dreamer state, pool counts, and recent runs.
//! - `GET  /api/memory/dream/runs` — recent persisted dream run history.
//! - `POST /api/memory/dream/run` — trigger an immediate pass (bypassing interval gating).
//! - `POST /api/memory/dream/preview` — read-only dry-run consolidation and purge preview.
//!
//! All four handlers are thin HTTP adapters over the single-producer
//! [`ox_engine::mctx::dreamer::Dreamer`] stored on [`crate::api::AppState`].

use ox_schema::id::now_millis;
use salvo::prelude::*;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;

use super::{session, state};

/// Default number of dream run history rows returned when `limit` is omitted.
const DEFAULT_RUN_LIMIT: usize = 20;

/// Upper bound on JSON request bodies accepted by dreamer control endpoints.
const MAX_BODY_BYTES: usize = 64 * 1024;

#[derive(Default, Deserialize)]
struct RunBody {
    #[serde(default)]
    project: Option<String>,
}

#[derive(Default, Deserialize)]
struct PreviewBody {
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    include_llm: bool,
}

fn normalize_project(raw: Option<String>) -> Option<String> {
    raw.filter(|project| !project.is_empty())
}

fn parse_limit(req: &Request) -> Result<usize, String> {
    match req.query::<String>("limit") {
        None => Ok(DEFAULT_RUN_LIMIT),
        Some(raw) => raw
            .parse::<usize>()
            .map_err(|_| format!("Invalid limit: {raw}")),
    }
}

async fn parse_optional_body<T>(req: &mut Request, res: &mut Response) -> Option<T>
where
    T: DeserializeOwned + Default,
{
    let bytes = match req.payload_with_max_size(MAX_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            session::invalid_request(res, "Invalid request body");
            return None;
        }
    };
    if bytes.is_empty() {
        return Some(T::default());
    }
    match serde_json::from_slice::<T>(bytes) {
        Ok(value) => Some(value),
        Err(_) => {
            session::invalid_request(res, "Invalid request body");
            None
        }
    }
}

#[handler] // operation_id: memory.dream.status
pub(crate) async fn dream_status(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(app) = state(depot, res) else {
        return;
    };
    let project = normalize_project(req.query::<String>("project"));
    let limit = match parse_limit(req) {
        Ok(limit) => limit,
        Err(message) => {
            session::invalid_request(res, &message);
            return;
        }
    };
    match app.dreamer.status(project.as_deref(), limit).await {
        Ok(status) => res.render(Json(json!({ "data": status }))),
        Err(error) => session::unknown_error(res, &error),
    }
}

#[handler] // operation_id: memory.dream.runs
pub(crate) async fn dream_runs(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(app) = state(depot, res) else {
        return;
    };
    let limit = match parse_limit(req) {
        Ok(limit) => limit,
        Err(message) => {
            session::invalid_request(res, &message);
            return;
        }
    };
    match app.dreamer.recent_runs(limit).await {
        Ok(runs) => res.render(Json(json!({ "data": runs }))),
        Err(error) => session::unknown_error(res, &error),
    }
}

#[handler] // operation_id: memory.dream.run
pub(crate) async fn dream_run(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(app) = state(depot, res) else {
        return;
    };
    let Some(body) = parse_optional_body::<RunBody>(req, res).await else {
        return;
    };
    let project = normalize_project(body.project);
    match app
        .dreamer
        .run_now("manual", project.as_deref(), now_millis())
        .await
    {
        Ok(record) => res.render(Json(json!({ "data": record }))),
        Err(error) => session::unknown_error(res, &error),
    }
}

#[handler] // operation_id: memory.dream.preview
pub(crate) async fn dream_preview(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(app) = state(depot, res) else {
        return;
    };
    let Some(body) = parse_optional_body::<PreviewBody>(req, res).await else {
        return;
    };
    let project = normalize_project(body.project);
    match app
        .dreamer
        .preview(project.as_deref(), now_millis(), body.include_llm)
        .await
    {
        Ok(preview) => res.render(Json(json!({ "data": preview }))),
        Err(error) => session::unknown_error(res, &error),
    }
}
