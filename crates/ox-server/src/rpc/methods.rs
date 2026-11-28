//! Static RPC-method to HTTP-handler mapping.
//!
//! The catalog is the only place where a local RPC method is bound to an HTTP
//! request. Every explicit route in `api::build_router` and in the compat and
//! automation mounts has a row; rows without an RPC name are deliberately not
//! exposed over local RPC. `operation_id` comments are not authoritative.

use std::path::Path;

use ox_schema::id::now_millis;
use serde::Serialize;

use crate::api::AppState;

/// The JSON-RPC error `data.field` used when `params.location.directory` is
/// missing or cannot be resolved.
pub(crate) const DIRECTORY_FIELD: &str = "params.location.directory";

/// One catalog row: an RPC name, the HTTP request it maps to, and whether it
/// is part of the local RPC surface. `-` means "no HTTP route".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MethodSpec {
    pub(crate) rpc: Option<&'static str>,
    pub(crate) http: &'static str,
    pub(crate) path: &'static str,
    pub(crate) exposed: bool,
    pub(crate) note: &'static str,
}

const fn route(
    rpc: Option<&'static str>,
    http: &'static str,
    path: &'static str,
    exposed: bool,
    note: &'static str,
) -> MethodSpec {
    MethodSpec {
        rpc,
        http,
        path,
        exposed,
        note,
    }
}

const fn exposed(
    rpc: &'static str,
    http: &'static str,
    path: &'static str,
    note: &'static str,
) -> MethodSpec {
    route(Some(rpc), http, path, true, note)
}

const fn hidden(http: &'static str, path: &'static str, source: &'static str) -> MethodSpec {
    route(None, http, path, false, source)
}

const fn synthetic(rpc: &'static str, note: &'static str) -> MethodSpec {
    route(Some(rpc), "-", "-", true, note)
}

