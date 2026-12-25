//! Authoritative read queries over `ox_db::Db` and lightweight UI settings
//! persistence for the Alma compatibility layer.
//!
//! Sessions, messages, and projects are NEVER duplicated here: every read goes
//! straight to `ox`'s SQLite tables (`session_v2`, `session_message`, `project`).

use std::path::PathBuf;
use std::sync::RwLock;

use anyhow::{Context as _, Result};
use serde_json::{Map, Value, json};

use ox_db::Db;
use ox_schema::inbox::UserPayload;
use ox_schema::message::{Message as OxMessage, TimeCreated};
use ox_tools::live_tool_metadata::LiveToolMetadata;

/// Projection of a row in `ox`'s `session_v2` table.
#[derive(Debug, Clone)]
pub struct SessionRecord {
    pub id: String,
    pub project_id: String,
    pub parent_id: Option<String>,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub tokens_input: i64,
    pub tokens_output: i64,
    pub tokens_reasoning: i64,
    pub tokens_cache_read: i64,
    pub tokens_cache_write: i64,
    pub directory: String,
    pub title: Option<String>,
    pub time_created: i64,
    pub time_updated: i64,
    pub time_archived: Option<i64>,
}

/// Projection of a row in `ox`'s `project` table.
#[derive(Debug, Clone)]
pub struct ProjectRecord {
    pub id: String,
    pub worktree: String,
    pub vcs: Option<String>,
    pub time_active: i64,
}

/// Narrow lookup locating the owning session and staged revert state for a
/// `session_message` row.
#[derive(Debug, Clone)]
pub struct MessageSessionRecord {
    pub session_id: String,
    pub directory: String,
    pub revert: Option<String>,
}

const SESSION_SQL_COLUMNS: &str = "id, project_id, parent_id, agent, model, \
    tokens_input, tokens_output, tokens_reasoning, tokens_cache_read, tokens_cache_write, \
    directory, title, time_created, time_updated, time_archived";

fn map_session(row: &ox_db::turso::Row) -> ox_db::turso::Result<SessionRecord> {
    Ok(SessionRecord {
        id: row.get(0)?,
        project_id: row.get(1)?,
        parent_id: row.get(2)?,
        agent: row.get(3)?,
        model: row.get(4)?,
        tokens_input: row.get(5)?,
        tokens_output: row.get(6)?,
        tokens_reasoning: row.get(7)?,
        tokens_cache_read: row.get(8)?,
        tokens_cache_write: row.get(9)?,
        directory: row.get(10)?,
        title: row.get(11)?,
        time_created: row.get(12)?,
        time_updated: row.get(13)?,
        time_archived: row.get(14)?,
    })
}

/// List non-archived top-level sessions ordered by most recently updated first.
pub async fn list_sessions(db: &Db, limit: i64) -> Result<Vec<SessionRecord>> {
    let conn = db.acquire().await?;
    let sql = format!(
        "SELECT {SESSION_SQL_COLUMNS} FROM session_v2 \
         WHERE time_archived IS NULL AND parent_id IS NULL \
         ORDER BY time_updated DESC, id DESC LIMIT ?1"
    );
    let mut stmt = conn.prepare(&sql).await?;
    let mut rows = stmt.query((limit,)).await?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().await? {
        out.push(map_session(&row)?);
    }
    Ok(out)
}

