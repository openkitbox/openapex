//! Catalog endpoints the clients probe at startup that ox answers with
//! empty or trivially-derived data. Shapes follow upstream's protocol
//! (`packages/protocol/openapi.json`); semantics are the ox MVP subset —
//! no plugins, commands, skills or forms exist (integrations are real:
//! `src/integration`), MCP is real
//! (src/mcp), and config exposes only the permission/agent rules clients need.
//! Unlike upstream, these endpoints
//! answer 200
//! with empty data for unknown locations instead of 404
//! `LocationNotFoundError` — an ox server owns its directory model, so
//! keep that divergence here rather than "fixing" endpoints piecemeal.

use salvo::prelude::*;
use serde_json::{Map, json};

/// The request's project directory (upstream `location.ts:73-75`):
/// `location[directory]` query, then the percent-encoded
/// `x-opencode-directory` header; `None` lets the caller fall back to the
/// server's own directory.
pub(crate) fn request_directory(req: &Request) -> Option<String> {
    if let Some(directory) = req
        .query::<String>("location[directory]")
        .filter(|directory| !directory.is_empty())
    {
        return Some(directory);
    }
    req.headers()
        .get("x-opencode-directory")
        .and_then(|value| value.to_str().ok())
        .map(percent_decode)
        .filter(|directory| !directory.is_empty())
}

/// The request's project directory, canonicalized when it exists on disk,
/// falling back to the server's directory. Every catalog envelope echoes
/// this one resolved value so responses stay consistent.
pub(crate) fn directory_of(req: &Request) -> String {
    request_directory(req)
        .map(|raw| {
            let path = std::path::PathBuf::from(&raw);
            path.canonicalize().unwrap_or(path).display().to_string()
        })
        .unwrap_or_else(fallback_directory)
}

fn fallback_directory() -> String {
    std::env::current_dir()
        .unwrap_or_default()
        .display()
        .to_string()
}

/// `decodeURIComponent` semantics with upstream's raw fallback: `%XX` byte
/// sequences decoded into a UTF-8 string; malformed input comes back as-is.
pub(crate) fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = (
                std::str::from_utf8(&bytes[index + 1..index + 2]).ok(),
                std::str::from_utf8(&bytes[index + 2..index + 3]).ok(),
            );
            if let (Some(high), Some(low)) = hex
                && let (Ok(high), Ok(low)) =
                    (u8::from_str_radix(high, 16), u8::from_str_radix(low, 16))
            {
                out.push(high * 16 + low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_owned())
}

/// The `{ location: { directory }, data }` envelope catalog endpoints share.
pub(crate) fn envelope(directory: &str, data: serde_json::Value) -> serde_json::Value {
    json!({ "location": { "directory": directory }, "data": data })
}

/// `GET /api/experimental/migration/v1` — upstream `experimental.migration
/// .v1.status`. ox owns its own database; there is nothing to migrate.
#[handler] // operation_id: experimental.migration.v1.status
pub(crate) async fn migration_status(res: &mut Response) {
    res.render(Json(json!({ "status": "completed" })));
}

/// `GET /api/experimental/usage/limits` — upstream `experimental.usage
/// .limits`. Limits come from an OpenCode Console account, which ox does not
/// have, so `data` is `null` (upstream's signed-out answer).
#[handler] // operation_id: experimental.usage.limits
pub(crate) async fn usage_limits(req: &mut Request, res: &mut Response) {
    res.render(Json(envelope(&directory_of(req), serde_json::Value::Null)));
}

/// `GET /api/config` — upstream `config.get`: a bare `Config.Entry[]`. The only
/// document is ox's config file, and its `info` carries the permission rules
/// clients need — never provider keys, db paths or other private config.
/// Upstream's `Config.Entry` has no location field, so the requested directory
/// is echoed as a response header instead of wrapping the array in an envelope.
#[handler] // operation_id: config.get
pub(crate) async fn config_get(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(state) = super::state(depot, res) else {
        return;
    };
    let directory = directory_of(req);
    let _ = res.add_header("x-opencode-directory", directory.as_str(), true);

    let services = state.services();
    let configured = &services.config.permissions.rules;
    let permissions = serde_json::to_value(configured).unwrap_or_else(|error| {
        tracing::error!(%error, "failed to serialize permission rules");
        json!([])
    });
    let mut agents = Map::new();
    for agent in ox_tools::agent::all() {
        let rules = serde_json::to_value(agent.permissions).unwrap_or_else(|error| {
            tracing::error!(agent = agent.id, %error, "failed to serialize agent rules");
            json!([])
        });
        agents.insert(agent.id.into(), json!({ "permissions": rules }));
    }
    res.render(Json(json!([{
        "type": "document",
        "path": state.config_path,
        "info": { "permissions": permissions, "agents": agents },
    }])));
}

