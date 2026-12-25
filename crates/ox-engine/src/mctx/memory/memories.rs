use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};

use crate::mctx::embed::BATCH_SIZE;
use crate::mctx::redact;
use ox_context::memory::MemoryCandidate;
use ox_db::{Db, WriteTx, optional};
use ox_schema::id::now_millis;

use super::{MemorySource, USER_SCOPE, owner_for, owner_match};

pub use ox_context::memory::{numeric_id, select_memories};

/// One active memory as the pinboard render reads it.
///
/// Public so the historian's `<project-memory>` renderer
/// ([`crate::mctx::historian::render_historian_memory_block`]) can take it:
/// that renderer is deliberately a different shape from the pinboard's.
///
/// `PartialEq` but not `Eq`: `importance` is an `f64`. The weight controls
/// selection ([`select_memories`]) and is deliberately absent from the wire, so
/// a classification-only update changes no prompt byte.
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryRow {
    /// `#N` handle body.
    pub id: String,
    /// One of [`CATEGORIES`](super::CATEGORIES).
    pub category: String,
    /// The fact text.
    pub content: String,
    /// Selection weight from the dreamer's classify task; `0` until it runs,
    /// which ties every row and leaves recency to decide.
    pub importance: f64,
    /// Last write to the row, in epoch milliseconds.
    pub updated_at: i64,
    /// Last verification against the cited files, in epoch milliseconds; `0`
    /// means never verified.
    pub verified_at: i64,
    /// Last retrieval by a model through `ctx_search` or `ctx_memory get`, in
    /// epoch milliseconds; `0` means never retrieved. A selection tiebreak
    /// only: recording a use is neither a write nor a verification.
    pub last_used_at: i64,
    /// How many historian folds have stated this fact (`1` for a row written
    /// on purpose). With [`MemorySource::Historian`] it is the row's
    /// confirmation: see [`select_memories`].
    pub seen_count: i64,
    /// Where the row came from.
    pub source: MemorySource,
}

impl MemoryRow {
    /// Whether the pinboard may carry this row. A historian-promoted fact is a
    /// one-model reading of one fold until a second fold states it again (or
    /// a human writes it); until then it is kept for the historian's own
    /// dedup and for `ctx_search`, but it does not ride every request.
    #[must_use]
    pub fn is_confirmed(&self) -> bool {
        self.source == MemorySource::Manual || self.seen_count >= PROMOTED_CONFIRMATION_SIGHTINGS
    }
}

impl MemoryCandidate for MemoryRow {
    fn is_confirmed(&self) -> bool {
        self.is_confirmed()
    }

    fn importance(&self) -> f64 {
        self.importance
    }

    fn last_touch(&self) -> i64 {
        self.verified_at.max(self.updated_at).max(self.last_used_at)
    }

    fn id(&self) -> &str {
        &self.id
    }

    fn content(&self) -> &str {
        &self.content
    }
}

/// Historian sightings before a promoted fact counts as confirmed.
pub(crate) const PROMOTED_CONFIRMATION_SIGHTINGS: i64 = 2;

/// One memory as `get` reads it (every status).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryDetail {
    /// `#N` handle body.
    pub id: String,
    /// One of [`CATEGORIES`](super::CATEGORIES).
    pub category: String,
    /// The fact text.
    pub content: String,
    /// `active` or `archived`.
    pub status: String,
    /// `#N` handle of the memory that replaced this row. `None` unless the
    /// row was archived by a merge or supersede.
    pub superseded_by: Option<String>,
}

/// Write a new memory; returns its `#N` handle body. The row's owner follows
/// the category ([`owner_for`]): a [`USER_PROFILE`] memory written from any
/// project lands in the user namespace.
#[cfg(test)]
pub(crate) async fn write_memory(
    db: &Db,
    project: &str,
    content: &str,
    category: &str,
) -> Result<String> {
    write_memory_with_embedding(db, project, content, category, None).await
}

/// Write a new memory, optionally persisting a precomputed `(identity, vector)`
/// embedding in the same transaction. Single producer for `write_memory`.
pub async fn write_memory_with_embedding(
    db: &Db,
    project: &str,
    content: &str,
    category: &str,
    embedding: Option<(&str, &[f32])>,
) -> Result<String> {
    let context = format!("write memory for project {project}");
    let content = redact::redact_secrets(content);
    let content = content.as_ref();
    let now = now_millis();
    let owner = owner_for(project, category);
    let result: Result<String> = async {
        let tx = db.begin().await?;
        let id = insert_memory(&tx, owner, content, category, now, embedding).await?;
        tx.commit().await?;
        Ok(id)
    }
    .await;
    result.with_context(|| context)
}

/// Outcome of an atomic deduplicated `ctx_memory write`.
#[derive(Debug, Clone, PartialEq)]
pub enum WriteMemoryOutcome {
    /// Exact normalized duplicate found; its `updated_at` was bumped.
    ExactDuplicate { id: String },
    /// Semantic near-duplicate found; no row was inserted.
    NearDuplicate { id: String, similarity: f32 },
    /// New memory inserted alongside a non-blocking similarity hint.
    InsertedWithHint {
        id: String,
        similar_id: String,
        similarity: f32,
    },
    /// New memory inserted cleanly.
    Inserted { id: String },
}

/// Deduplicate and write a memory, computing an optional embedding from the
/// redacted content BEFORE opening `WriteTx` so network I/O never holds the
/// database write gate. Single producer shared by `ctx_memory` and HTTP layers.
/// Returns `(outcome, was_redacted)`.
pub async fn write_memory_with_embedder(
    db: &Db,
    embedder: Option<&crate::mctx::embed::Embedder>,
    project: &str,
    content: &str,
    category: &str,
    now: i64,
) -> Result<(WriteMemoryOutcome, bool)> {
    let redacted = redact::redact_secrets(content);
    let was_redacted = matches!(redacted, std::borrow::Cow::Owned(_));
    let vector = match embedder {
        Some(embedder) => match embedder.embed_documents(&[redacted.as_ref()]).await {
            Ok(mut vectors) => vectors.pop(),
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "embed memory failed before write dedup; falling back to exact dedup"
                );
                None
            }
        },
        None => None,
    };
    let emb_ref = embedder
        .zip(vector.as_deref())
        .map(|(embedder, vector)| (embedder.identity(), vector));
    let outcome =
        write_memory_deduped(db, project, redacted.as_ref(), category, emb_ref, now).await?;
    Ok((outcome, was_redacted))
}

/// Deduplicate and write a memory inside a single `WriteTx` so concurrent
/// writers cannot race between the active-row scan and the insert/touch.
/// Any `embedding` must be computed before calling this function; never hold
/// `WriteTx` across network I/O.
pub async fn write_memory_deduped(
    db: &Db,
    project: &str,
    content: &str,
    category: &str,
    embedding: Option<(&str, &[f32])>,
    now: i64,
) -> Result<WriteMemoryOutcome> {
    let context = format!("write memory for project {project}");
    let content = redact::redact_secrets(content);
    let content = content.as_ref();
    let owner = owner_for(project, category);
    let result: Result<WriteMemoryOutcome> = async {
        let tx = db.begin().await?;
        let existing =
            super::active_dedup_rows(&tx, owner, embedding.map(|(identity, _)| identity)).await?;
        let candidate = super::DedupCandidate {
            category,
            content,
            embedding: embedding.map(|(_, vector)| vector),
        };
        match super::find_duplicate(&candidate, &existing, &super::DedupPolicy::for_write()) {
            super::WriteDedupVerdict::ExactDuplicate { id } => {
                let id = id.to_owned();
                tx.execute(
                    "UPDATE mc_memory SET updated_at = ?3
                      WHERE project = ?1 AND id = ?2 AND status = 'active'",
                    (owner, id.as_str(), now),
                )
                .await?;
                tx.commit().await?;
                Ok(WriteMemoryOutcome::ExactDuplicate { id })
            }
            super::WriteDedupVerdict::NearDuplicate { id, similarity } => {
                let id = id.to_owned();
                tx.rollback().await?;
                Ok(WriteMemoryOutcome::NearDuplicate { id, similarity })
            }
            super::WriteDedupVerdict::SimilarHint { id, similarity } => {
                let similar_id = id.to_owned();
                let id = insert_memory(&tx, owner, content, category, now, embedding).await?;
                tx.commit().await?;
                Ok(WriteMemoryOutcome::InsertedWithHint {
                    id,
                    similar_id,
                    similarity,
                })
            }
            super::WriteDedupVerdict::Unique => {
                let id = insert_memory(&tx, owner, content, category, now, embedding).await?;
                tx.commit().await?;
                Ok(WriteMemoryOutcome::Inserted { id })
            }
        }
    }
    .await;
    result.with_context(|| context)
}

