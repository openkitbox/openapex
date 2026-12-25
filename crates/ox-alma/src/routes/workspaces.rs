//! Workspace (project) management, local directory browsing, file reads, and
//! Git status endpoints for Alma's sidebar and Artifact dock.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use salvo::http::StatusCode;
use salvo::prelude::*;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::process::Command;

use super::{render_error, state};
use crate::store;
use crate::types::workspace_from_project;

const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const GIT_TIMEOUT: Duration = Duration::from_secs(10);

/// `GET /api/workspaces` -> `AlmaWorkspace[]`
#[handler]
pub async fn list_workspaces(depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let default_dir = alma.app.directory.to_string_lossy().into_owned();
    let _ = ox_server::project::resolve_project(&alma.app.db, &alma.app.directory).await;

    match store::list_projects(&alma.app.db).await {
        Ok(projects) => {
            let out: Vec<_> = projects
                .iter()
                .map(|p| workspace_from_project(p, p.worktree == default_dir))
                .collect();
            res.render(Json(out));
        }
        Err(error) => render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

/// `GET /api/workspaces/{id}`
#[handler]
pub async fn get_workspace(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let Some(id) = req.param::<String>("id") else {
        render_error(res, StatusCode::BAD_REQUEST, "missing workspace id");
        return;
    };
    let default_dir = alma.app.directory.to_string_lossy().into_owned();
    match store::load_project(&alma.app.db, &id).await {
        Ok(Some(project)) => {
            let is_default = project.worktree == default_dir;
            res.render(Json(workspace_from_project(&project, is_default)));
        }
        Ok(None) => render_error(res, StatusCode::NOT_FOUND, "workspace not found"),
        Err(error) => render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

#[derive(Deserialize)]
struct CreateWorkspaceBody {
    path: String,
}

/// `POST /api/workspaces` -> resolves & registers a directory in `ox`'s `project` table
#[handler]
pub async fn create_workspace(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let Ok(body) = req.parse_json::<CreateWorkspaceBody>().await else {
        render_error(res, StatusCode::BAD_REQUEST, "missing path");
        return;
    };
    let trimmed = body.path.trim().to_owned();
    let is_dir = tokio::fs::metadata(&trimmed)
        .await
        .is_ok_and(|meta| meta.is_dir());
    if !is_dir {
        render_error(res, StatusCode::BAD_REQUEST, "directory does not exist");
        return;
    }
    match ox_server::project::resolve_project(&alma.app.db, Path::new(&trimmed)).await {
        Ok(resolved) => {
            let record = store::ProjectRecord {
                id: resolved.id,
                worktree: resolved.canonical.to_string_lossy().into_owned(),
                vcs: resolved.vcs,
                time_active: ox_schema::id::now_millis(),
            };
            res.status_code(StatusCode::CREATED);
            res.render(Json(workspace_from_project(&record, false)));
        }
        Err(error) => render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

/// `GET /api/workspaces/{id}/git/is-repo`
#[handler]
pub async fn git_is_repo(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let Some(id) = req.param::<String>("id") else {
        render_error(res, StatusCode::BAD_REQUEST, "missing workspace id");
        return;
    };
    let Some(project) = store::load_project(&alma.app.db, &id).await.ok().flatten() else {
        render_error(res, StatusCode::NOT_FOUND, "workspace not found");
        return;
    };
    let is_repo = project.vcs.as_deref() == Some("git")
        || tokio::fs::try_exists(Path::new(&project.worktree).join(".git"))
            .await
            .unwrap_or(false);
    res.render(Json(json!({ "isGitRepo": is_repo })));
}

/// `GET /api/workspaces/{id}/git/status`
#[handler]
pub async fn git_status(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let Some(id) = req.param::<String>("id") else {
        render_error(res, StatusCode::BAD_REQUEST, "missing workspace id");
        return;
    };
    let Some(project) = store::load_project(&alma.app.db, &id).await.ok().flatten() else {
        render_error(res, StatusCode::NOT_FOUND, "workspace not found");
        return;
    };
    let mut cmd = Command::new("git");
    cmd.args([
        "--no-optional-locks",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.quotepath=false",
        "status",
        "--porcelain=v1",
        "-b",
    ])
    .current_dir(&project.worktree)
    .stdin(Stdio::null())
    .stderr(Stdio::null())
    .kill_on_drop(true);
    let output = tokio::time::timeout(GIT_TIMEOUT, cmd.output()).await;
    let Ok(Ok(output)) = output else {
        res.render(Json(json!({
            "isGitRepo": false, "branch": null, "upstream": null,
            "ahead": 0, "behind": 0, "staged": [], "unstaged": [], "conflicted": []
        })));
        return;
    };
    if !output.status.success() {
        res.render(Json(json!({
            "isGitRepo": false, "branch": null, "upstream": null,
            "ahead": 0, "behind": 0, "staged": [], "unstaged": [], "conflicted": []
        })));
        return;
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let mut branch: Option<String> = None;
    let mut staged = Vec::new();
    let mut unstaged = Vec::new();
    let mut conflicted = Vec::new();

    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("## ") {
            let b = rest.split("...").next().unwrap_or(rest).trim();
            if !b.is_empty() {
                branch = Some(b.to_owned());
            }
            continue;
        }
        if line.len() < 4 {
            continue;
        }
        let bytes = line.as_bytes();
        let x = bytes[0] as char;
        let y = bytes[1] as char;
        let file = line[3..].trim();
        if x == 'U' || y == 'U' {
            conflicted.push(json!({ "path": file, "status": "conflicted", "staged": false }));
            continue;
        }
        if x != ' ' && x != '?' {
            staged.push(json!({ "path": file, "status": git_code_label(x), "staged": true }));
        }
        if y != ' ' {
            unstaged.push(json!({ "path": file, "status": git_code_label(y), "staged": false }));
        }
    }

    res.render(Json(json!({
        "isGitRepo": true,
        "branch": branch,
        "upstream": null,
        "ahead": 0,
        "behind": 0,
        "staged": staged,
        "unstaged": unstaged,
        "conflicted": conflicted,
    })));
}

fn git_code_label(code: char) -> &'static str {
    match code {
        'A' => "added",
        'D' => "deleted",
        'R' => "renamed",
        '?' => "untracked",
        _ => "modified",
    }
}

/// `GET /api/workspaces/{id}/files` -> shallow directory listing for the dock
#[handler]
pub async fn list_workspace_files(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let Some(id) = req.param::<String>("id") else {
        render_error(res, StatusCode::BAD_REQUEST, "missing workspace id");
        return;
    };
    let Some(project) = store::load_project(&alma.app.db, &id).await.ok().flatten() else {
        render_error(res, StatusCode::NOT_FOUND, "workspace not found");
        return;
    };
    let root = PathBuf::from(&project.worktree);
    let rel = req.query::<String>("path").unwrap_or_default();
    let result = tokio::task::spawn_blocking(move || {
        let (canon_root, target) = safe_join(&root, &rel)?;
        Some(read_dir_nodes(&canon_root, &target).unwrap_or_default())
    })
    .await;
    match result {
        Ok(Some(entries)) => res.render(Json(entries)),
        Ok(None) => render_error(res, StatusCode::BAD_REQUEST, "invalid path"),
        Err(error) => render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

enum ReadFileOutcome {
    OutsideWorkspace,
    NotFound,
    TooLarge {
        size: u64,
    },
    NotUtf8,
    Ok {
        content: String,
        language: String,
        size: u64,
    },
}

/// `GET /api/workspaces/{id}/file?path=...` -> read one text file safely within workspace
#[handler]
pub async fn read_workspace_file(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let Some(id) = req.param::<String>("id") else {
        render_error(res, StatusCode::BAD_REQUEST, "missing workspace id");
        return;
    };
    let Some(rel) = req.query::<String>("path") else {
        render_error(res, StatusCode::BAD_REQUEST, "missing path query");
        return;
    };
    let Some(project) = store::load_project(&alma.app.db, &id).await.ok().flatten() else {
        render_error(res, StatusCode::NOT_FOUND, "workspace not found");
        return;
    };
    let root = PathBuf::from(&project.worktree);
    let rel_for_io = rel.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        let Some((_canon_root, target)) = safe_join(&root, &rel_for_io) else {
            return ReadFileOutcome::OutsideWorkspace;
        };
        let Ok(meta) = std::fs::metadata(&target) else {
            return ReadFileOutcome::NotFound;
        };
        if meta.len() > MAX_FILE_BYTES {
            return ReadFileOutcome::TooLarge { size: meta.len() };
        }
        match std::fs::read_to_string(&target) {
            Ok(content) => {
                let language = target
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or_default()
                    .to_owned();
                ReadFileOutcome::Ok {
                    content,
                    language,
                    size: meta.len(),
                }
            }
            Err(_) => ReadFileOutcome::NotUtf8,
        }
    })
    .await;

    match outcome {
        Ok(ReadFileOutcome::OutsideWorkspace) => {
            render_error(res, StatusCode::BAD_REQUEST, "path outside workspace");
        }
        Ok(ReadFileOutcome::NotFound) => {
            render_error(res, StatusCode::NOT_FOUND, "file not found");
        }
        Ok(ReadFileOutcome::TooLarge { size }) => {
            res.render(Json(json!({
                "content": "",
                "language": "",
                "path": rel,
                "size": size,
                "tooLarge": true,
            })));
        }
        Ok(ReadFileOutcome::NotUtf8) => {
            render_error(res, StatusCode::BAD_REQUEST, "file is not readable UTF-8");
        }
        Ok(ReadFileOutcome::Ok {
            content,
            language,
            size,
        }) => {
            res.render(Json(json!({
                "content": content,
                "language": language,
                "path": rel,
                "size": size,
            })));
        }
        Err(error) => render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

/// `GET /api/fs/browse?path=...` -> browse local folders for "Add Project"
#[handler]
pub async fn fs_browse(req: &mut Request, res: &mut Response) {
    let home = ox_core::config::user_home();
    let requested = req
        .query::<String>("path")
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.clone());
    let show_hidden = req.query::<bool>("showHidden").unwrap_or(false);

    let browse = tokio::task::spawn_blocking(move || {
        let target = std::fs::canonicalize(&requested).unwrap_or(requested);
        let parent = target.parent().map(|p| p.to_string_lossy().into_owned());
        let mut entries: Vec<Value> = Vec::new();
        if let Ok(read_dir) = std::fs::read_dir(&target) {
            for entry in read_dir.flatten() {
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if !ft.is_dir() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if !show_hidden && name.starts_with('.') {
                    continue;
                }
                entries.push(json!({
                    "name": name,
                    "path": entry.path().to_string_lossy(),
                }));
            }
        }
        entries.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        (target, parent, entries)
    })
    .await;

    match browse {
        Ok((target, parent, entries)) => {
            res.render(Json(json!({
                "path": target.to_string_lossy(),
                "parent": parent,
                "home": home.to_string_lossy(),
                "entries": entries,
                "truncated": false,
                "drives": false,
            })));
        }
        Err(error) => render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

fn safe_join(root: &Path, rel: &str) -> Option<(PathBuf, PathBuf)> {
    let canon_root = std::fs::canonicalize(root).ok()?;
    let trimmed = rel.trim_start_matches('/');
    let joined = if trimmed.is_empty() {
        canon_root.clone()
    } else {
        canon_root.join(trimmed)
    };
    let canon_target = std::fs::canonicalize(joined).ok()?;
    canon_target
        .starts_with(&canon_root)
        .then_some((canon_root, canon_target))
}

fn read_dir_nodes(canon_root: &Path, dir: &Path) -> Option<Vec<Value>> {
    let mut nodes = Vec::new();
    let read_dir = std::fs::read_dir(dir).ok()?;
    for entry in read_dir.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".git" || name == "target" || name == "node_modules" {
            continue;
        }
        let path = entry.path();
        let rel = path
            .strip_prefix(canon_root)
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| name.clone());
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let kind = if meta.is_dir() { "directory" } else { "file" };
        nodes.push(json!({
            "name": name,
            "path": rel,
            "type": kind,
            "size": meta.len(),
        }));
    }
    nodes.sort_by(|a, b| {
        let a_dir = a["type"] == "directory";
        let b_dir = b["type"] == "directory";
        b_dir
            .cmp(&a_dir)
            .then_with(|| a["name"].as_str().cmp(&b["name"].as_str()))
    });
    Some(nodes)
}