/// Wire names omit the slash; the TUI supplies it for display and completion.
pub(super) const AUTOMATION_COMMAND: &str = "automation";

/// `GET /api/command` — upstream `command.list`. `/automation` is a static
/// registry entry; `session.command` injects its prompt into the session.
#[handler] // operation_id: command.list
pub(crate) async fn command_list(req: &mut Request, res: &mut Response) {
    let directory = directory_of(req);
    res.render(Json(envelope(
        &directory,
        json!([{
            "name": AUTOMATION_COMMAND,
            "description": "Manage scheduled and event-driven automations",
        }]),
    )));
}

/// Empty catalog lists: reference / plugin.
/// (`provider` has a real handler in the parent module — the configured
/// model catalog; `integration` lives in `src/integration`.)
macro_rules! empty_catalog {
    ($name:ident, $operation:literal) => {
        #[handler] // operation_id: $operation
        pub(crate) async fn $name(req: &mut Request, res: &mut Response) {
            let directory = directory_of(req);
            res.render(Json(envelope(&directory, json!([]))));
        }
    };
}

empty_catalog!(reference_list, "reference.list");
empty_catalog!(plugin_list, "plugin.list");

/// `POST /api/rpc/{rpcID}/{method}` — upstream `rpc.call`. ox registers no
/// plugin RPCs, so every call gets upstream's unregistered-RPC reply
/// (`core/src/rpc.ts`: `rpc.unavailable`, mapped by `handlers/rpc.ts` to the
/// 400 `RpcError`). The body is never read: `input` is optional upstream, and
/// the answer does not depend on it. The 2.2.1 TUI calls `opencode.goal/get`
/// on every session open and treats any error as "no goal".
#[handler] // operation_id: rpc.call
pub(crate) async fn rpc_call(req: &mut Request, res: &mut Response) {
    let rpc_id = req.param::<String>("rpcID").unwrap_or_default();
    res.status_code(StatusCode::BAD_REQUEST);
    res.render(Json(json!({
        "_tag": "RpcError",
        "type": "rpc.unavailable",
        "message": format!("RPC is unavailable: {rpc_id}"),
    })));
}

/// `GET /api/mcp` — upstream `mcp.list`: every configured server with its
/// live status. The shape is `Mcp.Server[]`; `status` is a tagged object
/// (`{"status":"connected"}` / `{"status":"failed","error":"..."}`).
#[handler] // operation_id: mcp.list
pub(crate) async fn mcp_list(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(state) = super::state(depot, res) else {
        return;
    };
    let directory = directory_of(req);
    let data = serde_json::to_value(state.services().mcp.servers()).unwrap_or_else(|_| json!([]));
    res.render(Json(envelope(&directory, data)));
}

/// `GET /api/mcp/resource` — upstream `mcp.resource.catalog`: the resources
/// and templates discovered from connected servers. Servers without the
/// `resources` capability contribute nothing.
#[handler] // operation_id: mcp.resource.catalog
pub(crate) async fn mcp_resource_catalog(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(state) = super::state(depot, res) else {
        return;
    };
    let directory = directory_of(req);
    let (resources, templates) = state.services().mcp.resources();
    res.render(Json(envelope(
        &directory,
        json!({ "resources": resources, "templates": templates }),
    )));
}

/// Directories skipped by the fs walker (build/VCS noise, never useful in
/// the file picker).
const FS_SKIP: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "dist",
    "build",
    ".next",
    ".cache",
    ".venv",
    "__pycache__",
    ".svn",
];

