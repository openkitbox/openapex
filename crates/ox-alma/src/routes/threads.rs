//! Thread (session) CRUD, windowed message reads, turns, title regeneration,
//! context usage, and search endpoints mapped directly onto `ox`'s sessions.

use std::sync::Arc;

use salvo::http::StatusCode;
use salvo::prelude::*;
use serde::Deserialize;
use serde_json::{Value, json};

use ox_schema::event::SessionEventData;
use ox_schema::message::Message as OxMessage;
use ox_schema::support::ModelRef;
use ox_server::api::session::{RootSessionSpec, create_root_session, delete_session_tree};
use ox_tools::session_ops::{SwitchError, switch_model};

use super::{render_error, state};
use crate::store;
use crate::types::{
    AlmaMessage, AlmaThreadWithMessages, ContextUsage, alma_message_from_ox, parse_model_key,
    thread_from_session,
};

const DEFAULT_THREAD_LIST_LIMIT: i64 = 200;

/// `GET /api/threads` -> `AlmaThread[]`
#[handler]
pub async fn list_threads(depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    match store::list_sessions(&alma.app.db, DEFAULT_THREAD_LIST_LIMIT).await {
        Ok(sessions) => {
            let threads: Vec<_> = sessions
                .iter()
                .map(|s| thread_from_session(s, alma.app.runner.is_active(&s.id)))
                .collect();
            res.render(Json(threads));
        }
        Err(error) => render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

/// `GET /api/threads/{id}` (supports `?tail=N` and `?before=msgId&limit=N`)
#[handler]
pub async fn get_thread(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let Some(thread_id) = req.param::<String>("id") else {
        render_error(res, StatusCode::BAD_REQUEST, "missing thread id");
        return;
    };
    let session = match store::load_session(&alma.app.db, &thread_id).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            render_error(res, StatusCode::NOT_FOUND, "thread not found");
            return;
        }
        Err(error) => {
            render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
            return;
        }
    };

    let raw_messages = match store::load_messages(
        &alma.app.db,
        &alma.app.services().tools.live_tool_metadata,
        &thread_id,
    )
    .await
    {
        Ok(msgs) => msgs,
        Err(error) => {
            render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
            return;
        }
    };

    let all_messages = convert_visible_messages(&thread_id, &raw_messages, alma);
    let total = all_messages.len();

    let tail = req.query::<usize>("tail");
    let before = req.query::<String>("before");
    let limit = req.query::<usize>("limit");

    let (messages, offset, total_opt) = slice_window(all_messages, tail, before.as_deref(), limit);
    let thread = thread_from_session(&session, alma.app.runner.is_active(&session.id));
    let _ = total;

    res.render(Json(AlmaThreadWithMessages {
        thread,
        messages,
        messages_offset: offset,
        messages_total: total_opt,
    }));
}

fn convert_visible_messages(
    thread_id: &str,
    raw: &[OxMessage],
    alma: &crate::AlmaState,
) -> Vec<AlmaMessage> {
    let mut out = Vec::new();
    for msg in raw {
        let oid = alma.hub.optimistic_id_for(msg.id());
        if let Some(mut converted) = alma_message_from_ox(thread_id, msg, out.len(), oid.as_deref())
        {
            if let Some((epoch, seq)) = alma.hub.active_watermark(&converted.id) {
                converted
                    .metadata
                    .insert("streamEpoch".to_owned(), json!(epoch));
                converted
                    .metadata
                    .insert("streamSeq".to_owned(), json!(seq));
            }
            out.push(converted);
        }
    }
    out
}

fn slice_window(
    messages: Vec<AlmaMessage>,
    tail: Option<usize>,
    before: Option<&str>,
    limit: Option<usize>,
) -> (Vec<AlmaMessage>, Option<usize>, Option<usize>) {
    let total = messages.len();
    if let Some(anchor_id) = before {
        let count = limit.unwrap_or(40);
        if let Some(pos) = messages.iter().position(|m| m.id == anchor_id) {
            let start = pos.saturating_sub(count);
            return (messages[start..pos].to_vec(), Some(start), Some(total));
        }
        return (Vec::new(), Some(0), Some(total));
    }
    if let Some(tail_n) = tail {
        let start = total.saturating_sub(tail_n);
        return (messages[start..].to_vec(), Some(start), Some(total));
    }
    (messages, None, None)
}

