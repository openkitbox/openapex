//! Persistence for `acp_session` (`MIGRATION_V28`): maps each ox session to
//! its bound remote ACP `(provider, remote_session_id)` and sync watermark.

use anyhow::{Context as _, Result};
use ox_db::Db;
use ox_schema::id;
use ox_schema::support::ForkBoundary;

/// One persisted binding between a local ox session and a remote ACP session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AcpSessionBinding {
    pub session_id: String,
    pub provider: String,
    pub remote_session_id: String,
    pub cwd: String,
    pub remote_model: Option<String>,
    pub remote_mode: Option<String>,
    pub capabilities_json: Option<String>,
    pub last_synced_seq: i64,
}

/// Load the ACP session binding for `session_id`, if any.
pub(crate) async fn load(db: &Db, session_id: &str) -> Result<Option<AcpSessionBinding>> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare(
            "SELECT session_id, provider, remote_session_id, cwd, remote_model,
                    remote_mode, capabilities_json, last_synced_seq
             FROM acp_session
             WHERE session_id = ?1",
        )
        .await?;
    let Some(row) = ox_db::optional(&mut stmt, (session_id,)).await? else {
        return Ok(None);
    };
    Ok(Some(AcpSessionBinding {
        session_id: row.get(0)?,
        provider: row.get(1)?,
        remote_session_id: row.get(2)?,
        cwd: row.get(3)?,
        remote_model: row.get(4)?,
        remote_mode: row.get(5)?,
        capabilities_json: row.get(6)?,
        last_synced_seq: row.get(7)?,
    }))
}

/// Insert or replace the ACP session binding for `binding.session_id`.
pub(crate) async fn upsert(db: &Db, binding: &AcpSessionBinding) -> Result<()> {
    let now = id::now_millis();
    let conn = db.acquire_write().await?;
    conn.execute(
        "INSERT INTO acp_session (
            session_id, provider, remote_session_id, cwd, remote_model,
            remote_mode, capabilities_json, last_synced_seq, time_created, time_updated
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)
         ON CONFLICT(session_id) DO UPDATE SET
            provider = excluded.provider,
            remote_session_id = excluded.remote_session_id,
            cwd = excluded.cwd,
            remote_model = excluded.remote_model,
            remote_mode = excluded.remote_mode,
            capabilities_json = excluded.capabilities_json,
            last_synced_seq = excluded.last_synced_seq,
            time_updated = excluded.time_updated",
        (
            binding.session_id.as_str(),
            binding.provider.as_str(),
            binding.remote_session_id.as_str(),
            binding.cwd.as_str(),
            binding.remote_model.as_deref(),
            binding.remote_mode.as_deref(),
            binding.capabilities_json.as_deref(),
            binding.last_synced_seq,
            now,
        ),
    )
    .await
    .context("upsert acp_session binding")?;
    Ok(())
}

/// Advance the sync watermark (and optionally updated model/mode) after a
/// prompt turn completes.
pub(crate) async fn update_after_turn(
    db: &Db,
    session_id: &str,
    last_synced_seq: i64,
    remote_model: Option<&str>,
    remote_mode: Option<&str>,
) -> Result<()> {
    let now = id::now_millis();
    let conn = db.acquire_write().await?;
    conn.execute(
        "UPDATE acp_session
         SET last_synced_seq = ?2,
             remote_model = COALESCE(?3, remote_model),
             remote_mode = COALESCE(?4, remote_mode),
             time_updated = ?5
         WHERE session_id = ?1",
        (session_id, last_synced_seq, remote_model, remote_mode, now),
    )
    .await
    .context("update acp_session sync seq")?;
    Ok(())
}

