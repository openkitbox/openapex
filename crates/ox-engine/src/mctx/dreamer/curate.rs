use std::collections::BTreeMap;

use anyhow::Result;

use crate::mctx::embed::Embedder;
use crate::mctx::memory::{self, CurateRow};
use ox_db::Db;

use super::cluster;
use super::manifest::{
    self, ApplyReport, Archive, attr_of, complete_manifest_body, directive_shaped_project_rule,
    keep_batch_id, merge_regex,
};
use super::schedule::DreamState;
use super::scheduler::Dreamer;
use super::task::{FailureClass, TaskFailure, TaskOutcome};

#[cfg(test)]
mod tests;

const MAX_MERGED_CONTENT_CHARS: usize = 20_000;

/// The curate task's prefixed completion prompt, upgraded for bounded
/// similarity clusters, cross-category consolidation within an owner, lossless
/// multi-fact synthesis, and safe `PROJECT_RULES` directive consolidation.
pub(super) const CURATE_SYSTEM_PROMPT: &str = "You are a memory-pool curator for the magic-context system. You keep a project's cross-session memory store lean, non-redundant, and well-formed.

## Rules
1. **Assume the pool is accurate.** A separate verify task checks memories against code. You handle QUALITY only — duplicates, overlap, wording, and synthesis — never correctness, and you do NOT read the codebase.
2. **Never mint new facts.** Merge, tighten, and synthesize only what is already present; never add outside knowledge.
3. **Present-tense operational language.** \"X uses Y\", not \"X was changed to use Y\".
4. **One cohesive subject per memory.** When 3 or more memories state related non-overlapping facts about the same subject, synthesize them into ONE compact, standalone, present-tense memory via `<merge ids=\"1,2,3\" category=\"...\">...</merge>` with zero information loss.
5. **Be conservative with archives.** Emit `<archive>` only when another memory in this batch already preserves all of its information, and always give a nonblank `reason`. Never archive a `PROJECT_RULES` directive.
6. **Cross-category merges are allowed within the owner's allowed categories** listed in the user prompt. Choose the best-fitting allowed `category` for the consolidated memory.
7. **Directive safety (`PROJECT_RULES`).** If any memory in a `<merge>` is a `PROJECT_RULES` directive, the target `category` MUST be `PROJECT_RULES` and the merged text MUST remain a clear directive that preserves every rule constraint without dropping detail.

Output ONE XML manifest at the very end and NOTHING else — no narration, no per-memory commentary, no reasoning:
<curate>
<merge ids=\"1,2,3\" category=\"ARCHITECTURE\">consolidated canonical text</merge>
<archive id=\"4\" reason=\"fully restated by #1\"/>
</curate>

Rules:
- Each id you mention must appear at most once, and must come from the batch below.
- `<merge>` needs at least two ids and the consolidated text; `<archive>` needs a nonblank `reason`.
- A run that changes nothing is a valid answer: emit an empty `<curate></curate>`.";

/// Render the `curate` user prompt for one bounded batch. Each row displays its
/// handle and category (`#id [CATEGORY]: content`) so cross-category merges
/// have full context.
#[must_use]
pub(super) fn render_curate_prompt(
    owner: &str,
    allowed_categories: &[&str],
    batch: &[&CurateRow],
) -> String {
    let categories = allowed_categories.join(", ");
    let mut parts = Vec::with_capacity(batch.len() + 1);
    parts.push(format!(
        "## Owner: {owner}\n\nAllowed categories: `{categories}`.\n\nThe memories below are assumed ACCURATE (a separate verify task keeps them true). Merge duplicates, synthesize closely related facts about the same subject into compact standalone memories without losing detail, and archive only what another memory in this batch already restates. The batch:\n"
    ));
    for memory in batch {
        parts.push(format!(
            "#{} [{}]: {}",
            memory.id, memory.category, memory.content
        ));
    }
    parts.join("\n")
}

/// The parsed `<curate>` manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct CurateManifest {
    pub(super) merges: Vec<CurateMerge>,
    pub(super) archives: Vec<Archive>,
}

/// One `<merge>`: the ids to collapse, the optional target category, and the
/// consolidated text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CurateMerge {
    pub(super) ids: Vec<String>,
    pub(super) category: Option<String>,
    pub(super) content: String,
}

/// A `<merge>` that passed all safety and owner-scope invariants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ValidatedMerge {
    pub(super) ids: Vec<String>,
    pub(super) category: Option<String>,
    pub(super) content: String,
}

/// Pure validation output shared by [`apply_curate_manifest`] and read-only
/// `preview`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ValidatedCurate {
    pub(super) merges: Vec<ValidatedMerge>,
    pub(super) archives: Vec<Archive>,
    pub(super) refused: usize,
}