/// List sorted distinct non-archived root session IDs belonging to any of
/// `project_ids`.
pub async fn root_session_ids_for_projects(db: &Db, project_ids: &[String]) -> Result<Vec<String>> {
    if project_ids.is_empty() {
        return Ok(Vec::new());
    }
    let conn = db.acquire().await?;
    let mut out = Vec::new();
    for chunk in project_ids.chunks(500) {
        let placeholders = (1..=chunk.len())
            .map(|n| format!("?{n}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT DISTINCT id FROM session_v2 \
             WHERE time_archived IS NULL AND parent_id IS NULL \
             AND project_id IN ({placeholders}) \
             ORDER BY id ASC"
        );
        let params: Vec<ox_db::turso::Value> = chunk
            .iter()
            .map(|id| ox_db::turso::Value::Text(id.clone()))
            .collect();
        let mut stmt = conn.prepare(&sql).await?;
        let mut rows = stmt.query(params).await?;
        while let Some(row) = rows.next().await? {
            out.push(row.get::<String>(0)?);
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// Load a single session by ID.
pub async fn load_session(db: &Db, session_id: &str) -> Result<Option<SessionRecord>> {
    let conn = db.acquire().await?;
    let sql = format!("SELECT {SESSION_SQL_COLUMNS} FROM session_v2 WHERE id = ?1");
    let mut stmt = conn.prepare(&sql).await?;
    let row = ox_db::optional(&mut stmt, (session_id,)).await?;
    row.as_ref()
        .map(map_session)
        .transpose()
        .map_err(Into::into)
}

/// Search non-archived top-level sessions by title substring.
pub async fn search_sessions(db: &Db, query: &str, limit: i64) -> Result<Vec<SessionRecord>> {
    let conn = db.acquire().await?;
    let sql = format!(
        "SELECT {SESSION_SQL_COLUMNS} FROM session_v2 \
         WHERE time_archived IS NULL AND parent_id IS NULL AND title LIKE ?1 \
         ORDER BY time_updated DESC LIMIT ?2"
    );
    let pattern = format!("%{query}%");
    let mut stmt = conn.prepare(&sql).await?;
    let mut rows = stmt.query((pattern, limit)).await?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().await? {
        out.push(map_session(&row)?);
    }
    Ok(out)
}

/// Load all messages for a session in chronological order (`seq ASC`), applying
/// `ox`'s transcript drop overlay and live tool metadata.
pub async fn load_messages(
    db: &Db,
    live_tool_metadata: &LiveToolMetadata,
    session_id: &str,
) -> Result<Vec<OxMessage>> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare(
            "SELECT id, type, data FROM session_message WHERE session_id = ?1 ORDER BY seq ASC",
        )
        .await?;
    let mut rows = stmt.query((session_id,)).await?;
    let mut values: Vec<Value> = Vec::new();
    while let Some(row) = rows.next().await? {
        let message_id: String = row.get(0)?;
        let kind: String = row.get(1)?;
        let data: String = row.get(2)?;
        let mut value: Value =
            serde_json::from_str(&data).context("decode session_message.data")?;
        OxMessage::merge_row_columns(&message_id, &kind, &mut value);
        values.push(value);
    }
    drop(stmt);
    if let Err(error) =
        ox_engine::mctx::tagger::apply_transcript_overlay(db, session_id, &mut values).await
    {
        tracing::warn!(session = %session_id, %error, "drop overlay failed; serving raw transcript");
    }
    let mut messages: Vec<OxMessage> = values
        .into_iter()
        .map(|value| OxMessage::from_merged_row(value).context("decode session message row"))
        .collect::<Result<Vec<_>>>()?;
    live_tool_metadata.overlay(&mut messages);
    Ok(messages)
}

/// Load a single message row by ID within a session, applying `ox`'s
/// transcript drop overlay and live tool metadata via the single producer.
pub async fn load_message(
    db: &Db,
    live_tool_metadata: &LiveToolMetadata,
    session_id: &str,
    message_id: &str,
) -> Result<Option<OxMessage>> {
    ox_server::api::session::load_message_with_overlays(
        db,
        live_tool_metadata,
        session_id,
        message_id,
    )
    .await
}

/// Look up the owning session (plus its directory and staged revert JSON) for
/// `message_id` in `session_message`.
pub async fn find_message_session(
    db: &Db,
    message_id: &str,
) -> Result<Option<MessageSessionRecord>> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare(
            "SELECT s.id, s.directory, s.revert \
             FROM session_message m \
             JOIN session_v2 s ON s.id = m.session_id \
             WHERE m.id = ?1 \
             ORDER BY m.seq DESC LIMIT 1",
        )
        .await?;
    let Some(row) = ox_db::optional(&mut stmt, (message_id,)).await? else {
        return Ok(None);
    };
    Ok(Some(MessageSessionRecord {
        session_id: row.get(0)?,
        directory: row.get(1)?,
        revert: row.get(2)?,
    }))
}

/// Return whether `session_id` has an in-flight compaction either running in
/// `session_message` or queued in `session_inbox`.
pub async fn has_in_flight_compaction(db: &Db, session_id: &str) -> Result<bool> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare(
            "SELECT EXISTS(\
                 SELECT 1 FROM session_message \
                 WHERE session_id = ?1 AND type = 'compaction' \
                   AND json_extract(data, '$.status') = 'running'\
             ) OR EXISTS(\
                 SELECT 1 FROM session_inbox \
                 WHERE session_id = ?1 AND type = 'compaction'\
             )",
        )
        .await?;
    let row = stmt.query_row([session_id]).await?;
    Ok(row.get::<i64>(0)? != 0)
}

/// Load a pending user inbox row by ID within a session (before `InboxDelivered`
/// promotes it to `session_message`), decoded as an [`OxMessage::User`].
pub async fn load_pending_user_inbox_message(
    db: &Db,
    session_id: &str,
    inbox_id: &str,
) -> Result<Option<OxMessage>> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare(
            "SELECT payload, time_created FROM session_inbox \
             WHERE session_id = ?1 AND id = ?2 AND type = 'user'",
        )
        .await?;
    let Some(row) = ox_db::optional(&mut stmt, (session_id, inbox_id)).await? else {
        return Ok(None);
    };
    let raw_payload: String = row.get(0)?;
    let created: i64 = row.get(1)?;
    let payload: UserPayload =
        serde_json::from_str(&raw_payload).context("decode session_inbox.payload")?;
    Ok(Some(OxMessage::User {
        id: inbox_id.to_owned(),
        metadata: payload.metadata,
        time: TimeCreated { created },
        prompt: payload.prompt,
    }))
}

