//! LLM endpoint configuration: `[providers]`, `[models]` routes,
//! `[context_caps]` and the default model.
//!
//! [`LlmConfig`] is flattened into `ox-core`'s `Config`, so the TOML keys stay
//! at the top level of `ox.toml`.

use std::collections::BTreeMap;
use std::num::{NonZeroU64, NonZeroUsize};
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::credentials::Credentials;
use crate::messages::wire::MessagesDialect;
use crate::messages::wire::MessagesInputTokens;
use crate::responses::options::ResponsesOptions;

/// Environment variable overrides.
pub const ENV_DEFAULT_MODEL: &str = "OX_DEFAULT_MODEL";

/// The stall timeout applied to an endpoint that sets `max_concurrent` but no
/// `stall_timeout_secs`: a concurrency limit without a liveness bound lets a
/// hung stream hold a permit forever. Generous because reasoning models can
/// stay silent for minutes before their first byte.
pub const DEFAULT_LIMITED_STALL: Duration = Duration::from_secs(600);

/// Per-endpoint traffic limits, shared by `[providers.<name>]` (flattened
/// into [`ProviderConfig`]).
///
/// Both keys are optional and, when present, must be integers `>= 1`
/// (`0`, negatives and non-integers fail at load). With neither set the
/// endpoint behaves exactly as before: no queue, no timeout.
///
/// Operational notes:
/// - Queueing is FIFO and per endpoint; every model route that names the same
///   endpoint shares its limit.
/// - Values are read once at startup; changing them needs a restart.
/// - Misspelled keys are silently ignored (no `deny_unknown_fields`), which
///   means "no limit". The startup log lists each endpoint's effective limits.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct EndpointLimits {
    /// Maximum requests in flight to this endpoint; further requests wait in
    /// FIFO order instead of failing. Unset = unlimited.
    ///
    /// Recommend `>= 2`: with `1`, a long background fold (historian,
    /// dreamer) can block the foreground turn. An endpoint that is down holds
    /// each permit for up to the 10s connect timeout, so queued requests wait
    /// up to `ceil(queued / max_concurrent) * 10s` before failing over to a
    /// backup candidate.
    #[serde(default)]
    pub max_concurrent: Option<NonZeroUsize>,
    /// Maximum silence, in seconds, between bytes from this endpoint (while
    /// waiting for response headers and between body reads). It is **not** a
    /// total deadline: a stream that keeps producing bytes lives forever. A
    /// stall surfaces as a transport error (retried / failed over like any
    /// other). Unset: [`DEFAULT_LIMITED_STALL`] (600s) when `max_concurrent`
    /// is set, otherwise no timeout.
    #[serde(default)]
    pub stall_timeout_secs: Option<NonZeroU64>,
}

impl EndpointLimits {
    /// The silence bound to install on the endpoint's HTTP client: the
    /// explicit value if given, else [`DEFAULT_LIMITED_STALL`] when a
    /// concurrency limit is set, else `None`.
    #[must_use]
    pub fn stall_timeout(&self) -> Option<Duration> {
        match (self.stall_timeout_secs, self.max_concurrent) {
            (Some(secs), _) => Some(Duration::from_secs(secs.get())),
            (None, Some(_)) => Some(DEFAULT_LIMITED_STALL),
            (None, None) => None,
        }
    }
}

/// The wire protocol an endpoint speaks.
///
/// The protocol decides both the request shape and the path ox appends to
/// `base_url`, so the two can never disagree:
///
/// | protocol | path appended to `base_url` |
/// |---|---|
/// | [`Protocol::ChatCompletions`] | `/v1/chat/completions` (and `/v1/models`) |
/// | [`Protocol::Messages`] | `/v1/messages` (and `/v1/models`) |
/// | [`Protocol::Responses`] | `/v1/responses` (and `/v1/models`) |
///
/// `base_url` is still "the part before the version suffix": for a Messages
/// endpoint that already carries its own path prefix (DeepSeek publishes
/// `https://api.deepseek.com/anthropic`), configure that whole prefix — ox
/// only appends `/v1/messages`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
pub enum Protocol {
    /// OpenAI Chat Completions — the historical ox default.
    #[default]
    #[serde(rename = "chat_completions", alias = "completions")]
    ChatCompletions,
    /// Anthropic Messages (also served by DeepSeek under `/anthropic`).
    #[serde(rename = "messages")]
    Messages,
    /// OpenAI Responses — a native wire shape, not Chat Completions.
    #[serde(rename = "responses")]
    Responses,
    /// Agent Client Protocol (ACP) external agent over stdio JSON-RPC.
    #[serde(rename = "acp")]
    Acp,
}

