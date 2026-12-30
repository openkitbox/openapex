use agent_client_protocol::ErrorCode;
use agent_client_protocol::v1::schema::{SessionConfigKind, SessionConfigSelectOptions};
use ox_schema::support::ModelRef;
use serde_json::json;

use super::{Agent, Catalog, Change, Model};

fn sample_catalog() -> Catalog {
    let models: Vec<Model> = serde_json::from_value(json!([
        {
            "providerID": "anthropic",
            "id": "claude-sonnet",
            "name": "Claude Sonnet",
            "variants": [{"id": "high"}, {"id": "low"}],
            "enabled": true,
            "limit": {"context": 200_000, "input": 180_000, "output": 8_192}
        },
        {
            "providerID": "openai/eu",
            "id": "gpt-4o",
            "name": "GPT-4o",
            "variants": [],
            "enabled": true,
            "limit": {"context": 0}
        },
        {
            "providerID": "local",
            "id": "no-limit",
            "name": "No Limit",
            "variants": [],
            "enabled": true
        },
        {
            "providerID": "disabled",
            "id": "hidden-model",
            "name": "Hidden",
            "variants": [{"id": "high"}],
            "enabled": false,
            "limit": {"context": 128_000}
        }
    ]))
    .expect("sample models should deserialize");
    let agents: Vec<Agent> = serde_json::from_value(json!([
        {"id": "build", "name": "Build", "mode": "primary", "hidden": false},
        {"id": "plan", "name": "Plan", "mode": "primary", "hidden": false},
        {"id": "explore", "name": "Explore", "mode": "subagent", "hidden": false},
        {"id": "internal", "name": "Internal", "mode": "primary", "hidden": true}
    ]))
    .expect("sample agents should deserialize");
    Catalog { models, agents }
}

fn model_ref(provider_id: &str, id: &str, variant: Option<&str>) -> ModelRef {
    ModelRef {
        provider_id: provider_id.to_owned(),
        id: id.to_owned(),
        variant: variant.map(str::to_owned),
    }
}

#[test]
fn options_emits_model_selector_when_default_model_is_none() {
    let catalog = sample_catalog();
    let options = catalog.options(None, Some("build"));

    let model_opt = options
        .iter()
        .find(|option| option.id.0.as_ref() == "model")
        .expect("model option should be present even without default model");
    let SessionConfigKind::Select(select) = &model_opt.kind else {
        panic!("expected select kind for model option");
    };
    assert_eq!(select.current_value.0.as_ref(), "anthropic/claude-sonnet");
    let SessionConfigSelectOptions::Ungrouped(choices) = &select.options else {
        panic!("expected ungrouped choices");
    };
    assert_eq!(choices.len(), 3, "only enabled models should be listed");

    let effort_opt = options
        .iter()
        .find(|option| option.id.0.as_ref() == "effort")
        .expect("first selectable model has reasoning variants so effort should be emitted");
    let SessionConfigKind::Select(effort_select) = &effort_opt.kind else {
        panic!("expected select kind for effort option");
    };
    assert_eq!(effort_select.current_value.0.as_ref(), "default");

    let resolved = catalog
        .resolve(None, "effort", "high")
        .expect("advertised effort option must resolve against fallback model");
    let Change::Model(selected) = resolved else {
        panic!("expected Change::Model");
    };
    assert_eq!(
        selected,
        model_ref("anthropic", "claude-sonnet", Some("high"))
    );
}

#[test]
fn options_omits_effort_when_selected_model_has_no_variants() {
    let catalog = sample_catalog();
    let current = model_ref("openai/eu", "gpt-4o", None);
    let options = catalog.options(Some(&current), None);

    let model_opt = options
        .iter()
        .find(|option| option.id.0.as_ref() == "model")
        .expect("model option should be present");
    let SessionConfigKind::Select(select) = &model_opt.kind else {
        panic!("expected select kind");
    };
    assert_eq!(select.current_value.0.as_ref(), "openai%2Feu/gpt-4o");
    assert!(
        options
            .iter()
            .all(|option| option.id.0.as_ref() != "effort"),
        "model without variants must not emit effort option"
    );
}

#[test]
fn options_omits_model_selector_when_no_models_are_selectable() {
    let mut catalog = sample_catalog();
    catalog.models.retain(|model| !model.enabled);
    let options = catalog.options(None, Some("build"));

    assert!(
        options.iter().all(|option| option.id.0.as_ref() != "model"),
        "no selectable models should emit no model selector"
    );
    assert!(
        options.iter().any(|option| option.id.0.as_ref() == "mode"),
        "mode option should still be emitted"
    );
}

