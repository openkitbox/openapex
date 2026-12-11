//! Which model serves a request that is not the session's own turn.
//!
//! This module is the single owner of that decision. Everything here is a pure
//! function over a [`Config`], the cached model catalogue and an already
//! resolved session model: no IO, no cache, no lock, no database. Callers pass
//! logical model ids in and get a [`ModelRef`] out, which is what the turn
//! loop, title generation and compaction persist or send.
//!
//! Precedence, highest first:
//!
//! | request      | order                                                              |
//! |--------------|--------------------------------------------------------------------|
//! | title        | `[roles].title` (default [`SLIM`]) → the session model on a miss    |
//! | turn         | the one-turn override of this prompt → the session model            |
//! | compression  | `[magic_context].historian_model` → `[roles].compaction` → the session model → the catalogue default |
//! | child session| an explicit model → the parent session model                        |
//! | compaction   | the legacy per-turn snapshot path, still used by existing callers   |
//!
//! An explicit `[roles].compaction` outranks the turn snapshot because it is an
//! operator policy: compaction quality is load-bearing and its request size is
//! derived from the chosen model's window, so it must not follow a single
//! conversation's temporary downgrade.
//!
//! Invariants:
//! - Only logical ids travel through this module. Provider endpoints, candidate
//!   lists and failover state stay in the catalogue and router; nothing here
//!   copies or caches routing state.
//! - A miss on the catalogue is not fatal for title/turn/compaction: those fall
//!   back so the request still runs. A child session has no preference to
//!   resolve here: its caller uses an explicit model or the parent's.
//! - An explicit compression model that is not in the catalogue is an error,
//!   never a placeholder identity. Only the two implicit levels fall through.
//! - Resolution reads `ModelCatalog::cached()` only, never `entries()`, so no
//!   request waits on the network to pick a model.

use ox_core::config::Config;
use ox_llm::model_catalog::ModelCatalog;
use ox_schema::support::{ModelRef, Record, SLIM};

/// The [`ModelRef`] a logical model id resolves to, or `None` when the cached
/// catalogue does not know it.
///
/// With `[models.<id>]` routes configured the served catalogue projects one
/// entry per route key, so a logical id resolves here; in passthrough mode the
/// wire id is the logical id and resolves the same way. The variant stays unset:
/// a role picks a model, not a reasoning level.
pub(crate) fn logical(catalog: &ModelCatalog, id: &str) -> Option<ModelRef> {
    catalog
        .cached()
        .iter()
        .find(|entry| entry.id == id)
        .map(|entry| ModelRef {
            id: entry.id.clone(),
            provider_id: entry.provider.clone(),
            variant: None,
        })
}

/// The model for a session title: `[roles].title`, defaulting to [`SLIM`], and
/// the session's own model when that id is not in the catalogue.
pub(crate) fn title_model(
    config: &Config,
    catalog: &ModelCatalog,
    session_model: ModelRef,
) -> ModelRef {
    role_model(
        catalog,
        "title",
        config.roles.title.as_deref(),
        session_model,
    )
}

/// Resolve one auxiliary role: the configured logical id (or the default) when
/// the catalogue knows it, else the session model with a warning.
fn role_model(
    catalog: &ModelCatalog,
    role: &'static str,
    configured: Option<&str>,
    session_model: ModelRef,
) -> ModelRef {
    let id = configured.unwrap_or(SLIM);
    match logical(catalog, id) {
        Some(model) => model,
        None => {
            tracing::warn!(
                role,
                model = %id,
                session = %session_model.id,
                "logical model is not in the catalogue; using the session model",
            );
            session_model
        }
    }
}

/// The model for one turn: the prompt's one-turn override when it resolves,
/// otherwise the session's own model.
///
/// Takes no config on purpose: a turn override is a client decision, not an
/// operator policy like [`compaction_model`]'s role.
pub(crate) fn turn_model(
    catalog: &ModelCatalog,
    requested: Option<&str>,
    session_model: ModelRef,
) -> ModelRef {
    let Some(id) = requested else {
        return session_model;
    };
    match logical(catalog, id) {
        Some(model) => model,
        None => {
            tracing::warn!(
                role = "turn",
                model = %id,
                session = %session_model.id,
                "requested model is not in the catalogue; using the session model",
            );
            session_model
        }
    }
}

/// The model for a compaction request: `[roles].compaction`, then this turn's
/// snapshot, then the session's own model.
///
/// `turn` is the snapshot of the turn being compacted (`None` for a manual or
/// background compaction outside any turn). A configured role that does not
/// resolve is warned about and falls through rather than blocking the
/// compaction — the request still has to run.
pub(crate) fn compaction_model(
    config: &Config,
    catalog: &ModelCatalog,
    turn: Option<&ModelRef>,
    session_model: ModelRef,
) -> ModelRef {
    if let Some(id) = config.roles.compaction.as_deref() {
        if let Some(model) = logical(catalog, id) {
            return model;
        }
        tracing::warn!(
            role = "compaction",
            model = %id,
            "logical model is not in the catalogue; falling through to the turn model",
        );
    }
    turn.cloned().unwrap_or(session_model)
}