impl Protocol {
    /// The path ox appends to a provider's `base_url` for a streaming chat
    /// request. Empty for [`Protocol::Acp`], which speaks JSON-RPC over stdio.
    #[must_use]
    pub fn chat_path(self) -> &'static str {
        match self {
            Self::ChatCompletions => "/v1/chat/completions",
            Self::Messages => "/v1/messages",
            Self::Responses => "/v1/responses",
            Self::Acp => "",
        }
    }

    /// The path ox appends to a provider's `base_url` to list models.
    #[must_use]
    pub fn models_path(self) -> &'static str {
        "/v1/models"
    }
}

/// Subprocess pooling strategy for an ACP provider.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpProcessMode {
    /// Reuse one resident ACP subprocess across concurrent ox sessions.
    #[default]
    Shared,
    /// Spawn an isolated ACP subprocess per active ox session.
    PerSession,
}

/// How ox answers `session/request_permission` callbacks from an ACP agent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpPermissionMode {
    /// Automatically allow permission prompts (default for local CLI agents).
    #[default]
    AutoAllow,
    /// Bridge permission prompts through ox's `PermissionService` and UI.
    Bridge,
    /// Automatically reject permission prompts.
    Deny,
}

/// Default handshake timeout for an ACP subprocess (30 seconds).
pub const DEFAULT_ACP_STARTUP_TIMEOUT_MS: u64 = 30_000;
/// Default control RPC timeout (`session/new`, `session/load`, etc.) (60 seconds).
pub const DEFAULT_ACP_REQUEST_TIMEOUT_MS: u64 = 60_000;

const fn default_true() -> bool {
    true
}

const fn default_acp_startup_timeout_ms() -> u64 {
    DEFAULT_ACP_STARTUP_TIMEOUT_MS
}

const fn default_acp_request_timeout_ms() -> u64 {
    DEFAULT_ACP_REQUEST_TIMEOUT_MS
}

/// Timeout budgets (milliseconds) for an ACP provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub struct AcpTimeoutConfig {
    /// Handshake (`initialize`) timeout in milliseconds.
    #[serde(default = "default_acp_startup_timeout_ms")]
    pub startup: u64,
    /// Control RPC (`session/new`, `session/load`, `set_config_option`) timeout in milliseconds.
    #[serde(default = "default_acp_request_timeout_ms")]
    pub request: u64,
}

impl Default for AcpTimeoutConfig {
    fn default() -> Self {
        Self {
            startup: DEFAULT_ACP_STARTUP_TIMEOUT_MS,
            request: DEFAULT_ACP_REQUEST_TIMEOUT_MS,
        }
    }
}

/// Static model metadata declared under `[[providers.<name>.models]]`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct AcpModelConfig {
    /// Model id exposed under `<provider>/<id>`.
    pub id: String,
    /// Optional display name.
    #[serde(default)]
    pub name: Option<String>,
    /// Optional reasoning effort levels.
    #[serde(default)]
    pub reasoning: Vec<String>,
    /// Optional static context window in tokens.
    #[serde(default)]
    pub context: Option<i64>,
}

/// How ox shares its built-in prompts and `AGENTS.md` instructions with an
/// external ACP agent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpInstructionMode {
    /// Share ox's full workflow/engineering contract (including `.ox/plans`,
    /// `.ox/worktrees`, engineering rules) plus `~/.ox/AGENTS.md` and project
    /// `AGENTS.md` files from the same prompt producer as normal providers.
    #[default]
    OxWorkflow,
    /// Share only `~/.ox/AGENTS.md`, project `AGENTS.md` files, date, and
    /// environment metadata (without ox's built-in development workflow).
    Instructions,
    /// Do not inject ox's built-in prompts or `AGENTS.md`; only send explicit
    /// `system_prompt` / `instruction_files` if configured.
    None,
}