/// Parse a `<curate>` manifest against `batch` with fail-closed root, duplicate
/// id, and nonblank archive-reason checks.
pub(super) fn parse_curate_manifest(
    text: &str,
    batch: &[&CurateRow],
) -> Result<CurateManifest, String> {
    let body = complete_manifest_body(text, "curate")?;
    let mut manifest = CurateManifest {
        archives: manifest::parse_archives(&body)?,
        ..CurateManifest::default()
    };
    for captures in merge_regex().captures_iter(&body) {
        let attrs = captures.get(1).map_or("", |m| m.as_str());
        let raw_ids = attr_of(attrs, "ids").ok_or("curate manifest <merge> is missing ids")?;
        let mut ids: Vec<String> = Vec::new();
        for id in raw_ids.split(',') {
            let id = id.trim().to_owned();
            if id.is_empty() {
                continue;
            }
            if ids.contains(&id) {
                return Err(format!("curate manifest <merge> lists id {id} twice"));
            }
            ids.push(id);
        }
        if ids.len() < 2 {
            return Err("curate manifest <merge> needs at least two ids".to_owned());
        }
        manifest.merges.push(CurateMerge {
            ids,
            category: attr_of(attrs, "category"),
            content: captures.get(2).map_or("", |m| m.as_str()).trim().to_owned(),
        });
    }

    let batch_ids: Vec<&str> = batch.iter().map(|memory| memory.id.as_str()).collect();
    // A merge is all-or-nothing: one id outside the batch drops the whole
    // merge rather than rewriting a survivor from an unintended group.
    let mut known: Vec<String> = Vec::new();
    let mut unknown = 0usize;
    let mut merges: Vec<CurateMerge> = Vec::new();
    for merge in std::mem::take(&mut manifest.merges) {
        let outside = merge
            .ids
            .iter()
            .filter(|id| !batch_ids.contains(&id.as_str()))
            .count();
        if outside > 0 {
            unknown += outside;
            continue;
        }
        if let Some(duplicate) = merge.ids.iter().find(|id| known.contains(id)) {
            return Err(format!(
                "curate manifest lists id {duplicate} in more than one element"
            ));
        }
        known.extend(merge.ids.iter().cloned());
        merges.push(merge);
    }
    manifest.merges = merges;

    let mut error = None;
    manifest.archives.retain(|archive| {
        keep_batch_id(
            &archive.id,
            &batch_ids,
            &mut known,
            &mut unknown,
            &mut error,
        )
    });
    if let Some(error) = error {
        return Err(error);
    }
    if unknown > 0 {
        tracing::warn!(
            unknown,
            "curate manifest named memories outside the batch; dropped"
        );
    }
    Ok(manifest)
}

/// Pure verdict validator — single producer for both [`apply_curate_manifest`]
/// and read-only `preview`.
///
/// Enforces owner category scope, content bounds, strict refusal of directive
/// `<archive>`, and the three safety invariants for merging any
/// [`directive_shaped_project_rule`]:
/// 1. effective target category must be `PROJECT_RULES`;
/// 2. merged text must itself pass `directive_shaped_project_rule`;
/// 3. merged text must preserve at least 40% of the longest directive member's
///    character length.
#[must_use]
pub(super) fn validate_curate_manifest(
    owner: &str,
    batch: &[&CurateRow],
    manifest: &CurateManifest,
) -> ValidatedCurate {
    let allowed = memory::categories_of(owner);
    let mut out = ValidatedCurate::default();

    for merge in &manifest.merges {
        if let Some(cat) = merge.category.as_deref()
            && !allowed.contains(&cat)
        {
            tracing::warn!(
                owner,
                requested = cat,
                "curate merge target category outside owner scope; refused"
            );
            out.refused += 1;
            continue;
        }

        let members: Vec<&CurateRow> = merge
            .ids
            .iter()
            .filter_map(|id| batch.iter().copied().find(|row| row.id == *id))
            .collect();
        if members.len() < 2 || members.len() != merge.ids.len() {
            tracing::warn!(owner, "curate merge referenced ids outside batch; refused");
            out.refused += 1;
            continue;
        }

        let content = merge.content.trim();
        let content_chars = content.chars().count();
        if content.is_empty() || content_chars > MAX_MERGED_CONTENT_CHARS {
            tracing::warn!(
                owner,
                content_chars,
                "curate merge unsafe content length; refused"
            );
            out.refused += 1;
            continue;
        }

        let member_refs: Vec<(&str, &str, &str)> = members
            .iter()
            .copied()
            .map(|m| (m.id.as_str(), m.category.as_str(), m.content.as_str()))
            .collect();
        let target_category = match memory::check_directive_merge_safety(
            merge.category.as_deref(),
            &member_refs,
            content,
        ) {
            Ok(category) => category.map(str::to_owned),
            Err(reason) => {
                tracing::warn!(owner, reason, "curate safety refusal");
                out.refused += 1;
                continue;
            }
        };

        out.merges.push(ValidatedMerge {
            ids: merge.ids.clone(),
            category: target_category,
            content: content.to_owned(),
        });
    }

    for archive in &manifest.archives {
        let Some(row) = batch.iter().copied().find(|row| row.id == archive.id) else {
            tracing::warn!(
                owner,
                memory_id = %archive.id,
                "curate archive outside batch; refused"
            );
            out.refused += 1;
            continue;
        };
        if archive.reason.trim().is_empty() {
            tracing::warn!(
                owner,
                memory_id = %archive.id,
                "curate archive missing reason; refused"
            );
            out.refused += 1;
            continue;
        }
        if directive_shaped_project_rule(&row.category, &row.content) {
            tracing::warn!(
                owner,
                memory_id = %archive.id,
                reason = "directive-shaped-project-rule",
                "curate safety refusal"
            );
            out.refused += 1;
            continue;
        }
        out.archives.push(archive.clone());
    }

    out
}

