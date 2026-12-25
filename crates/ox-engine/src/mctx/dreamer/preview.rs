//! Read-only observability and dry-run consolidation preview for [`Dreamer`].
//!
//! Kept separate from `scheduler.rs` so read-only inspection and dry-run
//! simulation stay clearly isolated from mutating task execution while sharing
//! the exact same single-producer planner ([`super::cluster::plan_consolidation`]),
//! manifest validator ([`super::curate::validate_curate_manifest`]), and
//! lifecycle SQL predicates.

use anyhow::Result;

use crate::mctx::embed::Embedder;
use crate::mctx::memory;

use super::cluster;
use super::curate::{
    CURATE_SYSTEM_PROMPT, parse_curate_manifest, render_curate_prompt, validate_curate_manifest,
};
use super::expire;
use super::runs::{
    self, DreamPreview, DreamRunRecord, DreamerStatus, InFlightEntry, PreviewArchiveProposal,
    PreviewMergeProposal,
};
use super::schedule;
use super::scheduler::Dreamer;
use super::task::DreamTask;

impl Dreamer {
    /// Snapshot the live dreamer configuration, currently running `(project, task)`
    /// pairs, memory pool totals, persisted per-task schedule states, and recent
    /// run history.
    pub async fn status(&self, project: Option<&str>, run_limit: usize) -> Result<DreamerStatus> {
        let svc = self.live.current();
        let in_flight: Vec<InFlightEntry> = {
            let guard = self.in_flight.lock().expect("dreamer in-flight lock");
            let mut list: Vec<InFlightEntry> = guard
                .iter()
                .filter(|(owner, _)| project.is_none_or(|target| target == owner))
                .map(|(owner, task)| InFlightEntry {
                    project: owner.clone(),
                    task: task.as_str().to_owned(),
                })
                .collect();
            list.sort_by(|a, b| a.project.cmp(&b.project).then_with(|| a.task.cmp(&b.task)));
            list
        };
        let running = !in_flight.is_empty();
        let embed_identity = svc.embedder.as_deref().map(Embedder::identity);
        let memory_counts = memory::memory_pool_counts(&self.db, project, embed_identity)
            .await?
            .into();
        let states = runs::list_dream_states(&self.db, project).await?;
        let recent_runs = runs::recent_runs(&self.db, run_limit).await?;
        Ok(DreamerStatus {
            enabled: svc.config.magic_context.enabled && svc.config.magic_context.dreamer_enabled,
            interval_minutes: svc.config.magic_context.dreamer_interval_minutes,
            archive_retention_days: svc.config.magic_context.archive_retention_days,
            running,
            in_flight,
            memory_counts,
            states,
            recent_runs,
        })
    }

    /// Read the most recent persisted dream runs (bounded by `runs.rs`).
    pub async fn recent_runs(&self, limit: usize) -> Result<Vec<DreamRunRecord>> {
        runs::recent_runs(&self.db, limit).await
    }

    /// Strict zero-mutation dry-run preview of consolidation, expiration, and
    /// physical archive purge at `now`.
    ///
    /// Shares [`cluster::plan_consolidation`] and [`validate_curate_manifest`]
    /// with [`Dreamer::run_now`] / [`Dreamer::tick`] and never writes to
    /// `mc_memory`, `mc_dream_state`, or `mc_dream_run`.
    pub async fn preview(
        &self,
        project: Option<&str>,
        now: i64,
        include_llm: bool,
    ) -> Result<DreamPreview> {
        let svc = self.live.current();
        let embed_identity = svc.embedder.as_deref().map(Embedder::identity);
        let owners = match project {
            Some(owner) => vec![owner.to_owned()],
            None => memory::projects_with_active_memories(&self.db).await?,
        };
        let expire_policy = expire::policy_at(now);
        let mut preview = DreamPreview::default();

        for owner in &owners {
            let rows = memory::active_memories_for_curate(&self.db, owner, embed_identity).await?;
            let state = schedule::load_state(&self.db, owner, DreamTask::Curate).await?;
            let allowed = memory::categories_of(owner);
            let plan = cluster::plan_consolidation(
                &rows,
                allowed,
                state.rotation_cursor,
                Some(&state.fingerprints),
            );

            for merge in &plan.exact_merges {
                preview.exact_merges.push(PreviewMergeProposal {
                    project: owner.clone(),
                    survivor_id: rows[merge.survivor_idx].id.clone(),
                    loser_ids: merge
                        .loser_indices
                        .iter()
                        .map(|&idx| rows[idx].id.clone())
                        .collect(),
                    reason: merge.reason.to_owned(),
                    content: None,
                    category: None,
                });
            }
            for merge in &plan.similarity_merges {
                preview.similarity_merges.push(PreviewMergeProposal {
                    project: owner.clone(),
                    survivor_id: rows[merge.survivor_idx].id.clone(),
                    loser_ids: merge
                        .loser_indices
                        .iter()
                        .map(|&idx| rows[idx].id.clone())
                        .collect(),
                    reason: merge.reason.to_owned(),
                    content: None,
                    category: None,
                });
            }

            preview.llm_batches_planned += plan.llm_batches.len();

            if include_llm {
                for batch in &plan.llm_batches {
                    let batch_rows: Vec<&memory::CurateRow> =
                        batch.indices.iter().map(|&idx| &rows[idx]).collect();
                    let prompt = render_curate_prompt(owner, allowed, &batch_rows);
                    let text =
                        self.complete(CURATE_SYSTEM_PROMPT, &prompt)
                            .await
                            .map_err(|failure| {
                                anyhow::anyhow!(
                                    "preview llm curate ({}): {}",
                                    failure.class.as_str(),
                                    failure.message
                                )
                            })?;
                    preview.llm_executed = true;
                    let manifest = parse_curate_manifest(&text, &batch_rows).map_err(|msg| {
                        anyhow::anyhow!("preview curate manifest parse failed: {msg}")
                    })?;
                    let validated = validate_curate_manifest(owner, &batch_rows, &manifest);

                    for merge in validated.merges {
                        let mut sorted_ids = merge.ids;
                        sorted_ids.sort_by(|a, b| {
                            memory::numeric_id(a)
                                .cmp(&memory::numeric_id(b))
                                .then_with(|| a.cmp(b))
                        });
                        if let Some((survivor_id, losers)) = sorted_ids.split_first() {
                            preview.llm_merges.push(PreviewMergeProposal {
                                project: owner.clone(),
                                survivor_id: survivor_id.clone(),
                                loser_ids: losers.to_vec(),
                                reason: "llm_curate".to_owned(),
                                content: Some(merge.content),
                                category: merge.category,
                            });
                        }
                    }
                    for archive in validated.archives {
                        preview.llm_archives.push(PreviewArchiveProposal {
                            project: owner.clone(),
                            id: archive.id,
                            reason: archive.reason,
                        });
                    }
                }
            }

            preview.expirable +=
                memory::count_expirable_memories(&self.db, owner, &expire_policy).await?;
        }

        if let Some(cutoff) =
            memory::archive_retention_cutoff(now, svc.config.magic_context.archive_retention_days)
        {
            preview.purgeable = memory::count_purgeable_archived(&self.db, project, cutoff).await?;
        }

        Ok(preview)
    }
}