/// Configuration for an external ACP agent (`[providers.<name>]` with `protocol = "acp"`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AcpProviderConfig {
    /// Executable and arguments (argv), never passed through a shell.
    #[serde(default)]
    pub command: Vec<String>,
    /// Optional working directory for spawning the subprocess.
    #[serde(default)]
    pub cwd: Option<String>,
    /// Extra environment variables merged into the subprocess environment.
    #[serde(default)]
    pub environment: BTreeMap<String, String>,
    /// Subprocess pooling strategy (`shared` or `per_session`).
    #[serde(default)]
    pub process_mode: AcpProcessMode,
    /// Permission callback strategy (`auto_allow`, `bridge`, or `deny`).
    #[serde(default)]
    pub permission_mode: AcpPermissionMode,
    /// Whether `ModelCatalog` probes the ACP agent (`session/new` + `session/close`)
    /// to discover available models and reasoning variants.
    #[serde(default = "default_true")]
    pub probe_models: bool,
    /// Whether remote HTTP MCP servers from `ox.toml` may be forwarded on `session/new`.
    #[serde(default = "default_true")]
    pub forward_mcp: bool,
    /// Which layers of ox's shared prompt system to inject into ACP sessions.
    #[serde(default)]
    pub inject_instructions: AcpInstructionMode,
    /// Optional inline extra system instructions appended for this provider.
    #[serde(default)]
    pub system_prompt: Option<String>,
    /// Optional extra instruction files (absolute or relative to the session
    /// directory) appended for this provider.
    #[serde(default)]
    pub instruction_files: Vec<String>,
    /// Startup and control RPC timeouts in milliseconds.
    #[serde(default)]
    pub timeout: AcpTimeoutConfig,
    /// Optional static model list (merged with or used instead of probing).
    #[serde(default)]
    pub models: Vec<AcpModelConfig>,
}

/// One configured outbound endpoint (`[providers.<name>]`).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ProviderConfig {
    /// Base URL **without** the version suffix: ox appends the protocol's
    /// path (see [`Protocol`]). For vendors publishing `…/v1` or `…/v4`
    /// bases, configure the part before the suffix (`https://api.moonshot.ai`,
    /// `https://open.bigmodel.cn/api/paas`); a vendor that publishes a
    /// protocol prefix (`https://api.deepseek.com/anthropic`) keeps it.
    ///
    /// Omitting it is only valid for a builtin id, which then takes the
    /// builtin's own endpoint (see [`LlmConfig::apply_credentials`]).
    #[serde(default)]
    pub base_url: String,
    /// Bearer key for `Authorization`; omitted for gateways that need none.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Wire protocol this endpoint speaks. Unstated resolves to chat
    /// completions, except for a `[providers.<id>]` section that omits
    /// `base_url` for a builtin id: that section inherits the builtin's
    /// endpoint *and* protocol (see [`LlmConfig::apply_credentials`]).
    #[serde(default)]
    pub protocol: Option<Protocol>,
    /// `max_concurrent` / `stall_timeout_secs` for this endpoint; see
    /// [`EndpointLimits`].
    #[serde(default, flatten)]
    pub limits: EndpointLimits,
}

impl ProviderConfig {
    /// The protocol this endpoint speaks: the stated one, else the historical
    /// chat-completions default.
    #[must_use]
    pub fn protocol(&self) -> Protocol {
        self.protocol.unwrap_or_default()
    }
}

/// One model a builtin provider ships metadata for.
///
/// The catalogue still prefers what the endpoint reports (`GET /v1/models`);
/// these seeds carry what a list often omits (output limits, reasoning levels)
/// and stand in when the list is unreachable on a fresh start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeedModel {
    /// Wire model id.
    pub id: &'static str,
    /// Context window in tokens.
    pub context: i64,
    /// Maximum output tokens.
    pub output: i64,
    /// Reasoning variant names the model accepts, in display order; empty for
    /// a model that does not think.
    pub reasoning: &'static [&'static str],
}