/// Exhaustive snapshot of the explicit routes: 83 API, 14 compat, 6 automation,
/// plus the catch-all goal = 104. Synthetic methods have no HTTP path.
pub(crate) static METHODS: &[MethodSpec] = &[
    // --- plan 3.1: handshake -------------------------------------------------
    synthetic(
        "hello",
        "plan 3.1; directory validated before any other call",
    ),
    // --- /ox (api.rs:1005-1013) ---------------------------------------------
    hidden("POST", "/ox/location", "not exposed (api.rs:1007)"),
    hidden("GET", "/ox/directories", "not exposed (api.rs:1008)"),
    hidden("GET", "/ox/lease", "not exposed (api.rs:1009)"),
    hidden(
        "GET",
        "/ox/session/{id}/family",
        "not exposed (api.rs:1010)",
    ),
    hidden(
        "GET",
        "/ox/session/{sessionID}/media/{messageID}",
        "not exposed (api.rs:1011)",
    ),
    hidden("POST", "/ox/responses/webhook", "not exposed (api.rs:1012)"),
    // --- /api/info, location, project, worktree ------------------------------
    hidden("GET", "/api/info", "not exposed (api.rs:1017)"),
    hidden("GET", "/api/location", "not exposed (api.rs:1019-1020)"),
    hidden("POST", "/api/location/reload", "not exposed (api.rs:1021)"),
    hidden("GET", "/api/project", "not exposed (api.rs:1023)"),
    hidden("GET", "/api/worktree", "not exposed (api.rs:1024-1026)"),
    hidden("POST", "/api/worktree", "not exposed (api.rs:1024-1027)"),
    hidden("DELETE", "/api/worktree", "not exposed (api.rs:1024-1028)"),
    hidden("POST", "/api/worktree/refresh", "not exposed (api.rs:1029)"),
    // --- catalogs and event feed ---------------------------------------------
    hidden("GET", "/api/model", "not exposed (api.rs:1031)"),
    hidden("GET", "/api/model/default", "not exposed (api.rs:1032)"),
    hidden("GET", "/api/agent", "not exposed (api.rs:1033)"),
    exposed(
        "event.subscribe",
        "GET",
        "/api/event",
        "plan 4.3; SSE feed owned by T3",
    ),
    hidden(
        "POST",
        "/api/experimental/mcp/events",
        "not exposed (api.rs:1036-1037)",
    ),
    hidden(
        "POST",
        "/api/experimental/mcp/events/webhook",
        "not exposed (api.rs:1038)",
    ),
    hidden("GET", "/api/fs/read/{**path}", "not exposed (api.rs:1040)"),
    synthetic(
        "event.unsubscribe",
        "plan 4.3; no HTTP route, T3 owns subscriptions",
    ),
    synthetic(
        "request.cancel",
        "plan 4.2; notification, no HTTP route and no reply",
    ),
    // --- /api/vcs (api.rs:1041-1049) -----------------------------------------
    hidden("GET", "/api/vcs", "not exposed (api.rs:1042-1043)"),
    hidden("GET", "/api/vcs/base", "not exposed (api.rs:1044)"),
    hidden("GET", "/api/vcs/status", "not exposed (api.rs:1045)"),
    hidden("GET", "/api/vcs/branch", "not exposed (api.rs:1046)"),
    hidden("GET", "/api/vcs/diff", "not exposed (api.rs:1047)"),
    hidden("POST", "/api/vcs/init", "not exposed (api.rs:1048)"),
    // --- compat mount (compat.rs:331-355) ------------------------------------
    hidden("GET", "/api/config", "not exposed (compat.rs:334)"),
    hidden("GET", "/api/command", "not exposed (compat.rs:335)"),
    hidden(
        "POST",
        "/api/rpc/{rpcID}/{method}",
        "not exposed (compat.rs:336)",
    ),
    hidden("GET", "/api/mcp", "not exposed (compat.rs:337)"),
    hidden("GET", "/api/mcp/resource", "not exposed (compat.rs:338)"),
    hidden(
        "POST",
        "/api/experimental/mcp/{server}/connect",
        "not exposed (compat.rs:339-342)",
    ),
    hidden(
        "POST",
        "/api/experimental/mcp/{server}/disconnect",
        "not exposed (compat.rs:343-346)",
    ),
    hidden("GET", "/api/provider", "not exposed (compat.rs:347)"),
    hidden("GET", "/api/reference", "not exposed (compat.rs:348)"),
    hidden("GET", "/api/plugin", "not exposed (compat.rs:349)"),
    hidden("GET", "/api/fs/list", "not exposed (compat.rs:350)"),
    hidden("GET", "/api/fs/find", "not exposed (compat.rs:351)"),
    hidden(
        "GET",
        "/api/experimental/migration/v1",
        "not exposed (compat.rs:352)",
    ),
    hidden(
        "GET",
        "/api/experimental/usage/limits",
        "not exposed (compat.rs:353)",
    ),
    // --- automation mount (automation.rs:27-40) ------------------------------
    hidden(
        "GET",
        "/api/experimental/automation",
        "not exposed (automation.rs:30)",
    ),
    hidden(
        "POST",
        "/api/experimental/automation",
        "not exposed (automation.rs:31)",
    ),
    hidden(
        "GET",
        "/api/experimental/automation/{id}",
        "not exposed (automation.rs:34)",
    ),
    hidden(
        "DELETE",
        "/api/experimental/automation/{id}",
        "not exposed (automation.rs:35)",
    ),
    hidden(
        "POST",
        "/api/experimental/automation/{id}/pause",
        "not exposed (automation.rs:36)",
    ),
    hidden(
        "POST",
        "/api/experimental/automation/{id}/resume",
        "not exposed (automation.rs:37)",
    ),
    // --- integrations, permissions, skills, jobs, shells ---------------------
    hidden("GET", "/api/integration", "not exposed (api.rs:1052)"),
    hidden(
        "POST",
        "/api/integration/{integrationID}/connect/key",
        "not exposed (api.rs:1053-1056)",
    ),
    exposed("form.list", "GET", "/api/form", "plan 4.4"),
    exposed(
        "permission.list",
        "GET",
        "/api/permission/request",
        "plan 4.4; plan shorthand /api/permission, real route /request",
    ),
    exposed(
        "permission.saved.list",
        "GET",
        "/api/permission/saved",
        "plan 4.4",
    ),
    exposed(
        "permission.saved.clear",
        "DELETE",
        "/api/permission/saved/{id}",
        "plan 4.4; per-id route, no bulk DELETE /saved",
    ),
    hidden(
        "PATCH",
        "/api/permission/saved/{id}",
        "not exposed (api.rs:1064)",
    ),
    hidden("GET", "/api/skill", "not exposed (api.rs:1069)"),
    hidden("GET", "/api/experimental/job", "not exposed (api.rs:1072)"),
    hidden(
        "POST",
        "/api/experimental/job/{id}/cancel",
        "not exposed (api.rs:1073)",
    ),
    hidden("POST", "/api/shell", "not exposed (api.rs:1077)"),
    hidden("GET", "/api/shell", "not exposed (api.rs:1078)"),
    hidden("GET", "/api/shell/{id}", "not exposed (api.rs:1081)"),
    hidden("DELETE", "/api/shell/{id}", "not exposed (api.rs:1082)"),
    hidden("GET", "/api/shell/{id}/output", "not exposed (api.rs:1084)"),
    hidden(
        "POST",
        "/api/experimental/session/{sessionID}/wait",
        "not exposed (api.rs:1087-1089)",
    ),
    hidden(
        "GET",
        "/api/experimental/session/stats",
        "not exposed (api.rs:1090)",
    ),
    hidden(
        "POST",
        "/api/experimental/session/import",
        "not exposed (api.rs:1091)",
    ),
    hidden(
        "GET",
        "/api/experimental/session/{sessionID}/export",
        "not exposed (api.rs:1092-1095)",
    ),
    hidden(
        "GET",
        "/api/experimental/session/{sessionID}/log",
        "not exposed (api.rs:1096)",
    ),
    hidden(
        "POST",
        "/api/session/{sessionID}/synthetic",
        "not exposed (api.rs:1097)",
    ),
    // --- session collection (api.rs:1098-1171) -------------------------------
    exposed("session.list", "GET", "/api/session", "plan 4.1"),
    exposed("session.create", "POST", "/api/session", "plan 4.1"),
    hidden("GET", "/api/session/active", "not exposed (api.rs:1102)"),
    exposed("session.get", "GET", "/api/session/{sessionID}", "plan 4.1"),
    exposed(
        "session.update",
        "PATCH",
        "/api/session/{sessionID}",
        "plan 4.1",
    ),
    exposed(
        "session.delete",
        "DELETE",
        "/api/session/{sessionID}",
        "plan 4.1",
    ),
    hidden(
        "POST",
        "/api/session/{sessionID}/fork",
        "not exposed (api.rs:1108)",
    ),
    hidden(
        "POST",
        "/api/session/{sessionID}/view",
        "not exposed (api.rs:1109)",
    ),
    exposed(
        "session.agent",
        "POST",
        "/api/session/{sessionID}/agent",
        "plan 4.1",
    ),
    exposed(
        "session.model",
        "POST",
        "/api/session/{sessionID}/model",
        "plan 4.1; set only, no GET route in build_router",
    ),
    hidden(
        "PUT",
        "/api/session/{sessionID}/environment",
        "not exposed (api.rs:1113)",
    ),
    hidden(
        "GET",
        "/api/session/{sessionID}/memory",
        "not exposed (api.rs:1117)",
    ),
    hidden(
        "POST",
        "/api/session/{sessionID}/memory",
        "not exposed (api.rs:1118)",
    ),
    hidden(
        "POST",
        "/api/session/{sessionID}/memory/clear",
        "not exposed (api.rs:1120)",
    ),
    hidden(
        "GET",
        "/api/session/{sessionID}/message",
        "not exposed (api.rs:1125)",
    ),
    hidden(
        "GET",
        "/api/session/{sessionID}/message/{messageID}",
        "not exposed (api.rs:1128)",
    ),
    exposed(
        "session.submit",
        "POST",
        "/api/session/{sessionID}/prompt",
        "plan 4.2; enqueue only, inboxID correlates delivery",
    ),
    hidden(
        "POST",
        "/api/session/{sessionID}/compact",
        "not exposed (api.rs:1132)",
    ),
    hidden(
        "POST",
        "/api/session/{sessionID}/shell",
        "not exposed (api.rs:1133)",
    ),
    hidden(
        "POST",
        "/api/session/{sessionID}/command",
        "not exposed (api.rs:1134)",
    ),
    exposed(
        "session.generate",
        "POST",
        "/api/session/{sessionID}/generate",
        "plan 4.1; read-only, data.text/tokens/cost required",
    ),
    hidden(
        "POST",
        "/api/session/{sessionID}/move",
        "not exposed (api.rs:1136)",
    ),
    exposed(
        "session.inbox.list",
        "GET",
        "/api/session/{sessionID}/inbox",
        "plan 4.2",
    ),
    hidden(
        "PATCH",
        "/api/session/{sessionID}/inbox/{inboxID}",
        "not exposed (api.rs:1140)",
    ),
    exposed(
        "session.inbox.cancel",
        "DELETE",
        "/api/session/{sessionID}/inbox/{inboxID}",
        "plan 4.2",
    ),
    exposed(
        "session.interrupt",
        "POST",
        "/api/session/{sessionID}/interrupt",
        "plan 4.2; request/response, unlike request.cancel",
    ),
    hidden(
        "POST",
        "/api/session/{sessionID}/background",
        "not exposed (api.rs:1145)",
    ),
    hidden(
        "GET",
        "/api/session/{sessionID}/permission",
        "not exposed (api.rs:1148)",
    ),
    hidden(
        "GET",
        "/api/session/{sessionID}/permission/{requestID}",
        "not exposed (api.rs:1151)",
    ),
    exposed(
        "permission.reply",
        "POST",
        "/api/session/{sessionID}/permission/{requestID}/reply",
        "plan 4.4; plan shorthand /api/permission/reply, real session-scoped route",
    ),
    hidden(
        "GET",
        "/api/session/{sessionID}/form",
        "not exposed (api.rs:1160)",
    ),
    hidden(
        "POST",
        "/api/session/{sessionID}/form",
        "not exposed (api.rs:1161)",
    ),
    hidden(
        "GET",
        "/api/session/{sessionID}/form/{formID}",
        "not exposed (api.rs:1164)",
    ),
    hidden(
        "DELETE",
        "/api/session/{sessionID}/form/{formID}",
        "not exposed (api.rs:1165)",
    ),
    exposed(
        "form.reply",
        "POST",
        "/api/session/{sessionID}/form/{formID}/reply",
        "plan 4.4; plan shorthand /api/form/reply, real session-scoped route",
    ),
    hidden(
        "ANY",
        "/{**rest}",
        "not exposed (api.rs:1172); unmatched goal",
    ),
];

