//! HTTP API handlers.
//!
//! Field names follow the opencode v2 protocol
//! (`packages/protocol/openapi.json`): `server.info` -> `ServerInfo`,
//! `location.get` -> `Location.PublicInfo`, `project.list` -> `Project[]`,
//! `agent.list` / `model.list` -> `{ location, data }` envelopes.

use std::path::PathBuf;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use salvo::http::{Method, StatusCode};
use salvo::prelude::*;
use serde::{Deserialize, Serialize};

use ox_core::event_bus::EventBus;
use ox_db::Db;
use ox_engine::mctx::embed::Embedder;
use ox_engine::permission::PermissionService;
use ox_engine::runner::{Live, Runner, Services};
use ox_llm::model_catalog::ModelCatalog;
use ox_schema::id::now_millis;

use crate::rpc::bridge::InProcessRequest;

mod attachment;
mod automation;
pub mod compat;
pub mod event;
pub mod family;
pub mod files;
pub mod form;
mod integration;
pub(crate) mod job;
pub mod lease;
mod mcp;
// T7 owns this file; declared here so the module path stays inside the API.
// T8 must not redeclare it at the crate root.
#[path = "mcp_events.rs"]
pub(crate) mod mcp_events;
mod media;
pub(crate) mod permission;
pub(crate) mod responses;
pub mod session;
pub mod shell;
pub mod skill;
pub mod stats;
pub mod vcs;

/// Shared application state, injected via `salvo::affix_state`.
#[derive(Clone)]
pub struct AppState {
    pub db: Db,
    /// In-process event bus; every session mutation is published through it.
    pub bus: EventBus,
    /// Working directory, canonicalized once at startup.
    pub directory: PathBuf,
    /// Per-session execution actor registry (task 6).
    pub runner: Runner,
    /// The runner's permission gate, shared by every V2 HTTP handler. This is
    /// the only pending registry; handlers never build a second one.
    pub permissions: Arc<PermissionService>,
    /// Config-derived services (config, model catalogue, MCP hub, toolset),
    /// shared with `Runner`; read through [`AppState::services`].
    pub live: Arc<Live>,
    /// The `ox.toml` a reload re-reads.
    pub config_path: PathBuf,
    /// Client leases; the server may exit only while none is held.
    pub lifecycle: Arc<crate::lifecycle::Lifecycle>,
    /// Embedding client shared by the memory tools and the coverage sweep; read
    /// only by the server's composer.
    pub(crate) embedder: Option<Arc<Embedder>>,
    /// Composition-scoped shutdown owner. HTTP handlers use it to reject new
    /// ingress, while the serve loop is its sole close/wait supervisor.
    pub runtime: Arc<crate::runtime::Runtime>,
    /// Optional password for managed service mode. `None` keeps the API anonymous.
    pub service_password: Option<String>,
}

impl AppState {
    /// The current config-derived snapshot. Take it once per request so a
    /// handler never mixes two generations.
    #[must_use]
    pub fn services(&self) -> Arc<Services> {
        self.live.current()
    }

    /// The shell domain shared by the registry and HTTP handlers.
    #[must_use]
    pub fn shells(&self) -> Arc<ox_tools::shell::sessions::ShellSessions> {
        Arc::clone(&self.services().tools.shells)
    }

    /// Whether this composition has closed HTTP ingress.
    #[must_use]
    pub fn is_closing(&self) -> bool {
        self.runtime.is_closing()
    }
}

#[handler]
async fn desktop_cors(req: &mut Request, res: &mut Response, ctrl: &mut FlowCtrl) {
    const ORIGIN: &str = "oc://renderer";
    let _ = res.add_header("Vary", "Origin", false);
    if req.headers().get("origin").and_then(|v| v.to_str().ok()) != Some(ORIGIN) {
        return;
    }
    let _ = res.add_header("Access-Control-Allow-Origin", ORIGIN, true);
    let _ = res.add_header("Access-Control-Allow-Credentials", "true", true);
    if req.method() == Method::OPTIONS
        && req.headers().contains_key("access-control-request-method")
    {
        let _ = res.add_header(
            "Access-Control-Allow-Methods",
            "GET, HEAD, POST, PUT, PATCH, DELETE, OPTIONS",
            true,
        );
        let _ = res.add_header(
            "Access-Control-Allow-Headers",
            "authorization, content-type, x-opencode-capabilities, x-opencode-directory",
            true,
        );
        res.status_code(StatusCode::NO_CONTENT);
        ctrl.skip_rest();
    }
}

/// A request is admitted only while the composition is open. This is a thin
/// ingress check: execution admission remains the runner's responsibility.
#[handler]
async fn reject_when_closing(depot: &mut Depot, res: &mut Response, ctrl: &mut FlowCtrl) {
    let Some(state) = state(depot, res) else {
        ctrl.skip_rest();
        return;
    };
    if state.is_closing() {
        res.status_code(StatusCode::SERVICE_UNAVAILABLE);
        ctrl.skip_rest();
    }
}

