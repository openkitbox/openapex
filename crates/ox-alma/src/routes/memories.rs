//! Alma memory endpoints (`/api/memories/*`) backed strictly by
//! `ox_engine::mctx::memory` and `ox_engine::mctx::search`.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use jiff::Timestamp;
use salvo::http::StatusCode;
use salvo::prelude::*;
use serde::Deserialize;
use serde_json::{Value, json};

use ox_engine::mctx::memory::{
    MemoryRow, MemorySource, USER_SCOPE, WriteMemoryOutcome, active_memories, archive_memories,
    numeric_id, projects_with_active_memories, update_memory as mctx_update_memory, user_profile,
    write_memory_with_embedder,
};
use ox_engine::mctx::search::{CompartmentScope, SearchRequest, Source, SourceFilter, search};
use ox_schema::id::now_millis;

use super::{render_error, state};
use crate::AlmaState;
use crate::store;
use crate::types::iso_from_millis;

const DEFAULT_MEMORY_CATEGORY: &str = "ARCHITECTURE";
const USER_PROFILE_CATEGORY: &str = "USER_PROFILE";
const PROJECT_CATEGORIES: [&str; 5] = [
    "PROJECT_RULES",
    "ARCHITECTURE",
    "CONSTRAINTS",
    "CONFIG_VALUES",
    "NAMING",
];
const FLAT_LIST_CAP: usize = 100;
const DEFAULT_PAGE_LIMIT: usize = 20;
const MAX_PAGE_LIMIT: usize = 100;
const DEFAULT_SEARCH_LIMIT: usize = 20;
const MAX_SEARCH_LIMIT: usize = 25;

#[must_use]
fn memory_to_alma(row: &MemoryRow, owner: &str) -> Value {
    let source = match row.source {
        MemorySource::Manual => "manual",
        MemorySource::Historian => "auto",
    };
    let durability = if row.importance >= 80.0 {
        "permanent"
    } else {
        "temporary"
    };
    let user_id = (owner == USER_SCOPE).then_some(USER_SCOPE);
    let ts = iso_from_millis(row.updated_at);
    json!({
        "id": row.id,
        "content": row.content,
        "metadata": {
            "source": source,
            "category": row.category,
            "owner": owner,
            "importance": row.importance,
            "accessCount": row.seen_count,
            "durability": durability,
        },
        "threadId": Value::Null,
        "messageId": Value::Null,
        "userId": user_id,
        "createdAt": ts,
        "updatedAt": ts,
    })
}

async fn collect_memories(
    alma: &AlmaState,
    thread_id: Option<&str>,
) -> Result<Vec<(String, MemoryRow)>> {
    let mut rows: Vec<(String, MemoryRow)> = Vec::new();
    if let Some(tid) = thread_id.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(session) = store::load_session(&alma.app.db, tid).await? {
            let owner = session.directory;
            for row in active_memories(&alma.app.db, &owner).await? {
                rows.push((owner.clone(), row));
            }
        }
    } else {
        for row in user_profile(&alma.app.db).await? {
            rows.push((USER_SCOPE.to_owned(), row));
        }
        for owner in projects_with_active_memories(&alma.app.db).await? {
            if owner == USER_SCOPE {
                continue;
            }
            for row in active_memories(&alma.app.db, &owner).await? {
                rows.push((owner.clone(), row));
            }
        }
    }
    rows.sort_by(|a, b| {
        b.1.updated_at
            .cmp(&a.1.updated_at)
            .then_with(|| numeric_id(&b.1.id).cmp(&numeric_id(&a.1.id)))
            .then_with(|| b.1.id.cmp(&a.1.id))
    });
    Ok(rows)
}

async fn find_active_memory(alma: &AlmaState, id: &str) -> Result<Option<(String, MemoryRow)>> {
    for owner in projects_with_active_memories(&alma.app.db).await? {
        for row in active_memories(&alma.app.db, &owner).await? {
            if row.id == id {
                return Ok(Some((owner, row)));
            }
        }
    }
    Ok(None)
}