/// The one model for every hidden compression request: a fold, a checkpoint
/// or a historian run.
///
/// The operator's explicit references come first, in the order above; each
/// must name a catalogue entry. A session model already carries its provider,
/// so it is used when the cached catalogue still knows it, otherwise the
/// configured catalogue default stands in. The result is resolved once and
/// returned by value, so no per-chunk caller resolves or clones it again.
pub(crate) fn compression_model(
    config: &Config,
    catalog: &ModelCatalog,
    session_model: &ModelRef,
) -> anyhow::Result<ModelRef> {
    let entries = catalog.cached();
    if let Some(reference) = config.magic_context.historian_model.as_deref() {
        return explicit_model(&entries, "magic_context.historian_model", reference);
    }
    if let Some(reference) = config.roles.compaction.as_deref() {
        return explicit_model(&entries, "[roles].compaction", reference);
    }
    if entries
        .iter()
        .any(|entry| entry.id == session_model.id && entry.provider == session_model.provider_id)
    {
        return Ok(session_model.clone());
    }
    let entry = catalog.default_entry(&config.llm).ok_or_else(|| {
        anyhow::anyhow!(
            "no model configured for compression: set magic_context.historian_model, [roles].compaction, a session model, or a default model"
        )
    })?;
    Ok(ModelRef {
        id: entry.id,
        provider_id: entry.provider,
        variant: None,
    })
}

/// Resolve an explicitly configured `provider/id` (or bare id) against the
/// cached catalogue. A qualified reference must name the same provider.
fn explicit_model(
    entries: &[ox_llm::model_catalog::ModelEntry],
    key: &str,
    reference: &str,
) -> anyhow::Result<ModelRef> {
    let (provider, id) = reference
        .split_once('/')
        .map_or((None, reference), |(provider, id)| (Some(provider), id));
    let entry = entries
        .iter()
        .find(|entry| entry.id == id && provider.is_none_or(|name| entry.provider == name))
        .ok_or_else(|| {
            anyhow::anyhow!("{key} `{reference}` does not match a model in the catalogue")
        })?;
    Ok(ModelRef {
        id: entry.id.clone(),
        provider_id: entry.provider.clone(),
        variant: None,
    })
}

/// The one-turn model override a user prompt carries in its metadata, or `None`.
///
/// A present but empty value is `None`: the tool and TUI never mean "switch to
/// nothing", and an empty id can never resolve.
pub(crate) fn override_id(metadata: &Record) -> Option<&str> {
    let id = metadata
        .get(ox_schema::inbox::TURN_MODEL_KEY)
        .and_then(serde_json::Value::as_str)?
        .trim();
    (!id.is_empty()).then_some(id)
}

#[cfg(test)]
mod tests {
    use ox_llm::model_catalog::ModelCatalog;
    use ox_llm::model_catalog::ModelEntry;

    use super::*;

    fn model(provider: &str, id: &str) -> ModelRef {
        ModelRef {
            id: id.to_owned(),
            provider_id: provider.to_owned(),
            variant: None,
        }
    }

    fn entry(provider: &str, id: &str) -> ModelEntry {
        ModelEntry {
            provider: provider.to_owned(),
            id: id.to_owned(),
            name: None,
            model_type: None,
            context: None,
            input: None,
            output: None,
            input_modalities: Vec::new(),
            output_modalities: Vec::new(),
            temperature: None,
            reasoning: false,
            supported_reasoning_levels: Vec::new(),
        }
    }

    fn catalog() -> ModelCatalog {
        ModelCatalog::from_entries(vec![
            entry("historian-provider", "h"),
            entry("role-provider", "r"),
            entry("session-provider", "s"),
            entry("default-provider", "d"),
        ])
    }

    #[test]
    fn compression_model_precedence() -> anyhow::Result<()> {
        let catalog = catalog();
        let session = model("session-provider", "s");
        let mut config = Config::default();
        config.magic_context.historian_model = Some("historian-provider/h".to_owned());
        config.roles.compaction = Some("role-provider/r".to_owned());
        assert_eq!(
            compression_model(&config, &catalog, &session)?,
            model("historian-provider", "h"),
            "historian_model outranks the role"
        );

        config.magic_context.historian_model = None;
        assert_eq!(
            compression_model(&config, &catalog, &session)?,
            model("role-provider", "r"),
            "the compaction role outranks the session model"
        );

        config.roles.compaction = None;
        assert_eq!(
            compression_model(&config, &catalog, &session)?,
            session,
            "a catalogue-known session model is used unchanged"
        );

        config.llm.default_model = Some("default-provider/d".to_owned());
        assert_eq!(
            compression_model(&config, &catalog, &model("gone", "gone"))?,
            model("default-provider", "d"),
            "the default resolves when the session model is no longer in the catalogue"
        );
        Ok(())
    }

    #[test]
    fn explicit_compression_model_must_resolve() {
        let catalog = catalog();
        let session = model("session-provider", "s");
        let mut config = Config::default();
        config.magic_context.historian_model = Some("missing/h".to_owned());
        let error = compression_model(&config, &catalog, &session)
            .expect_err("an unknown historian_model must not fall through");
        assert!(
            error.to_string().contains("magic_context.historian_model"),
            "the error must name the bad key: {error}"
        );

        config.magic_context.historian_model = None;
        config.roles.compaction = Some("missing/r".to_owned());
        let error = compression_model(&config, &catalog, &session)
            .expect_err("an unknown compaction role must not fall through");
        assert!(
            error.to_string().contains("[roles].compaction"),
            "the error must name the bad key: {error}"
        );
    }
}
