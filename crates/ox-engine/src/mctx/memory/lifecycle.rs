//! Memory lifecycle queries, archive physical purge, and consolidation/dedup
//! row loaders.
//!
//! Kept separate from `memories.rs` to maintain single-responsibility file
//! boundaries while sharing its single-producer SQL predicates
//! ([`EXPIRE_ELIGIBLE_WHERE`]) and monotonic ID guard
//! ([`preserve_memory_max_id`]).

use anyhow::{Context as _, Result};
use ox_core::config::MAX_ARCHIVE_RETENTION_DAYS;
use ox_db::{Db, WriteTx};
use ox_schema::id::now_millis;

use super::MemorySource;
use super::memories::{
    EXPIRE_ELIGIBLE_WHERE, ExpirePolicy, PROMOTED_CONFIRMATION_SIGHTINGS, preserve_memory_max_id,
};

#[cfg(test)]
mod tests;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// Single-producer SQL predicate for physically purgeable archived rows,
/// shared by [`purge_archived_memories`] and [`count_purgeable_archived`].
/// Bind position: `?1 = cutoff_ms`.
const ARCHIVE_PURGEABLE_WHERE: &str =
    "status = 'archived' AND COALESCE(archived_at, updated_at) < ?1";

/// Maximum archived rows physically deleted in a single dreamer pass.
pub const MAX_PURGE_PER_PASS: usize = 500;

/// Epoch-millisecond cutoff below which an archived memory may be physically
/// purged. `0` disables physical purge (`None`); values above
/// [`MAX_ARCHIVE_RETENTION_DAYS`] are clamped and subtraction saturates.
#[must_use]
pub fn archive_retention_cutoff(now_ms: i64, retention_days: u32) -> Option<i64> {
    if retention_days == 0 {
        return None;
    }
    let clamped = retention_days.min(MAX_ARCHIVE_RETENTION_DAYS);
    let window = i64::from(clamped) * DAY_MS;
    Some(now_ms.saturating_sub(window))
}

/// Physically delete up to `limit` archived memories whose archive timestamp is
/// strictly older than `cutoff_ms`, oldest first. Preserves the monotonic ID
/// high-water mark inside the same transaction so purged IDs are never reused.
pub async fn purge_archived_memories(db: &Db, cutoff_ms: i64, limit: usize) -> Result<usize> {
    purge_archived_memories_for(db, None, cutoff_ms, limit).await
}

/// Physically delete up to `limit` archived memories older than `cutoff_ms`,
/// optionally scoped to a single `project` owner so project-scoped manual runs
/// never delete another project's archived rows. Preserves the monotonic ID
/// high-water mark inside the same transaction.
pub async fn purge_archived_memories_for(
    db: &Db,
    project: Option<&str>,
    cutoff_ms: i64,
    limit: usize,
) -> Result<usize> {
    if limit == 0 {
        return Ok(0);
    }
    let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
    let result: Result<usize> = async {
        let tx = db.begin().await?;
        let mut ids: Vec<String> = Vec::new();
        {
            match project {
                Some(owner) => {
                    let select_sql = format!(
                        "SELECT id FROM mc_memory
                          WHERE {ARCHIVE_PURGEABLE_WHERE} AND project = ?2
                          ORDER BY COALESCE(archived_at, updated_at) ASC, CAST(id AS INTEGER) ASC
                          LIMIT ?3"
                    );
                    let mut stmt = tx.prepare(&select_sql).await?;
                    let mut rows = stmt.query((cutoff_ms, owner, limit_i64)).await?;
                    while let Some(row) = rows.next().await? {
                        ids.push(row.get(0)?);
                    }
                }
                None => {
                    let select_sql = format!(
                        "SELECT id FROM mc_memory
                          WHERE {ARCHIVE_PURGEABLE_WHERE}
                          ORDER BY COALESCE(archived_at, updated_at) ASC, CAST(id AS INTEGER) ASC
                          LIMIT ?2"
                    );
                    let mut stmt = tx.prepare(&select_sql).await?;
                    let mut rows = stmt.query((cutoff_ms, limit_i64)).await?;
                    while let Some(row) = rows.next().await? {
                        ids.push(row.get(0)?);
                    }
                }
            }
        }
        if ids.is_empty() {
            tx.rollback().await?;
            return Ok(0);
        }
        // Snapshot the table's max id before deletion so even an upgraded V28
        // database that has not yet written a new memory preserves monotonicity.
        preserve_memory_max_id(&tx, now_millis()).await?;
        let mut deleted = 0usize;
        {
            let mut stmt = tx
                .prepare("DELETE FROM mc_memory WHERE id = ?1 AND status = 'archived'")
                .await?;
            for id in &ids {
                deleted += stmt.execute([id.as_str()]).await? as usize;
            }
        }
        tx.commit().await?;
        Ok(deleted)
    }
    .await;
    result.context("purge archived memories")
}