/// Outcome of publishing an automatic lesson; explicit writes bypass this gate.
pub(crate) enum LessonPublication {
    Recorded(String),
    AlreadyRecorded,
    Ineligible,
}

/// Recheck every contributing session, deduplicate the redacted fact via
/// [`super::find_duplicate`] (exact normalized text + optional precomputed
/// vector), and insert under the same write transaction. Any embedding vector
/// must be computed before opening the transaction; never hold `WriteTx`
/// across a model or embedding call.
pub(crate) async fn publish_lesson_with_embedding(
    db: &Db,
    project: &str,
    content: &str,
    category: &str,
    source_sessions: &[&str],
    embedding: Option<(&str, &[f32])>,
) -> Result<LessonPublication> {
    let content = redact::redact_secrets(content);
    let owner = owner_for(project, category);
    let tx = db.begin().await?;
    let mut eligibility = tx
        .prepare(
            "SELECT 1 FROM session_v2 s WHERE s.id = ?1 AND s.directory = ?2
         AND NOT EXISTS (SELECT 1 FROM kv WHERE key = ?3 OR key = ?4)",
        )
        .await?;
    if source_sessions.is_empty() {
        tx.rollback().await?;
        return Ok(LessonPublication::Ineligible);
    }
    for session in source_sessions {
        let eligible = optional(
            &mut eligibility,
            (
                *session,
                project,
                ox_schema::support::memory_mode_key(session).as_str(),
                ox_schema::support::session_taint_key(session).as_str(),
            ),
        )
        .await?
        .is_some();
        if !eligible {
            tx.rollback().await?;
            return Ok(LessonPublication::Ineligible);
        }
    }
    let existing =
        super::active_dedup_rows(&tx, owner, embedding.map(|(identity, _)| identity)).await?;
    let candidate = super::DedupCandidate {
        category,
        content: content.as_ref(),
        embedding: embedding.map(|(_, vector)| vector),
    };
    match super::find_duplicate(
        &candidate,
        &existing,
        &super::DedupPolicy::for_retrospective(),
    ) {
        super::WriteDedupVerdict::ExactDuplicate { .. }
        | super::WriteDedupVerdict::NearDuplicate { .. } => {
            tx.rollback().await?;
            return Ok(LessonPublication::AlreadyRecorded);
        }
        super::WriteDedupVerdict::SimilarHint { .. } | super::WriteDedupVerdict::Unique => {}
    }
    let id = insert_memory(&tx, owner, &content, category, now_millis(), embedding).await?;
    tx.commit().await?;
    Ok(LessonPublication::Recorded(id))
}

/// Monotonic high-water mark in `kv` preventing physical archive purges from
/// ever recycling a previously allocated `#N` memory handle.
const MEMORY_MAX_ID_KV_KEY: &str = "mctx:memory_max_id";

async fn read_memory_max_id_kv(tx: &WriteTx<'_>) -> Result<i64> {
    let mut stmt = tx.prepare("SELECT value FROM kv WHERE key = ?1").await?;
    let Some(row) = optional(&mut stmt, [MEMORY_MAX_ID_KV_KEY]).await? else {
        return Ok(0);
    };
    let raw: String = row.get(0)?;
    Ok(raw.trim().parse::<i64>().unwrap_or(0))
}

async fn write_memory_max_id_kv(tx: &WriteTx<'_>, max_id: i64, now: i64) -> Result<()> {
    tx.execute(
        "INSERT INTO kv (key, value, time_created, time_updated) VALUES (?1, ?2, ?3, ?3)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, time_updated = ?3",
        (MEMORY_MAX_ID_KV_KEY, max_id.to_string(), now),
    )
    .await?;
    Ok(())
}

/// Advance the monotonic high-water mark to at least `candidate` inside `tx`.
pub(super) async fn bump_memory_max_id(tx: &WriteTx<'_>, candidate: i64, now: i64) -> Result<()> {
    let kv_max = read_memory_max_id_kv(tx).await?;
    if candidate > kv_max {
        write_memory_max_id_kv(tx, candidate, now).await?;
    }
    Ok(())
}

/// Persist the current `mc_memory` maximum id into `kv` before a physical
/// delete so rows created prior to V29 never lose their high-water mark.
pub(super) async fn preserve_memory_max_id(tx: &WriteTx<'_>, now: i64) -> Result<()> {
    let mut stmt = tx
        .prepare("SELECT COALESCE(MAX(CAST(id AS INTEGER)), 0) FROM mc_memory")
        .await?;
    let table_max: i64 = stmt.query_row(()).await?.get(0)?;
    bump_memory_max_id(tx, table_max, now).await
}

/// Atomically allocate `count` consecutive monotonic memory ids inside `tx`,
/// returning the first allocated id and advancing `kv[mctx:memory_max_id]` to
/// `first + count - 1`. Consults both `mc_memory` and `kv` so physically
/// purged ids can never be reused.
pub async fn allocate_memory_ids(tx: &WriteTx<'_>, count: i64) -> Result<i64> {
    anyhow::ensure!(
        count >= 0,
        "memory id allocation count must be non-negative, got {count}"
    );
    let mut stmt = tx
        .prepare("SELECT COALESCE(MAX(CAST(id AS INTEGER)), 0) FROM mc_memory")
        .await?;
    let table_max: i64 = stmt.query_row(()).await?.get(0)?;
    let kv_max = read_memory_max_id_kv(tx).await?;
    let first = table_max.max(kv_max) + 1;
    if count > 0 {
        let last = first + count - 1;
        write_memory_max_id_kv(tx, last, now_millis()).await?;
    }
    Ok(first)
}

async fn insert_memory(
    tx: &WriteTx<'_>,
    owner: &str,
    content: &str,
    category: &str,
    now: i64,
    embedding: Option<(&str, &[f32])>,
) -> Result<String> {
    let id = allocate_memory_ids(tx, 1).await?.to_string();
    match embedding {
        Some((identity, vector)) => {
            let blob = crate::mctx::embed::to_blob(vector);
            tx.execute(
                "INSERT INTO mc_memory
                     (id, project, content, category, created_at, updated_at, status,
                      embedding, embedding_model)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5, 'active', ?6, ?7)",
                (id.as_str(), owner, content, category, now, blob, identity),
            )
            .await?;
        }
        None => {
            tx.execute(
                "INSERT INTO mc_memory (id, project, content, category, created_at, updated_at, status)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5, 'active')",
                (id.as_str(), owner, content, category, now),
            )
            .await?;
        }
    }
    Ok(id)
}

