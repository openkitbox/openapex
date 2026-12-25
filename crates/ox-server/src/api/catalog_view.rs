//! Authoritative catalog wire projections shared by HTTP (`/api/model`,
//! `/api/provider`, `/api/agent`), local RPC (`catalog.list`), and companion
//! adapters.

use serde::Serialize;

use ox_llm::model_catalog::{ModelCatalog, ModelEntry};
use ox_tools::agent::{Agent, Mode};

/// Minimal upstream `Model.Info` shape (required fields only).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelInfo {
    pub id: String,
    #[serde(rename = "modelID")]
    pub model_id: String,
    #[serde(rename = "providerID")]
    pub provider_id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub model_type: String,
    pub capabilities: ModelCapabilities,
    pub variants: Vec<ModelVariant>,
    pub time: ModelTime,
    pub cost: Vec<serde_json::Value>,
    pub status: &'static str,
    pub enabled: bool,
    pub limit: ModelLimit,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelCapabilities {
    pub tools: bool,
    pub temperature: bool,
    pub input: Vec<String>,
    pub output: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelVariant {
    pub id: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelTime {
    pub released: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelLimit {
    pub context: i64,
    pub input: i64,
    pub output: i64,
}

/// Return whether `entry` matches the requested model-type filter.
///
/// With no explicit filter (`None`), only interactive `"chat"` and `"text"`
/// models match so embedding/image entries do not leak into chat pickers.
#[must_use]
pub fn model_type_matches(entry: &ModelEntry, types: Option<&[String]>) -> bool {
    let model_type = entry.model_type.as_deref().unwrap_or("chat");
    let Some(types) = types else {
        return matches!(model_type, "chat" | "text");
    };
    types
        .iter()
        .flat_map(|value| value.split(','))
        .any(|requested| !requested.is_empty() && requested.trim() == model_type)
}

/// The `Model.Info` projection of a configured model (required upstream
/// fields; limits default to zero — the endpoint router owns the real
/// routing). `id` and `modelID` are both the bare model id, matching
/// upstream's `Model.Info.default` — clients use `id` as the model identifier
/// when selecting, so a qualified value would leak into requests. The
/// reasoning levels the endpoint advertises become `{id}` variants in catalog
/// order (upstream `Model.Variant` is `{id}` on the wire); a model without
/// advertised levels gets none.
///
/// `limit.context` is the window the *runner* budgets against
/// (`ModelCatalog::window_of_for`: the report lowered by `[context_caps]`),
/// not the raw report: a client divides its context percentage by this value,
/// so advertising the uncapped window makes the footer disagree with ox's own
/// pressure. `window_of_for` answers `None` exactly when the entry carries no
/// usable context, which stays zero on the wire.
#[must_use]
pub fn model_info(entry: &ModelEntry, catalog: &ModelCatalog) -> ModelInfo {
    ModelInfo {
        id: entry.id.clone(),
        model_id: entry.id.clone(),
        provider_id: entry.provider.clone(),
        name: entry.name.clone().unwrap_or_else(|| entry.id.clone()),
        model_type: entry
            .model_type
            .clone()
            .unwrap_or_else(|| "chat".to_owned()),
        capabilities: ModelCapabilities {
            tools: true,
            temperature: entry.temperature.unwrap_or(false),
            input: modalities(&entry.input_modalities),
            output: modalities(&entry.output_modalities),
        },
        variants: if entry.reasoning {
            entry
                .supported_reasoning_levels
                .iter()
                .map(|level| ModelVariant {
                    id: level.effort.clone(),
                })
                .collect()
        } else {
            Vec::new()
        },
        time: ModelTime { released: 0 },
        cost: Vec::new(),
        status: "active",
        enabled: true,
        limit: ModelLimit {
            context: catalog
                .window_of_for(&entry.provider, &entry.id)
                .map_or_else(|| entry.context.unwrap_or(0), i64::from),
            input: entry.input.unwrap_or(0),
            output: entry.output.unwrap_or(0),
        },
    }
}

/// The modalities to advertise for a model.
///
/// The endpoint's own list wins: DeepSeek reports `["text","image"]` for the
/// models that accept images. A listing that states nothing is a listing that
/// makes no claim, so it falls back to `text` — every chat model reads and
/// writes text, and advertising an image input the endpoint never offered
/// would make the client attach one and the request fail.
#[must_use]
pub fn modalities(reported: &[String]) -> Vec<String> {
    if reported.is_empty() {
        vec!["text".to_owned()]
    } else {
        reported.to_vec()
    }
}

/// Upstream `Provider.Info` (required: id, name, activation, package).
#[derive(Debug, Clone, Serialize)]
pub struct ProviderInfo {
    pub id: String,
    pub name: String,
    pub activation: &'static str,
    pub package: &'static str,
}

/// Human-friendly display name for a provider id: the builtin's own label when
/// there is one (`"deepseek"` -> `"DeepSeek"`), else the capitalized id
/// (`"moonshot"` -> `"Moonshot"`).
#[must_use]
pub fn provider_display_name(provider_id: &str) -> String {
    if let Some(builtin) = ox_llm::config::builtin(provider_id) {
        return builtin.label.to_owned();
    }
    let mut chars = provider_id.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// Derive distinct provider records from catalog entries in first-appearance
/// order. ox never loads npm provider packages; the package value mirrors what
/// an OpenAI-compatible provider uses (`provider.npm` in upstream config).
#[must_use]
pub fn provider_infos(entries: &[ModelEntry]) -> Vec<ProviderInfo> {
    let mut providers: Vec<ProviderInfo> = Vec::new();
    for entry in entries {
        if providers
            .iter()
            .any(|provider| provider.id == entry.provider)
        {
            continue;
        }
        providers.push(ProviderInfo {
            id: entry.provider.clone(),
            name: provider_display_name(&entry.provider),
            activation: "auto",
            package: "@ai-sdk/openai-compatible",
        });
    }
    providers
}

/// Upstream `Agent.Info` wire record.
#[derive(Debug, Clone, Serialize)]
pub struct AgentInfo {
    pub id: &'static str,
    pub name: &'static str,
    pub request: AgentRequest,
    pub mode: &'static str,
    pub hidden: bool,
    /// Static rules from the agent table — the same slice the engine evaluates.
    pub permissions: &'static [ox_schema::permission::Rule],
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentRequest {
    pub settings: serde_json::Value,
    pub headers: serde_json::Value,
    pub body: serde_json::Value,
}

/// The wire shape of one agent record. `name` is the id: clients capitalize
/// it for display. `permissions` comes straight from the built-in agent table.
#[must_use]
pub fn agent_info(agent: &'static Agent) -> AgentInfo {
    AgentInfo {
        id: agent.id,
        name: agent.id,
        request: AgentRequest {
            settings: serde_json::json!({}),
            headers: serde_json::json!({}),
            body: serde_json::json!({}),
        },
        mode: match agent.mode {
            Mode::Primary => "primary",
            Mode::Subagent => "subagent",
        },
        hidden: false,
        permissions: agent.permissions,
    }
}

/// Built-in agent records in display order.
#[must_use]
pub fn agent_infos() -> Vec<AgentInfo> {
    ox_tools::agent::all().iter().map(agent_info).collect()
}
