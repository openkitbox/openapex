//! Dreamer run history persistence and observability/control-plane DTOs.
//!
//! Owns the SQL for `mc_dream_run` and read-only projections of
//! `mc_dream_state`, plus the serializable response types returned by the
//! dreamer status, history, manual-run, and dry-run preview endpoints.

use anyhow::{Context as _, Result};
use ox_db::Db;
use serde::{Deserialize, Serialize};

use super::task::{TaskEntry, TickStatus};
use crate::mctx::memory::MemoryPoolCounts;

#[cfg(test)]
mod tests;

/// Maximum rows retained in `mc_dream_run`; older rows are pruned on insert.
pub const MAX_DREAM_RUN_HISTORY: usize = 200;

/// Default page size for [`recent_runs`] when the caller passes `0`.
pub const DEFAULT_DREAM_RUN_LIMIT: usize = 20;

/// Hard upper bound on [`recent_runs`] page size.
pub const MAX_DREAM_RUN_LIMIT: usize = 100;

/// Serializable summary of one `(project, task)` execution inside a dream run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DreamRunEntry {
    pub project: String,
    pub task: String,
    pub status: String,
    pub detail: Option<String>,
    pub error_class: Option<String>,
}

impl From<&TaskEntry> for DreamRunEntry {
    fn from(entry: &TaskEntry) -> Self {
        let (status, detail, error_class) = match &entry.status {
            TickStatus::Completed { detail } => ("completed", Some(detail.clone()), None),
            TickStatus::Skipped { detail } => ("skipped", Some(detail.clone()), None),
            TickStatus::Failed { class, message } => (
                "failed",
                Some(message.clone()),
                Some(class.as_str().to_owned()),
            ),
            TickStatus::Busy => ("busy", None, None),
        };
        Self {
            project: entry.project.clone(),
            task: entry.task.as_str().to_owned(),
            status: status.to_owned(),
            detail,
            error_class,
        }
    }
}

/// Persisted record of one scheduled tick or manual dreamer run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DreamRunRecord {
    pub id: String,
    pub trigger: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub status: String,
    pub entries: Vec<DreamRunEntry>,
    pub merged: usize,
    pub archived: usize,
    pub purged: usize,
    pub error: Option<String>,
}

/// Aggregate mutation totals collected across one dreamer pass.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct PassTotals {
    pub(super) merged: usize,
    pub(super) archived: usize,
    pub(super) purged: usize,
}

impl DreamRunRecord {
    /// Construct a completed or failed run record from one scheduler pass.
    pub(super) fn from_pass(
        trigger: &str,
        started_at: i64,
        ended_at: i64,
        entries: &[TaskEntry],
        totals: PassTotals,
        purge_error: Option<String>,
    ) -> Self {
        let first_task_error = entries.iter().find_map(|entry| match &entry.status {
            TickStatus::Failed { class, message } => Some(format!(
                "{}/{}: {}: {message}",
                entry.project,
                entry.task.as_str(),
                class.as_str()
            )),
            _ => None,
        });
        let error = purge_error.or(first_task_error);
        let status = if error.is_some() {
            "failed"
        } else {
            "completed"
        };
        Self {
            id: ox_schema::id::id("drm"),
            trigger: trigger.to_owned(),
            started_at,
            ended_at: Some(ended_at),
            status: status.to_owned(),
            entries: entries.iter().map(DreamRunEntry::from).collect(),
            merged: totals.merged,
            archived: totals.archived,
            purged: totals.purged,
            error,
        }
    }
}

/// Read-only snapshot of one `(project, task)` row in `mc_dream_state`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DreamStateRecord {
    pub project: String,
    pub task: String,
    pub last_run_at: Option<i64>,
    pub last_attempt_at: i64,
    pub last_status: Option<String>,
    pub last_error: Option<String>,
    pub consecutive_failures: u32,
    pub rotation_cursor: u32,
}

/// A `(project, task)` pair currently executing inside the dreamer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InFlightEntry {
    pub project: String,
    pub task: String,
}

/// Serializable aggregate counts of the memory pool.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryPoolSummary {
    pub active: usize,
    pub archived: usize,
    pub embedded: usize,
    pub unembedded: usize,
}

impl From<MemoryPoolCounts> for MemoryPoolSummary {
    fn from(counts: MemoryPoolCounts) -> Self {
        Self {
            active: counts.active,
            archived: counts.archived,
            embedded: counts.embedded,
            unembedded: counts.unembedded,
        }
    }
}

/// Live dreamer configuration, in-flight activity, pool counts, and history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DreamerStatus {
    pub enabled: bool,
    pub interval_minutes: u64,
    pub archive_retention_days: u32,
    pub running: bool,
    pub in_flight: Vec<InFlightEntry>,
    pub memory_counts: MemoryPoolSummary,
    pub states: Vec<DreamStateRecord>,
    pub recent_runs: Vec<DreamRunRecord>,
}

/// One proposed memory merge surfaced by a dry-run preview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewMergeProposal {
    pub project: String,
    pub survivor_id: String,
    pub loser_ids: Vec<String>,
    pub reason: String,
    pub content: Option<String>,
    pub category: Option<String>,
}

/// One proposed memory archive surfaced by a dry-run preview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewArchiveProposal {
    pub project: String,
    pub id: String,
    pub reason: String,
}

/// Dry-run consolidation, expiration, and physical purge preview.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DreamPreview {
    pub exact_merges: Vec<PreviewMergeProposal>,
    pub similarity_merges: Vec<PreviewMergeProposal>,
    pub llm_merges: Vec<PreviewMergeProposal>,
    pub llm_archives: Vec<PreviewArchiveProposal>,
    pub llm_batches_planned: usize,
    pub llm_executed: bool,
    pub expirable: usize,
    pub purgeable: usize,
}