/// A provider ox ships defaults for: base URLs, protocol, credential
/// environment variable and model seeds.
///
/// Unlike `[providers.<name>]` (the operator's own endpoints), a builtin is
/// only materialized when it has a credential — from `ox.toml`, the
/// credential file, or its environment variable. A builtin without one does
/// not exist at all, so it cannot advertise models that cannot answer.
#[derive(Debug, Clone, Copy)]
pub struct BuiltinProvider {
    /// Provider id (`deepseek`); also the `[providers.<id>]` key that
    /// overrides it and the `provider` the catalogue reports.
    pub id: &'static str,
    /// Human name for the `/connect` dialog and provider listing.
    pub label: &'static str,
    /// Base URL for [`Protocol::ChatCompletions`] — no version suffix.
    pub completions_base_url: &'static str,
    /// Base URL for [`Protocol::Messages`] — may carry a path prefix
    /// (`https://api.deepseek.com/anthropic`), still no version suffix.
    pub messages_base_url: &'static str,
    /// Base URL answering `GET /v1/models`.
    pub models_base_url: &'static str,
    /// The protocol used when the operator has not chosen one.
    pub protocol: Protocol,
    /// The Messages dialect this builtin's endpoint speaks. Installed into the
    /// resolved configuration so routing never has to match on a provider id.
    pub messages_dialect: MessagesDialect,
    /// Environment variable that can supply the key
    /// (`DEEPSEEK_API_KEY`).
    pub env_key: &'static str,
    /// Seed models, first one first — the default model when nothing is
    /// selected.
    pub models: &'static [SeedModel],
}

impl BuiltinProvider {
    /// The base URL for `protocol`.
    #[must_use]
    pub fn base_url(&self, protocol: Protocol) -> &'static str {
        match protocol {
            Protocol::ChatCompletions => self.completions_base_url,
            Protocol::Messages => self.messages_base_url,
            // No builtin ships a Responses or ACP endpoint; an explicit config
            // is required, so this empty value fails `LlmConfig::validate`.
            Protocol::Responses | Protocol::Acp => "",
        }
    }

    /// Whether `model` belongs to this provider's namespace: one of the seeds,
    /// or an id carrying the provider's own prefix (`deepseek-…`).
    ///
    /// The prefix rule is what routes a model the endpoint added after this
    /// build shipped, without a `[models]` route for it: provider ids are
    /// chosen to prefix their model ids for exactly this reason.
    #[must_use]
    pub fn owns(&self, model: &str) -> bool {
        self.models.iter().any(|seed| seed.id == model)
            || model
                .strip_prefix(self.id)
                .is_some_and(|rest| rest.starts_with('-') || rest.starts_with('/'))
    }
}

/// Every provider ox ships defaults for.
pub static BUILTINS: &[BuiltinProvider] = &[BuiltinProvider {
    id: DEEPSEEK,
    label: "DeepSeek",
    completions_base_url: "https://api.deepseek.com",
    messages_base_url: "https://api.deepseek.com/anthropic",
    models_base_url: "https://api.deepseek.com",
    protocol: Protocol::Messages,
    messages_dialect: MessagesDialect::DeepSeek,
    env_key: ENV_DEEPSEEK_KEY,
    models: &[
        SeedModel {
            id: "deepseek-flash",
            context: 1_048_576,
            output: 256_000,
            reasoning: &["off", "low", "high", "max"],
        },
        SeedModel {
            id: "deepseek-v4-pro",
            context: 1_048_576,
            output: 256_000,
            reasoning: &["off", "high", "max"],
        },
    ],
}];

/// The key for `builtin`: the credential file first, then its environment
/// variable. An empty value counts as absent.
fn stored_key(credentials: &Credentials, builtin: &BuiltinProvider) -> Option<String> {
    if let Some(key) = credentials.key(builtin.id) {
        return Some(key.to_owned());
    }
    std::env::var(builtin.env_key)
        .ok()
        .filter(|key| !key.trim().is_empty())
}

/// The DeepSeek provider id.
pub const DEEPSEEK: &str = "deepseek";

/// The environment variable that can supply the DeepSeek key.
pub const ENV_DEEPSEEK_KEY: &str = "DEEPSEEK_API_KEY";

/// The builtin provider with `id`, if one exists.
#[must_use]
pub fn builtin(id: &str) -> Option<&'static BuiltinProvider> {
    BUILTINS.iter().find(|builtin| builtin.id == id)
}