/// Look up an exposed RPC method. A row that is not exposed cannot be invoked
/// even if its name happens to be present in another catalog entry.
#[must_use]
pub(crate) fn find(name: &str) -> Option<&'static MethodSpec> {
    METHODS.iter().find(|method| {
        let shape_ok = (method.http == "-" && method.path == "-")
            || (method.http != "-" && method.path != "-");
        method.exposed && method.rpc == Some(name) && shape_ok && !method.note.is_empty()
    })
}

/// Resolve the `hello` location exactly as `GET /api/location` does: the raw
/// requested string is echoed verbatim while the canonical path and project ID
/// come from the shared project resolver.
pub(crate) async fn hello_location(
    directory: &str,
    state: &AppState,
) -> Result<HelloLocation, HelloError> {
    if directory.is_empty() {
        return Err(invalid_directory("directory must not be empty".to_owned()));
    }
    let project = crate::project::resolve_project(&state.db, Path::new(directory))
        .await
        .map_err(|error| invalid_directory(format!("project resolution failed: {error}")))?;
    crate::project::activate_project(&state.db, &project.id, now_millis())
        .await
        .map_err(|error| invalid_directory(format!("project activation failed: {error}")))?;
    Ok(HelloLocation {
        directory: directory.to_owned(),
        canonical: project.canonical.to_string_lossy().into_owned(),
        project_id: project.id,
    })
}