/// Require the managed service credential before any API handler runs.
#[handler]
async fn authenticate_service(
    req: &mut Request,
    depot: &mut Depot,
    res: &mut Response,
    ctrl: &mut FlowCtrl,
) {
    let Some(state) = state(depot, res) else {
        ctrl.skip_rest();
        return;
    };
    // External providers cannot send the managed Basic credential; this route
    // authenticates each delivery with its own HMAC instead.
    if webhook_path_is_public(req.uri().path()) {
        return;
    }
    let password = state.service_password.as_deref();
    if !service_authentication_required(req, password) {
        return;
    }
    let Some(password) = password else {
        return;
    };
    if service_authorization_is_valid(req.headers().get("authorization"), password) {
        return;
    }
    res.status_code(StatusCode::UNAUTHORIZED);
    let _ = res.add_header("WWW-Authenticate", "Basic realm=\"Secure Area\"", true);
    res.render(Json(serde_json::json!({
        "_tag": "UnauthorizedError",
        "message": "Authentication required",
    })));
    ctrl.skip_rest();
}

/// Only the HMAC-authenticated Responses webhook bypasses managed Basic auth.
fn webhook_path_is_public(path: &str) -> bool {
    path == "/ox/responses/webhook"
}

/// Return whether managed service authentication applies to this request.
/// Unknown addresses fail closed; only requests that provably never left the
/// host process bypass Basic authentication — an explicitly identified Unix
/// socket, or the local RPC bridge continuing one after its peer-uid check.
fn service_authentication_required(req: &Request, password: Option<&str>) -> bool {
    password.is_some() && !local_transport(req)
}

/// Whether this request reached the router without crossing a network socket.
fn local_transport(req: &Request) -> bool {
    req.local_addr().is_unix() || req.extensions().get::<InProcessRequest>().is_some()
}

/// Return whether an Authorization header exactly matches the service credential.
fn service_authorization_is_valid(
    authorization: Option<&salvo::http::HeaderValue>,
    password: &str,
) -> bool {
    authorization
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            let mut fields = value.split_ascii_whitespace();
            let scheme = fields.next()?;
            let encoded = fields.next()?;
            (fields.next().is_none() && scheme.eq_ignore_ascii_case("basic")).then_some(encoded)
        })
        .and_then(|encoded| BASE64_STANDARD.decode(encoded).ok())
        .and_then(|decoded| String::from_utf8(decoded).ok())
        .is_some_and(|credentials| credentials == format!("opencode:{password}"))
}

/// Fetch the injected app state; on failure logs the error and renders a
/// 500, returning `None` so the handler can bail out without panicking
/// (project rule: no expect/unwrap in request paths).
pub(crate) fn state<'a>(depot: &'a Depot, res: &mut Response) -> Option<&'a AppState> {
    match depot.get_typed::<AppState>() {
        Ok(state) => Some(state),
        Err(_) => {
            tracing::error!("app state missing from depot");
            res.status_code(StatusCode::INTERNAL_SERVER_ERROR);
            None
        }
    }
}

// ---------------------------------------------------------------------------
// server.info — GET /api/info
// ---------------------------------------------------------------------------

/// Upstream `ServerInfo` schema (required: version, pid, urls, paths).
#[derive(Serialize)]
struct ServerInfo {
    version: &'static str,
    pid: u32,
    urls: Vec<String>,
    paths: ServerPaths,
    capabilities: ServerCapabilities,
}

#[derive(Serialize)]
struct ServerPaths {
    tmp: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ServerCapabilities {
    persistent_pty: bool,
}

/// Keep the HTTP health version aligned with managed service registration.
fn server_info_version() -> &'static str {
    crate::service::UPSTREAM_COMPAT_VERSION
}

#[handler] // operation_id: server.info
async fn server_info(depot: &mut Depot, res: &mut Response) {
    let Some(state) = state(depot, res) else {
        return;
    };
    let svc = state.services();
    res.render(Json(ServerInfo {
        version: server_info_version(),
        pid: std::process::id(),
        urls: vec![format!("http://{}", svc.config.listen)],
        paths: ServerPaths {
            tmp: std::env::temp_dir().to_string_lossy().into_owned(),
        },
        capabilities: ServerCapabilities {
            persistent_pty: false,
        },
    }));
}

// ---------------------------------------------------------------------------
// location.get — GET /api/location
// ---------------------------------------------------------------------------

/// Upstream `Location.PublicInfo` schema.
#[derive(Serialize)]
struct LocationInfo {
    directory: String,
    project: LocationProject,
}

#[derive(Serialize)]
struct LocationProject {
    id: String,
    directory: String,
    canonical: String,
}

#[handler] // operation_id: location.get
async fn location_get(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(state) = state(depot, res) else {
        return;
    };
    // Upstream `location.get` echoes the REQUESTED directory (deepObject
    // `location[directory]` query, or the `x-opencode-directory` header),
    // resolving its project; the client anchors the session's project on this
    // response.
    let directory = compat::directory_of(req);
    let project =
        match crate::project::resolve_project(&state.db, std::path::Path::new(&directory)).await {
            Ok(project) => project,
            Err(error) => {
                res.status_code(StatusCode::INTERNAL_SERVER_ERROR);
                res.render(Json(serde_json::json!({
                    "_tag": "InternalError",
                    "message": format!("project resolution failed: {error}"),
                })));
                return;
            }
        };
    if let Err(error) = crate::project::activate_project(&state.db, &project.id, now_millis()).await
    {
        session::unknown_error(res, &error);
        return;
    }
    res.render(Json(LocationInfo {
        project: LocationProject {
            id: project.id,
            directory: project.directory.to_string_lossy().into_owned(),
            canonical: project.canonical.to_string_lossy().into_owned(),
        },
        directory,
    }));
}