/// A builtin provider whose credentials resolved at load time.
#[derive(Debug, Clone)]
pub struct ResolvedBuiltin {
    /// The table row this was materialized from.
    pub builtin: &'static BuiltinProvider,
    /// The endpoint it contributes: base URL, key, protocol.
    pub config: ProviderConfig,
}

/// One ordered fallback target inside a `[models.<id>]` route.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct CandidateConfig {
    /// A configured `[providers]` key or a credential-resolved builtin id.
    pub provider: String,
    /// The wire model id to request on that endpoint.
    pub model: String,
}

/// One logical model's ordered candidate routes (`[models.<id>]`).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ModelRouteConfig {
    /// Tried in order; the first endpoint whose stream opens serves the turn.
    #[serde(default)]
    pub candidates: Vec<CandidateConfig>,
}

/// Routing metadata shared by transport and runtime geometry; contains no credentials.
#[derive(Default)]
pub struct Routes {
    explicit: BTreeMap<String, ModelRouteConfig>,
    providers: Vec<String>,
    builtins: Vec<(&'static str, &'static BuiltinProvider)>,
}

/// Borrowed routing decision in actual transport order.
pub enum Targets<'a> {
    Explicit(&'a [CandidateConfig]),
    Endpoint { provider: &'a str, model: &'a str },
    NoRoute,
}

impl Routes {
    #[must_use]
    pub fn new(config: &LlmConfig) -> Self {
        Self {
            explicit: config.models.clone(),
            providers: config.providers.keys().cloned().collect(),
            builtins: config
                .builtins
                .values()
                .map(|resolved| (resolved.builtin.id, resolved.builtin))
                .collect(),
        }
    }

    #[must_use]
    pub fn resolve<'a>(&'a self, provider: Option<&'a str>, model: &'a str) -> Targets<'a> {
        if let Some(route) = self.explicit.get(model)
            && provider.is_none_or(|selected| {
                route
                    .candidates
                    .first()
                    .is_some_and(|candidate| candidate.provider == selected)
            })
        {
            return if route.candidates.is_empty() {
                Targets::NoRoute
            } else {
                Targets::Explicit(&route.candidates)
            };
        }
        if let Some(selected) = provider {
            return if self.providers.iter().any(|name| name == selected)
                || self.builtins.iter().any(|(name, _)| *name == selected)
            {
                Targets::Endpoint {
                    provider: selected,
                    model,
                }
            } else {
                Targets::NoRoute
            };
        }
        if let Some((provider, _)) = self
            .builtins
            .iter()
            .find(|(_, builtin)| builtin.owns(model))
        {
            return Targets::Endpoint { provider, model };
        }
        Targets::NoRoute
    }
}

/// The wire shape of the LLM slice of `ox.toml`.
///
/// The raw provider and model tables are kept alongside the typed structs only
/// during deserialization: `[providers.<id>] responses_options`,
/// `[models.<id>] candidates[].responses_options`, `messages_dialect` and
/// `messages_input_tokens` need to be captured without adding fields to
/// `ProviderConfig`/`CandidateConfig` (those types are constructed by other
/// crates).
#[derive(Deserialize)]
struct RawLlmConfig {
    #[serde(default)]
    providers: BTreeMap<String, Value>,
    #[serde(default)]
    models: BTreeMap<String, Value>,
    #[serde(default)]
    context_caps: BTreeMap<String, u32>,
    #[serde(default)]
    default_model: Option<String>,
}