/// Count one more sighting of memory `id`, inside `tx`.
pub(crate) async fn bump_seen_count(tx: &WriteTx<'_>, id: &str, now: i64) -> Result<()> {
    tx.execute(
        "UPDATE mc_memory SET seen_count = seen_count + 1, updated_at = ?2
         WHERE id = ?1",
        (id, now),
    )
    .await?;
    Ok(())
}

/// Insert a historian-promoted memory under `id` (from [`allocate_memory_ids`]),
/// inside `tx`.
#[cfg(test)]
pub(crate) async fn insert_promoted(
    tx: &WriteTx<'_>,
    id: &str,
    project: &str,
    category: &str,
    content: &str,
    now: i64,
) -> Result<()> {
    insert_promoted_with_embedding(tx, id, project, category, content, now, None).await
}

/// Insert a historian-promoted memory under `id` inside `tx`, optionally
/// persisting a precomputed `(identity, vector)` embedding. Single producer
/// for [`insert_promoted`].
pub async fn insert_promoted_with_embedding(
    tx: &WriteTx<'_>,
    id: &str,
    project: &str,
    category: &str,
    content: &str,
    now: i64,
    embedding: Option<(&str, &[f32])>,
) -> Result<()> {
    let content = redact::redact_secrets(content);
    match embedding {
        Some((identity, vector)) => {
            let blob = crate::mctx::embed::to_blob(vector);
            tx.execute(
                "INSERT INTO mc_memory
                     (id, project, content, category, created_at, updated_at, status, source,
                      embedding, embedding_model)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5, 'active', 'historian', ?6, ?7)",
                (id, project, content.as_ref(), category, now, blob, identity),
            )
            .await?;
        }
        None => {
            tx.execute(
                "INSERT INTO mc_memory
                     (id, project, content, category, created_at, updated_at, status, source)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5, 'active', 'historian')",
                (id, project, content.as_ref(), category, now),
            )
            .await?;
        }
    }
    if let Ok(numeric) = id.parse::<i64>() {
        bump_memory_max_id(tx, numeric, now).await?;
    }
    Ok(())
}

/// Rewrite one memory. `category` omitted keeps the stored one. `false` =
/// no such id in this project.
///
/// A rewrite clears `verified_at`: the claims are new text, so the old
/// verification says nothing about them.
///
/// A recategorization is confined to the row's owner: a new category whose
/// owner ([`owner_for`]) differs from the row's matches nothing, so a project
/// fact cannot be turned into a user observation (or back) by rewording.
pub async fn update_memory(
    db: &Db,
    project: &str,
    id: &str,
    content: &str,
    category: Option<&str>,
) -> Result<bool> {
    let context = format!("update memory #{id} for project {project}");
    let content = redact::redact_secrets(content);
    let content = content.as_ref();
    let now = now_millis();
    let (own, user) = owner_match(project);
    let result: Result<bool> = async {
        let conn = db.acquire_write().await?;
        let changed = match category {
            Some(category) => {
                conn.execute(
                    "UPDATE mc_memory SET content = ?3, category = ?4, updated_at = ?5,
                         verified_at = 0, embedding = NULL, embedding_model = NULL
                         WHERE id = ?2 AND project IN (?1, ?6) AND project = ?7",
                    (
                        own,
                        id,
                        content,
                        category,
                        now,
                        user,
                        owner_for(project, category),
                    ),
                )
                .await?
            }
            None => {
                conn.execute(
                    "UPDATE mc_memory SET content = ?3, updated_at = ?4, verified_at = 0,
                         embedding = NULL, embedding_model = NULL
                         WHERE id = ?2 AND project IN (?1, ?5)",
                    (own, id, content, now, user),
                )
                .await?
            }
        };
        Ok(changed > 0)
    }
    .await;
    result.with_context(|| context)
}

/// A row's status and owner when it is inside the caller's reach
/// ([`owner_match`]): `(project, id, user)`.
const STATUS_IN_REACH_SQL: &str =
    "SELECT status, project FROM mc_memory WHERE id = ?2 AND project IN (?1, ?3)";

/// Archive the given memories (any status may be given; already-archived
/// rows are left alone). Returns the ids that were actually archived.
pub async fn archive_memories(
    db: &Db,
    project: &str,
    ids: &[String],
    reason: Option<&str>,
) -> Result<Vec<String>> {
    let context = format!("archive memories for project {project}");
    let now = now_millis();
    let (own, user) = owner_match(project);
    let result: Result<Vec<String>> = async {
        let tx = db.begin().await?;
        let mut archived = Vec::new();
        {
            let mut stmt = tx.prepare(STATUS_IN_REACH_SQL).await?;
            for id in ids {
                let status: Option<String> =
                    match optional(&mut stmt, (own, id.as_str(), user)).await? {
                        Some(row) => Some(row.get(0)?),
                        None => None,
                    };
                if status.as_deref() == Some("active") && !archived.contains(id) {
                    archived.push(id.clone());
                }
            }
        }
        for id in &archived {
            tx.execute(
                "UPDATE mc_memory
                    SET status = 'archived', archive_reason = ?3, archived_at = ?4,
                        updated_at = ?4, embedding = NULL, embedding_model = NULL
                  WHERE id = ?2 AND project IN (?1, ?5)",
                (own, id.as_str(), reason, now, user),
            )
            .await?;
        }
        tx.commit().await?;
        Ok(archived)
    }
    .await;
    result.with_context(|| context)
}

/// Outcome of an atomic snapshot-checked archive attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArchiveAttempt {
    Archived,
    Refused,
    Skipped,
}

/// Atomically archive `id` inside one write transaction only if it is still
/// `active`, its `updated_at` matches `expected_updated_at`, and (when
/// `forbid_directive` is true) its live `(category, content)` is not a
/// [`super::directive_shaped_project_rule`].
pub(crate) async fn archive_memory_if_unchanged(
    db: &Db,
    project: &str,
    id: &str,
    expected_updated_at: i64,
    reason: &str,
    forbid_directive: bool,
) -> Result<ArchiveAttempt> {
    let context = format!("archive memory #{id} if unchanged for project {project}");
    let now = now_millis();
    let (own, user) = owner_match(project);
    let result: Result<ArchiveAttempt> = async {
        let tx = db.begin().await?;
        let live: Option<(String, String, String, i64)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT status, category, content, updated_at FROM mc_memory
                      WHERE id = ?2 AND project IN (?1, ?3)",
                )
                .await?;
            match optional(&mut stmt, (own, id, user)).await? {
                Some(row) => Some((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                None => None,
            }
        };
        let Some((status, category, content, updated_at)) = live else {
            tx.rollback().await?;
            return Ok(ArchiveAttempt::Skipped);
        };
        if status != "active" {
            tx.rollback().await?;
            return Ok(ArchiveAttempt::Skipped);
        }
        if updated_at != expected_updated_at
            || (forbid_directive && super::directive_shaped_project_rule(&category, &content))
        {
            tx.rollback().await?;
            return Ok(ArchiveAttempt::Refused);
        }
        tx.execute(
            "UPDATE mc_memory
                SET status = 'archived', archive_reason = ?3, archived_at = ?4,
                    updated_at = ?4, embedding = NULL, embedding_model = NULL
              WHERE id = ?2 AND project IN (?1, ?5) AND status = 'active'",
            (own, id, reason, now, user),
        )
        .await?;
        tx.commit().await?;
        Ok(ArchiveAttempt::Archived)
    }
    .await;
    result.with_context(|| context)
}