/// Load the parent session's ACP binding and copied history watermark when
/// `session_id` was forked from the head of a parent session bound to the same
/// `(provider, cwd)`.
///
/// Fails closed (`Ok(None)`) for non-fork sessions, mismatched provider/cwd,
/// mid-history forks, or parents that already have newer turns past the fork
/// boundary so remote `session/fork` never leaks future history.
pub(crate) async fn load_fork_eligible_head(
    db: &Db,
    session_id: &str,
    provider: &str,
    cwd: &str,
) -> Result<Option<(AcpSessionBinding, i64)>> {
    let fork_info: Option<(Option<String>, Option<String>)> = {
        let conn = db.acquire().await?;
        let mut stmt = conn
            .prepare("SELECT fork_session_id, fork_boundary FROM session_v2 WHERE id = ?1")
            .await?;
        match ox_db::optional(&mut stmt, (session_id,)).await? {
            Some(row) => Some((row.get(0)?, row.get(1)?)),
            None => None,
        }
    };

    let Some((Some(parent_id), Some(boundary_json))) = fork_info else {
        return Ok(None);
    };
    let Ok(boundary) = serde_json::from_str::<ForkBoundary>(&boundary_json) else {
        tracing::warn!(
            session = %session_id,
            parent = %parent_id,
            "failed to parse fork_boundary JSON; skipping ACP session/fork"
        );
        return Ok(None);
    };

    let Some(parent) = load(db, &parent_id).await? else {
        return Ok(None);
    };
    if parent.provider != provider || parent.cwd != cwd || parent.last_synced_seq <= 0 {
        return Ok(None);
    }

    let (boundary_message_id, is_before) = match &boundary {
        ForkBoundary::Before { message_id } => (message_id.as_str(), true),
        ForkBoundary::Through { message_id } => (message_id.as_str(), false),
    };

    let conn = db.acquire().await?;
    let mut boundary_stmt = conn
        .prepare("SELECT seq FROM session_message WHERE session_id = ?1 AND id = ?2")
        .await?;
    let Some(boundary_row) = ox_db::optional(
        &mut boundary_stmt,
        (parent_id.as_str(), boundary_message_id),
    )
    .await?
    else {
        return Ok(None);
    };
    let boundary_seq: i64 = boundary_row.get(0)?;

    let mut copied_stmt = conn
        .prepare(if is_before {
            "SELECT seq FROM session_message
             WHERE session_id = ?1 AND seq < ?2
             ORDER BY seq DESC LIMIT 1"
        } else {
            "SELECT seq FROM session_message
             WHERE session_id = ?1 AND seq <= ?2
             ORDER BY seq DESC LIMIT 1"
        })
        .await?;
    let Some(copied_row) =
        ox_db::optional(&mut copied_stmt, (parent_id.as_str(), boundary_seq)).await?
    else {
        return Ok(None);
    };
    let copied_seq: i64 = copied_row.get(0)?;

    if copied_seq < parent.last_synced_seq {
        return Ok(None);
    }

    let mut unsynced_stmt = conn
        .prepare(
            "SELECT 1 FROM session_message
             WHERE session_id = ?1
               AND seq > ?2
               AND seq <= ?3
               AND (
                   type = 'user'
                   OR (
                       type = 'synthetic'
                       AND COALESCE(json_extract(data, '$.metadata.acpNotice'), 0) != 1
                   )
               )
             LIMIT 1",
        )
        .await?;
    if ox_db::optional(
        &mut unsynced_stmt,
        (parent_id.as_str(), parent.last_synced_seq, copied_seq),
    )
    .await?
    .is_some()
    {
        return Ok(None);
    }

    let mut unsettled_stmt = conn
        .prepare(
            "SELECT 1 FROM session_message
             WHERE session_id = ?1
               AND seq <= ?2
               AND (
                   (type = 'assistant' AND json_extract(data, '$.time.completed') IS NULL)
                   OR (type = 'compaction' AND json_extract(data, '$.status') = 'running')
               )
             LIMIT 1",
        )
        .await?;
    if ox_db::optional(&mut unsettled_stmt, (parent_id.as_str(), copied_seq))
        .await?
        .is_some()
    {
        return Ok(None);
    }

    let mut newer_stmt = conn
        .prepare(
            "SELECT 1 FROM session_message
             WHERE session_id = ?1
               AND seq > ?2
               AND type IN ('user', 'assistant', 'synthetic', 'compaction')
             LIMIT 1",
        )
        .await?;
    if ox_db::optional(&mut newer_stmt, (parent_id.as_str(), copied_seq))
        .await?
        .is_some()
    {
        return Ok(None);
    }

    Ok(Some((parent, copied_seq)))
}