/// The LLM-endpoint slice of `ox.toml`.
#[derive(Debug, Clone, Default)]
pub struct LlmConfig {
    /// Outbound endpoints (`[providers.<name>]`) and credential-resolved
    /// builtins. With none, every request fails closed with
    /// [`crate::error::ChatError::NoRoute`].
    pub providers: BTreeMap<String, ProviderConfig>,
    /// Builtin providers whose credentials resolved at load time (see
    /// [`BuiltinProvider`]). Never read from `ox.toml`: a section there is a
    /// normal `[providers]` entry and wins outright.
    pub builtins: BTreeMap<String, ResolvedBuiltin>,
    /// ox's logical model surface with ordered candidate routes
    /// (`[models.<id>]`). Explicit candidates win over direct endpoint
    /// requests; an unrouted model needs an explicitly selected provider.
    pub models: BTreeMap<String, ModelRouteConfig>,
    /// Per-model context-window caps (`[context_caps]`, `model id = tokens`).
    /// A cap can only lower known shared context and input limits across
    /// the route's candidates. It cannot establish an unknown limit or turn
    /// an input-only bound into a shared window for summary admission.
    pub context_caps: BTreeMap<String, u32>,
    /// Model backing sessions without an explicit selection: either a
    /// qualified reference (`provider/id`) or a bare id that names a catalogue
    /// entry. An unknown name has no default rather than inventing an endpoint.
    /// When unset the first chat-capable catalogue entry is the default.
    pub default_model: Option<String>,
    /// Responses options declared on `[providers.<id>]`, by provider id.
    pub responses_options_providers: BTreeMap<String, ResponsesOptions>,
    /// Responses options declared on `[models.<id>] candidates[]`, keyed by
    /// (model id, candidate index). The index is a wire-stable position: the
    /// candidate list must never be reordered after options are captured, or
    /// an option would attach to the wrong endpoint.
    pub responses_options_candidates: BTreeMap<(String, usize), ResponsesOptions>,
    /// Explicit Messages dialects by endpoint name. Builtins add their
    /// compatibility dialect during [`Self::apply_credentials`].
    pub messages_dialects: BTreeMap<String, MessagesDialect>,
    /// Explicit Messages input-token contracts by endpoint name. Unstated
    /// endpoints use [`MessagesInputTokens::Exclusive`]. This is an
    /// endpoint-level declaration: a translation gateway reports inclusive
    /// totals while a native passthrough stays exclusive, and it is never
    /// inferred from the provider or model name.
    pub messages_input_tokens: BTreeMap<String, MessagesInputTokens>,
    /// External ACP provider configurations (`protocol = "acp"`), keyed by
    /// provider name.
    pub acp_providers: BTreeMap<String, AcpProviderConfig>,
    /// Optional privacy decorator. Never read from `ox.toml`: the composition
    /// root attaches it after loading so this crate stays config-agnostic.
    pub privacy: Option<std::sync::Arc<crate::privacy::PrivacyLayer>>,
}

impl<'de> Deserialize<'de> for LlmConfig {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawLlmConfig::deserialize(deserializer)?;
        let mut config = LlmConfig {
            context_caps: raw.context_caps,
            default_model: raw.default_model,
            ..Default::default()
        };
        for (name, table) in raw.providers {
            if let Some(options) = table.get("responses_options") {
                let parsed =
                    ResponsesOptions::deserialize(options).map_err(serde::de::Error::custom)?;
                config
                    .responses_options_providers
                    .insert(name.clone(), parsed);
            }
            if let Some(dialect) = table.get("messages_dialect") {
                let parsed =
                    MessagesDialect::deserialize(dialect).map_err(serde::de::Error::custom)?;
                config.messages_dialects.insert(name.clone(), parsed);
            }
            if let Some(input_tokens) = table.get("messages_input_tokens") {
                let parsed = MessagesInputTokens::deserialize(input_tokens)
                    .map_err(serde::de::Error::custom)?;
                config.messages_input_tokens.insert(name.clone(), parsed);
            }
            let provider: ProviderConfig =
                serde_json::from_value(table.clone()).map_err(serde::de::Error::custom)?;
            if provider.protocol() == Protocol::Acp {
                let acp: AcpProviderConfig =
                    serde_json::from_value(table).map_err(serde::de::Error::custom)?;
                config.acp_providers.insert(name.clone(), acp);
            }
            config.providers.insert(name, provider);
        }
        for (id, table) in raw.models {
            if let Some(candidates) = table.get("candidates").and_then(Value::as_array) {
                for (index, candidate) in candidates.iter().enumerate() {
                    if let Some(options) = candidate.get("responses_options") {
                        let parsed = ResponsesOptions::deserialize(options)
                            .map_err(serde::de::Error::custom)?;
                        config
                            .responses_options_candidates
                            .insert((id.clone(), index), parsed);
                    }
                }
            }
            let route: ModelRouteConfig =
                serde_json::from_value(table).map_err(serde::de::Error::custom)?;
            config.models.insert(id, route);
        }
        Ok(config)
    }
}