/// `GET /api/threads/{id}/turns` -> `{ "turns": [{ id, text }] }`
#[handler]
pub async fn get_thread_turns(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let Some(thread_id) = req.param::<String>("id") else {
        render_error(res, StatusCode::BAD_REQUEST, "missing thread id");
        return;
    };
    let raw_messages = match store::load_messages(
        &alma.app.db,
        &alma.app.services().tools.live_tool_metadata,
        &thread_id,
    )
    .await
    {
        Ok(msgs) => msgs,
        Err(error) => {
            render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
            return;
        }
    };
    let turns: Vec<Value> = raw_messages
        .iter()
        .filter_map(|msg| match msg {
            OxMessage::User { id, prompt, .. } => {
                let text: String = prompt.text.chars().take(400).collect();
                Some(json!({ "id": id, "text": text }))
            }
            _ => None,
        })
        .collect();
    res.render(Json(json!({ "turns": turns })));
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateThreadBody {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    workspace_id: Option<String>,
    #[serde(default)]
    workspace_path: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<String>,
}

/// `POST /api/threads` -> creates an `ox` session and returns `AlmaThread`
#[handler]
pub async fn create_thread(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let body = req
        .parse_json::<CreateThreadBody>()
        .await
        .unwrap_or_default();

    let directory = resolve_create_directory(alma, &body).await;
    let catalog = alma.app.services().model_catalog.entries().await;
    let model = body
        .model
        .as_deref()
        .and_then(|raw| parse_model_key(raw, &catalog, body.reasoning_effort.as_deref()));

    let created = match create_root_session(
        &alma.app,
        RootSessionSpec {
            session_id: None,
            directory: Some(directory),
            workspace_id: None,
            title: body.title.filter(|t| !t.trim().is_empty()),
            agent: None,
            model,
            metadata: None,
            permissions: None,
        },
    )
    .await
    {
        Ok(created) => created,
        Err(error) => {
            render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
            return;
        }
    };

    match store::load_session(&alma.app.db, &created.session_id).await {
        Ok(Some(row)) => {
            let thread = thread_from_session(&row, false);
            res.status_code(StatusCode::CREATED);
            res.render(Json(thread));
        }
        Ok(None) => render_error(
            res,
            StatusCode::INTERNAL_SERVER_ERROR,
            "session missing after create",
        ),
        Err(error) => render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

async fn is_existing_dir(path: &str) -> bool {
    tokio::fs::metadata(path)
        .await
        .is_ok_and(|meta| meta.is_dir())
}

async fn resolve_create_directory(alma: &crate::AlmaState, body: &CreateThreadBody) -> String {
    if let Some(path) = body.workspace_path.as_deref()
        && is_existing_dir(path).await
    {
        return path.to_owned();
    }
    if let Some(ws_id) = body.workspace_id.as_deref()
        && let Ok(Some(project)) = store::load_project(&alma.app.db, ws_id).await
        && is_existing_dir(&project.worktree).await
    {
        return project.worktree;
    }
    alma.app.directory.to_string_lossy().into_owned()
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateThreadBody {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    archived: Option<bool>,
}

/// `PUT /api/threads/{id}` & `PATCH /api/threads/{id}` -> updates session title/model
#[handler]
pub async fn update_thread(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let Some(thread_id) = req.param::<String>("id") else {
        render_error(res, StatusCode::BAD_REQUEST, "missing thread id");
        return;
    };
    let session = match store::load_session(&alma.app.db, &thread_id).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            render_error(res, StatusCode::NOT_FOUND, "thread not found");
            return;
        }
        Err(error) => {
            render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
            return;
        }
    };
    let body = req
        .parse_json::<UpdateThreadBody>()
        .await
        .unwrap_or_default();

    if let Some(title) = body.title.as_deref().map(str::trim)
        && !title.is_empty()
        && session.title.as_deref() != Some(title)
        && let Err(error) = alma
            .app
            .bus
            .publish(SessionEventData::SessionRenamed {
                session_id: thread_id.clone(),
                title: title.to_owned(),
            })
            .await
    {
        render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
        return;
    }

    if body.model.is_some() || body.reasoning_effort.is_some() {
        let catalog = alma.app.services().model_catalog.entries().await;
        let next = match body.model.as_deref() {
            Some(raw) => parse_model_key(raw, &catalog, body.reasoning_effort.as_deref()),
            None => session
                .model
                .as_deref()
                .and_then(|raw| serde_json::from_str::<ModelRef>(raw).ok())
                .map(|mut m| {
                    m.variant = body
                        .reasoning_effort
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && *s != "off")
                        .map(str::to_owned);
                    m
                }),
        };
        if let Some(model) = next {
            match switch_model(&alma.app.db, &alma.app.bus, &thread_id, model).await {
                Ok(_) => {}
                Err(SwitchError::SessionNotFound(_)) => {
                    render_error(res, StatusCode::NOT_FOUND, "thread not found");
                    return;
                }
                Err(error) => {
                    render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
                    return;
                }
            }
        }
    }

    if let Some(archived) = body.archived {
        let already = session.time_archived.is_some();
        if archived != already {
            let ev = if archived {
                SessionEventData::SessionArchived {
                    session_id: thread_id.clone(),
                }
            } else {
                SessionEventData::SessionUnarchived {
                    session_id: thread_id.clone(),
                }
            };
            if let Err(error) = alma.app.bus.publish(ev).await {
                render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
                return;
            }
        }
    }

    match store::load_session(&alma.app.db, &thread_id).await {
        Ok(Some(updated)) => {
            let thread = thread_from_session(&updated, alma.app.runner.is_active(&updated.id));
            alma.hub.broadcast_thread_updated(&thread);
            res.render(Json(thread));
        }
        Ok(None) => render_error(res, StatusCode::NOT_FOUND, "thread not found"),
        Err(error) => render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

/// `DELETE /api/threads/{id}` -> delegates to `ox`'s authoritative `delete_session_tree`
#[handler]
pub async fn delete_thread(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let Some(thread_id) = req.param::<String>("id") else {
        render_error(res, StatusCode::BAD_REQUEST, "missing thread id");
        return;
    };
    match store::load_session(&alma.app.db, &thread_id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            render_error(res, StatusCode::NOT_FOUND, "thread not found");
            return;
        }
        Err(error) => {
            render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
            return;
        }
    }
    if let Err(error) = delete_session_tree(&alma.app, &thread_id).await {
        render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
        return;
    }
    res.status_code(StatusCode::NO_CONTENT);
}

/// `POST /api/threads/{id}/regenerate-title`
#[handler]
pub async fn regenerate_title(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let Some(thread_id) = req.param::<String>("id") else {
        render_error(res, StatusCode::BAD_REQUEST, "missing thread id");
        return;
    };
    let svc = alma.app.services();
    let db = alma.app.db.clone();
    let bus = alma.app.bus.clone();
    let chat = Arc::clone(&svc.chat);
    let config = Arc::clone(&svc.config);
    let catalog = Arc::clone(&svc.model_catalog);
    let tid = thread_id.clone();
    let _ = alma
        .app
        .runtime
        .own(async move {
            ox_engine::runner::title::generate(db, bus, chat, config, catalog, tid).await;
        })
        .await;
    let title = store::load_session(&alma.app.db, &thread_id)
        .await
        .ok()
        .flatten()
        .and_then(|s| s.title)
        .unwrap_or_else(|| "New Chat".to_owned());
    res.render(Json(json!({ "title": title })));
}

/// `GET /api/threads/{id}/context-usage`
#[handler]
pub async fn get_context_usage(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let Some(thread_id) = req.param::<String>("id") else {
        render_error(res, StatusCode::BAD_REQUEST, "missing thread id");
        return;
    };
    let session = match store::load_session(&alma.app.db, &thread_id).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            render_error(res, StatusCode::NOT_FOUND, "thread not found");
            return;
        }
        Err(error) => {
            render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
            return;
        }
    };

    let svc = alma.app.services();
    let entries = svc.model_catalog.entries().await;
    let query_model = req.query::<String>("model");
    let model_ref = query_model
        .as_deref()
        .and_then(|raw| parse_model_key(raw, &entries, None))
        .or_else(|| {
            session
                .model
                .as_deref()
                .and_then(|raw| serde_json::from_str::<ModelRef>(raw).ok())
        });

    let context_window = model_ref
        .as_ref()
        .and_then(|m| {
            svc.model_catalog
                .window_of_for(&m.provider_id, &m.id)
                .map(i64::from)
                .or_else(|| {
                    entries
                        .iter()
                        .find(|e| e.provider == m.provider_id && e.id == m.id)
                        .and_then(|e| e.context.or(e.input))
                })
        })
        .unwrap_or(200_000);

    let total_tokens = session.tokens_input + session.tokens_cache_read;
    let usage_percent = if context_window > 0 {
        ((total_tokens as f64 / context_window as f64) * 100.0).min(100.0)
    } else {
        0.0
    };

    res.render(Json(ContextUsage {
        usage_percent,
        total_tokens,
        context_window,
        output_reserve: 0,
        compact_window: 0,
        pending_tokens: 0,
    }));
}

