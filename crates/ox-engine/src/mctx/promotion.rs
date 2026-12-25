//! Historian facts → project memory: the promotion pass that turns a run's
//! `<facts>` side channel into `mc_memory` writes.
//!
//! The decision ([`plan_promotion`]) is pure: it delegates duplicate detection
//! to the single-producer [`memory::find_duplicate`] under
//! [`memory::DedupPolicy::for_promotion`] and emits a write action per fact.
//! [`apply`] is the thin edge that reads the rows and executes the actions
//! inside the historian's publish transaction, so compartments and promoted
//! memories commit or roll back together. Every `mc_memory` statement lives in
//! [`crate::mctx::memory`]; this module only orchestrates its primitives.
//!
//! Reference: magic-context `memory/promotion.ts::promoteSessionFactsDurable`
//! (`:49-94`) and `storage-memory.ts::getMemoryByHash` (`:347-356`).
//!
//! # Deviations from the reference (documented, not accidental)
//!
//! - **D1 — no stored hash.** The reference stores an md5 `normalized_hash`
//!   column under `UNIQUE(project_path, category, normalized_hash)`. ox stores
//!   none and normalizes in memory on every pass via
//!   [`memory::normalize_fact`] inside [`memory::find_duplicate`]: a derived
//!   column would drift from `content` across the memory tool's UPDATEs, and a
//!   project holds few memories.
//! - **D2 — no per-category TTL.** The reference stores `expires_at`; ox's
//!   dreamer instead derives expiry for historian facts from existing usage,
//!   verification and write timestamps in the dreamer's `expire` task.
//! - **D3 — archived rows count as hits (same as the reference).** The
//!   reference's hash lookup has no status filter; ox matches `active` and
//!   `archived` rows alike via [`memory::promotion_dedup_rows`]. A hit on an
//!   archived row only bumps it: a fact the user, expiry, verify, curate or
//!   merge retired is never automatically reactivated or re-inserted. Archival
//!   is sticky regardless of reason; this pass provides no restore API.
//! - **D4 — pre-transaction embeddings.** When an embedder is configured, the
//!   caller computes embeddings once before opening the publish transaction
//!   (best-effort, never blocking a fold on endpoint failure). New rows persist
//!   their vector atomically in the same `INSERT`; the transaction never
//!   performs network I/O.
//! - **D5 — the five v2 categories only.** The reference's
//!   `PROMOTABLE_CATEGORIES` also admits legacy categories. ox accepts
//!   [`crate::mctx::memory::CATEGORIES`] only, and the historian parser has
//!   already dropped every other category, so this pass does not re-check.
//!
//! The historian's `<user_observations>` take the same path into the user
//! tier: [`user_candidates`] shapes them as [`FactCandidate`]s of
//! [`crate::mctx::memory::USER_PROFILE`], and [`apply`] runs against
//! [`crate::mctx::memory::USER_SCOPE`] instead of the project. One dedup, one
//! `seen_count`, one confirmation rule for both tiers.

use std::collections::HashSet;

use anyhow::{Context as _, Result};

use crate::mctx::historian_validate::FactCandidate;
use crate::mctx::memory;
use crate::mctx::redact;
use ox_db::WriteTx;

#[cfg(test)]
mod tests;

/// One write the promotion pass makes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum PromotionAction<'a> {
    /// The fact matches an existing stored memory (exact or semantic): count
    /// the sighting.
    Bump {
        /// The stored memory's id.
        id: &'a str,
    },
    /// The fact is new: insert it.
    Insert {
        /// The fact's category.
        category: &'a str,
        /// The fact text, verbatim.
        content: &'a str,
        /// Precomputed embedding vector, when available.
        embedding: Option<&'a [f32]>,
    },
}

/// What one promotion pass wrote, for the run log.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PromotionSummary {
    /// New memories inserted.
    pub inserted: usize,
    /// Existing memories whose `seen_count` was bumped.
    pub bumped: usize,
}