/// Persist `run` into `mc_dream_run` and prune rows beyond
/// [`MAX_DREAM_RUN_HISTORY`] inside one transaction.
pub(super) async fn record_run(db: &Db, run: &DreamRunRecord) -> Result<()> {
    let entries_json = serde_json::to_string(&run.entries)
        .with_context(|| format!("serialize dream run entries for {}", run.id))?;
    let params = (
        run.id.as_str(),
        run.trigger.as_str(),
        run.started_at,
        run.ended_at,
        run.status.as_str(),
        entries_json.as_str(),
        i64::try_from(run.merged).unwrap_or(i64::MAX),
        i64::try_from(run.archived).unwrap_or(i64::MAX),
        i64::try_from(run.purged).unwrap_or(i64::MAX),
        run.error.as_deref(),
    );
    let history_cap = i64::try_from(MAX_DREAM_RUN_HISTORY).unwrap_or(i64::MAX);

    let result: Result<()> = async {
        let tx = db.begin().await?;
        tx.execute(
            "INSERT INTO mc_dream_run
                 (id, trigger, started_at, ended_at, status, entries_json,
                  merged, archived, purged, error)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params,
        )
        .await?;
        tx.execute(
            "DELETE FROM mc_dream_run WHERE id NOT IN (
                 SELECT id FROM mc_dream_run ORDER BY started_at DESC, id DESC LIMIT ?1
             )",
            (history_cap,),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }
    .await;
    result.with_context(|| format!("record dream run {}", run.id))
}

/// Load the most recent dream runs ordered by `started_at DESC, id DESC`.
/// `limit == 0` uses [`DEFAULT_DREAM_RUN_LIMIT`]; larger values are clamped to
/// [`MAX_DREAM_RUN_LIMIT`].
pub(super) async fn recent_runs(db: &Db, limit: usize) -> Result<Vec<DreamRunRecord>> {
    let effective = if limit == 0 {
        DEFAULT_DREAM_RUN_LIMIT
    } else {
        limit.min(MAX_DREAM_RUN_LIMIT)
    };
    let limit_i64 = i64::try_from(effective).unwrap_or(i64::MAX);
    let result: Result<Vec<DreamRunRecord>> = async {
        let conn = db.acquire().await?;
        let mut stmt = conn
            .prepare(
                "SELECT id, trigger, started_at, ended_at, status, entries_json,
                        merged, archived, purged, error
                   FROM mc_dream_run ORDER BY started_at DESC, id DESC LIMIT ?1",
            )
            .await?;
        let mut rows = stmt.query((limit_i64,)).await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(read_run_row(&row)?);
        }
        Ok(out)
    }
    .await;
    result.context("load recent dream runs")
}

/// List persisted `mc_dream_state` rows, optionally filtered to one `project`,
/// ordered by `project ASC, task ASC`.
pub(super) async fn list_dream_states(
    db: &Db,
    project: Option<&str>,
) -> Result<Vec<DreamStateRecord>> {
    const COLS: &str = "project, task, last_run_at, last_attempt_at, last_status, \
                        last_error, consecutive_failures, rotation_cursor";
    let result: Result<Vec<DreamStateRecord>> = async {
        let conn = db.acquire().await?;
        match project {
            Some(owner) => {
                let sql = format!(
                    "SELECT {COLS} FROM mc_dream_state WHERE project = ?1 ORDER BY project ASC, task ASC"
                );
                let mut stmt = conn.prepare(&sql).await?;
                let mut rows = stmt.query([owner]).await?;
                collect_state_rows(&mut rows).await
            }
            None => {
                let sql = format!("SELECT {COLS} FROM mc_dream_state ORDER BY project ASC, task ASC");
                let mut stmt = conn.prepare(&sql).await?;
                let mut rows = stmt.query(()).await?;
                collect_state_rows(&mut rows).await
            }
        }
    }
    .await;
    result.context("list dream states")
}

async fn collect_state_rows(rows: &mut ox_db::turso::Rows) -> Result<Vec<DreamStateRecord>> {
    let mut out = Vec::new();
    while let Some(row) = rows.next().await? {
        let consecutive_failures: i64 = row.get(6)?;
        let rotation_cursor: i64 = row.get(7)?;
        out.push(DreamStateRecord {
            project: row.get(0)?,
            task: row.get(1)?,
            last_run_at: row.get(2)?,
            last_attempt_at: row.get(3)?,
            last_status: row.get(4)?,
            last_error: row.get(5)?,
            consecutive_failures: u32::try_from(consecutive_failures).unwrap_or(0),
            rotation_cursor: u32::try_from(rotation_cursor).unwrap_or(0),
        });
    }
    Ok(out)
}

fn read_run_row(row: &ox_db::turso::Row) -> Result<DreamRunRecord> {
    let entries_json: String = row.get(5)?;
    let merged: i64 = row.get(6)?;
    let archived: i64 = row.get(7)?;
    let purged: i64 = row.get(8)?;
    Ok(DreamRunRecord {
        id: row.get(0)?,
        trigger: row.get(1)?,
        started_at: row.get(2)?,
        ended_at: row.get(3)?,
        status: row.get(4)?,
        entries: serde_json::from_str(&entries_json).unwrap_or_default(),
        merged: usize::try_from(merged).unwrap_or(0),
        archived: usize::try_from(archived).unwrap_or(0),
        purged: usize::try_from(purged).unwrap_or(0),
        error: row.get(9)?,
    })
}