/// Validate and apply a parsed `<curate>` manifest against `db`, re-checking
/// each row's snapshot `updated_at` and live directive invariants atomically
/// inside each write transaction.
pub(super) async fn apply_curate_manifest(
    db: &Db,
    owner: &str,
    batch: &[&CurateRow],
    manifest: &CurateManifest,
) -> Result<ApplyReport> {
    let validated = validate_curate_manifest(owner, batch, manifest);
    let mut report = ApplyReport {
        refused: validated.refused,
        ..ApplyReport::default()
    };

    for merge in &validated.merges {
        let member_versions: Vec<(&str, i64)> = merge
            .ids
            .iter()
            .filter_map(|id| {
                batch
                    .iter()
                    .copied()
                    .find(|row| row.id == *id)
                    .map(|row| (row.id.as_str(), row.updated_at))
            })
            .collect();
        match memory::merge_memories_checked(
            db,
            owner,
            &member_versions,
            &merge.content,
            merge.category.as_deref(),
            true,
        )
        .await?
        {
            memory::MergeAttempt::Merged(_) => report.merged += 1,
            memory::MergeAttempt::Refused => report.refused += 1,
            memory::MergeAttempt::Skipped => {}
        }
    }

    for archive in &validated.archives {
        let Some(row) = batch.iter().copied().find(|row| row.id == archive.id) else {
            report.refused += 1;
            continue;
        };
        match memory::archive_memory_if_unchanged(
            db,
            owner,
            &archive.id,
            row.updated_at,
            &archive.reason,
            true,
        )
        .await?
        {
            memory::ArchiveAttempt::Archived => report.archived += 1,
            memory::ArchiveAttempt::Refused => report.refused += 1,
            memory::ArchiveAttempt::Skipped => {}
        }
    }

    Ok(report)
}

/// Extract `"unembedded:<category>:"` from an unembedded fallback batch key so
/// rotation preserves fingerprints of other unembedded categories while stale
/// `cluster:*` keys are garbage-collected.
fn unembedded_category_prefix(key: &str) -> Option<&str> {
    let rest = key.strip_prefix("unembedded:")?;
    let colon = rest.find(':')?;
    Some(&key[..("unembedded:".len() + colon + 1)])
}