fn invalid_directory(message: String) -> HelloError {
    HelloError {
        code: -32602,
        message,
        data: HelloErrorData {
            field: DIRECTORY_FIELD,
        },
    }
}

/// The `result.location` object from plan 3.1.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub(crate) struct HelloLocation {
    pub(crate) directory: String,
    pub(crate) canonical: String,
    #[serde(rename = "projectID")]
    pub(crate) project_id: String,
}

/// A JSON-RPC error object with the invalid-params code and the offending
/// field in `data`.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub(crate) struct HelloError {
    pub(crate) code: i32,
    pub(crate) message: String,
    pub(crate) data: HelloErrorData,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub(crate) struct HelloErrorData {
    pub(crate) field: &'static str,
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use ox_core::config::Config;
    use ox_core::event_bus::EventBus;
    use ox_db::Db;
    use ox_llm::chat_completions::router::EndpointRouter;
    use serde_json::json;

    use super::{DIRECTORY_FIELD, METHODS, find, hello_location};
    use crate::api::AppState;
    use crate::runner;

    async fn test_state(home: &Path) -> AppState {
        let mut config = Config::default();
        config.magic_context.enabled = false;
        config.magic_context.dreamer_enabled = false;
        let db = Db::open_in_memory().await.expect("in-memory database");
        let bus = EventBus::new(db.clone());
        let chat = EndpointRouter::from_config(&config.llm).expect("empty chat router");
        crate::build_state_on_with_bus(
            config,
            Arc::new(chat),
            runner::ToolRegistry::with_builtins(),
            db,
            bus,
            home.to_path_buf(),
        )
        .await
        .expect("test state")
    }

    fn isolated_home(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("ox-rpc-methods-{tag}"));
        std::fs::create_dir_all(&path).expect("isolated home");
        path
    }

    #[test]
    fn catalog_has_unique_exposed_names_and_exhaustive_routes() {
        let mut names = HashSet::new();
        for method in METHODS {
            if method.exposed {
                let name = method.rpc.expect("exposed method has a name");
                assert!(
                    names.insert(name),
                    "duplicate RPC method in catalog: {name}"
                );
            } else {
                assert!(
                    method.rpc.is_none(),
                    "hidden route must not carry an RPC name: {:?}",
                    method.path
                );
            }
        }
        let routes = METHODS.iter().filter(|method| method.path != "-").count();
        // 104 is expanded (method, path) lines: 83 API + 14 compat + 6
        // automation + 1 catch-all; the 48 push/mount call sites in api.rs
        // are not the same count.
        assert_eq!(routes, 104, "83 API + 14 compat + 6 automation + catch-all");
        assert_eq!(names.len(), 22, "plan 3.1 and 4.1-4.4 method count");
        for required in [
            "hello",
            "session.create",
            "session.list",
            "session.get",
            "session.delete",
            "session.update",
            "session.agent",
            "session.model",
            "session.generate",
            "session.submit",
            "session.inbox.list",
            "session.inbox.cancel",
            "session.interrupt",
            "request.cancel",
            "event.subscribe",
            "event.unsubscribe",
            "permission.list",
            "permission.saved.list",
            "permission.saved.clear",
            "permission.reply",
            "form.list",
            "form.reply",
        ] {
            assert!(
                find(required).is_some(),
                "missing required method: {required}"
            );
        }
        assert!(find("session.agent").is_some_and(|m| m.http == "POST"));
        assert!(find("form.reply").is_some_and(|m| m.path.contains("{formID}")));
        assert!(
            find("session.fork").is_none(),
            "hidden route must not resolve"
        );
    }

    #[tokio::test]
    async fn hello_location_echoes_raw_directory_and_returns_canonical_project() {
        let home = isolated_home("ok");
        let work = home.join("work");
        let nested = work.join("nested");
        std::fs::create_dir_all(&nested).expect("work directory");
        let requested = format!("{}/./nested/..", work.display());
        let state = test_state(&home).await;

        let result = hello_location(&requested, &state)
            .await
            .expect("existing directory resolves");
        assert_eq!(
            result.directory, requested,
            "raw directory must be echoed verbatim"
        );
        assert_eq!(
            result.canonical,
            work.canonicalize()
                .expect("canonical work")
                .to_string_lossy(),
            "canonical path must be separate from the echoed input"
        );
        assert!(
            !result.project_id.is_empty(),
            "project ID must be populated"
        );
        let again = hello_location(&requested, &state)
            .await
            .expect("repeat resolution");
        assert_eq!(
            again.project_id, result.project_id,
            "project ID must be stable"
        );
        drop(state);
        std::fs::remove_dir_all(&home).expect("clean isolated home");
    }

    #[tokio::test]
    async fn hello_location_rejects_unknown_directory_with_invalid_params() {
        let home = isolated_home("bad");
        let state = test_state(&home).await;
        let missing = home.join("does-not-exist").to_string_lossy().into_owned();

        let error = hello_location(&missing, &state)
            .await
            .expect_err("unknown directory must fail");
        assert_eq!(error.code, -32602);
        assert_eq!(error.data.field, DIRECTORY_FIELD);
        assert_eq!(
            serde_json::to_value(&error).expect("error serializes"),
            json!({
                "code": -32602,
                "message": error.message,
                "data": { "field": "params.location.directory" },
            })
        );
        let empty = hello_location("", &state)
            .await
            .expect_err("empty directory must not default to server cwd");
        assert_eq!(empty.data.field, DIRECTORY_FIELD);
        drop(state);
        std::fs::remove_dir_all(&home).expect("clean isolated home");
    }
}