/// Count archived rows currently eligible for physical purge under `cutoff_ms`,
/// optionally scoped to a single `project` owner. Shares
/// [`ARCHIVE_PURGEABLE_WHERE`] with [`purge_archived_memories`].
pub async fn count_purgeable_archived(
    db: &Db,
    project: Option<&str>,
    cutoff_ms: i64,
) -> Result<usize> {
    let result: Result<usize> = async {
        let conn = db.acquire().await?;
        let count: i64 = match project {
            Some(owner) => {
                let sql = format!(
                    "SELECT count(*) FROM mc_memory WHERE {ARCHIVE_PURGEABLE_WHERE} AND project = ?2"
                );
                let mut stmt = conn.prepare(&sql).await?;
                stmt.query_row((cutoff_ms, owner)).await?.get(0)?
            }
            None => {
                let sql = format!("SELECT count(*) FROM mc_memory WHERE {ARCHIVE_PURGEABLE_WHERE}");
                let mut stmt = conn.prepare(&sql).await?;
                stmt.query_row((cutoff_ms,)).await?.get(0)?
            }
        };
        Ok(usize::try_from(count).unwrap_or(0))
    }
    .await;
    result.context("count purgeable archived memories")
}

/// Count `owner`'s active historian rows eligible for archival under `policy`.
/// Shares [`EXPIRE_ELIGIBLE_WHERE`] with [`super::memories::expire_memories`].
pub async fn count_expirable_memories(
    db: &Db,
    owner: &str,
    policy: &ExpirePolicy<'_>,
) -> Result<usize> {
    let sql = format!("SELECT count(*) FROM mc_memory WHERE {EXPIRE_ELIGIBLE_WHERE}");
    let result: Result<usize> = async {
        let conn = db.acquire().await?;
        let mut stmt = conn.prepare(&sql).await?;
        let count: i64 = stmt
            .query_row((
                owner,
                MemorySource::HISTORIAN,
                PROMOTED_CONFIRMATION_SIGHTINGS,
                policy.unused_before,
                policy.unconfirmed_before,
            ))
            .await?
            .get(0)?;
        Ok(usize::try_from(count).unwrap_or(0))
    }
    .await;
    result.with_context(|| format!("count expirable memories for {owner}"))
}

/// Aggregate active/archived and current-model embedding coverage counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemoryPoolCounts {
    pub active: usize,
    pub archived: usize,
    pub embedded: usize,
    pub unembedded: usize,
}

