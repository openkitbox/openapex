//! Session revert orchestration, ported from upstream
//! `packages/core/src/session/revert.ts`.
//!
//! `stage` validates the boundary message, captures the pre-restore tree
//! (or reuses the one a prior stage recorded), restores every file the
//! later steps touched to that step's start tree, diffs the result for the
//! preview, and publishes `session.revert.staged`. `clear` restores the
//! staged files from the recorded original and publishes `cleared`.
//! `commit` only publishes `committed` — the files already moved at stage
//! time. The HTTP layer (`api/session/revert.rs`) owns the busy guard and
//! the wire error mapping; this module owns the file orchestration.

use std::collections::HashMap;
use std::sync::Arc;

use ox_core::event_bus::EventBus;
use ox_db::Db;
use ox_schema::event::{SessionEventData, SessionRevert};
use ox_schema::message::Message;
use ox_schema::support::SnapshotId;

use crate::snapshot::{SnapshotError, SnapshotStore};

/// Why a revert operation could not run. The HTTP layer maps these onto
/// `MessageNotFoundError` (404), `InvalidRequestError` (400), and
/// `UnknownError` (500) respectively.
#[derive(Debug, thiserror::Error)]
pub enum RevertError {
    /// The boundary message does not exist in this session.
    #[error("message not found: {0}")]
    MessageNotFound(String),
    /// A restore path escapes the worktree or a stored tree id is invalid.
    #[error("{0}")]
    Invalid(String),
    /// Any other failure (snapshot store, git, DB, bus).
    #[error("{0}")]
    Other(String),
}

impl From<SnapshotError> for RevertError {
    fn from(error: SnapshotError) -> Self {
        match error {
            SnapshotError::Escape(path) => {
                RevertError::Invalid(format!("path escapes the project: {path}"))
            }
            SnapshotError::Invalid(message) => RevertError::Invalid(message),
            SnapshotError::Other(message) => RevertError::Other(message),
        }
    }
}

impl From<anyhow::Error> for RevertError {
    fn from(error: anyhow::Error) -> Self {
        RevertError::Other(error.to_string())
    }
}

impl From<ox_db::turso::Error> for RevertError {
    fn from(error: ox_db::turso::Error) -> Self {
        RevertError::Other(error.to_string())
    }
}

/// Everything `stage` needs for one operation. Grouped so the signature
/// stays readable as the operation grows; `prior` is the session's
/// currently staged revert (from its `revert` column), if any.
pub struct StageRequest<'a> {
    pub db: &'a Db,
    pub bus: &'a EventBus,
    pub store: &'a Arc<SnapshotStore>,
    pub directory: &'a std::path::Path,
    pub session_id: &'a str,
    pub message_id: &'a str,
    /// `files: false` stages a conversation-only revert (no file moves).
    pub include_files: bool,
    pub prior: Option<&'a SessionRevert>,
}

/// Stage a revert of `session_id` to just before `message_id`.
///
/// `prior`'s recorded snapshot is the undo anchor and its files are
/// restored first, so re-staging never strands the worktree in the prior
/// stage's state (upstream `stage` semantics).
pub async fn stage(request: StageRequest<'_>) -> std::result::Result<SessionRevert, RevertError> {
    let StageRequest {
        db,
        bus,
        store,
        directory,
        session_id,
        message_id,
        include_files,
        prior,
    } = request;
    let plan = plan(db, session_id, message_id).await?;
    let original: Option<SnapshotId> = match prior.and_then(|revert| revert.snapshot.clone()) {
        Some(snapshot) => Some(snapshot),
        // A failed capture is a 500, never a silently snapshot-less stage:
        // without the anchor `clear` could not restore the files.
        None => Some(store.capture(directory).await?),
    };
    let mut restore: HashMap<String, SnapshotId> = HashMap::new();
    if let (Some(original_tree), Some(prior_revert)) = (&original, prior) {
        for file in prior_revert.files.as_deref().unwrap_or(&[]) {
            restore.insert(file.file.clone(), original_tree.clone());
        }
    }
    if include_files {
        for (file, tree) in &plan {
            restore.insert(file.clone(), tree.clone());
        }
    }
    if !restore.is_empty() {
        let targets: Vec<(String, SnapshotId)> = restore.into_iter().collect();
        store.restore(&targets).await?;
    }
    let paths: Vec<String> = if include_files {
        plan.keys().cloned().collect()
    } else {
        Vec::new()
    };
    let files = match &original {
        Some(original_tree) => {
            let to = store.capture(directory).await.unwrap_or_else(|error| {
                tracing::warn!(error = %error, "post-restore snapshot capture failed; previewing against the pre-restore tree");
                original_tree.clone()
            });
            store.diff(original_tree, &to, &paths).await?
        }
        None => Vec::new(),
    };
    let revert = SessionRevert {
        message_id: message_id.to_owned(),
        part_id: None,
        snapshot: original,
        files: Some(files),
    };
    bus.publish(SessionEventData::SessionRevertStaged {
        session_id: session_id.to_owned(),
        revert: revert.clone(),
    })
    .await?;
    Ok(revert)
}

