//! Single-producer write-side deduplication decision logic.
//!
//! Pure function over borrowed candidate text, optional precomputed vector, and
//! stored [`DedupRow`]s (zero I/O, zero database access). All three memory
//! write paths (`ctx_memory write`, `dreamer::retrospective` via
//! `publish_lesson_with_embedding`, and `historian` promotion) delegate here
//! with their own [`DedupPolicy`].

use crate::mctx::embed;

use super::{DedupRow, directive_shaped_project_rule, normalize_fact};

#[cfg(test)]
mod tests;

/// Cosine threshold at or above which `ctx_memory write` and retrospective
/// lesson publication automatically treat a non-directive candidate as a
/// near-duplicate and skip insertion.
pub const WRITE_DEDUP_AUTO_THRESHOLD: f32 = 0.92;

/// Cosine threshold at or above which `ctx_memory write` still inserts the new
/// memory but attaches a non-fatal hint pointing at the most similar row.
pub const WRITE_DEDUP_HINT_THRESHOLD: f32 = 0.80;

/// Stricter cosine threshold required before auto-blocking a directive-shaped
/// `PROJECT_RULES` entry (and only against another `PROJECT_RULES` row),
/// preventing near-antonym rules such as "must" vs "must not" from colliding.
pub const RULE_DEDUP_AUTO_THRESHOLD: f32 = 0.95;

/// Cosine threshold at or above which historian promotion treats a candidate as
/// a sighting of an existing memory and bumps `seen_count` instead of
/// inserting a second row.
pub const PROMOTION_SEMANTIC_DEDUP_THRESHOLD: f32 = 0.90;

/// The fact a caller is about to write, with its already-redacted text and
/// optional precomputed embedding vector.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DedupCandidate<'a> {
    /// Target category (`PROJECT_RULES`, `ARCHITECTURE`, `USER_PROFILE`, ...).
    pub category: &'a str,
    /// Candidate fact text (redacted by the caller before dedup).
    pub content: &'a str,
    /// Precomputed embedding vector for `content`, if available.
    pub embedding: Option<&'a [f32]>,
}

/// Thresholds and category matching rules for one write entry point.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DedupPolicy {
    /// Minimum cosine similarity for a non-directive near-duplicate block.
    pub auto_threshold: f32,
    /// Minimum cosine similarity for a directive-shaped `PROJECT_RULES` block.
    pub rule_auto_threshold: f32,
    /// Optional lower threshold for returning a non-blocking [`WriteDedupVerdict::SimilarHint`].
    pub hint_threshold: Option<f32>,
    /// Whether exact normalized text matching must also match `category`.
    pub require_same_category_for_exact: bool,
}

impl DedupPolicy {
    /// Policy for explicit `ctx_memory write` tool calls.
    #[must_use]
    pub const fn for_write() -> Self {
        Self {
            auto_threshold: WRITE_DEDUP_AUTO_THRESHOLD,
            rule_auto_threshold: RULE_DEDUP_AUTO_THRESHOLD,
            hint_threshold: Some(WRITE_DEDUP_HINT_THRESHOLD),
            require_same_category_for_exact: false,
        }
    }

    /// Policy for automatic retrospective lesson publication.
    #[must_use]
    pub const fn for_retrospective() -> Self {
        Self {
            auto_threshold: WRITE_DEDUP_AUTO_THRESHOLD,
            rule_auto_threshold: RULE_DEDUP_AUTO_THRESHOLD,
            hint_threshold: None,
            require_same_category_for_exact: false,
        }
    }

    /// Policy for historian `<facts>` / `<user_observations>` promotion.
    #[must_use]
    pub const fn for_promotion() -> Self {
        Self {
            auto_threshold: PROMOTION_SEMANTIC_DEDUP_THRESHOLD,
            rule_auto_threshold: RULE_DEDUP_AUTO_THRESHOLD,
            hint_threshold: None,
            require_same_category_for_exact: true,
        }
    }
}

/// Result of comparing a [`DedupCandidate`] against existing rows of the same
/// owner.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WriteDedupVerdict<'a> {
    /// Normalized text matched an existing row exactly.
    ExactDuplicate { id: &'a str },
    /// Cosine similarity reached the effective auto-block threshold.
    NearDuplicate { id: &'a str, similarity: f32 },
    /// Cosine similarity fell in the hint band (`hint_threshold..auto`).
    SimilarHint { id: &'a str, similarity: f32 },
    /// No duplicate or similar row matched under `policy`.
    Unique,
}

/// Decide whether `candidate` duplicates or closely resembles any row in
/// `existing` under `policy`.
#[must_use]
pub fn find_duplicate<'a>(
    candidate: &DedupCandidate<'_>,
    existing: &'a [DedupRow],
    policy: &DedupPolicy,
) -> WriteDedupVerdict<'a> {
    let normalized = normalize_fact(candidate.content);
    if normalized.is_empty() {
        return WriteDedupVerdict::Unique;
    }

    let candidate_is_directive =
        directive_shaped_project_rule(candidate.category, candidate.content);

    // 1. Exact normalized text pass. A directive-shaped `PROJECT_RULES`
    //    candidate must not be shadowed by an unprotected non-rule row.
    for row in existing {
        if (policy.require_same_category_for_exact || candidate_is_directive)
            && row.category != candidate.category
        {
            continue;
        }
        if normalize_fact(&row.content) == normalized {
            return WriteDedupVerdict::ExactDuplicate { id: &row.id };
        }
    }

    // 2. Semantic cosine pass (only when the caller provided a candidate vector).
    let Some(candidate_vec) = candidate.embedding else {
        return WriteDedupVerdict::Unique;
    };

    let mut best_near: Option<(&'a DedupRow, f32)> = None;
    let mut best_any: Option<(&'a DedupRow, f32)> = None;
    for row in existing {
        let Some(row_vec) = row.embedding.as_deref() else {
            continue;
        };
        let sim = embed::cosine(candidate_vec, row_vec);
        if !sim.is_finite() {
            continue;
        }
        if best_any.is_none_or(|(_, best_sim)| sim > best_sim) {
            best_any = Some((row, sim));
        }
        let qualifies_near = if candidate_is_directive
            || directive_shaped_project_rule(&row.category, &row.content)
        {
            candidate.category == row.category && sim >= policy.rule_auto_threshold
        } else {
            sim >= policy.auto_threshold
        };
        if qualifies_near && best_near.is_none_or(|(_, best_sim)| sim > best_sim) {
            best_near = Some((row, sim));
        }
    }

    if let Some((row, similarity)) = best_near {
        return WriteDedupVerdict::NearDuplicate {
            id: &row.id,
            similarity,
        };
    }

    if let Some((row, similarity)) = best_any
        && policy
            .hint_threshold
            .is_some_and(|threshold| similarity >= threshold)
    {
        return WriteDedupVerdict::SimilarHint {
            id: &row.id,
            similarity,
        };
    }

    WriteDedupVerdict::Unique
}