/// Archive every active memory of one owner — a project directory or
/// [`USER_SCOPE`] — with `reason`. The user's one-shot reset: rows are
/// archived, not deleted, so `ctx_memory get` can still read them and a
/// mistake is recoverable. Returns how many rows changed.
pub async fn clear_owner(db: &Db, owner: &str, reason: &str) -> Result<usize> {
    let now = now_millis();
    let conn = db.acquire_write().await?;
    let changed = conn
        .execute(
            "UPDATE mc_memory
                SET status = 'archived', archive_reason = ?2, archived_at = ?3,
                    updated_at = ?3, embedding = NULL, embedding_model = NULL
              WHERE project = ?1 AND status = 'active'",
            (owner, reason, now),
        )
        .await
        .with_context(|| format!("clear memories of {owner}"))?;
    Ok(usize::try_from(changed).unwrap_or(usize::MAX))
}

/// The result of a merge: the surviving handle and every handle the merge
/// actually touched (survivor first, then the archived losers).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Merged {
    /// `#N` handle body of the surviving row.
    pub survivor: String,
    /// Handles that were merged, survivor included.
    pub sources: Vec<String>,
}

/// Collapse duplicates into one: the lowest id among the *active* rows
/// survives (rewritten to the merged content), the rest are archived with
/// reason `"merged"`. `None` = fewer than two active rows among the ids, so
/// nothing was merged.
pub(crate) async fn merge_memories(
    db: &Db,
    project: &str,
    ids: &[String],
    content: &str,
    category: Option<&str>,
) -> Result<Option<Merged>> {
    let context = format!("merge memories for project {project}");
    let content = redact::redact_secrets(content);
    let content = content.as_ref();
    let now = now_millis();
    let (own, user) = owner_match(project);
    let result: Result<Option<Merged>> = async {
        let tx = db.begin().await?;
        // Only ACTIVE rows are merge candidates: an archived row must
        // neither survive (its content would be stranded outside the
        // pinboard) nor lose (its own archive reason would be
        // overwritten).
        // A merge needs at least two live rows of one owner; anything else
        // is reported as "nothing merged" rather than silently rewriting one
        // row or fusing a project fact with a user observation.
        let Some((owner, mut live)) = live_rows_of_one_owner(&tx, (own, user), ids).await? else {
            tx.rollback().await?;
            return Ok(None);
        };
        let project = owner.as_str();
        // The survivor keeps its owner's category set.
        if category.is_some_and(|category| owner_for(project, category) != project) {
            tx.rollback().await?;
            return Ok(None);
        }
        // The survivor is the lowest id (the oldest row).
        live.sort_by_key(|id| id.parse::<i64>().unwrap_or(i64::MAX));
        let Some((survivor, losers)) = live.split_first() else {
            tx.rollback().await?;
            return Ok(None);
        };
        match category {
            Some(category) => {
                tx.execute(
                    "UPDATE mc_memory SET content = ?3, category = ?4, updated_at = ?5,
                         verified_at = 0, embedding = NULL, embedding_model = NULL
                     WHERE project = ?1 AND id = ?2",
                    (project, survivor.as_str(), content, category, now),
                )
                .await?;
            }
            None => {
                tx.execute(
                    "UPDATE mc_memory SET content = ?3, updated_at = ?4, verified_at = 0,
                         embedding = NULL, embedding_model = NULL
                     WHERE project = ?1 AND id = ?2",
                    (project, survivor.as_str(), content, now),
                )
                .await?;
            }
        }
        archive_superseded(&tx, project, losers, survivor.as_str(), "merged", now).await?;
        tx.commit().await?;
        Ok(Some(Merged {
            survivor: survivor.clone(),
            sources: live,
        }))
    }
    .await;
    result.with_context(|| context)
}

/// The active rows among `ids` inside `reach` (`(project, user)`), deduped,
/// with the owner they all share: `None` when fewer than two are live or
/// they span two owners.
async fn live_rows_of_one_owner(
    tx: &WriteTx<'_>,
    reach: (&str, &str),
    ids: &[String],
) -> Result<Option<(String, Vec<String>)>> {
    let (own, user) = reach;
    let mut stmt = tx.prepare(STATUS_IN_REACH_SQL).await?;
    let mut live: Vec<String> = Vec::new();
    let mut owner: Option<String> = None;
    for id in ids {
        let Some(row) = optional(&mut stmt, (own, id.as_str(), user)).await? else {
            continue;
        };
        let status: String = row.get(0)?;
        let row_owner: String = row.get(1)?;
        if status != "active" || live.contains(id) {
            continue;
        }
        if owner.as_deref().is_some_and(|known| known != row_owner) {
            return Ok(None);
        }
        owner.get_or_insert(row_owner);
        live.push(id.clone());
    }
    if live.len() < 2 {
        return Ok(None);
    }
    Ok(owner.map(|owner| (owner, live)))
}

/// Archive active rows of `owner` as replaced by `survivor`, inside `tx`.
/// Eligibility is the caller's job; the `status = 'active'` guard keeps an
/// archived row a terminal state.
async fn archive_superseded(
    tx: &WriteTx<'_>,
    owner: &str,
    ids: &[String],
    survivor: &str,
    reason: &str,
    now: i64,
) -> Result<()> {
    let mut stmt = tx
        .prepare(
            "UPDATE mc_memory
                SET status = 'archived', archive_reason = ?3, superseded_by = ?4,
                    archived_at = ?5, updated_at = ?5,
                    embedding = NULL, embedding_model = NULL
              WHERE project = ?1 AND id = ?2 AND status = 'active'",
        )
        .await?;
    for id in ids {
        stmt.execute((owner, id.as_str(), reason, survivor, now))
            .await?;
    }
    Ok(())
}

/// Outcome of an atomic snapshot-checked merge attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MergeAttempt {
    Merged(Merged),
    Refused,
    Skipped,
}

