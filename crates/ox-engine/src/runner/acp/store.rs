//! Persistence for `acp_session` (`MIGRATION_V28`): maps each ox session to
//! its bound remote ACP `(provider, remote_session_id)` and sync watermark.

use anyhow::{Context as _, Result};
use ox_db::Db;
use ox_schema::id;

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