fn parse_from_millis(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    trimmed
        .parse::<i64>()
        .ok()
        .or_else(|| {
            trimmed
                .parse::<Timestamp>()
                .ok()
                .map(Timestamp::as_millisecond)
        })
        .or_else(|| {
            (trimmed.len() == 10)
                .then(|| format!("{trimmed}T00:00:00Z").parse::<Timestamp>().ok())
                .flatten()
                .map(Timestamp::as_millisecond)
        })
}

fn parse_nonneg_usize(raw: &str) -> Option<usize> {
    (!raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()))
        .then(|| raw.parse::<usize>().ok())
        .flatten()
}

fn parse_memory_id(req: &Request, res: &mut Response) -> Option<String> {
    let Some(raw) = req.param::<String>("id") else {
        render_error(res, StatusCode::BAD_REQUEST, "missing memory id");
        return None;
    };
    let Ok(parsed) = raw.trim().parse::<i64>() else {
        render_error(res, StatusCode::BAD_REQUEST, "invalid memory id");
        return None;
    };
    Some(parsed.to_string())
}

fn parse_list_pagination(
    raw_limit: Option<&str>,
    raw_offset: Option<&str>,
) -> std::result::Result<Option<(usize, usize)>, &'static str> {
    if raw_limit.is_none() && raw_offset.is_none() {
        return Ok(None);
    }
    let limit = match raw_limit {
        None => DEFAULT_PAGE_LIMIT,
        Some(raw) => match parse_nonneg_usize(raw) {
            Some(n) if (1..=MAX_PAGE_LIMIT).contains(&n) => n,
            _ => return Err("limit must be 1–100"),
        },
    };
    let offset = match raw_offset {
        None => 0,
        Some(raw) => parse_nonneg_usize(raw).ok_or("offset must be a nonnegative integer")?,
    };
    Ok(Some((limit, offset)))
}

fn resolve_create_category(metadata: Option<&Value>) -> &'static str {
    if let Some(cat) = metadata
        .and_then(|m| m.get("category"))
        .and_then(Value::as_str)
        .map(str::trim)
    {
        if cat == USER_PROFILE_CATEGORY {
            return USER_PROFILE_CATEGORY;
        }
        if let Some(&known) = PROJECT_CATEGORIES.iter().find(|&&c| c == cat) {
            return known;
        }
    }
    let requests_user = metadata
        .and_then(|m| m.get("owner"))
        .and_then(Value::as_str)
        .is_some_and(|owner| owner == USER_SCOPE);
    if requests_user {
        USER_PROFILE_CATEGORY
    } else {
        DEFAULT_MEMORY_CATEGORY
    }
}

fn resolve_update_category(owner: &str, metadata: Option<&Value>) -> Option<&'static str> {
    let cat = metadata
        .and_then(|m| m.get("category"))
        .and_then(Value::as_str)
        .map(str::trim)?;
    if owner == USER_SCOPE {
        (cat == USER_PROFILE_CATEGORY).then_some(USER_PROFILE_CATEGORY)
    } else {
        PROJECT_CATEGORIES.iter().copied().find(|&c| c == cat)
    }
}

/// `GET /api/memories`
#[handler]
pub async fn list_memories(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let thread_id = req.query::<String>("threadId");
    let raw_from = req.query::<String>("from");
    let from_ms = match raw_from.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => match parse_from_millis(raw) {
            Some(ms) => Some(ms),
            None => {
                render_error(res, StatusCode::BAD_REQUEST, "invalid from timestamp");
                return;
            }
        },
        None => None,
    };
    let raw_limit = req.query::<String>("limit");
    let raw_offset = req.query::<String>("offset");
    let pagination = match parse_list_pagination(raw_limit.as_deref(), raw_offset.as_deref()) {
        Ok(page) => page,
        Err(message) => {
            render_error(res, StatusCode::BAD_REQUEST, message);
            return;
        }
    };

    let mut rows = match collect_memories(alma, thread_id.as_deref()).await {
        Ok(rows) => rows,
        Err(error) => {
            render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
            return;
        }
    };
    if let Some(min_ms) = from_ms {
        rows.retain(|(_, row)| row.updated_at >= min_ms);
    }

    if let Some((limit, offset)) = pagination {
        let total = rows.len();
        let start = offset.min(total);
        let end = start.saturating_add(limit).min(total);
        let items: Vec<Value> = rows[start..end]
            .iter()
            .map(|(owner, row)| memory_to_alma(row, owner))
            .collect();
        res.render(Json(json!({
            "items": items, "total": total, "limit": limit, "offset": offset,
        })));
    } else {
        let items: Vec<Value> = rows
            .iter()
            .take(FLAT_LIST_CAP)
            .map(|(owner, row)| memory_to_alma(row, owner))
            .collect();
        res.render(Json(items));
    }
}