#[test]
fn context_window_returns_positive_limit_or_none() {
    let catalog = sample_catalog();

    let sonnet = model_ref("anthropic", "claude-sonnet", None);
    assert_eq!(catalog.context_window(Some(&sonnet)), Some(200_000));

    let zero_limit = model_ref("openai/eu", "gpt-4o", None);
    assert_eq!(catalog.context_window(Some(&zero_limit)), None);

    let missing_limit = model_ref("local", "no-limit", None);
    assert_eq!(catalog.context_window(Some(&missing_limit)), None);

    let disabled = model_ref("disabled", "hidden-model", None);
    assert_eq!(catalog.context_window(Some(&disabled)), None);

    let unknown = model_ref("anthropic", "unknown", None);
    assert_eq!(catalog.context_window(Some(&unknown)), None);
    assert_eq!(catalog.context_window(None), None);
}

#[test]
fn resolve_handles_model_mode_and_effort() {
    let catalog = sample_catalog();
    let sonnet = model_ref("anthropic", "claude-sonnet", Some("high"));

    // Selecting the same model preserves its active variant.
    let same_model = catalog
        .resolve(Some(&sonnet), "model", "anthropic/claude-sonnet")
        .expect("known model should resolve");
    let Change::Model(resolved) = same_model else {
        panic!("expected Change::Model");
    };
    assert_eq!(resolved, sonnet);

    // Switching to another model decodes percent-encoded provider and drops variant.
    let switched = catalog
        .resolve(Some(&sonnet), "model", "openai%2Feu/gpt-4o")
        .expect("percent-encoded provider should resolve");
    let Change::Model(resolved) = switched else {
        panic!("expected Change::Model");
    };
    assert_eq!(resolved, model_ref("openai/eu", "gpt-4o", None));

    // Mode resolves visible primary agent and rejects hidden/subagent.
    let mode = catalog
        .resolve(Some(&sonnet), "mode", "plan")
        .expect("visible primary agent should resolve");
    let Change::Agent(agent) = mode else {
        panic!("expected Change::Agent");
    };
    assert_eq!(agent, "plan");
    assert!(catalog.resolve(Some(&sonnet), "mode", "explore").is_err());
    assert!(catalog.resolve(Some(&sonnet), "mode", "internal").is_err());

    // Effort accepts advertised variants and "default", rejects unknown or missing model.
    let effort = catalog
        .resolve(Some(&sonnet), "effort", "low")
        .expect("advertised variant should resolve");
    let Change::Model(resolved) = effort else {
        panic!("expected Change::Model");
    };
    assert_eq!(resolved.variant.as_deref(), Some("low"));

    let default_effort = catalog
        .resolve(Some(&sonnet), "effort", "default")
        .expect("default variant should resolve");
    let Change::Model(resolved) = default_effort else {
        panic!("expected Change::Model");
    };
    assert_eq!(resolved.variant.as_deref(), Some("default"));

    assert!(catalog.resolve(Some(&sonnet), "effort", "ultra").is_err());

    // When model is None, effort resolves against the first selectable model.
    let fallback_effort = catalog
        .resolve(None, "effort", "high")
        .expect("fallback model with variants should resolve effort");
    let Change::Model(resolved) = fallback_effort else {
        panic!("expected Change::Model");
    };
    assert_eq!(
        resolved,
        model_ref("anthropic", "claude-sonnet", Some("high"))
    );

    // When the fallback model has no reasoning variants, effort returns INVALID_PARAMS.
    let mut non_reasoning = sample_catalog();
    non_reasoning.models.remove(0);
    let err = match non_reasoning.resolve(None, "effort", "high") {
        Ok(_) => panic!("fallback model without variants should reject effort"),
        Err(err) => err,
    };
    assert_eq!(err.code, ErrorCode::INVALID_PARAMS);

    // When no models exist, effort returns INVALID_PARAMS.
    let empty = Catalog {
        models: Vec::new(),
        agents: Vec::new(),
    };
    let err = match empty.resolve(None, "effort", "high") {
        Ok(_) => panic!("empty catalog should reject effort"),
        Err(err) => err,
    };
    assert_eq!(err.code, ErrorCode::INVALID_PARAMS);
}