impl LlmConfig {
    /// Resolve every builtin provider's credentials and materialize the ones
    /// that have a key.
    ///
    /// Precedence for a builtin: a `[providers.<id>] api_key` in `ox.toml`,
    /// then the credential file (`/connect`'s store), then the provider's
    /// environment variable. A builtin with no key is *not* materialized at
    /// all — it cannot advertise models that would 401, and never turns a
    /// missing key into a silent fallback. A `[providers.<id>]` section that
    /// exists but has no key gets the same resolution, so
    /// `[providers.deepseek] base_url = "…"` alone still works with
    /// `DEEPSEEK_API_KEY` set.
    pub fn apply_credentials(&mut self, credentials: &Credentials) {
        let mut builtin_dialects: Vec<(String, MessagesDialect)> = Vec::new();
        for builtin in BUILTINS {
            if let Some(provider) = self.providers.get_mut(builtin.id) {
                // `[providers.deepseek]` without a `base_url` is the one-line
                // override form: it means "the builtin's own endpoint", so the
                // base URL and the protocol both come from the builtin. Naming
                // a base URL makes the section an ordinary endpoint, where an
                // unstated protocol is chat completions.
                if provider.base_url.trim().is_empty() {
                    let protocol = provider.protocol.unwrap_or(builtin.protocol);
                    provider.protocol = Some(protocol);
                    provider.base_url = builtin.base_url(protocol).to_owned();
                    builtin_dialects.push((builtin.id.to_owned(), builtin.messages_dialect));
                }
                if provider.api_key.as_deref().is_none_or(str::is_empty) {
                    provider.api_key = stored_key(credentials, builtin);
                }
                continue;
            }
            let Some(api_key) = stored_key(credentials, builtin) else {
                continue;
            };
            let protocol = builtin.protocol;
            builtin_dialects.push((builtin.id.to_owned(), builtin.messages_dialect));
            self.builtins.insert(
                builtin.id.to_owned(),
                ResolvedBuiltin {
                    builtin,
                    config: ProviderConfig {
                        base_url: builtin.base_url(protocol).to_owned(),
                        api_key: Some(api_key),
                        protocol: Some(protocol),
                        limits: EndpointLimits::default(),
                    },
                },
            );
        }
        for (name, dialect) in builtin_dialects {
            self.messages_dialects.entry(name).or_insert(dialect);
        }
    }

    /// The Messages dialect an endpoint declared, or the portable default.
    /// Builtin compatibility dialects are installed by [`Self::apply_credentials`].
    #[must_use]
    pub fn messages_dialect_for(&self, name: &str) -> MessagesDialect {
        self.messages_dialects
            .get(name)
            .copied()
            .unwrap_or_default()
    }

    /// The Messages input-token contract an endpoint declared, or the
    /// official exclusive default.
    #[must_use]
    pub fn messages_input_tokens_for(&self, name: &str) -> MessagesInputTokens {
        self.messages_input_tokens
            .get(name)
            .copied()
            .unwrap_or_default()
    }

    /// The ACP provider configuration for `name`, if configured with `protocol = "acp"`.
    #[must_use]
    pub fn acp_provider(&self, name: &str) -> Option<&AcpProviderConfig> {
        self.acp_providers.get(name)
    }

    /// Whether `name` is configured as an ACP provider.
    #[must_use]
    pub fn is_acp_provider(&self, name: &str) -> bool {
        self.acp_providers.contains_key(name)
    }

    /// The endpoint configuration for `name`, whether the operator wrote it
    /// under `[providers]` or it was materialized from a builtin.
    #[must_use]
    pub fn provider(&self, name: &str) -> Option<&ProviderConfig> {
        self.providers
            .get(name)
            .or_else(|| self.builtins.get(name).map(|builtin| &builtin.config))
    }

    /// Whether `name` came from a builtin table rather than `[providers]`.
    #[must_use]
    pub fn is_builtin(&self, name: &str) -> bool {
        self.builtins.contains_key(name)
    }