/// `GET /api/threads/{id}/context-images`
#[handler]
pub async fn get_context_images(res: &mut Response) {
    res.render(Json(json!({ "images": [] })));
}

/// `GET /api/search/threads?q=...`
#[handler]
pub async fn search_threads(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let q = req.query::<String>("q").unwrap_or_default();
    let trimmed = q.trim();
    if trimmed.is_empty() {
        res.render(Json(json!([])));
        return;
    }
    match store::search_sessions(&alma.app.db, trimmed, 50).await {
        Ok(sessions) => {
            let results: Vec<Value> = sessions
                .iter()
                .map(|s| {
                    let thread = thread_from_session(s, alma.app.runner.is_active(&s.id));
                    let mut val = serde_json::to_value(thread).unwrap_or_else(|_| json!({}));
                    if let Value::Object(map) = &mut val {
                        map.insert("matchCount".to_owned(), json!(1));
                        map.insert("messages".to_owned(), json!([]));
                    }
                    val
                })
                .collect();
            res.render(Json(results));
        }
        Err(error) => render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

/// `GET /api/threads/{id}/goal`
#[handler]
pub async fn get_goal(res: &mut Response) {
    res.render(Json(json!({ "goal": null, "active": false })));
}

/// `GET /api/threads/{id}/loop`
#[handler]
pub async fn get_loop(res: &mut Response) {
    res.render(Json(json!({ "loop": null, "active": false })));
}

/// `GET /api/threads/{id}/file-writes`
#[handler]
pub async fn get_file_writes(res: &mut Response) {
    res.render(Json(json!({ "writes": [] })));
}

/// `GET /api/threads/{id}/diff-stats`
#[handler]
pub async fn get_diff_stats(res: &mut Response) {
    res.render(Json(json!({ "files": 0, "additions": 0, "deletions": 0 })));
}

/// `GET /api/threads/{id}/traces`
#[handler]
pub async fn get_thread_traces(res: &mut Response) {
    res.render(Json(json!({ "traces": [] })));
}

/// `GET /api/messages/{id}/trace`
#[handler]
pub async fn get_message_trace(res: &mut Response) {
    render_error(res, StatusCode::NOT_FOUND, "No trace for message");
}
