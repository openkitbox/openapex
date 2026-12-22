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
//! | compaction   | `[roles].compaction` → turn snapshot → session model   |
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
    resolve_compression(
        config,
        catalog,
        Compression::Manual {
            turn,
            session_model,
        },
    )
    .expect("manual compaction always has a session model")
    .primary
}

pub(crate) fn compression_model(
    config: &Config,
    catalog: &ModelCatalog,
    session_model: &ModelRef,
) -> anyhow::Result<ModelRef> {
    Ok(resolve_compression(config, catalog, Compression::Session(session_model))?.primary)
}

pub(crate) struct CompressionModels {
    pub(crate) primary: ModelRef,
    pub(crate) fallback: Option<ModelRef>,
}

enum Compression<'a> {
    Manual {
        turn: Option<&'a ModelRef>,
        session_model: ModelRef,
    },
    Session(&'a ModelRef),
    Dreamer,
}

pub(crate) fn dreamer_models(
    config: &Config,
    catalog: &ModelCatalog,
) -> anyhow::Result<CompressionModels> {
    resolve_compression(config, catalog, Compression::Dreamer)
}

fn resolve_compression(
    config: &Config,
    catalog: &ModelCatalog,
    request: Compression<'_>,
) -> anyhow::Result<CompressionModels> {
    let role = config.roles.compaction.as_deref();
    if let Compression::Manual {
        turn,
        session_model,
    } = request
    {
        let primary = role.and_then(|id| {
            let model = logical(catalog, id);
            if model.is_none() {
                tracing::warn!(role = "compaction", model = %id, "using the turn or session model");
            }
            model
        }).or_else(|| turn.cloned()).unwrap_or(session_model);
        return Ok(CompressionModels {
            primary,
            fallback: None,
        });
    }
    let entries = catalog.cached();
    let explicit = if let Some(reference) = config.magic_context.historian_model.as_deref() {
        Some(explicit_model(
            &entries,
            "magic_context.historian_model",
            reference,
        )?)
    } else if let Some(reference) = role {
        Some(explicit_model(&entries, "[roles].compaction", reference)?)
    } else {
        None
    };
    let default = || {
        catalog.default_entry(&config.llm).map(|entry| ModelRef {
            id: entry.id,
            provider_id: entry.provider,
            variant: None,
        })
    };
    if let Some(primary) = explicit {
        let fallback = matches!(request, Compression::Dreamer)
            .then(default)
            .flatten();
        return Ok(CompressionModels { primary, fallback });
    }
    let session = match request {
        Compression::Session(model)
            if entries
                .iter()
                .any(|entry| entry.id == model.id && entry.provider == model.provider_id) =>
        {
            Some(model.clone())
        }
        _ => None,
    };
    let primary = session.or_else(default).ok_or_else(|| {
        anyhow::anyhow!(
            "no model configured for compression: set magic_context.historian_model, [roles].compaction, a session model, or a default model"
        )
    })?;
    Ok(CompressionModels {
        primary,
        fallback: None,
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
    use super::*;
    use crate::mctx::historian::ModelChain;

    fn model(id: &str) -> ModelRef {
        ModelRef {
            id: id.into(),
            provider_id: "p".into(),
            variant: None,
        }
    }

    fn catalog() -> ModelCatalog {
        ModelCatalog::from_entries(
            ["default", "role", "history", "session"]
                .into_iter()
                .map(|id| {
                    serde_json::from_value(serde_json::json!({"provider": "p", "id": id})).unwrap()
                })
                .collect(),
        )
    }

    #[test]
    fn manual_role_then_turn_then_session() {
        let catalog = catalog();
        let mut config = Config::default();
        config.magic_context.historian_model = Some("history".into());
        let pick =
            |config: &Config, turn| compaction_model(config, &catalog, turn, model("session"));
        let turn = model("turn");
        config.roles.compaction = Some("role".into());
        assert_eq!(pick(&config, Some(&turn)), model("role"));
        config.roles.compaction = Some("missing".into());
        assert_eq!(pick(&config, Some(&turn)), turn);
        assert_eq!(pick(&config, None), model("session"));
    }

    #[test]
    fn background_explicit_models_are_strict_and_ordered() {
        let catalog = catalog();
        let mut config = Config::default();
        let pick = |config: &Config| compression_model(config, &catalog, &model("session"));
        config.roles.compaction = Some("p/role".into());
        assert_eq!(pick(&config).unwrap(), model("role"));
        assert_eq!(
            dreamer_models(&config, &catalog).unwrap().primary,
            model("role")
        );
        config.magic_context.historian_model = Some("history".into());
        assert_eq!(pick(&config).unwrap(), model("history"));
        assert_eq!(
            dreamer_models(&config, &catalog).unwrap().primary,
            model("history")
        );
        config.magic_context.historian_model = Some("other/history".into());
        assert!(
            pick(&config)
                .unwrap_err()
                .to_string()
                .contains("historian_model")
        );
        assert!(dreamer_models(&config, &catalog).is_err());
        config.magic_context.historian_model = None;
        config.roles.compaction = Some("missing".into());
        assert!(
            pick(&config)
                .unwrap_err()
                .to_string()
                .contains("[roles].compaction")
        );
        assert!(dreamer_models(&config, &catalog).is_err());
    }

    #[test]
    fn background_session_requires_provider_match() {
        let catalog = catalog();
        let config = Config::default();
        let mut session = model("session");
        assert_eq!(
            compression_model(&config, &catalog, &session).unwrap(),
            session
        );
        session.provider_id = "other".into();
        assert_eq!(
            compression_model(&config, &catalog, &session).unwrap(),
            model("default")
        );
    }

    #[test]
    fn dreamer_falls_back_once_only_to_a_distinct_default() {
        let catalog = catalog();
        let mut config = Config::default();
        let models = dreamer_models(&config, &catalog).unwrap();
        assert_eq!(models.primary, model("default"));
        assert!(models.fallback.is_none());
        for id in ["role", "default"] {
            config.roles.compaction = Some(id.into());
            let models = dreamer_models(&config, &catalog).unwrap();
            let chain = ModelChain::from_primary(&models.primary, models.fallback.as_ref());
            assert_eq!(chain.primary(), &model(id));
            assert_eq!(
                chain.next_after(chain.primary()).cloned(),
                (id == "role").then(|| model("default"))
            );
            assert!(chain.next_after(&model("default")).is_none());
        }
    }
}