impl Dreamer {
    /// `curate`: three-layer consolidation funnel planned by the single
    /// producer [`cluster::plan_consolidation`]:
    /// 1. Layer 1a zero-LLM exact normalized dedup (`exact_dup`);
    /// 2. Layer 2 zero-LLM high-similarity dedup (`similarity_merge`, exempting
    ///    directive-shaped `PROJECT_RULES` and oversized clusters);
    /// 3. Layer 3 bounded (`<= 20` rows, `<= 4` batches/tick) LLM consolidation
    ///    with per-batch dirty fingerprinting.
    pub(super) async fn run_curate(
        &self,
        project: &str,
        state: &DreamState,
        started_at: i64,
    ) -> TaskOutcome {
        let svc = self.live.current();
        let embed_identity = svc.embedder.as_deref().map(Embedder::identity);
        let rows = match memory::active_memories_for_curate(&self.db, project, embed_identity).await
        {
            Ok(rows) => rows,
            Err(error) => return TaskOutcome::Failed(TaskFailure::host("read memories", &error)),
        };
        let allowed = memory::categories_of(project);
        let plan = cluster::plan_consolidation(
            &rows,
            allowed,
            state.rotation_cursor,
            Some(&state.fingerprints),
        );

        let mut report = ApplyReport::default();
        let mut auto_applied = 0usize;

        for merge in plan
            .exact_merges
            .iter()
            .chain(plan.similarity_merges.iter())
        {
            let survivor = &rows[merge.survivor_idx];
            let losers: Vec<(String, i64)> = merge
                .loser_indices
                .iter()
                .map(|&idx| (rows[idx].id.clone(), rows[idx].updated_at))
                .collect();
            match memory::archive_duplicates(
                &self.db,
                project,
                &survivor.id,
                survivor.updated_at,
                &losers,
                merge.reason,
                started_at,
            )
            .await
            {
                Ok(archived) if archived > 0 => {
                    report.merged += 1;
                    report.archived += archived;
                    auto_applied += archived;
                }
                Ok(_) => {}
                Err(error) => {
                    let failure = TaskFailure::host("archive duplicate memories", &error);
                    if auto_applied == 0 {
                        return TaskOutcome::Failed(failure);
                    }
                    tracing::warn!(
                        project = %project,
                        error = %failure.message,
                        "dreamer curate hit error after earlier auto-merges; settling partial progress"
                    );
                    return TaskOutcome::Completed {
                        detail: report.describe(),
                        cursor: None,
                        fingerprints: None,
                        merged: report.merged,
                        archived: report.archived,
                    };
                }
            }
        }

        // Seed `next_fingerprints` with:
        // 1. Every previously settled entry whose key is still active in
        //    `plan.active_keys` (preserving settled clusters across multi-tick
        //    traversal and surviving mid-pass failures, while GC-ing dissolved
        //    cluster keys); and
        // 2. Unvisited `unembedded:*` category keys from `state.fingerprints`
        //    so other categories in rotation retain their settled fingerprints.
        let visited_unembedded_prefixes: Vec<&str> = plan
            .active_keys
            .iter()
            .filter_map(|key| unembedded_category_prefix(key))
            .collect();
        let mut next_fingerprints: BTreeMap<String, String> = state
            .fingerprints
            .iter()
            .filter(|(key, _)| {
                plan.active_keys.contains(key.as_str())
                    || unembedded_category_prefix(key)
                        .is_some_and(|prefix| !visited_unembedded_prefixes.contains(&prefix))
            })
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        let mut llm_batches_run = 0usize;
        let mut llm_failed = false;

        for batch in &plan.llm_batches {
            let fp_val = cluster::batch_fingerprint_value(&rows, &batch.indices);
            let batch_rows: Vec<&CurateRow> = batch.indices.iter().map(|&idx| &rows[idx]).collect();
            let prompt = render_curate_prompt(project, allowed, &batch_rows);
            let outcome = match self.complete(CURATE_SYSTEM_PROMPT, &prompt).await {
                Ok(text) => match parse_curate_manifest(&text, &batch_rows) {
                    Ok(manifest) => {
                        apply_curate_manifest(&self.db, project, &batch_rows, &manifest)
                            .await
                            .map_err(|error| TaskFailure::host("apply curate manifest", &error))
                    }
                    Err(message) => Err(TaskFailure {
                        class: FailureClass::ParseFailed,
                        message,
                    }),
                },
                Err(failure) => Err(failure),
            };
            match outcome {
                Ok(batch_report) => {
                    report.merged += batch_report.merged;
                    report.archived += batch_report.archived;
                    report.refused += batch_report.refused;
                    llm_batches_run += 1;
                    // Record the input fingerprint: if this batch mutated rows,
                    // their `updated_at` moved so the next pass re-checks once
                    // and then settles.
                    next_fingerprints.insert(batch.key.clone(), fp_val);
                }
                Err(failure) => {
                    next_fingerprints.remove(&batch.key);
                    if auto_applied == 0 && llm_batches_run == 0 {
                        return TaskOutcome::Failed(failure);
                    }
                    tracing::warn!(
                        project = %project,
                        batch = %batch.key,
                        class = failure.class.as_str(),
                        error = %failure.message,
                        "dreamer curate batch failed after prior progress; deferring remainder"
                    );
                    llm_failed = true;
                    break;
                }
            }
        }

        if auto_applied == 0 && llm_batches_run == 0 {
            let detail = if plan.skipped_unchanged_batches > 0 {
                format!(
                    "all {} planned batches unchanged since last curate run",
                    plan.skipped_unchanged_batches
                )
            } else {
                "no duplicate, similar, or unembedded batch eligible for curation".to_owned()
            };
            return TaskOutcome::Skipped {
                detail,
                cursor: plan.next_cursor,
            };
        }

        TaskOutcome::Completed {
            detail: report.describe(),
            cursor: if llm_failed { None } else { plan.next_cursor },
            fingerprints: Some(next_fingerprints),
            merged: report.merged,
            archived: report.archived,
        }
    }
}