/// Atomically re-verify snapshot `updated_at` watermarks and live directive
/// safety inside one `WriteTx`, then merge at least two active rows of one
/// owner into the lowest-numeric-id active survivor.
///
/// Rows concurrently archived are ignored (allowing the merge to proceed if at
/// least two unchanged active rows remain); any active member whose live
/// `updated_at` diverged from its snapshot or that fails
/// [`super::check_directive_merge_safety`] aborts with [`MergeAttempt::Refused`].
pub(crate) async fn merge_memories_checked(
    db: &Db,
    project: &str,
    members: &[(&str, i64)],
    content: &str,
    requested_category: Option<&str>,
    check_directives: bool,
) -> Result<MergeAttempt> {
    let context = format!("merge memories (checked) for project {project}");
    let content = redact::redact_secrets(content);
    let content = content.as_ref();
    let now = now_millis();
    let (own, user) = owner_match(project);
    let result: Result<MergeAttempt> = async {
        let tx = db.begin().await?;
        let mut live: Vec<(String, String, String)> = Vec::new();
        let mut owner: Option<String> = None;
        {
            let mut stmt = tx
                .prepare(
                    "SELECT status, project, category, content, updated_at FROM mc_memory
                      WHERE id = ?2 AND project IN (?1, ?3)",
                )
                .await?;
            for &(id, expected_updated_at) in members {
                if live.iter().any(|(seen, _, _)| seen == id) {
                    continue;
                }
                let Some(row) = optional(&mut stmt, (own, id, user)).await? else {
                    continue;
                };
                let status: String = row.get(0)?;
                if status != "active" {
                    continue;
                }
                let row_owner: String = row.get(1)?;
                let category: String = row.get(2)?;
                let live_content: String = row.get(3)?;
                let updated_at: i64 = row.get(4)?;
                if updated_at != expected_updated_at {
                    tx.rollback().await?;
                    return Ok(MergeAttempt::Refused);
                }
                if owner.as_deref().is_some_and(|known| known != row_owner) {
                    tx.rollback().await?;
                    return Ok(MergeAttempt::Skipped);
                }
                owner.get_or_insert(row_owner);
                live.push((id.to_owned(), category, live_content));
            }
        }
        let Some(owner) = owner else {
            tx.rollback().await?;
            return Ok(MergeAttempt::Skipped);
        };
        if live.len() < 2 {
            tx.rollback().await?;
            return Ok(MergeAttempt::Skipped);
        }
        let effective_category = if check_directives {
            let refs: Vec<(&str, &str, &str)> = live
                .iter()
                .map(|(id, cat, text)| (id.as_str(), cat.as_str(), text.as_str()))
                .collect();
            match super::check_directive_merge_safety(requested_category, &refs, content) {
                Ok(category) => category,
                Err(reason) => {
                    tracing::warn!(owner = %owner, reason, "curate live merge safety refusal");
                    tx.rollback().await?;
                    return Ok(MergeAttempt::Refused);
                }
            }
        } else {
            requested_category
        };
        if effective_category.is_some_and(|cat| owner_for(&owner, cat) != owner) {
            tx.rollback().await?;
            return Ok(MergeAttempt::Refused);
        }
        live.sort_by_key(|(id, _, _)| numeric_id(id));
        let ids: Vec<String> = live.into_iter().map(|(id, _, _)| id).collect();
        let Some((survivor, losers)) = ids.split_first() else {
            tx.rollback().await?;
            return Ok(MergeAttempt::Skipped);
        };
        match effective_category {
            Some(category) => {
                tx.execute(
                    "UPDATE mc_memory SET content = ?3, category = ?4, updated_at = ?5,
                         verified_at = 0, embedding = NULL, embedding_model = NULL
                     WHERE project = ?1 AND id = ?2",
                    (owner.as_str(), survivor.as_str(), content, category, now),
                )
                .await?;
            }
            None => {
                tx.execute(
                    "UPDATE mc_memory SET content = ?3, updated_at = ?4, verified_at = 0,
                         embedding = NULL, embedding_model = NULL
                     WHERE project = ?1 AND id = ?2",
                    (owner.as_str(), survivor.as_str(), content, now),
                )
                .await?;
            }
        }
        archive_superseded(&tx, &owner, losers, survivor.as_str(), "merged", now).await?;
        tx.commit().await?;
        Ok(MergeAttempt::Merged(Merged {
            survivor: survivor.clone(),
            sources: ids,
        }))
    }
    .await;
    result.with_context(|| context)
}

/// Archive duplicate rows of `owner` in favor of `survivor_id` inside one write
/// transaction after verifying snapshot `updated_at` watermarks and live
/// safety invariants (`exact_dup` normalized content equality;
/// `similarity_merge` directive rule protection). The survivor inherits
/// `MAX(importance)`, `MAX(last_used_at)`, and `MAX(seen_count)` across itself
/// and all qualifying losers without altering its `content`, `embedding`, or
/// `verified_at`. Returns how many loser rows were archived.
pub async fn archive_duplicates(
    db: &Db,
    owner: &str,
    survivor_id: &str,
    survivor_expected_updated_at: i64,
    losers: &[(String, i64)],
    reason: &str,
    now: i64,
) -> Result<usize> {
    let context = format!("archive duplicate memories into #{survivor_id} for {owner}");
    let result: Result<usize> = async {
        let tx = db.begin().await?;
        let (
            survivor_category,
            survivor_content,
            survivor_updated_at,
            mut max_importance,
            mut max_last_used_at,
            mut max_seen_count,
        ): (String, String, i64, f64, i64, i64) = {
            let mut stmt = tx
                .prepare(
                    "SELECT category, content, updated_at, importance, last_used_at, seen_count
                       FROM mc_memory
                      WHERE project = ?1 AND id = ?2 AND status = 'active'",
                )
                .await?;
            let Some(row) = optional(&mut stmt, (owner, survivor_id)).await? else {
                tx.rollback().await?;
                return Ok(0);
            };
            (
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            )
        };
        if survivor_updated_at != survivor_expected_updated_at {
            tx.rollback().await?;
            return Ok(0);
        }
        if reason == "similarity_merge"
            && super::directive_shaped_project_rule(&survivor_category, &survivor_content)
        {
            tx.rollback().await?;
            return Ok(0);
        }
        let survivor_norm =
            (reason == "exact_dup").then(|| super::normalize_fact(&survivor_content));
        let mut active_losers: Vec<String> = Vec::new();
        {
            let mut stmt = tx
                .prepare(
                    "SELECT category, content, updated_at, importance, last_used_at, seen_count
                       FROM mc_memory
                      WHERE project = ?1 AND id = ?2 AND status = 'active'",
                )
                .await?;
            for (loser, expected_updated_at) in losers {
                if loser == survivor_id || active_losers.contains(loser) {
                    continue;
                }
                let Some(row) = optional(&mut stmt, (owner, loser.as_str())).await? else {
                    continue;
                };
                let loser_category: String = row.get(0)?;
                let loser_content: String = row.get(1)?;
                let loser_updated_at: i64 = row.get(2)?;
                if loser_updated_at != *expected_updated_at {
                    continue;
                }
                if let Some(expected_norm) = survivor_norm.as_deref()
                    && super::normalize_fact(&loser_content) != expected_norm
                {
                    continue;
                }
                if reason == "similarity_merge"
                    && super::directive_shaped_project_rule(&loser_category, &loser_content)
                {
                    continue;
                }
                let importance: f64 = row.get(3)?;
                let last_used_at: i64 = row.get(4)?;
                let seen_count: i64 = row.get(5)?;
                if importance > max_importance {
                    max_importance = importance;
                }
                max_last_used_at = max_last_used_at.max(last_used_at);
                max_seen_count = max_seen_count.max(seen_count);
                active_losers.push(loser.clone());
            }
        }
        if active_losers.is_empty() {
            tx.rollback().await?;
            return Ok(0);
        }
        tx.execute(
            "UPDATE mc_memory
                SET importance = ?3, last_used_at = ?4, seen_count = ?5
              WHERE project = ?1 AND id = ?2 AND status = 'active'",
            (
                owner,
                survivor_id,
                max_importance,
                max_last_used_at,
                max_seen_count,
            ),
        )
        .await?;
        archive_superseded(&tx, owner, &active_losers, survivor_id, reason, now).await?;
        tx.commit().await?;
        Ok(active_losers.len())
    }
    .await;
    result.with_context(|| context)
}

/// Fetch memories by id in every status, in the requested order (unknown
/// ids are skipped).
pub async fn get_memories(db: &Db, project: &str, ids: &[String]) -> Result<Vec<MemoryDetail>> {
    let context = format!("get memories for project {project}");
    let (own, user) = owner_match(project);
    let result: Result<Vec<MemoryDetail>> = async {
        let conn = db.acquire().await?;
        let mut out = Vec::new();
        let mut stmt = conn
            .prepare(
                "SELECT id, category, content, status, superseded_by FROM mc_memory
                 WHERE id = ?2 AND project IN (?1, ?3)",
            )
            .await?;
        for id in ids {
            let Some(row) = optional(&mut stmt, (own, id.as_str(), user)).await? else {
                continue;
            };
            let id: String = row.get(0)?;
            let category: String = row.get(1)?;
            let content: String = row.get(2)?;
            let status: String = row.get(3)?;
            let superseded_by: Option<String> = row.get(4)?;
            // The row's own handle: a repeated request id must not
            // print the same memory twice.
            if !out.iter().any(|row: &MemoryDetail| row.id == id) {
                out.push(MemoryDetail {
                    id,
                    category,
                    content,
                    status,
                    superseded_by,
                });
            }
        }
        Ok(out)
    }
    .await;
    result.with_context(|| context)
}