/// `GET /api/memories/stats`
#[handler]
pub async fn get_memory_stats(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let thread_id = req.query::<String>("threadId");
    let rows = match collect_memories(alma, thread_id.as_deref()).await {
        Ok(rows) => rows,
        Err(error) => {
            render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
            return;
        }
    };
    let (mut manual, mut auto) = (0usize, 0usize);
    for (_, row) in &rows {
        match row.source {
            MemorySource::Manual => manual += 1,
            MemorySource::Historian => auto += 1,
        }
    }
    res.render(Json(json!({
        "total": rows.len(),
        "bySource": { "manual": manual, "auto": auto },
        "byThread": {},
        "activity": 0,
    })));
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateMemoryBody {
    #[serde(default)]
    content: String,
    #[serde(default)]
    metadata: Option<Value>,
    #[serde(default)]
    thread_id: Option<String>,
}

/// `POST /api/memories`
#[handler]
pub async fn create_memory(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let Ok(body) = req.parse_json::<CreateMemoryBody>().await else {
        render_error(res, StatusCode::BAD_REQUEST, "invalid request body");
        return;
    };
    let content = body.content.trim();
    if content.is_empty() {
        render_error(res, StatusCode::BAD_REQUEST, "content is required");
        return;
    }

    let project = match body
        .thread_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(tid) => match store::load_session(&alma.app.db, tid).await {
            Ok(Some(session)) => session.directory,
            Ok(None) => alma.app.directory.to_string_lossy().into_owned(),
            Err(error) => {
                render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
                return;
            }
        },
        None => alma.app.directory.to_string_lossy().into_owned(),
    };
    let category = resolve_create_category(body.metadata.as_ref());
    let embedder = alma.app.services().embedder.clone();
    let id = match write_memory_with_embedder(
        &alma.app.db,
        embedder.as_deref(),
        &project,
        content,
        category,
        now_millis(),
    )
    .await
    {
        Ok((
            WriteMemoryOutcome::Inserted { id }
            | WriteMemoryOutcome::InsertedWithHint { id, .. }
            | WriteMemoryOutcome::ExactDuplicate { id }
            | WriteMemoryOutcome::NearDuplicate { id, .. },
            _,
        )) => id,
        Err(error) => {
            render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
            return;
        }
    };
    let effective_owner = if category == USER_PROFILE_CATEGORY {
        USER_SCOPE
    } else {
        project.as_str()
    };

    match active_memories(&alma.app.db, effective_owner).await {
        Ok(rows) => match rows.into_iter().find(|row| row.id == id) {
            Some(row) => {
                res.status_code(StatusCode::CREATED);
                res.render(Json(memory_to_alma(&row, effective_owner)));
            }
            None => render_error(
                res,
                StatusCode::INTERNAL_SERVER_ERROR,
                "memory missing after create",
            ),
        },
        Err(error) => render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateMemoryBody {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    metadata: Option<Value>,
}

/// `PUT /api/memories/{id}`
#[handler]
pub async fn update_memory(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let Some(id) = parse_memory_id(req, res) else {
        return;
    };
    let Ok(body) = req.parse_json::<UpdateMemoryBody>().await else {
        render_error(res, StatusCode::BAD_REQUEST, "invalid request body");
        return;
    };
    let (owner, existing) = match find_active_memory(alma, &id).await {
        Ok(Some(found)) => found,
        Ok(None) => {
            render_error(res, StatusCode::NOT_FOUND, "memory not found");
            return;
        }
        Err(error) => {
            render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
            return;
        }
    };
    let next_content = match body.content.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                render_error(res, StatusCode::BAD_REQUEST, "content must not be empty");
                return;
            }
            trimmed
        }
        None => existing.content.as_str(),
    };
    let next_category = resolve_update_category(&owner, body.metadata.as_ref());
    match mctx_update_memory(&alma.app.db, &owner, &id, next_content, next_category).await {
        Ok(true) => {}
        Ok(false) => {
            render_error(res, StatusCode::NOT_FOUND, "memory not found");
            return;
        }
        Err(error) => {
            render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
            return;
        }
    }
    match active_memories(&alma.app.db, &owner).await {
        Ok(rows) => match rows.into_iter().find(|row| row.id == id) {
            Some(row) => res.render(Json(memory_to_alma(&row, &owner))),
            None => render_error(res, StatusCode::NOT_FOUND, "memory not found"),
        },
        Err(error) => render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

/// `DELETE /api/memories/{id}`
#[handler]
pub async fn delete_memory(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let Some(id) = parse_memory_id(req, res) else {
        return;
    };
    let (owner, _) = match find_active_memory(alma, &id).await {
        Ok(Some(found)) => found,
        Ok(None) => {
            render_error(res, StatusCode::NOT_FOUND, "memory not found");
            return;
        }
        Err(error) => {
            render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
            return;
        }
    };
    if let Err(error) =
        archive_memories(&alma.app.db, &owner, &[id], Some("deleted via ox-alma")).await
    {
        render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
        return;
    }
    res.status_code(StatusCode::NO_CONTENT);
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchMemoriesBody {
    #[serde(default)]
    query: String,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    thread_id: Option<String>,
}

/// `POST /api/memories/search`
#[handler]
pub async fn search_memories(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let Ok(body) = req.parse_json::<SearchMemoriesBody>().await else {
        render_error(res, StatusCode::BAD_REQUEST, "invalid request body");
        return;
    };
    let query = body.query.trim();
    if query.is_empty() {
        res.render(Json(json!({ "results": [], "rewrittenQuery": "" })));
        return;
    }
    let limit = body
        .limit
        .unwrap_or(DEFAULT_SEARCH_LIMIT)
        .clamp(1, MAX_SEARCH_LIMIT);

    let owners: Vec<String> = match body
        .thread_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(tid) => match store::load_session(&alma.app.db, tid).await {
            Ok(Some(session)) => vec![session.directory, USER_SCOPE.to_owned()],
            Ok(None) => Vec::new(),
            Err(error) => {
                render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
                return;
            }
        },
        None => match projects_with_active_memories(&alma.app.db).await {
            Ok(owners) => owners,
            Err(error) => {
                render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
                return;
            }
        },
    };

    let mut seen: HashSet<String> = HashSet::new();
    let mut matched: Vec<(String, String)> = Vec::new();
    for owner in &owners {
        let request = SearchRequest {
            project: owner.as_str(),
            session_id: "",
            compartment_scope: CompartmentScope::Session,
            query,
            sources: SourceFilter::only(Source::Memory),
            limit,
            from_ms: None,
            to_ms: None,
        };
        let hits = match search(&alma.app.db, None, &request).await {
            Ok(hits) => hits,
            Err(error) => {
                render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
                return;
            }
        };
        for hit in hits {
            if seen.insert(hit.id.clone()) {
                matched.push((hit.scope, hit.id));
            }
        }
    }
    matched.truncate(limit);

    let mut by_owner: HashMap<String, Vec<MemoryRow>> = HashMap::new();
    for (owner, _) in &matched {
        if !by_owner.contains_key(owner) {
            match active_memories(&alma.app.db, owner).await {
                Ok(rows) => {
                    by_owner.insert(owner.clone(), rows);
                }
                Err(error) => {
                    render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
                    return;
                }
            }
        }
    }

    let results: Vec<Value> = matched
        .iter()
        .filter_map(|(owner, id)| {
            by_owner
                .get(owner)
                .and_then(|rows| rows.iter().find(|r| r.id == *id))
                .map(|row| memory_to_alma(row, owner))
        })
        .collect();
    res.render(Json(json!({ "results": results, "rewrittenQuery": query })));
}