/// Decide the write for each fact, in order.
///
/// Delegates duplicate detection to [`memory::find_duplicate`] under
/// [`memory::DedupPolicy::for_promotion`]: an exact `(category, normalized
/// content)` hit (including archived rows, preserving D3 sticky archival) or a
/// semantic near-duplicate (`>= 0.90`, or `>= 0.95` within `PROJECT_RULES` for
/// directive-shaped rules) bumps that memory; otherwise it is inserted.
///
/// Facts that normalize to the same `(category, key)` within one batch produce
/// one action: the first decides, the rest are dropped. Multiple paraphrased
/// facts in the same batch matching the same stored memory id bump that memory
/// at most once per fold. Blank facts are skipped, as in the reference.
///
/// Stored rows hold redacted text, so each fact is keyed on its redacted
/// form; facts that differ only in a secret share one key.
#[must_use]
pub(crate) fn plan_promotion<'a>(
    facts: &'a [FactCandidate],
    fact_embeddings: &[Option<&'a [f32]>],
    existing: &'a [memory::DedupRow],
) -> Vec<PromotionAction<'a>> {
    let policy = memory::DedupPolicy::for_promotion();
    let mut seen: HashSet<(&'a str, String)> = HashSet::new();
    let mut bumped: HashSet<&'a str> = HashSet::new();
    let mut actions = Vec::new();
    for (idx, fact) in facts.iter().enumerate() {
        let redacted = redact::redact_secrets(&fact.content);
        let key = memory::normalize_fact(&redacted);
        if key.is_empty() {
            continue;
        }
        let category = fact.category.as_str();
        if !seen.insert((category, key)) {
            continue;
        }
        let embedding = fact_embeddings.get(idx).copied().flatten();
        let candidate = memory::DedupCandidate {
            category,
            content: &redacted,
            embedding,
        };
        match memory::find_duplicate(&candidate, existing, &policy) {
            memory::WriteDedupVerdict::ExactDuplicate { id }
            | memory::WriteDedupVerdict::NearDuplicate { id, .. } => {
                if bumped.insert(id) {
                    actions.push(PromotionAction::Bump { id });
                }
            }
            memory::WriteDedupVerdict::SimilarHint { .. } | memory::WriteDedupVerdict::Unique => {
                actions.push(PromotionAction::Insert {
                    category,
                    // Raw text is fine here: `insert_promoted_with_embedding` redacts on store.
                    content: &fact.content,
                    embedding,
                });
            }
        }
    }
    actions
}

/// The historian's user observations as promotion candidates for the user
/// tier. Observations carry no compartment anchor (they are about the user,
/// not a stretch of transcript). Consumes the strings: the observations are
/// not read again after promotion.
#[must_use]
pub(crate) fn user_candidates(observations: Vec<String>) -> Vec<FactCandidate> {
    observations
        .into_iter()
        .map(|content| FactCandidate {
            category: memory::USER_PROFILE.to_owned(),
            content,
            origin_compartment_index: None,
        })
        .collect()
}

/// Promote `facts` into `owner`'s memories inside the caller's transaction,
/// where `owner` is a project or [`memory::USER_SCOPE`].
///
/// Reads the owner's active and archived memories via
/// [`memory::promotion_dedup_rows`], plans the writes with [`plan_promotion`]
/// and executes them. Any `embeddings` (`(identity, per_fact_vectors)`) must be
/// computed before the transaction opens. A storage failure is returned so the
/// caller's publish rolls back as a whole.
pub(crate) async fn apply(
    tx: &WriteTx<'_>,
    project: &str,
    facts: &[FactCandidate],
    embeddings: Option<(&str, &[Option<Vec<f32>>])>,
    now: i64,
) -> Result<PromotionSummary> {
    let result: Result<PromotionSummary> = async {
        let embed_identity = embeddings.map(|(identity, _)| identity);
        let rows = memory::promotion_dedup_rows(tx, project, embed_identity).await?;
        let borrowed_embeddings: Vec<Option<&[f32]>> = match embeddings {
            Some((_, vectors)) => vectors.iter().map(|vec| vec.as_deref()).collect(),
            None => Vec::new(),
        };
        let actions = plan_promotion(facts, &borrowed_embeddings, &rows);

        let mut summary = PromotionSummary::default();
        let insert_count = actions
            .iter()
            .filter(|action| matches!(action, PromotionAction::Insert { .. }))
            .count();
        let mut next_id = if insert_count > 0 {
            let count_i64 = i64::try_from(insert_count).context("promotion batch size overflow")?;
            memory::allocate_memory_ids(tx, count_i64).await?
        } else {
            0
        };
        for action in actions {
            match action {
                PromotionAction::Bump { id } => {
                    memory::bump_seen_count(tx, id, now).await?;
                    summary.bumped += 1;
                }
                PromotionAction::Insert {
                    category,
                    content,
                    embedding,
                } => {
                    let id = next_id.to_string();
                    next_id += 1;
                    let emb = embed_identity.zip(embedding);
                    memory::insert_promoted_with_embedding(
                        tx, &id, project, category, content, now, emb,
                    )
                    .await?;
                    summary.inserted += 1;
                }
            }
        }
        Ok(summary)
    }
    .await;
    result.with_context(|| format!("promote historian facts for project {project}"))
}