/// Every active memory of `owner` (a project, or [`USER_SCOPE`]), ids
/// ascending (the renderer applies category order).
pub async fn active_memories(db: &Db, owner: &str) -> Result<Vec<MemoryRow>> {
    let context = format!("read active memories for {owner}");
    let result: Result<Vec<MemoryRow>> = async {
        let conn = db.acquire().await?;
        let mut stmt = conn
            .prepare(
                "SELECT id, category, content, importance, updated_at, verified_at,
                        last_used_at, seen_count, source
                   FROM mc_memory
                  WHERE project = ?1 AND status = 'active'
                  ORDER BY CAST(id AS INTEGER)",
            )
            .await?;
        let mut rows = stmt.query([owner]).await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            let source: String = row.get(8)?;
            out.push(MemoryRow {
                id: row.get(0)?,
                category: row.get(1)?,
                content: row.get(2)?,
                importance: row.get(3)?,
                updated_at: row.get(4)?,
                verified_at: row.get(5)?,
                last_used_at: row.get(6)?,
                seen_count: row.get(7)?,
                source: MemorySource::parse(&source),
            });
        }
        Ok(out)
    }
    .await;
    result.with_context(|| context)
}

/// The user's active profile memories: what [`active_memories`] reads for
/// [`USER_SCOPE`], named so a caller cannot pass a directory by mistake.
pub async fn user_profile(db: &Db) -> Result<Vec<MemoryRow>> {
    active_memories(db, USER_SCOPE).await
}

/// One active memory as the dreamer's gate reads it: the render's shape plus
/// the `updated_at` watermark the verify task compares file mtimes against
/// (the reference's `last_verified_at` stand-in — see
/// [`crate::mctx::dreamer`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredMemory {
    /// `#N` handle body.
    pub id: String,
    /// One of [`CATEGORIES`](super::CATEGORIES).
    pub category: String,
    /// The fact text.
    pub content: String,
    /// Last write to the row, in epoch milliseconds.
    pub updated_at: i64,
    /// Last verification against the cited files, in epoch milliseconds; `0`
    /// means never verified.
    pub verified_at: i64,
}

/// [`active_memories`] with both watermarks attached (`updated_at` for the
/// write, `verified_at` for the dreamer's gate). Kept separate from the
/// pinboard read because the dreamer wants the watermark pair without the
/// selection weight: the two shapes differ, and neither grows a field its own
/// caller does not read.
pub(crate) async fn active_memories_with_watermark(
    db: &Db,
    project: &str,
) -> Result<Vec<StoredMemory>> {
    let context = format!("read active memories with updated_at for project {project}");
    let result: Result<Vec<StoredMemory>> = async {
        let conn = db.acquire().await?;
        let mut stmt = conn
            .prepare(
                "SELECT id, category, content, updated_at, verified_at FROM mc_memory
                 WHERE project = ?1 AND status = 'active'
                 ORDER BY CAST(id AS INTEGER)",
            )
            .await?;
        let mut rows = stmt.query([project]).await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(StoredMemory {
                id: row.get(0)?,
                category: row.get(1)?,
                content: row.get(2)?,
                updated_at: row.get(3)?,
                verified_at: row.get(4)?,
            });
        }
        Ok(out)
    }
    .await;
    result.with_context(|| context)
}

/// Store one memory's vector under `identity` (see [`crate::mctx::embed`]),
/// conditional on the text the vector came from.
///
/// The write is a compare-and-set on `content` and `status = 'active'`: an
/// embedding call can take up to the endpoint's timeout, and a concurrent edit
/// or archive in that window rewrites the text or clears the vector. An
/// unconditional write would then stamp a stale vector onto modified or
/// archived rows. Returns whether the row was still active with `content`,
/// so a caller can tell a write it made from one a concurrent edit or archive
/// made stale.
///
/// The affected-row count is the value this driver's `execute` returns.
pub(super) async fn store_embedding(
    db: &Db,
    id: &str,
    content: &str,
    identity: &str,
    vector: &[f32],
) -> Result<bool> {
    let context = format!("store the embedding of memory #{id}");
    let blob = crate::mctx::embed::to_blob(vector);
    let result: Result<bool> = async {
        let conn = db.acquire_write().await?;
        let affected = conn
            .execute(
                "UPDATE mc_memory SET embedding = ?3, embedding_model = ?4
                  WHERE id = ?1 AND content = ?2 AND status = 'active'",
                (id, content, blob, identity),
            )
            .await?;
        Ok(affected > 0)
    }
    .await;
    result.with_context(|| context)
}

/// The rows that still need a vector for a given identity: none stored yet, or
/// one produced under a different model/prefix.
///
/// One definition with two readers — [`memories_needing_embedding`]'s fetch and
/// the pass-end count — because `remaining` is the only coverage signal an
/// operator sees: a copy that drifted would report coverage the sweep never
/// measured. The identity is bound as `?1` by both readers, so this fragment
/// cannot be concatenated ahead of bind parameters in another order.
const EMBEDDING_PENDING: &str =
    "status = 'active' AND (embedding IS NULL OR embedding_model IS NOT ?1)";

/// Active memories of every project whose vector is missing or was produced
/// under another identity, newest first, up to `limit`.
///
/// Project-agnostic on purpose: this feeds [`embed_missing`], the background
/// that owns embedding coverage, and coverage is a property of the whole store
/// rather than of whichever project a search happened to touch. Newest first
/// because the freshest facts are the ones a search is most likely to need.
async fn memories_needing_embedding(
    db: &Db,
    identity: &str,
    limit: i64,
) -> Result<Vec<(String, String)>> {
    let result: Result<Vec<(String, String)>> = async {
        let conn = db.acquire().await?;
        let mut stmt = conn
            .prepare(&format!(
                "SELECT id, content FROM mc_memory
                  WHERE {EMBEDDING_PENDING}
                  ORDER BY CAST(id AS INTEGER) DESC
                  LIMIT ?2"
            ))
            .await?;
        let mut rows = stmt.query((identity, limit)).await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push((row.get::<String>(0)?, row.get::<String>(1)?));
        }
        Ok(out)
    }
    .await;
    result.with_context(|| "find memories to embed")
}

/// What one embedding sweep pass accomplished.
#[derive(Debug, Default)]
struct SweepReport {
    /// Rows that received a vector under the sweep's identity during the pass.
    embedded: usize,
    /// Rows whose embedding or store call failed; they stay pending.
    failed: usize,
    /// Batches the pass actually attempted, whether or not they succeeded.
    batches: usize,
    /// Rows still without a vector for this identity when the pass ended.
    remaining: i64,
}