/// Count active, archived, embedded, and unembedded memories globally or for
/// one `project` owner. When `embed_identity` is `None`, no embedding model is
/// active so `embedded == 0` and `unembedded == active`.
pub async fn memory_pool_counts(
    db: &Db,
    project: Option<&str>,
    embed_identity: Option<&str>,
) -> Result<MemoryPoolCounts> {
    let result: Result<MemoryPoolCounts> = async {
        let conn = db.acquire().await?;
        let (active, archived, embedded): (i64, i64, i64) = match (project, embed_identity) {
            (Some(owner), Some(identity)) => {
                let mut stmt = conn
                    .prepare(
                        "SELECT
                             COALESCE(SUM(CASE WHEN status = 'active' THEN 1 ELSE 0 END), 0),
                             COALESCE(SUM(CASE WHEN status = 'archived' THEN 1 ELSE 0 END), 0),
                             COALESCE(SUM(CASE WHEN status = 'active' AND embedding IS NOT NULL AND embedding_model = ?2 THEN 1 ELSE 0 END), 0)
                           FROM mc_memory
                          WHERE project = ?1",
                    )
                    .await?;
                let row = stmt.query_row((owner, identity)).await?;
                (row.get(0)?, row.get(1)?, row.get(2)?)
            }
            (Some(owner), None) => {
                let mut stmt = conn
                    .prepare(
                        "SELECT
                             COALESCE(SUM(CASE WHEN status = 'active' THEN 1 ELSE 0 END), 0),
                             COALESCE(SUM(CASE WHEN status = 'archived' THEN 1 ELSE 0 END), 0)
                           FROM mc_memory
                          WHERE project = ?1",
                    )
                    .await?;
                let row = stmt.query_row([owner]).await?;
                (row.get(0)?, row.get(1)?, 0)
            }
            (None, Some(identity)) => {
                let mut stmt = conn
                    .prepare(
                        "SELECT
                             COALESCE(SUM(CASE WHEN status = 'active' THEN 1 ELSE 0 END), 0),
                             COALESCE(SUM(CASE WHEN status = 'archived' THEN 1 ELSE 0 END), 0),
                             COALESCE(SUM(CASE WHEN status = 'active' AND embedding IS NOT NULL AND embedding_model = ?1 THEN 1 ELSE 0 END), 0)
                           FROM mc_memory",
                    )
                    .await?;
                let row = stmt.query_row([identity]).await?;
                (row.get(0)?, row.get(1)?, row.get(2)?)
            }
            (None, None) => {
                let mut stmt = conn
                    .prepare(
                        "SELECT
                             COALESCE(SUM(CASE WHEN status = 'active' THEN 1 ELSE 0 END), 0),
                             COALESCE(SUM(CASE WHEN status = 'archived' THEN 1 ELSE 0 END), 0)
                           FROM mc_memory",
                    )
                    .await?;
                let row = stmt.query_row(()).await?;
                (row.get(0)?, row.get(1)?, 0)
            }
        };
        let active = usize::try_from(active).unwrap_or(0);
        let archived = usize::try_from(archived).unwrap_or(0);
        let embedded = usize::try_from(embedded).unwrap_or(0).min(active);
        Ok(MemoryPoolCounts {
            active,
            archived,
            embedded,
            unembedded: active.saturating_sub(embedded),
        })
    }
    .await;
    result.context("count memory pool totals")
}

/// One active memory with metadata and optional current-model embedding for
/// the dreamer's consolidation planner.
#[derive(Debug, Clone, PartialEq)]
pub struct CurateRow {
    pub id: String,
    pub category: String,
    pub content: String,
    pub source: MemorySource,
    pub seen_count: i64,
    pub importance: f64,
    pub updated_at: i64,
    pub last_used_at: i64,
    pub embedding: Option<Vec<f32>>,
}

/// Load `owner`'s active memories for consolidation, decoding stored vectors
/// only when they match `embed_identity`.
pub async fn active_memories_for_curate(
    db: &Db,
    owner: &str,
    embed_identity: Option<&str>,
) -> Result<Vec<CurateRow>> {
    let result: Result<Vec<CurateRow>> = async {
        let conn = db.acquire().await?;
        let mut out = Vec::new();
        match embed_identity {
            Some(identity) => {
                let mut stmt = conn
                    .prepare(
                        "SELECT id, category, content, source, seen_count, importance,
                                updated_at, last_used_at,
                                CASE WHEN embedding_model = ?2 THEN embedding ELSE NULL END
                           FROM mc_memory
                          WHERE project = ?1 AND status = 'active'
                          ORDER BY CAST(id AS INTEGER)",
                    )
                    .await?;
                let mut rows = stmt.query((owner, identity)).await?;
                while let Some(row) = rows.next().await? {
                    let source: String = row.get(3)?;
                    let blob: Option<Vec<u8>> = row.get(8)?;
                    out.push(CurateRow {
                        id: row.get(0)?,
                        category: row.get(1)?,
                        content: row.get(2)?,
                        source: MemorySource::parse(&source),
                        seen_count: row.get(4)?,
                        importance: row.get(5)?,
                        updated_at: row.get(6)?,
                        last_used_at: row.get(7)?,
                        embedding: blob.map(|bytes| crate::mctx::embed::from_blob(&bytes)),
                    });
                }
            }
            None => {
                let mut stmt = conn
                    .prepare(
                        "SELECT id, category, content, source, seen_count, importance,
                                updated_at, last_used_at
                           FROM mc_memory
                          WHERE project = ?1 AND status = 'active'
                          ORDER BY CAST(id AS INTEGER)",
                    )
                    .await?;
                let mut rows = stmt.query([owner]).await?;
                while let Some(row) = rows.next().await? {
                    let source: String = row.get(3)?;
                    out.push(CurateRow {
                        id: row.get(0)?,
                        category: row.get(1)?,
                        content: row.get(2)?,
                        source: MemorySource::parse(&source),
                        seen_count: row.get(4)?,
                        importance: row.get(5)?,
                        updated_at: row.get(6)?,
                        last_used_at: row.get(7)?,
                        embedding: None,
                    });
                }
            }
        }
        Ok(out)
    }
    .await;
    result.with_context(|| format!("load active memories for curate ({owner})"))
}