// Keep the existing compat resolution contract local to these filesystem routes:
// request parsing is nonblocking, but canonicalization and cwd lookup are not.
async fn directory_base(req: &Request) -> Result<PathBuf, tokio::task::JoinError> {
    let requested = compat::request_directory(req);
    tokio::task::spawn_blocking(move || {
        let path = requested.map_or_else(
            || std::env::current_dir().unwrap_or_default(),
            |raw| {
                let path = PathBuf::from(raw);
                path.canonicalize().unwrap_or(path)
            },
        );
        // compat::directory_of renders lossily before callers reparse the path.
        PathBuf::from(path.to_string_lossy().as_ref())
    })
    .await
}

/// Validate a Home directory without creating a session or changing location.get.
#[handler]
async fn location_validate(req: &mut Request, res: &mut Response) {
    let Some(raw) = req.query::<String>("directory") else {
        res.status_code(StatusCode::BAD_REQUEST);
        return;
    };
    let Ok(base) = directory_base(req).await else {
        res.status_code(StatusCode::BAD_REQUEST);
        return;
    };
    let expanded = ox_core::home_paths::expand_tilde(&raw, &ox_core::config::user_home())
        .unwrap_or_else(|| PathBuf::from(&raw));
    let destination = base.join(expanded);
    if let Ok(path) = tokio::fs::canonicalize(destination).await
        && !raw.trim().is_empty()
        && tokio::fs::metadata(&path).await.is_ok_and(|m| m.is_dir())
    {
        res.render(Json(
            serde_json::json!({"directory": path.display().to_string()}),
        ));
    } else {
        res.status_code(StatusCode::BAD_REQUEST);
    }
}

/// Immediate child directories for /cd, including paths outside the project.
#[handler]
async fn directories(req: &mut Request, res: &mut Response) {
    let query = req.query::<String>("query").unwrap_or_default();
    let query = if query == "~" || !query.is_empty() && query.split('/').all(|part| part == "..") {
        format!("{query}/")
    } else {
        query
    };
    let (parent, prefix) = query
        .rsplit_once('/')
        .map_or(("", query.as_str()), |(p, s)| (&query[..p.len() + 1], s));
    let expanded = ox_core::home_paths::expand_tilde(parent, &ox_core::config::user_home())
        .unwrap_or_else(|| PathBuf::from(parent));
    let mut paths = Vec::new();
    let Ok(base) = directory_base(req).await else {
        res.render(Json(paths));
        return;
    };
    let root = base.join(expanded);
    let prefix = prefix.to_lowercase();
    if let Ok(mut entries) = tokio::fs::read_dir(root).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.to_lowercase().starts_with(&prefix)
                && (!prefix.is_empty() || !name.starts_with('.'))
                && entry.metadata().await.is_ok_and(|m| m.is_dir())
            {
                paths.push(format!("{parent}{name}/"));
            }
        }
    }
    paths.sort();
    paths.truncate(200);
    res.render(Json(paths));
}

/// `POST /api/location/reload` — re-read `ox.toml` and hot-swap the services
/// derived from it. Any failure answers 503 `ServiceUnavailableError` and the
/// running services stay in place.
#[handler] // operation_id: location.reload
async fn location_reload(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(state) = state(depot, res) else {
        return;
    };
    let directory = compat::directory_of(req);
    match crate::reload::run(state, &directory).await {
        Ok(()) => {
            res.status_code(StatusCode::NO_CONTENT);
        }
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "location reload failed");
            res.status_code(StatusCode::SERVICE_UNAVAILABLE);
            res.render(Json(serde_json::json!({
                "_tag": "ServiceUnavailableError",
                "message": format!("{error:#}"),
                "service": "location",
            })));
        }
    }
}

// ---------------------------------------------------------------------------
// project.list — GET /api/project
// ---------------------------------------------------------------------------

/// Upstream `Project.Info` schema. Rows are durable project identities; the
/// list endpoint never invents a project for the server working directory.
#[derive(Serialize)]
struct Project {
    id: String,
    canonical: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    vcs: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    icon: Option<ProjectIcon>,
    #[serde(skip_serializing_if = "Option::is_none")]
    commands: Option<serde_json::Value>,
    time: ProjectTime,
    sandboxes: Vec<String>,
}

#[derive(Serialize)]
struct ProjectIcon {
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "override")]
    override_value: Option<String>,
    #[serde(rename = "color", skip_serializing_if = "Option::is_none")]
    color: Option<String>,
}

#[derive(Serialize)]
struct ProjectTime {
    created: i64,
    updated: i64,
    active: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    archived: Option<i64>,
}

#[handler] // operation_id: project.list
async fn project_list(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(state) = state(depot, res) else {
        return;
    };

    let archived = match req.query::<String>("archived").as_deref() {
        None | Some("false") => false,
        Some("true") => true,
        Some(value) => {
            session::invalid_request(res, &format!("Invalid archived: {value}"));
            return;
        }
    };
    let projects = match query_projects(&state.db, archived).await {
        Ok(rows) => rows,
        Err(error) => {
            session::unknown_error(res, &error);
            return;
        }
    };

    res.render(Json(projects));
}

