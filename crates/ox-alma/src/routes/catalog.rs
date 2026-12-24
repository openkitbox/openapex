//! Providers, models, settings, skills, and MCP server catalog endpoints.
//!
//! All provider/model/MCP/skill data is read directly from `ox`'s authoritative
//! live services (`AppState::services()` + `ox_tools::skills::discover`).

use std::path::Path;

use salvo::http::StatusCode;
use salvo::prelude::*;
use serde_json::{Value, json};

use super::{render_error, state};
use crate::types::{format_model_key, model_from_entry, providers_from_entries, skill_from_ox};

/// `GET /api/models` -> `{ "data": AlmaModel[] }`
#[handler]
pub async fn get_models(depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let entries = alma.app.services().model_catalog.entries().await;
    let data: Vec<_> = entries.iter().map(model_from_entry).collect();
    res.render(Json(json!({ "data": data })));
}

/// `GET /api/providers` -> `AlmaProvider[]`
#[handler]
pub async fn get_providers(depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let entries = alma.app.services().model_catalog.entries().await;
    res.render(Json(providers_from_entries(&entries)));
}

/// `GET /api/settings` -> merged settings JSON object
#[handler]
pub async fn get_settings(depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let default_model = resolve_default_model_key(alma).await;
    res.render(Json(alma.settings.snapshot(default_model.as_deref())));
}

/// `PUT /api/settings` -> deep-merge partial UI settings
#[handler]
pub async fn put_settings(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let Ok(patch) = req.parse_json::<Value>().await else {
        render_error(res, StatusCode::BAD_REQUEST, "invalid JSON settings patch");
        return;
    };
    if let Err(error) = alma.settings.update(&patch) {
        render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
        return;
    }
    let default_model = resolve_default_model_key(alma).await;
    let snapshot = alma.settings.snapshot(default_model.as_deref());
    alma.hub.broadcast_settings_changed(&snapshot);
    res.render(Json(snapshot));
}

/// `GET /api/tool-model` -> `{ "model": string | null }`
#[handler]
pub async fn get_tool_model(depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let svc = alma.app.services();
    let model = svc.config.roles.title.clone();
    res.render(Json(json!({ "model": model })));
}

/// `GET /api/skills` -> `{ "skills": AlmaSkill[] }`
#[handler]
pub async fn get_skills(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let root = req
        .query::<String>("workspacePath")
        .filter(|p| !p.trim().is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| alma.app.directory.clone());
    let discovered = ox_tools::skills::discover(&root);
    let skills: Vec<_> = discovered.iter().map(skill_from_ox).collect();
    res.render(Json(json!({ "skills": skills })));
}

/// `GET /api/skills/{id}` -> single skill with full content
#[handler]
pub async fn get_skill_by_id(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let Some(id) = req.param::<String>("id") else {
        render_error(res, StatusCode::BAD_REQUEST, "missing skill id");
        return;
    };
    let discovered = ox_tools::skills::discover(&alma.app.directory);
    let Some(skill) = discovered
        .iter()
        .find(|s| s.id == id || s.name.eq_ignore_ascii_case(&id))
    else {
        render_error(res, StatusCode::NOT_FOUND, "skill not found");
        return;
    };
    let mut val = serde_json::to_value(skill_from_ox(skill)).unwrap_or_else(|_| json!({}));
    if let Value::Object(map) = &mut val {
        map.insert("content".to_owned(), json!(skill.content));
    }
    res.render(Json(val));
}

/// `GET /api/mcp-servers` -> `McpServer[]` derived from `ox`'s live MCP hub
#[handler]
pub async fn get_mcp_servers(depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let servers: Vec<Value> = alma
        .app
        .services()
        .mcp
        .servers()
        .into_iter()
        .map(|s| {
            json!({
                "id": s.name,
                "name": s.name,
                "enabled": true,
                "status": format!("{:?}", s.status).to_lowercase(),
            })
        })
        .collect();
    res.render(Json(servers));
}

/// `GET /api/mcp-client/resources` -> `[]`
#[handler]
pub async fn get_mcp_resources(res: &mut Response) {
    res.render(Json(json!([])));
}

/// Resolve `ox`'s default model into Alma's `"provider:model"` string.
pub(crate) async fn resolve_default_model_key(alma: &crate::AlmaState) -> Option<String> {
    let svc = alma.app.services();
    let entries = svc.model_catalog.entries().await;
    if let Some(configured) = svc.config.llm.default_model.as_deref() {
        if let Some((p, m)) = configured.split_once('/') {
            return Some(format_model_key(p, m));
        }
        if let Some((p, m)) = configured.split_once(':') {
            return Some(format_model_key(p, m));
        }
        if let Some(found) = entries.iter().find(|e| e.id == configured) {
            return Some(format_model_key(&found.provider, &found.id));
        }
    }
    entries
        .first()
        .map(|e| format_model_key(&e.provider, &e.id))
}

/// Check whether `dir` is a valid directory on disk.
pub(crate) fn existing_dir(path: &str) -> Option<&Path> {
    let p = Path::new(path);
    p.is_dir().then_some(p)
}
