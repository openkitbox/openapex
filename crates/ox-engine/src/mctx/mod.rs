//! magic-context integration: assembly and the `[magic_context]` config
//! section.
//!
//! Task 1 lays down the skeleton only: configuration parsing and the module
//! tree. With `magic_context.enabled = false` (the default) nothing in this
//! module runs and the server behaves exactly as before.

pub use ox_core::config::{EmbeddingConfig, EmbeddingProvider, MctxConfig};
use ox_schema::support::ModelRef;

/// The budgets for a session step running `model_id`.
///
/// The session model's window comes from the catalogue; the fold's window from
/// `compression`, the model the caller already resolved for its hidden
/// completion. Passing it in rather than resolving a second time keeps the
/// chunk budget anchored to the model the wire actually uses. A model the
/// catalogue does not know leaves its window unknown, which [`Budget::derive`]
/// answers with the reference's assumed default.
///
/// `baseline_tokens` is what the request carries before any conversation
/// (the static system layer and the tools array): the usage reading measures
/// the conversation against the room left after it.
///
/// Lives in `mctx` because it is the one place that knows both models; the
/// runner resolves the compression model once and passes it here and to the
/// completion, then reads the [`Budget`] fields.
pub(crate) fn budget_for(
    config: &ox_core::config::Config,
    catalog: &ox_llm::model_catalog::ModelCatalog,
    provider: &str,
    model_id: &str,
    compression: Option<&ModelRef>,
    baseline_tokens: u32,
) -> budget::Budget {
    let historian =
        compression.and_then(|model| catalog.window_of_for(&model.provider_id, &model.id));
    budget::Budget::derive(
        &config.magic_context,
        catalog.window_of_for(provider, model_id),
        historian,
    )
    .with_baseline(baseline_tokens)
}

/// The `ctx_*` family's shared one-line system-layer guidance. The family's
/// policy is cross-tool (which member to reach for), so it is written once
/// here and every member answers with the same line; `prompt::system_static`
/// renders identical contributions once.
pub(crate) const CTX_GUIDANCE: &str = "ctx_note parks follow-ups, ctx_reduce drops stale items, ctx_expand recovers them, ctx_search finds the archive, ctx_memory stores facts. A memory records what was true when it was written, not what the code does now: verify a claim against the source when it is drift-prone (paths, line numbers, config, status) and say so when you rely on unverified memory. When <project-memory> or <user-profile> entries shaped a reply, end it with `<mem-used>#id, #id</mem-used>` naming them; the mark is removed before anyone sees it and keeps those memories from expiring.";

/// The embedding client and its vector helpers.
pub mod embed;

/// cache-core integration: classification predicates, render handoff,
/// whole-value CAS state.
pub mod cache;
mod cache_core;

/// §N§ part tagging, `[dropped §N§]` placeholders and `ctx_expand` recovery.
pub mod tagger;

/// Project memories (`ctx_memory`) and scratch notes (`ctx_note`): tools,
/// storage and prompt rendering.
pub mod memory;

/// `<mem-used>` citation feedback: streamed-delta gate, final-text strip and
/// the `last_used_at` stamps it feeds.
pub mod citation;

/// Compartment records, coverage ends and pressure thresholds.
pub mod compartments;

/// Where the rendered head stops covering history, and the bounded digest a cut
/// checkpoint carries.
pub(crate) mod cut;

/// The deterministic tier-decay curve (age/importance/budget → tier).
pub mod decay;

/// Decay rendering: turns chronological compartments into the markdown
/// history body that fills `m[0]`/`m[1]`.
pub mod decay_render;

/// Decay rendering and `m[0]`/`m[1]` synthetic-message composition.
pub mod render;

/// Token estimates for the budget walks: `bytes/4` scaled by the session's
/// measured provider ratio.
pub mod tokens;

/// The session's provider ÷ local ratio, measured from the provider's own
/// `prompt_tokens` and applied to every budget walk.
pub mod calibration;

/// Temporal awareness: the per-message gap markers (`<!-- +1h 5m -->`).
pub mod temporal;

/// Model-window geometry: the pressure bands and the three token budgets every
/// consumer measures against.
pub mod budget;

/// The per-session transform pass: plan → classify → step the cache kernel →
/// CAS write-back (the `m[0]`/`m[1]` head producer).
pub mod pass;

/// Checkpoint slice request preparation and model execution.
pub mod checkpoint_slices;

/// Historian: triggering, chunking, prompt, completion execution, validation
/// and publication of compartments.
pub mod historian;

/// Validation of the historian's raw completion: the `<output>` parser plus the
/// coverage/boundary rules that decide what is safe to publish.
pub mod historian_validate;

/// Promotion of the historian's `<facts>` into project memory, with dedup.
mod promotion;

/// The per-session external-content mark that withholds promotion.
pub mod taint;

/// The per-session memory switch (read + extract), and the one question the
/// historian asks before promoting: is promotion withheld, and why.
pub mod memory_mode;

/// Provider quota guard: the last throttle seen, and the cool-down it puts
/// on background completions.
pub mod quota;

/// Secret redaction applied to every memory write.
mod redact;

/// `ctx_search`: unified retrieval over memories, notes and compartments.
pub mod search;

/// Dreamer: periodic memory-consolidation task on a tokio interval.
pub mod dreamer;

/// Registration of the `ctx_*` tools into the existing tool registry.
pub mod tools;

#[cfg(test)]
mod budget_tests {
    use ox_core::config::Config;
    use ox_llm::model_catalog::{ModelCatalog, ModelEntry};

    use super::*;

    fn entry(provider: &str, id: &str, context: Option<i64>) -> ModelEntry {
        ModelEntry {
            provider: provider.to_owned(),
            id: id.to_owned(),
            name: None,
            model_type: None,
            context,
            input: None,
            output: None,
            input_modalities: Vec::new(),
            output_modalities: Vec::new(),
            temperature: None,
            reasoning: false,
            supported_reasoning_levels: Vec::new(),
        }
    }

    #[test]
    fn fold_window_comes_from_the_passed_compression_model() {
        let catalog = ModelCatalog::from_entries(vec![
            entry("session", "s", Some(200_000)),
            entry("compress", "c", Some(64_000)),
        ]);
        let compression = ModelRef {
            id: "c".to_owned(),
            provider_id: "compress".to_owned(),
            variant: None,
        };
        let config = Config::default();
        let budget = budget_for(&config, &catalog, "session", "s", Some(&compression), 0);
        assert_eq!(
            budget.window(),
            Some(200_000),
            "the session window is unchanged"
        );
        assert_eq!(
            budget.historian_chunk, 16_000,
            "the fold window is the passed model's 64k window, not the session's 200k"
        );
    }
}