/// Collect relative file/dir paths under `root`, sorted for deterministic
/// output. Bounded walk: stops at `limit` entries, so very large trees may
/// be truncated silently (the picker is a suggestion surface, not a listing
/// contract).
fn walk(root: &std::path::Path, limit: usize) -> Vec<(String, &'static str)> {
    let mut found = Vec::new();
    let mut frontier = vec![std::path::PathBuf::from("")];
    while let Some(relative) = frontier.pop() {
        let absolute = root.join(&relative);
        let Ok(entries) = std::fs::read_dir(&absolute) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            // Skipped directories are recognised by basename, before `name` is
            // consumed building the relative path.
            if is_dir && FS_SKIP.contains(&name.as_str()) {
                continue;
            }
            // `name` moves into the path at the top level; deeper entries have
            // to format it into `parent/name`.
            let path = if relative.as_os_str().is_empty() {
                name
            } else {
                format!("{}/{name}", relative.display())
            };
            if is_dir {
                // The same string has to live in both the frontier (an owned
                // `PathBuf` for the next `root.join`) and the result, so one
                // copy is unavoidable: `PathBuf::from(&path)` builds the
                // frontier's copy, the original moves into `found`.
                frontier.push(std::path::PathBuf::from(&path));
                found.push((path, "directory"));
            } else {
                found.push((path, "file"));
            }
            if found.len() >= limit {
                found.sort();
                return found;
            }
        }
    }
    found.sort();
    found
}

/// `GET /api/fs/list?location[directory]=X[&path=Y]` — upstream `fs.list`:
/// relative entries under the directory. `path` expands leading `~`, accepts
/// absolute paths as-is, and resolves relative paths against the requested
/// location, never relative to the server process.
#[handler] // operation_id: fs.list
pub(crate) async fn fs_list(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(app) = super::state(depot, res) else {
        return;
    };
    let directory = directory_of(req);
    let raw_path = req.query::<String>("path").unwrap_or_default();
    let root =
        ox_core::home_paths::resolve_workspace_path(std::path::Path::new(&directory), &raw_path);
    let limit = req.query::<usize>("limit").unwrap_or(200).min(2_000);
    // The walk is plain filesystem I/O; keep it off the async workers.
    let entries = app
        .runtime
        .own_blocking(move || walk(&root, limit))
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|(path, kind)| json!({ "path": path, "type": kind }))
        .collect::<Vec<_>>();
    res.render(Json(envelope(&directory, json!(entries))));
}

/// `GET /api/fs/find?location[directory]=X&query=Q[&limit=N]` — upstream
/// `fs.find`: case-insensitive substring match over the walked paths (the
/// @-file picker).
#[handler] // operation_id: fs.find
pub(crate) async fn fs_find(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(app) = super::state(depot, res) else {
        return;
    };
    let directory = directory_of(req);
    let Some(query) = req.query::<String>("query") else {
        res.status_code(StatusCode::BAD_REQUEST);
        res.render(Json(json!({
            "_tag": "InvalidRequestError",
            "message": "Missing query",
        })));
        return;
    };
    let kind = req.query::<String>("type");
    let limit = req.query::<usize>("limit").unwrap_or(20).min(500);
    let needle = query.to_lowercase();
    let root = std::path::PathBuf::from(&directory);
    let entries = app
        .runtime
        .own_blocking(move || walk(&root, 5_000))
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|(path, entry_kind)| {
            path.to_lowercase().contains(&needle)
                && kind.as_deref().is_none_or(|wanted| wanted == *entry_kind)
        })
        .take(limit)
        .map(|(path, kind)| json!({ "path": path, "type": kind }))
        .collect::<Vec<_>>();
    res.render(Json(envelope(&directory, json!(entries))));
}

/// Mount every compat endpoint under the `/api` router.
pub(crate) fn mount(api: Router) -> Router {
    api.push(
        Router::new()
            .push(Router::with_path("config").get(config_get))
            .push(Router::with_path("command").get(command_list))
            .push(Router::with_path("rpc/{rpcID}/{method}").post(rpc_call))
            .push(Router::with_path("mcp").get(mcp_list))
            .push(Router::with_path("mcp/resource").get(mcp_resource_catalog))
            .push(
                Router::with_path("experimental/mcp/{server}/connect")
                    .post(super::mcp::mcp_connect),
            )
            .push(
                Router::with_path("experimental/mcp/{server}/disconnect")
                    .post(super::mcp::mcp_disconnect),
            )
            .push(Router::with_path("provider").get(super::provider_list))
            .push(Router::with_path("reference").get(reference_list))
            .push(Router::with_path("plugin").get(plugin_list))
            .push(Router::with_path("fs/list").get(fs_list))
            .push(Router::with_path("fs/find").get(fs_find))
            .push(Router::with_path("experimental/migration/v1").get(migration_status))
            .push(Router::with_path("experimental/usage/limits").get(usage_limits)),
    )
}