/// Embed active memories that carry no vector for `embedder`'s identity, newest
/// first, in batches, at most `batch_cap` batches per pass.
///
/// Invariants: idempotent (a row already carrying this identity's vector is
/// never selected, so a repeated pass is a no-op), interruptible (each batch
/// stores its own rows, so a dropped pass leaves completed work behind and the
/// next pass resumes at the head), and bounded (at most `batch_cap` batches of
/// [`BATCH_SIZE`] rows, whatever the store's size).
///
/// Forward progress is guaranteed: a failed batch degrades to per-row attempts,
/// so one text the endpoint rejects no longer strands its batch-mates, and a
/// row that fails alone is skipped for the rest of the pass rather than pinning
/// the head. Every row the pass failed on is remembered, and the query window
/// grows by that count, so a failed row cannot hide the older rows behind it —
/// up to `batch_cap` x [`BATCH_SIZE`] rows, the most one pass can skip, which
/// the window (`BATCH_SIZE + |skipped|`) always covers. `failed` therefore
/// counts distinct rows, never attempts.
///
/// A batch of more than one row whose rows all fail their own single-input
/// attempt is not a batch of poison texts but an endpoint that is down: the pass
/// stops there and leaves the rest for the next one, so a dead endpoint costs
/// one batch of timeouts per pass instead of `batch_cap` of them. A batch of one
/// proves nothing about the endpoint, so it does not stop the pass.
///
/// `remaining` is measured after the pass rather than derived from it: the
/// count is the only thing that says how far behind coverage is, and a caller
/// that logs it can tell a caught-up store from one the cap held back.
#[must_use = "the report says how much of the store the pass covered"]
async fn embed_missing(
    db: &Db,
    embedder: &crate::mctx::embed::Embedder,
    batch_cap: usize,
) -> Result<SweepReport> {
    let identity = embedder.identity();
    let mut report = SweepReport::default();
    // Rows this pass already failed on. They stay pending in the store, so the
    // next query would hand them back as the newest rows and starve the rows
    // behind them; widening the window by their count keeps the batch full of
    // rows the pass has not tried yet.
    let mut skipped: Vec<String> = Vec::new();
    for _ in 0..batch_cap {
        let window = (BATCH_SIZE + skipped.len()) as i64;
        let pending: Vec<(String, String)> = memories_needing_embedding(db, identity, window)
            .await?
            .into_iter()
            .filter(|(id, _)| !skipped.contains(id))
            .take(BATCH_SIZE)
            .collect();
        if pending.is_empty() {
            break;
        }
        report.batches += 1;
        let texts: Vec<&str> = pending
            .iter()
            .map(|(_, content)| content.as_str())
            .collect();
        match embedder.embed_documents(&texts).await {
            Ok(vectors) => {
                for ((id, content), vector) in pending.iter().zip(vectors) {
                    store_swept_row(
                        db,
                        id,
                        content,
                        identity,
                        &vector,
                        &mut report,
                        &mut skipped,
                    )
                    .await;
                }
            }
            Err(error) => {
                tracing::warn!(
                    rows = pending.len(),
                    error = %error,
                    "embed memory batch failed; retrying its rows one at a time"
                );
                // One endpoint call rejects every text it was given, so the
                // batch is retried row by row: a text that is bad on its own
                // must not keep its batch-mates from getting their vectors.
                let mut rejected = 0;
                for (id, content) in &pending {
                    let vectors = match embedder.embed_documents(&[content.as_str()]).await {
                        Ok(vectors) => vectors,
                        Err(error) => {
                            tracing::debug!(memory = %id, error = %error, "embed memory row failed on its own");
                            fail_swept_row(id, &mut report, &mut skipped);
                            rejected += 1;
                            continue;
                        }
                    };
                    let Some(vector) = vectors.first() else {
                        tracing::debug!(
                            memory = %id,
                            "embeddings endpoint returned no vector for one input"
                        );
                        fail_swept_row(id, &mut report, &mut skipped);
                        rejected += 1;
                        continue;
                    };
                    store_swept_row(db, id, content, identity, vector, &mut report, &mut skipped)
                        .await;
                }
                if rejected == pending.len() && pending.len() > 1 {
                    // Not one text of the batch passed on its own, so the texts
                    // are not the problem: the endpoint is. Leave the rest of the
                    // queue for the next pass rather than paying `batch_cap`
                    // batches of timeouts against a dead endpoint. A batch of one
                    // is not evidence of that: one poison row has already been
                    // skipped for the pass and the cap still bounds the work.
                    tracing::warn!(
                        rows = pending.len(),
                        "every row of the batch failed alone; treating the endpoint as down and ending this pass"
                    );
                    break;
                }
            }
        }
    }
    let remaining: i64 = async {
        let conn = db.acquire().await?;
        let mut stmt = conn
            .prepare(&format!(
                "SELECT count(*) FROM mc_memory WHERE {EMBEDDING_PENDING}"
            ))
            .await?;
        let mut rows = stmt.query([identity]).await?;
        let count: i64 = match rows.next().await? {
            Some(row) => row.get(0)?,
            None => 0,
        };
        Ok::<i64, anyhow::Error>(count)
    }
    .await
    .context("count memories still needing an embedding")?;
    Ok(SweepReport {
        remaining,
        ..report
    })
}

/// Store one swept row's vector under `identity`. A store failure is logged,
/// counted and skipped: the row stays pending for the next pass, and the rest
/// of this pass moves on. A row whose text changed while the batch was being
/// embedded is neither: the compare-and-set declined the write, so the row is
/// already pending with its new text and a later pass picks it up.
async fn store_swept_row(
    db: &Db,
    id: &str,
    content: &str,
    identity: &str,
    vector: &[f32],
    report: &mut SweepReport,
    skipped: &mut Vec<String>,
) {
    match store_embedding(db, id, content, identity, vector).await {
        Ok(true) => report.embedded += 1,
        Ok(false) => {
            tracing::debug!(memory = %id, "memory changed under the sweep; leaving it pending");
        }
        Err(error) => {
            tracing::warn!(memory = %id, error = %error, "store swept embedding failed");
            fail_swept_row(id, report, skipped);
        }
    }
}

/// Count a row this pass failed on and keep the rest of the pass from retrying
/// it, so one bad row cannot pin the head of the queue.
fn fail_swept_row(id: &str, report: &mut SweepReport, skipped: &mut Vec<String>) {
    report.failed += 1;
    skipped.push(id.to_owned());
}

/// Batches one sweep pass may run: `SWEEP_BATCH_CAP` x [`BATCH_SIZE`] rows (640
/// at the sizes these constants carry), whatever the store's size.
const SWEEP_BATCH_CAP: usize = 20;
/// The gap between two sweep passes, measured from the end of the previous one
/// rather than on a fixed clock (see [`spawn_embedding_sweep`]).
const SWEEP_INTERVAL: Duration = Duration::from_secs(600);

/// Keep every active memory's embedding current for the configured embedder.
///
/// Coverage belongs to the store, not to query traffic: a search only reads
/// vectors, and the write path embeds new rows inline, so what is left is
/// whatever a failed inline embed or a model change left behind. This sweep is
/// that owner — newest rows first, a bounded number per pass, idempotent, and
/// moving past a failing row so one unreachable endpoint or one rejected text
/// cannot stall coverage. One pass runs at startup, then one every
/// [`SWEEP_INTERVAL`], counted from the end of the previous pass so a slow pass
/// never stacks passes behind it.
///
/// Started from the server's composer rather than from state construction:
/// tests must not acquire a background writer against their database (the same
/// reason the dreamer, the pruners and the retention sweepers are started
/// there).
#[must_use]
pub fn spawn_embedding_sweep(
    db: Db,
    embedder: Option<Arc<crate::mctx::embed::Embedder>>,
    stop: tokio_util::sync::CancellationToken,
) -> Option<tokio::task::JoinHandle<()>> {
    let embedder = embedder?;
    Some(tokio::spawn(async move {
        loop {
            match embed_missing(&db, &embedder, SWEEP_BATCH_CAP).await {
                Ok(report) => log_sweep(report, SWEEP_BATCH_CAP),
                Err(error) => tracing::warn!(error = %error, "memory embedding sweep failed"),
            }
            // Sleep after the pass rather than ticking a fixed schedule:
            // `interval`'s default burst behaviour fires every missed tick back
            // to back, so an endpoint that hangs one pass would be hit again
            // immediately instead of once per interval.
            tokio::select! {
                () = stop.cancelled() => return,
                () = tokio::time::sleep(SWEEP_INTERVAL) => {}
            }
        }
    }))
}