async fn query_projects(db: &Db, archived: bool) -> anyhow::Result<Vec<Project>> {
    // Upstream's drizzle schema stores the canonical directory in the
    // `worktree` column and exposes it as `canonical` in the protocol
    // (`core/src/project.ts`: `canonical: row.worktree`). `sandboxes` is a
    // JSON-encoded TEXT array of strings.
    let conn = db.acquire().await?;
    let sql = if archived {
        "SELECT id, worktree, vcs, name, icon_url, icon_url_override, icon_color,
                commands, time_created, time_updated, time_active, time_archived, sandboxes
         FROM project ORDER BY time_active DESC, id ASC"
    } else {
        "SELECT id, worktree, vcs, name, icon_url, icon_url_override, icon_color,
                commands, time_created, time_updated, time_active, time_archived, sandboxes
         FROM project WHERE time_archived IS NULL ORDER BY time_active DESC, id ASC"
    };
    let mut stmt = conn.prepare(sql).await?;
    let mut rows = stmt.query(()).await?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().await? {
        let sandboxes_raw: String = row.get(12)?;
        let sandboxes: Vec<String> = serde_json::from_str(&sandboxes_raw).unwrap_or_default();
        out.push(Project {
            id: row.get(0)?,
            canonical: row.get(1)?,
            vcs: row.get(2)?,
            name: row.get(3)?,
            icon: {
                let url: Option<String> = row.get(4)?;
                let override_value: Option<String> = row.get(5)?;
                let color: Option<String> = row.get(6)?;
                (url.is_some() || override_value.is_some() || color.is_some()).then_some(
                    ProjectIcon {
                        url,
                        override_value,
                        color,
                    },
                )
            },
            commands: row
                .get::<Option<String>>(7)?
                .and_then(|raw| serde_json::from_str(&raw).ok()),
            time: ProjectTime {
                created: row.get(8)?,
                updated: row.get(9)?,
                active: row.get::<Option<i64>>(10)?.unwrap_or(0),
                archived: row.get(11)?,
            },
            sandboxes,
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// worktree.list / worktree.refresh — the server's worktree API
// ---------------------------------------------------------------------------

/// `GET /api/worktree?projectID=` — a bare `Worktree.Directory[]` (upstream
/// `Worktree.List`: no `location`/`data` envelope), read from git rather than
/// from an inventory table (see `crate::worktree`).
#[handler] // operation_id: worktree.list
async fn worktree_list(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(state) = state(depot, res) else {
        return;
    };
    let directory = worktree_directory(
        state,
        req,
        req.query::<String>("projectID")
            .as_deref()
            .unwrap_or_default(),
    )
    .await;
    res.render(Json(crate::worktree::list(&directory).await));
}

/// `POST /api/worktree/refresh` — clients call this to reconcile a server-side
/// inventory with git. ox keeps none, so it only acknowledges; the
/// following list already answers from fresh `git worktree list` state.
#[handler] // operation_id: worktree.refresh
async fn worktree_refresh(res: &mut Response) {
    res.status_code(StatusCode::NO_CONTENT);
}

/// Upstream `Worktree.CreateInput`: `projectID` plus an optional name, with
/// `from`/`branch`/`directory` available to clients.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorktreeCreateBody {
    #[serde(default)]
    project_id: Option<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    directory: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

/// Upstream `Worktree.RemoveInput`; `force` is required on the wire there, ox
/// treats a missing value as `false` so a plain delete still works.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorktreeRemoveBody {
    #[serde(default)]
    project_id: Option<String>,
    directory: String,
    #[serde(default)]
    force: bool,
}

/// `POST /api/worktree` — create a linked checkout and return
/// `Worktree.Info` (`{ directory }`).
#[handler] // operation_id: worktree.create
async fn worktree_create(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(state) = state(depot, res) else {
        return;
    };
    let Ok(body) = req.parse_json::<WorktreeCreateBody>().await else {
        return session::invalid_request(res, "Invalid worktree create payload");
    };
    let project_id = body.project_id.clone().unwrap_or_default();
    let directory = worktree_directory(state, req, &project_id).await;
    let input = crate::worktree::CreateInput {
        from: body.from,
        branch: body.branch,
        directory: body.directory,
        name: body.name,
    };
    match crate::worktree::create(&directory, input).await {
        Ok(created) => {
            state.bus.broadcast_ephemeral(
                "worktree.updated",
                serde_json::json!({ "projectID": project_id }),
                Some(&directory),
            );
            res.render(Json(serde_json::json!({ "directory": created })));
        }
        Err(failure) => worktree_error(res, failure),
    }
}

/// `DELETE /api/worktree` — remove a linked checkout. A dirty checkout without
/// `force` answers a `WorktreeError` carrying `forceRequired`.
#[handler] // operation_id: worktree.remove
async fn worktree_remove(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(state) = state(depot, res) else {
        return;
    };
    let Ok(body) = req.parse_json::<WorktreeRemoveBody>().await else {
        return session::invalid_request(res, "Invalid worktree remove payload");
    };
    match crate::worktree::remove(&body.directory, body.force).await {
        Ok(()) => {
            state.bus.broadcast_ephemeral(
                "worktree.updated",
                serde_json::json!({ "projectID": body.project_id.unwrap_or_default() }),
                None,
            );
            res.status_code(StatusCode::NO_CONTENT);
        }
        Err(failure) => worktree_error(res, failure),
    }
}

fn worktree_error(res: &mut Response, failure: crate::worktree::Failure) {
    res.status_code(StatusCode::BAD_REQUEST);
    let mut data = serde_json::Map::new();
    data.insert("message".into(), failure.message.into());
    if failure.force_required {
        data.insert("forceRequired".into(), true.into());
    }
    res.render(Json(serde_json::json!({
        "name": "WorktreeError",
        "data": serde_json::Value::Object(data),
    })));
}

/// The directory whose checkouts the requested project covers: the `project`
/// row's canonical directory when the DB is shared with an upstream server,
/// otherwise the directory the client asked about (`x-opencode-directory`).
async fn worktree_directory(state: &AppState, req: &mut Request, requested: &str) -> String {
    if !requested.is_empty() && state.db.table_exists("project").await.unwrap_or(false) {
        match query_projects(&state.db, true).await {
            Ok(rows) => {
                if let Some(project) = rows.into_iter().find(|project| project.id == requested) {
                    return project.canonical;
                }
            }
            Err(error) => tracing::warn!(error = %error, "worktree list: project query failed"),
        }
    }
    compat::directory_of(req)
}

// ---------------------------------------------------------------------------
// model.list — GET /api/model
// ---------------------------------------------------------------------------

/// Upstream `Model.Info` envelope: `{ location: { directory }, data: [...] }`.
/// NOTE (Task 5): this will be replaced by a live model catalogue from the
/// configured providers; for now it serves the statically configured `models`.
#[derive(Serialize)]
struct ModelList {
    location: LocationRef,
    data: Vec<ModelInfo>,
}

#[derive(Serialize)]
struct LocationRef {
    directory: String,
}

/// Minimal upstream `Model.Info` shape (required fields only).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ModelInfo {
    id: String,
    #[serde(rename = "modelID")]
    model_id: String,
    #[serde(rename = "providerID")]
    provider_id: String,
    name: String,
    #[serde(rename = "type")]
    model_type: String,
    capabilities: ModelCapabilities,
    variants: Vec<ModelVariant>,
    time: ModelTime,
    cost: Vec<serde_json::Value>,
    status: &'static str,
    enabled: bool,
    limit: ModelLimit,
}

#[derive(Serialize)]
struct ModelCapabilities {
    tools: bool,
    temperature: bool,
    input: Vec<String>,
    output: Vec<String>,
}

#[derive(Serialize)]
struct ModelVariant {
    id: String,
}

#[derive(Serialize)]
struct ModelTime {
    released: i64,
}

#[derive(Serialize)]
struct ModelLimit {
    context: i64,
    input: i64,
    output: i64,
}

#[handler] // operation_id: model.list
async fn model_list(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(state) = state(depot, res) else {
        return;
    };
    let svc = state.services();
    let entries = svc.model_catalog.entries().await;
    let types = model_type_filter(req);
    let data = entries
        .iter()
        .filter(|entry| model_type_matches(entry, types.as_deref()))
        .map(|entry| model_info(entry, &svc.model_catalog))
        .collect();
    res.render(Json(ModelList {
        location: LocationRef {
            directory: compat::directory_of(req),
        },
        data,
    }));
}

fn model_type_filter(req: &Request) -> Option<Vec<String>> {
    let mut types = req.query::<Vec<String>>("types").unwrap_or_default();
    types.extend(req.query::<Vec<String>>("type").unwrap_or_default());
    (!types.is_empty()).then_some(types)
}

fn model_type_matches(entry: &ox_llm::model_catalog::ModelEntry, types: Option<&[String]>) -> bool {
    let model_type = entry.model_type.as_deref().unwrap_or("chat");
    let Some(types) = types else {
        return matches!(model_type, "chat" | "text");
    };
    types
        .iter()
        .flat_map(|value| value.split(','))
        .any(|requested| !requested.is_empty() && requested.trim() == model_type)
}

/// The `Model.Info` projection of a configured model (required upstream
/// fields; limits default to zero — the endpoint router owns the real
/// routing). `id`
/// and `modelID` are both the bare model id, matching upstream's
/// `Model.Info.default` — clients use `id` as the model identifier when
/// selecting, so a qualified value would leak into requests. The reasoning
/// levels the endpoint advertises become `{id}` variants in catalog order
/// (upstream `Model.Variant` is `{id}` on the wire); a model without
/// advertised levels gets none.
///
/// `limit.context` is the window the *runner* budgets against
/// (`ModelCatalog::window_of`: the report lowered by `[context_caps]`), not the
/// raw report: a client divides its context percentage by this value, so
/// advertising the uncapped window makes the footer disagree with ox's own
/// pressure. `window_of` answers `None` exactly when the entry carries no
/// usable context, which stays zero on the wire.
fn model_info(m: &ox_llm::model_catalog::ModelEntry, catalog: &ModelCatalog) -> ModelInfo {
    ModelInfo {
        id: m.id.clone(),
        model_id: m.id.clone(),
        provider_id: m.provider.clone(),
        name: m.name.clone().unwrap_or_else(|| m.id.clone()),
        model_type: m.model_type.clone().unwrap_or_else(|| "chat".to_owned()),
        capabilities: ModelCapabilities {
            tools: true,
            temperature: m.temperature.unwrap_or(false),
            input: modalities(&m.input_modalities),
            output: modalities(&m.output_modalities),
        },
        variants: if m.reasoning {
            m.supported_reasoning_levels
                .iter()
                .map(|level| ModelVariant {
                    id: level.effort.clone(),
                })
                .collect()
        } else {
            Vec::new()
        },
        time: ModelTime { released: 0 },
        cost: Vec::new(),
        status: "active",
        enabled: true,
        limit: ModelLimit {
            context: catalog
                .window_of_for(&m.provider, &m.id)
                .map_or_else(|| m.context.unwrap_or(0), i64::from),
            input: m.input.unwrap_or(0),
            output: m.output.unwrap_or(0),
        },
    }
}

/// The modalities to advertise for a model.
///
/// The endpoint's own list wins: DeepSeek reports `["text","image"]` for the
/// models that accept images. A listing that states nothing is a listing that
/// makes no claim, so it falls back to `text` — every chat model reads and
/// writes text, and advertising an image input the endpoint never offered
/// would make the client attach one and the request fail.
fn modalities(reported: &[String]) -> Vec<String> {
    if reported.is_empty() {
        vec!["text".to_owned()]
    } else {
        reported.to_vec()
    }
}

/// `model.default` — GET /api/model/default. The model backing sessions
/// without an explicit selection (config `default_model`, else the first
/// `[[models]]` entry); `data: null` when nothing is configured.
#[derive(Serialize)]
struct ModelDefault {
    location: LocationRef,
    data: Option<ModelInfo>,
}

#[handler] // operation_id: model.default
async fn model_default(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(state) = state(depot, res) else {
        return;
    };
    let svc = state.services();
    let data = svc
        .model_catalog
        .default_entry(&svc.config.llm)
        .map(|entry| model_info(&entry, &svc.model_catalog));
    res.render(Json(ModelDefault {
        location: LocationRef {
            directory: compat::directory_of(req),
        },
        data,
    }));
}

// ---------------------------------------------------------------------------
// provider.list — GET /api/provider
// ---------------------------------------------------------------------------

/// Upstream `Provider.Info` (required: id, name, activation, package).
#[derive(Serialize)]
struct ProviderInfo {
    id: String,
    name: String,
    activation: &'static str,
    package: &'static str,
}

/// Upstream `Provider.Info[]` envelope: `{ location: { directory }, data }`.
/// Derived from `[[models]]`: one provider per distinct `provider` id, in
/// first-appearance order. ox never loads npm provider packages; the
/// package value mirrors what an OpenAI-compatible provider uses
/// (`provider.npm` in upstream config).
#[derive(Serialize)]
struct ProviderList {
    location: LocationRef,
    data: Vec<ProviderInfo>,
}

#[handler] // operation_id: provider.list
async fn provider_list(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(state) = state(depot, res) else {
        return;
    };
    let entries = state.services().model_catalog.entries().await;
    let mut data: Vec<ProviderInfo> = Vec::new();
    for m in entries.iter() {
        if data.iter().any(|p| p.id == m.provider) {
            continue;
        }
        // Display name: the builtin's own label when there is one
        // ("deepseek" → "DeepSeek"), else the capitalized id
        // ("moonshot" → "Moonshot").
        let name = match ox_llm::config::builtin(&m.provider) {
            Some(builtin) => builtin.label.to_owned(),
            None => {
                let mut name = m.provider.clone();
                if let Some(first) = name.chars().next() {
                    name = first.to_uppercase().collect::<String>() + &name[first.len_utf8()..];
                }
                name
            }
        };
        data.push(ProviderInfo {
            id: m.provider.clone(),
            name,
            activation: "auto",
            package: "@ai-sdk/openai-compatible",
        });
    }
    res.render(Json(ProviderList {
        location: LocationRef {
            directory: compat::directory_of(req),
        },
        data,
    }));
}

// ---------------------------------------------------------------------------
// agent.list — GET /api/agent
// ---------------------------------------------------------------------------

/// Upstream `Agent.Info` envelope: `{ location: { directory }, data: [...] }`.
/// One entry per built-in agent ([`ox_tools::agent::all`]), in display order;
/// clients filter subagents and hidden entries out of their pickers.
#[derive(Serialize)]
struct AgentList {
    location: LocationRef,
    data: Vec<AgentInfo>,
}

#[derive(Serialize)]
struct AgentInfo {
    id: &'static str,
    name: &'static str,
    request: AgentRequest,
    mode: &'static str,
    hidden: bool,
    /// Static rules from the agent table — the same slice the engine evaluates.
    permissions: &'static [ox_schema::permission::Rule],
}

#[derive(Serialize)]
struct AgentRequest {
    settings: serde_json::Value,
    headers: serde_json::Value,
    body: serde_json::Value,
}

#[handler] // operation_id: agent.list
async fn agent_list(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(_state) = state(depot, res) else {
        return;
    };
    let data: Vec<AgentInfo> = ox_tools::agent::all().iter().map(agent_info).collect();
    res.render(Json(AgentList {
        location: LocationRef {
            directory: compat::directory_of(req),
        },
        data,
    }));
}

/// The wire shape of one agent record. `name` is the id: clients capitalize
/// it for display. `permissions` comes straight from the built-in agent table.
fn agent_info(agent: &'static ox_tools::agent::Agent) -> AgentInfo {
    AgentInfo {
        id: agent.id,
        name: agent.id,
        request: AgentRequest {
            settings: serde_json::json!({}),
            headers: serde_json::json!({}),
            body: serde_json::json!({}),
        },
        mode: match agent.mode {
            ox_tools::agent::Mode::Primary => "primary",
            ox_tools::agent::Mode::Subagent => "subagent",
        },
        hidden: false,
        permissions: agent.permissions,
    }
}

/// Build the salvo router with all `/api` endpoints mounted.
#[must_use]
pub fn build_router(state: AppState) -> Router {
    Router::new()
        .hoop(desktop_cors)
        .hoop(affix_state::inject(state))
        .hoop(reject_when_closing)
        .hoop(authenticate_service)
        // ox-only endpoints live beside `/api`, never under it, so upstream
        // opencode paths stay distinguishable.
        .push(
            Router::with_path("ox")
                .push(Router::with_path("location").post(location_validate))
                .push(Router::with_path("directories").get(directories))
                .push(Router::with_path("lease").get(lease::lease))
                .push(Router::with_path("session/{id}/family").get(family::family))
                .push(Router::with_path("session/{sessionID}/media/{messageID}").get(media::media))
                .push(Router::with_path("responses/webhook").post(responses::webhook)),
        )
        .push(
            Router::with_path("api")
                .hoop(reject_when_closing)
                .push(Router::with_path("info").get(server_info))
                .push(
                    Router::with_path("location")
                        .get(location_get)
                        .push(Router::with_path("reload").post(location_reload)),
                )
                .push(Router::with_path("project").get(project_list))
                .push(
                    Router::with_path("worktree")
                        .get(worktree_list)
                        .post(worktree_create)
                        .delete(worktree_remove)
                        .push(Router::with_path("refresh").post(worktree_refresh)),
                )
                .push(Router::with_path("model").get(model_list))
                .push(Router::with_path("model/default").get(model_default))
                .push(Router::with_path("agent").get(agent_list))
                .push(Router::with_path("event").get(event::subscribe))
                .push(
                    Router::with_path("experimental/mcp/events")
                        .post(mcp_events::subscribe)
                        .push(Router::with_path("webhook").post(mcp_events::webhook)),
                )
                .push(Router::with_path("fs/read/{**path}").get(files::read))
                .push(
                    Router::with_path("vcs")
                        .get(vcs::info)
                        .push(Router::with_path("base").get(vcs::base))
                        .push(Router::with_path("status").get(vcs::status))
                        .push(Router::with_path("branch").get(vcs::branches))
                        .push(Router::with_path("diff").get(vcs::diff))
                        .push(Router::with_path("init").post(vcs::init)),
                )
                .push(compat::mount(Router::new()))
                .push(automation::mount(Router::new()))
                .push(Router::with_path("integration").get(integration::list))
                .push(
                    Router::with_path("integration/{integrationID}/connect/key")
                        .post(integration::connect_key),
                )
                .push(Router::with_path("form").get(form::list))
                .push(
                    Router::with_path("permission")
                        .push(Router::with_path("request").get(permission::request_list))
                        .push(
                            Router::with_path("saved").get(permission::saved_list).push(
                                Router::with_path("{id}")
                                    .patch(permission::saved_update)
                                    .delete(permission::saved_delete),
                            ),
                        ),
                )
                .push(Router::with_path("skill").get(skill::list))
                .push(
                    Router::with_path("experimental/job")
                        .get(job::list)
                        .push(Router::with_path("{id}/cancel").post(job::cancel)),
                )
                .push(
                    Router::with_path("shell")
                        .post(shell::create)
                        .get(shell::list)
                        .push(
                            Router::with_path("{id}")
                                .get(shell::get)
                                .delete(shell::remove),
                        )
                        .push(Router::with_path("{id}/output").get(shell::output)),
                )
                .push(
                    Router::with_path("experimental/session/{sessionID}/wait")
                        .post(session::wait_idle),
                )
                .push(Router::with_path("experimental/session/stats").get(stats::get))
                .push(Router::with_path("experimental/session/import").post(session::import))
                .push(
                    Router::with_path("experimental/session/{sessionID}/export")
                        .get(session::export),
                )
                .push(Router::with_path("experimental/session/{sessionID}/log").get(event::log))
                .push(Router::with_path("session/{sessionID}/synthetic").post(session::synthetic))
                .push(
                    Router::with_path("session")
                        .get(session::list)
                        .post(session::create)
                        .push(Router::with_path("active").get(session::active))
                        .push(
                            Router::with_path("{sessionID}")
                                .get(session::get)
                                .patch(session::update)
                                .delete(session::remove)
                                .push(Router::with_path("fork").post(session::fork))
                                .push(Router::with_path("view").post(session::view))
                                .push(Router::with_path("agent").post(session::switch_agent))
                                .push(Router::with_path("model").post(session::switch_model))
                                .push(
                                    Router::with_path("environment").put(session::set_environment),
                                )
                                .push(
                                    Router::with_path("memory")
                                        .get(session::memory_get)
                                        .post(session::memory_set)
                                        .push(
                                            Router::with_path("clear").post(session::memory_clear),
                                        ),
                                )
                                .push(
                                    Router::with_path("message")
                                        .get(session::message_list)
                                        .push(
                                            Router::with_path("{messageID}")
                                                .get(session::message_get),
                                        ),
                                )
                                .push(Router::with_path("prompt").post(session::prompt))
                                .push(Router::with_path("compact").post(session::compact))
                                .push(
                                    Router::with_path("revert")
                                        .delete(session::revert_clear)
                                        .push(
                                            Router::with_path("stage").post(session::revert_stage),
                                        )
                                        .push(
                                            Router::with_path("commit")
                                                .post(session::revert_commit),
                                        ),
                                )
                                .push(Router::with_path("shell").post(session::shell))
                                .push(Router::with_path("command").post(session::command))
                                .push(Router::with_path("generate").post(session::generate))
                                .push(Router::with_path("move").post(session::move_session))
                                .push(
                                    Router::with_path("inbox").get(session::inbox_list).push(
                                        Router::with_path("{inboxID}")
                                            .patch(session::inbox_update)
                                            .delete(session::inbox_cancel),
                                    ),
                                )
                                .push(Router::with_path("interrupt").post(session::interrupt))
                                .push(Router::with_path("background").post(session::background))
                                .push(
                                    Router::with_path("permission")
                                        .get(session::permission_list)
                                        .push(
                                            Router::with_path("{requestID}")
                                                .get(session::permission_get)
                                                .push(
                                                    Router::with_path("reply")
                                                        .post(session::permission_reply),
                                                ),
                                        ),
                                )
                                .push(
                                    Router::with_path("form")
                                        .get(form::session_list)
                                        .post(form::create)
                                        .push(
                                            Router::with_path("{formID}")
                                                .get(form::get)
                                                .delete(form::cancel)
                                                .push(Router::with_path("reply").post(form::reply)),
                                        ),
                                ),
                        ),
                ),
        )
        .push(Router::with_path("{**rest}").goal(unmatched))
}

/// Fallback for unmatched routes: upstream's Effect HttpApi always answers
/// JSON, never salvo's default HTML 404 page. Log the miss (compat triage)
/// and answer a structured error.
#[handler]
async fn unmatched(req: &mut Request, res: &mut Response) {
    tracing::warn!(method = %req.method(), path = %req.uri().path(), "unmatched route");
    res.status_code(StatusCode::NOT_FOUND);
    res.render(Json(serde_json::json!({
        "_tag": "NotFoundError",
        "message": format!("No route for {} {}", req.method(), req.uri().path()),
    })));
}

#[cfg(test)]
mod auth_tests {
    use super::*;
    use salvo::conn::SocketAddr;

    fn request(address: SocketAddr) -> Request {
        let mut request = Request::new();
        *request.local_addr_mut() = address;
        request
    }

    #[test]
    fn managed_service_authentication_applies_to_network_transports_only() {
        let tcp: SocketAddr = "127.0.0.1:14090"
            .parse::<std::net::SocketAddr>()
            .unwrap()
            .into();
        assert!(service_authentication_required(
            &request(tcp),
            Some("secret")
        ));
        assert!(service_authentication_required(
            &request(SocketAddr::Unknown),
            Some("secret")
        ));
        assert!(!service_authentication_required(
            &request(SocketAddr::Unknown),
            None
        ));
    }

    #[test]
    fn in_process_bridge_requests_skip_managed_service_authentication() {
        let mut request = request(SocketAddr::Unknown);
        assert!(service_authentication_required(&request, Some("secret")));
        request.extensions_mut().insert(InProcessRequest);
        assert!(!service_authentication_required(&request, Some("secret")));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn service_authentication_skips_explicit_unix_socket() {
        let path = std::env::temp_dir().join(format!(
            "ox-api-auth-{}-{}.sock",
            std::process::id(),
            now_millis()
        ));
        let listener = tokio::net::UnixListener::bind(&path).expect("bind test Unix socket");
        let unix: SocketAddr = listener
            .local_addr()
            .expect("read test Unix socket address")
            .into();

        assert!(unix.is_unix());
        assert!(!service_authentication_required(
            &request(unix),
            Some("secret")
        ));

        drop(listener);
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod desktop_tests {
    use super::*;
    use salvo::test::TestClient;

    #[test]
    fn empty_location_uses_the_next_directory_source() {
        let mut request = TestClient::get("http://localhost/api/location")
            .query("location[directory]", "")
            .build();
        assert_eq!(compat::request_directory(&request), None);

        request
            .add_header("x-opencode-directory", "example%20project", true)
            .unwrap();
        assert_eq!(
            compat::request_directory(&request).as_deref(),
            Some("example project")
        );
    }

    #[tokio::test]
    async fn only_the_desktop_origin_receives_preflight_permission() {
        let service = Service::new(Router::new().hoop(desktop_cors).goal(unmatched));
        for origin in ["oc://renderer", "https://example.invalid"] {
            let response = TestClient::options("http://localhost/")
                .add_header("origin", origin, true)
                .add_header("access-control-request-method", "GET", true)
                .add_header(
                    "access-control-request-headers",
                    "x-opencode-capabilities",
                    true,
                )
                .send(&service)
                .await;
            if origin == "oc://renderer" {
                assert_eq!(response.status_code, Some(StatusCode::NO_CONTENT));
                assert_eq!(response.headers()["access-control-allow-origin"], origin);
                assert!(
                    response.headers()["access-control-allow-headers"]
                        .to_str()
                        .unwrap()
                        .split(", ")
                        .any(|name| name == "x-opencode-capabilities")
                );
            } else {
                assert!(
                    !response
                        .headers()
                        .contains_key("access-control-allow-origin")
                );
            }
        }
    }
}