/// Cancel a staged revert: restore its files from the recorded original
/// and publish `session.revert.cleared`. A no-op without a staged revert.
pub async fn clear(
    bus: &EventBus,
    store: &Arc<SnapshotStore>,
    session_id: &str,
    prior: Option<&SessionRevert>,
) -> std::result::Result<(), RevertError> {
    let Some(prior) = prior else {
        return Ok(());
    };
    if let Some(original) = &prior.snapshot {
        let targets: Vec<(String, SnapshotId)> = prior
            .files
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(|file| (file.file.clone(), original.clone()))
            .collect();
        if !targets.is_empty() {
            store.restore(&targets).await?;
        }
    }
    bus.publish(SessionEventData::SessionRevertCleared {
        session_id: session_id.to_owned(),
    })
    .await?;
    Ok(())
}

/// Confirm a staged revert. Publishes `session.revert.committed` with the
/// boundary message id as `to`; a no-op without a staged revert.
pub async fn commit(
    bus: &EventBus,
    session_id: &str,
    prior: Option<&SessionRevert>,
) -> std::result::Result<(), RevertError> {
    let Some(prior) = prior else {
        return Ok(());
    };
    bus.publish(SessionEventData::SessionRevertCommitted {
        session_id: session_id.to_owned(),
        to: prior.message_id.clone(),
    })
    .await?;
    Ok(())
}

/// The restore plan for a boundary: every file touched by assistant steps
/// after `message_id`, mapped to the earliest such step's start tree.
async fn plan(
    db: &Db,
    session_id: &str,
    message_id: &str,
) -> std::result::Result<HashMap<String, SnapshotId>, RevertError> {
    let boundary_seq = {
        let conn = db.acquire().await?;
        let mut stmt = conn
            .prepare("SELECT seq FROM session_message WHERE session_id = ?1 AND id = ?2")
            .await?;
        let row = ox_db::optional(&mut stmt, [session_id, message_id]).await?;
        match row {
            Some(row) => row.get::<i64>(0)?,
            None => return Err(RevertError::MessageNotFound(message_id.to_owned())),
        }
    };
    let rows = {
        let conn = db.acquire().await?;
        let mut stmt = conn
            .prepare(
                "SELECT id, data FROM session_message
                 WHERE session_id = ?1 AND type = 'assistant' AND seq > ?2
                 ORDER BY seq ASC",
            )
            .await?;
        let mut rows = stmt.query((session_id, boundary_seq)).await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push((row.get::<String>(0)?, row.get::<String>(1)?));
        }
        out
    };
    let mut files: HashMap<String, SnapshotId> = HashMap::new();
    for (id, data) in &rows {
        let value: serde_json::Value = match serde_json::from_str(data) {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!(message = %id, error = %error, "skipping undecodable assistant row in revert plan");
                continue;
            }
        };
        let Ok(message) = Message::from_row_data(id, "assistant", value) else {
            tracing::warn!(message = %id, "skipping assistant row that does not decode for revert plan");
            continue;
        };
        let Message::Assistant(msg) = message else {
            continue;
        };
        let Some(snapshot) = msg.snapshot.as_ref() else {
            continue;
        };
        let Some(start) = snapshot.start.as_ref() else {
            continue;
        };
        for file in snapshot.files.as_deref().unwrap_or(&[]) {
            files.entry(file.clone()).or_insert_with(|| start.clone());
        }
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ox_db::Db;

    #[tokio::test]
    async fn stage_unknown_message_is_not_found() {
        let db = Db::open_in_memory().await.expect("memory db");
        let bus = EventBus::new(db.clone());
        // No store needed: the boundary check fails before any file work,
        // but stage() takes a store argument, so build one from a temp repo.
        let dir = std::env::temp_dir().join(format!("ox-revert-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let init = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&dir)
            .output()
            .expect("git init");
        assert!(init.status.success(), "git init failed");
        let store = crate::snapshot::store_for(&dir)
            .await
            .expect("temp repo store");
        let error = stage(StageRequest {
            db: &db,
            bus: &bus,
            store: &store,
            directory: &dir,
            session_id: "ses_missing",
            message_id: "msg_missing",
            include_files: true,
            prior: None,
        })
        .await
        .expect_err("unknown message must fail");
        assert!(
            matches!(error, RevertError::MessageNotFound(_)),
            "expected MessageNotFound, got {error:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