    /// Every usable endpoint: the operator's `[providers]` first, then the
    /// credential-resolved builtins, both in name order.
    #[must_use]
    pub fn endpoints(&self) -> Vec<(&str, &ProviderConfig)> {
        let mut endpoints: Vec<(&str, &ProviderConfig)> = self
            .providers
            .iter()
            .map(|(name, provider)| (name.as_str(), provider))
            .collect();
        endpoints.extend(
            self.builtins
                .iter()
                .map(|(name, builtin)| (name.as_str(), &builtin.config)),
        );
        endpoints
    }

    /// Apply the `OX_DEFAULT_MODEL` environment override.
    pub fn apply_env(&mut self) {
        if let Ok(model) = std::env::var(ENV_DEFAULT_MODEL) {
            self.default_model = Some(model);
        }
    }

    /// Reject inconsistent endpoint configuration: `[providers]`/`[models]`
    /// consistency and positive `[context_caps]`.
    pub fn validate(&self) -> Result<()> {
        self.validate_providers()?;
        self.validate_context_caps()
    }

    /// `[providers]`/`[models]` consistency: usable base URLs, non-empty
    /// candidate lists, every candidate provider resolvable.
    fn validate_providers(&self) -> Result<()> {
        for (name, provider) in &self.providers {
            let protocol = provider.protocol();
            if protocol == Protocol::Acp {
                if !provider.base_url.trim().is_empty() {
                    anyhow::bail!(
                        "providers.{name}.base_url must not be set when protocol = \"acp\""
                    );
                }
                let Some(acp) = self.acp_providers.get(name) else {
                    anyhow::bail!(
                        "providers.{name}: missing ACP configuration for protocol = \"acp\""
                    );
                };
                if acp.command.is_empty() || acp.command[0].trim().is_empty() {
                    anyhow::bail!(
                        "providers.{name}.command must be a non-empty argv array for protocol = \"acp\""
                    );
                }
                if acp.timeout.startup == 0 || acp.timeout.request == 0 {
                    anyhow::bail!("providers.{name}.timeout values must be positive milliseconds");
                }
                for model in &acp.models {
                    if model.id.trim().is_empty() {
                        anyhow::bail!("providers.{name}.models: model id must not be empty");
                    }
                }
                continue;
            }
            if provider.base_url.is_empty() {
                anyhow::bail!(
                    "providers.{name}.base_url is empty: set it, or drop the section and put only \
                     `api_key` to use the builtin provider of that id"
                );
            }
            if matches!(protocol, Protocol::ChatCompletions | Protocol::Responses)
                && provider.base_url.ends_with("/v1")
            {
                anyhow::bail!(
                    "providers.{name}.base_url must not end with /v1: ox appends {} itself",
                    protocol.chat_path()
                );
            }
            if !provider.base_url.starts_with("http://")
                && !provider.base_url.starts_with("https://")
            {
                anyhow::bail!("providers.{name}.base_url must be an http(s) URL");
            }
        }
        for (id, route) in &self.models {
            if route.candidates.is_empty() {
                anyhow::bail!("models.{id}.candidates is empty: list at least one candidate");
            }
            let mut acp_candidates = 0usize;
            for candidate in &route.candidates {
                if candidate.model.is_empty() {
                    anyhow::bail!("models.{id}: candidate model must not be empty");
                }
                let Some(provider) = self.provider(&candidate.provider) else {
                    anyhow::bail!(
                        "models.{id}: candidate provider `{}` is neither under [providers] nor a \
                         credential-resolved builtin",
                        candidate.provider
                    );
                };
                if provider.protocol() == Protocol::Acp {
                    acp_candidates += 1;
                }
            }
            if acp_candidates > 0 && route.candidates.len() > 1 {
                if acp_candidates == route.candidates.len() {
                    anyhow::bail!(
                        "models.{id}: multiple ACP candidates are not supported in one route"
                    );
                }
                anyhow::bail!(
                    "models.{id}: cannot mix protocol = \"acp\" candidates with non-ACP candidates \
                     in the same route"
                );
            }
        }
        Ok(())
    }

    /// `[context_caps]`: every value is a positive token count.
    fn validate_context_caps(&self) -> Result<()> {
        for (id, cap) in &self.context_caps {
            if *cap == 0 {
                anyhow::bail!("context_caps.{id} must be a positive token count, got 0");
            }
        }
        Ok(())
    }
}