/// One stored memory as write-side deduplication inspects it.
#[derive(Debug, Clone, PartialEq)]
pub struct DedupRow {
    pub id: String,
    pub category: String,
    pub content: String,
    pub status: String,
    pub embedding: Option<Vec<f32>>,
}

async fn load_dedup_rows(
    conn: &ox_db::turso::Connection,
    owner: &str,
    include_archived: bool,
    embed_identity: Option<&str>,
) -> Result<Vec<DedupRow>> {
    let status_filter = if include_archived {
        "status IN ('active', 'archived')"
    } else {
        "status = 'active'"
    };
    let mut out = Vec::new();
    match embed_identity {
        Some(identity) => {
            let sql = format!(
                "SELECT id, category, content, status,
                        CASE WHEN embedding_model = ?2 THEN embedding ELSE NULL END
                   FROM mc_memory
                  WHERE project = ?1 AND {status_filter}
                  ORDER BY CAST(id AS INTEGER)"
            );
            let mut stmt = conn.prepare(&sql).await?;
            let mut rows = stmt.query((owner, identity)).await?;
            while let Some(row) = rows.next().await? {
                let blob: Option<Vec<u8>> = row.get(4)?;
                out.push(DedupRow {
                    id: row.get(0)?,
                    category: row.get(1)?,
                    content: row.get(2)?,
                    status: row.get(3)?,
                    embedding: blob.map(|bytes| crate::mctx::embed::from_blob(&bytes)),
                });
            }
        }
        None => {
            let sql = format!(
                "SELECT id, category, content, status
                   FROM mc_memory
                  WHERE project = ?1 AND {status_filter}
                  ORDER BY CAST(id AS INTEGER)"
            );
            let mut stmt = conn.prepare(&sql).await?;
            let mut rows = stmt.query([owner]).await?;
            while let Some(row) = rows.next().await? {
                out.push(DedupRow {
                    id: row.get(0)?,
                    category: row.get(1)?,
                    content: row.get(2)?,
                    status: row.get(3)?,
                    embedding: None,
                });
            }
        }
    }
    Ok(out)
}

/// Load `owner`'s active memories inside `tx` for atomic write-side
/// deduplication (`ctx_memory write` and `retrospective`).
pub(crate) async fn active_dedup_rows(
    tx: &WriteTx<'_>,
    owner: &str,
    embed_identity: Option<&str>,
) -> Result<Vec<DedupRow>> {
    load_dedup_rows(tx, owner, false, embed_identity)
        .await
        .with_context(|| format!("load active dedup rows for {owner}"))
}

/// Load `owner`'s active and archived memories inside `tx` for historian
/// promotion deduplication (preserving sticky archival).
pub async fn promotion_dedup_rows(
    tx: &WriteTx<'_>,
    owner: &str,
    embed_identity: Option<&str>,
) -> Result<Vec<DedupRow>> {
    load_dedup_rows(tx, owner, true, embed_identity)
        .await
        .with_context(|| format!("load promotion dedup rows for {owner}"))
}