/// Log one sweep pass: nothing when the pass found no work (the common case on a
/// caught-up store), one `info` line when it did, plus a `warn` when the cap the
/// pass was given held coverage back.
fn log_sweep(report: SweepReport, batch_cap: usize) {
    if report.embedded + report.failed == 0 {
        return;
    }
    tracing::info!(
        embedded = report.embedded,
        failed = report.failed,
        remaining = report.remaining,
        "memory embedding sweep"
    );
    if report.batches == batch_cap && report.remaining > 0 {
        tracing::warn!(
            remaining = report.remaining,
            "memory embedding sweep used its whole batch cap; coverage is still behind"
        );
    }
}

/// One active memory with its stored vector, as `ctx_search`'s semantic lane
/// reads it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EmbeddedMemory {
    /// `#N` handle body.
    pub(crate) id: String,
    /// One of [`CATEGORIES`](super::CATEGORIES).
    pub(crate) category: String,
    /// The fact text.
    pub(crate) content: String,
    /// Creation time (ms), for the search's date filter.
    pub(crate) created_at: i64,
    /// The stored vector, decoded.
    pub(crate) vector: Vec<f32>,
}

/// The project's active memories with the vectors stored under `identity`.
/// Rows embedded under another identity are omitted (they rank as a mismatch
/// anyway, and the sweep re-embeds them).
pub(crate) async fn embedded_memories(
    db: &Db,
    project: &str,
    identity: &str,
) -> Result<Vec<EmbeddedMemory>> {
    let context = format!("load embedded memories for project {project}");
    let result: Result<Vec<EmbeddedMemory>> = async {
        let conn = db.acquire().await?;
        // The inverse of `EMBEDDING_PENDING`: a row is visible to the semantic
        // lane exactly when the sweep would not pick it up.
        let mut stmt = conn
            .prepare(
                "SELECT id, category, content, created_at, embedding FROM mc_memory
                  WHERE project = ?1 AND status = 'active' AND embedding_model = ?2
                    AND embedding IS NOT NULL",
            )
            .await?;
        let mut rows = stmt.query((project, identity)).await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            let blob: Vec<u8> = row.get(4)?;
            out.push(EmbeddedMemory {
                id: row.get(0)?,
                category: row.get(1)?,
                content: row.get(2)?,
                created_at: row.get(3)?,
                vector: crate::mctx::embed::from_blob(&blob),
            });
        }
        Ok(out)
    }
    .await;
    result.with_context(|| context)
}

/// Owners with active memories, ascending. Only pool-hygiene tasks use this
/// enumeration; note and retrospective owners come from their own inputs.
pub async fn projects_with_active_memories(db: &Db) -> Result<Vec<String>> {
    let result: Result<Vec<String>> = async {
        let conn = db.acquire().await?;
        let mut stmt = conn
            .prepare(
                "SELECT DISTINCT project FROM mc_memory WHERE status = 'active' ORDER BY project",
            )
            .await?;
        let mut rows = stmt.query(()).await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(row.get(0)?);
        }
        Ok(out)
    }
    .await;
    result.context("enumerate projects with active memories")
}

/// Stamp the "last checked against the cited files" watermark of the given
/// active memories: `verified_at = at`, nothing else about the row.
///
/// `at` is the START of the run that produced the verdict, not the moment the
/// verdict is applied: a file changed while the verification was in flight must
/// stay newer than the watermark, or that change would only be noticed after
/// the file changed again. `updated_at` is untouched — a verification is not a
/// write, and conflating them made an edited memory look freshly verified.
///
/// A memory rewritten while the verdict was in flight has `updated_at > at`
/// (and `verified_at` already cleared to 0 by the rewrite); it is not stamped,
/// because the verdict never saw its new text. The count excludes such rows.
pub(crate) async fn touch_memories(
    db: &Db,
    project: &str,
    ids: &[String],
    at: i64,
) -> Result<usize> {
    let context = format!("verify memories for project {project}");
    let result: Result<usize> = async {
        let tx = db.begin().await?;
        let mut touched = 0;
        {
            let mut stmt = tx
                .prepare(
                    "UPDATE mc_memory SET verified_at = ?3
                      WHERE project = ?1 AND id = ?2 AND status = 'active'
                        AND updated_at <= ?3",
                )
                .await?;
            for id in ids {
                touched += stmt.execute((project, id.as_str(), at)).await? as usize;
            }
        }
        tx.commit().await?;
        Ok(touched)
    }
    .await;
    result.with_context(|| context)
}

/// Stamp `last_used_at = at` on the active memories a model just retrieved
/// (`ctx_search` hits, `ctx_memory get` rows). Archived and unknown ids are
/// ignored. `updated_at` and `verified_at` are untouched: a retrieval is
/// neither a write nor a verification, and must not move the verify
/// watermark. No DB access when `ids` is empty.
pub(crate) async fn record_use(db: &Db, project: &str, ids: &[&str], at: i64) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let context = format!("record memory use for project {project}");
    let (own, user) = owner_match(project);
    let result: Result<()> = async {
        let tx = db.begin().await?;
        {
            let mut stmt = tx
                .prepare(
                    "UPDATE mc_memory SET last_used_at = ?3
                      WHERE id = ?2 AND project IN (?1, ?4) AND status = 'active'",
                )
                .await?;
            for &id in ids {
                stmt.execute((own, id, at, user)).await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }
    .await;
    result.with_context(|| context)
}

/// The cut-offs of one expiry pass (see `dreamer::expire`). Instants, not
/// ages: the policy is decided once at the task's `now`, and the store only
/// compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExpirePolicy<'a> {
    /// An unconfirmed historian row whose activity timestamps are older than
    /// this is archived.
    pub unconfirmed_before: i64,
    /// A confirmed historian row whose activity timestamps are older than this
    /// is archived.
    pub unused_before: i64,
    /// The `archive_reason` to stamp.
    pub reason: &'a str,
}

/// Single-producer SQL predicate for historian expiry, shared by
/// [`expire_memories`] and [`crate::mctx::memory::count_expirable_memories`].
/// Bind positions: `?1 = owner`, `?2 = source`, `?3 = confirmation sightings`,
/// `?4 = unused_before`, `?5 = unconfirmed_before`.
pub(super) const EXPIRE_ELIGIBLE_WHERE: &str = "project = ?1 AND status = 'active' AND source = ?2 AND MAX(updated_at, last_used_at) < CASE WHEN seen_count >= ?3 THEN ?4 ELSE ?5 END";

/// Archive `owner`'s historian-sourced rows that have aged past `policy`.
/// Returns how many rows were archived. Rows with
/// [`MemorySource::Manual`] are never touched.
///
/// "Touched" is the latest of `updated_at` (a write or a sighting bump) and
/// `last_used_at` (a retrieval or a citation); `verified_at` deliberately does
/// not extend expiry, so periodic file verification cannot keep unused rows
/// alive indefinitely.
pub(crate) async fn expire_memories(
    db: &Db,
    owner: &str,
    policy: &ExpirePolicy<'_>,
    now: i64,
) -> Result<usize> {
    let context = format!("expire memories for {owner}");
    let sql = format!(
        "UPDATE mc_memory
            SET status = 'archived', archive_reason = ?6, archived_at = ?7,
                updated_at = ?7, embedding = NULL, embedding_model = NULL
          WHERE {EXPIRE_ELIGIBLE_WHERE}"
    );
    let result: Result<usize> = async {
        let conn = db.acquire_write().await?;
        let affected = conn
            .execute(
                &sql,
                (
                    owner,
                    MemorySource::HISTORIAN,
                    PROMOTED_CONFIRMATION_SIGHTINGS,
                    policy.unused_before,
                    policy.unconfirmed_before,
                    policy.reason,
                    now,
                ),
            )
            .await?;
        Ok(affected as usize)
    }
    .await;
    result.with_context(|| context)
}