/// List non-archived projects ordered by most recently active first.
pub async fn list_projects(db: &Db) -> Result<Vec<ProjectRecord>> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare(
            "SELECT id, worktree, vcs, time_active FROM project \
             WHERE time_archived IS NULL ORDER BY time_active DESC, time_updated DESC",
        )
        .await?;
    let mut rows = stmt.query(()).await?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().await? {
        out.push(ProjectRecord {
            id: row.get(0)?,
            worktree: row.get(1)?,
            vcs: row.get(2)?,
            time_active: row.get(3)?,
        });
    }
    Ok(out)
}

/// Load a single project by ID.
pub async fn load_project(db: &Db, project_id: &str) -> Result<Option<ProjectRecord>> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare("SELECT id, worktree, vcs, time_active FROM project WHERE id = ?1")
        .await?;
    let Some(row) = ox_db::optional(&mut stmt, (project_id,)).await? else {
        return Ok(None);
    };
    Ok(Some(ProjectRecord {
        id: row.get(0)?,
        worktree: row.get(1)?,
        vcs: row.get(2)?,
        time_active: row.get(3)?,
    }))
}

// ---------------------------------------------------------------------------
// Lightweight Alma UI settings store (~/.ox/alma-settings.json)
// ---------------------------------------------------------------------------

/// Stores UI-only Alma settings (theme, sidebar preferences, etc.) without
/// touching `ox.toml`. Deep-merges partial updates from `PUT /api/settings`.
pub struct SettingsStore {
    path: Option<PathBuf>,
    data: RwLock<Map<String, Value>>,
}

impl SettingsStore {
    /// Load persisted Alma UI settings from `path`, falling back to defaults if
    /// the file does not exist yet.
    #[must_use]
    pub fn load(path: Option<PathBuf>) -> Self {
        let initial = path
            .as_deref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|raw| serde_json::from_str::<Map<String, Value>>(&raw).ok())
            .unwrap_or_default();
        Self {
            path,
            data: RwLock::new(initial),
        }
    }

    /// Return the current settings object merged over Alma's required defaults
    /// and `ox`'s configured default model.
    #[must_use]
    pub fn snapshot(&self, default_model: Option<&str>) -> Value {
        let mut base = default_alma_settings(default_model);
        if let Ok(guard) = self.data.read() {
            deep_merge(&mut base, &Value::Object(guard.clone()));
        }
        base
    }

    /// Deep-merge `patch` into the settings object and best-effort persist it.
    pub fn update(&self, patch: &Value) -> Result<()> {
        let Some(patch_obj) = patch.as_object() else {
            return Ok(());
        };
        let serialized = {
            let mut guard = self
                .data
                .write()
                .map_err(|_| anyhow::anyhow!("settings lock poisoned"))?;
            let mut current = Value::Object(std::mem::take(&mut *guard));
            deep_merge(&mut current, &Value::Object(patch_obj.clone()));
            if let Value::Object(updated) = current {
                *guard = updated;
            }
            serde_json::to_string_pretty(&*guard)?
        };
        if let Some(path) = &self.path {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(path, serialized);
        }
        Ok(())
    }
}

fn default_alma_settings(default_model: Option<&str>) -> Value {
    json!({
        "general": {
            "language": "zh",
            "theme": "system",
            "almaEnabled": true,
            "herdrEnabled": false,
            "analyticsEnabled": false,
            "autoDownloadUpdates": false
        },
        "chat": {
            "defaultModel": default_model.unwrap_or(""),
            "streamResponse": true,
            "autoSaveHistory": true,
            "showTokenUsage": true,
            "enableMarkdown": true,
            "autoCollapseReasoning": true,
            "defaultToolSelection": "auto",
            "defaultSkillSelection": "auto",
            "autoCompact": {
                "enabled": true,
                "threshold": 80,
                "keepRecentMessages": 4
            }
        },
        "agents": {
            "enabled": true,
            "subagents": true,
            "allowSubagentDelegation": true,
            "profiles": []
        },
        "memory": {
            "enabled": false
        },
        "mobileRelay": {
            "enabled": false
        },
        "network": {
            "proxy": { "enabled": false, "type": "http", "host": "", "port": 8080 },
            "requestLog": false
        }
    })
}

fn deep_merge(target: &mut Value, patch: &Value) {
    match (target, patch) {
        (Value::Object(t), Value::Object(p)) => {
            for (k, v) in p {
                match t.get_mut(k) {
                    Some(existing) => deep_merge(existing, v),
                    None => {
                        t.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        (target, patch) => {
            *target = patch.clone();
        }
    }
}
