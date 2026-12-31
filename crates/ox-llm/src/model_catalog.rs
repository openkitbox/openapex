//! The model catalogue: every configured endpoint's `GET /v1/models`, not ox's
//! config file.
//!
//! The endpoints already report what a client needs — the id, the provider
//! (`owned_by`), shared context (`context_length` / `context_window`) and
//! separate input limit (`max_input_tokens`) — so keeping a `[[models]]`
//! list in `ox.toml` was a second source of truth that drifted the moment a
//! model was added upstream.
//! The file now names at most a *default* (`default_model`) and, once `[models]`
//! routes exist, the logical ids the client sees; the metadata behind them
//! still comes from here.
//!
//! The cache is deliberately simple: one snapshot, refreshed when older than
//! [`CATALOG_TTL`], served stale if a refresh fails — the previous list is far
//! more useful than an empty one, and the failure is logged once per attempt,
//! not per request.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use serde::Deserialize;

use crate::config::{
    AcpModelConfig, BuiltinProvider, CandidateConfig, LlmConfig, Protocol, SeedModel,
};

/// Async model-discovery future returned by [`ModelDiscovery::discover`].
pub type ModelDiscoveryFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Vec<ModelEntry>>> + Send + 'a>>;

/// Discovery seam for non-HTTP providers (such as ACP agents) that report their
/// model lists out-of-band instead of via `GET /v1/models`.
pub trait ModelDiscovery: Send + Sync {
    /// Discover models exposed by `provider`.
    fn discover<'a>(&'a self, provider: &'a str) -> ModelDiscoveryFuture<'a>;
}

/// One model as the client sees it, built from the gateway's model list
/// ([`crate::model_catalog`]).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ModelEntry {
    /// Provider identifier, e.g. `anthropic`.
    pub provider: String,
    /// Model identifier, e.g. `claude-sonnet-4-5`.
    pub id: String,
    /// Human-readable display name.
    pub name: Option<String>,
    /// Wire model type (`chat`, `text`, `image`, or an unknown provider value).
    /// Missing gateway metadata is treated as `chat` by the API projection.
    #[serde(default, rename = "type")]
    pub model_type: Option<String>,
    /// Context window in tokens. Drives the client's context-usage
    /// percentage (it divides the last assistant turn's tokens by this), so a
    /// missing value means the client shows a raw token count with no
    /// percentage rather than a wrong one.
    #[serde(default)]
    pub context: Option<i64>,
    /// Input token limit, when the provider states one.
    #[serde(default)]
    pub input: Option<i64>,
    /// Maximum output tokens, when the provider states one.
    #[serde(default)]
    pub output: Option<i64>,
    /// Input modalities the model accepts (`text`, `image`), as the endpoint's
    /// own listing reports them. Empty means the listing said nothing, and the
    /// API projection then falls back to `text`.
    #[serde(default)]
    pub input_modalities: Vec<String>,
    /// Output modalities the model produces. Empty as above.
    #[serde(default)]
    pub output_modalities: Vec<String>,
    /// Whether the model accepts a sampling temperature parameter.
    #[serde(default)]
    pub temperature: Option<bool>,
    /// Whether the gateway advertises reasoning effort levels for this model.
    #[serde(default)]
    pub reasoning: bool,
    /// Advertised levels, each as `{ "effort": "<name>" }` in catalog order
    /// (the Chat Completions model-list row shape). Empty unless
    /// [`ModelEntry::reasoning`].
    #[serde(default)]
    pub supported_reasoning_levels: Vec<ReasoningLevel>,
}

/// One entry of an endpoint's `supported_reasoning_levels` (`{effort}` only).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ReasoningLevel {
    /// The level name as the chat wire accepts it (`low`, `high`, …).
    pub effort: String,
}

/// How long a fetched catalogue is considered fresh. Model lists change when
/// someone adds a provider upstream, so minutes rather than seconds; a client
/// that wants a fresh list after a change restarts or waits one TTL.
const CATALOG_TTL: Duration = Duration::from_secs(300);
/// Per-endpoint timeout budget for HTTP background probes so a stalled
/// provider cannot pin `refresh_slot`.
const BACKGROUND_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// Per-endpoint timeout budget for background ACP discovery probes when a
/// provider has not yet been discovered (e.g. cold-start retry).
const ACP_BACKGROUND_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// `GET /v1/models` — the OpenAI list shape each gateway serves.
const MODELS_PATH: &str = "/v1/models";
/// `GET /models` — where a builtin provider publishes its list (origin root,
/// no version segment and no protocol prefix).
const BUILTIN_MODELS_PATH: &str = "/models";

/// One endpoint to list models from.
struct CatalogEndpoint {
    /// Configured provider name; also the `owned_by` fallback label.
    name: String,
    base_url: String,
    api_key: Option<String>,
    /// Where the endpoint lists models (`/v1/models` for OpenAI-compatible
    /// gateways, `/models` for DeepSeek, which publishes it at the origin).
    models_path: &'static str,
    /// Metadata this build ships for the endpoint's models, used to fill gaps
    /// in the endpoint's own list and as the whole list when it is unreachable.
    seeds: &'static [SeedModel],
    /// Set for a credential-resolved builtin provider: the table row, so the
    /// merge can report its label and the provider name it owns.
    builtin: Option<&'static BuiltinProvider>,
}

/// A physical dimension is never inferred from display metadata. `Partial`
/// carries both the tightest known cap and the first reason for missing data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    Known { tokens: u64, source: &'static str },
    Partial { tokens: u64, reason: &'static str },
    Unknown { reason: &'static str },
}

impl Limit {
    /// Only a complete intersection can establish a trusted route window.
    #[must_use]
    pub fn tokens(self) -> Option<u64> {
        match self {
            Self::Known { tokens, .. } => Some(tokens),
            Self::Partial { .. } | Self::Unknown { .. } => None,
        }
    }

    /// Tightest known constraint for sending, not proof every candidate fits.
    #[must_use]
    pub fn known_cap(self) -> Option<u64> {
        match self {
            Self::Known { tokens, .. } | Self::Partial { tokens, .. } => Some(tokens),
            Self::Unknown { .. } => None,
        }
    }
}

/// Intersection across every endpoint the router can attempt.
#[derive(Debug, Clone, Copy)]
pub struct RuntimeLimits {
    pub shared_context: Limit,
    pub input: Limit,
    pub output: Limit,
    pub candidates: usize,
    /// Maximum extra JSON string bytes a routed candidate model name adds over
    /// the logical request model. Zero for direct endpoints or candidates no
    /// longer than the logical id.
    pub model_name_overhead: usize,
    pub stale: bool,
}

impl Default for RuntimeLimits {
    fn default() -> Self {
        let unknown = Limit::Unknown {
            reason: "missing_snapshot_or_unverified_geometry",
        };
        Self {
            shared_context: unknown,
            input: unknown,
            output: unknown,
            candidates: 0,
            model_name_overhead: 0,
            stale: true,
        }
    }
}

/// Byte length of `value` as a JSON string, including quotes and escaping.
#[must_use]
fn json_string_len(value: &str) -> usize {
    value.bytes().fold(2usize, |length, byte| {
        length.saturating_add(match byte {
            b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 8 | 12 => 2,
            0..=31 => 6,
            _ => 1,
        })
    })
}

#[derive(Debug, Clone, Copy)]
struct CandidateLimits {
    shared_context: Limit,
    input: Limit,
    output: Limit,
    advertised: [Option<i64>; 3],
}

/// One ACP provider entry tracked by the catalogue.
struct AcpCatalogEndpoint {
    name: String,
    probe_models: bool,
    static_models: Vec<AcpModelConfig>,
}

/// A fetched model catalogue with a TTL cache.
pub struct ModelCatalog {
    resolver: crate::config::Routes,
    client: reqwest::Client,
    /// Every configured HTTP `[providers]` entry and credential-resolved builtin.
    endpoints: Vec<CatalogEndpoint>,
    /// Every configured `protocol = "acp"` provider.
    acp_endpoints: Vec<AcpCatalogEndpoint>,
    /// Optional out-of-band model discovery backend for ACP providers.
    discovery: Option<Arc<dyn ModelDiscovery>>,
    /// `[models]` route table; non-empty switches the served surface from the
    /// endpoints' raw lists to the route keys.
    routes: BTreeMap<String, Vec<CandidateConfig>>,
    /// `[context_caps]` by logical model id. Lowers known runtime limits in
    /// [`Self::runtime_limits_for`] and the separate [`Self::window_of`] display.
    context_caps: BTreeMap<String, u32>,
    cache: RwLock<Snapshot>,
    refresh_slot: Arc<tokio::sync::Semaphore>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefreshMode {
    Blocking,
    BackgroundProbe,
}

struct AcpProbeResult {
    provider: String,
    /// True only when `probe_models` is enabled and discovery succeeded with
    /// non-empty models.
    discovered: bool,
    entries: Vec<ModelEntry>,
}

#[derive(Default)]
struct Snapshot {
    limits: BTreeMap<String, BTreeMap<String, CandidateLimits>>,
    http_raw_entries: Vec<ModelEntry>,
    acp_entries: BTreeMap<String, Vec<ModelEntry>>,
    acp_discovered: BTreeSet<String>,
    acp_learned_context: BTreeMap<(String, String), i64>,
    live_acp: BTreeMap<String, (u64, Vec<ModelEntry>)>,
    entries: Arc<Vec<ModelEntry>>,
    fetched_at: Option<Instant>,
    failed_at: Option<Instant>,
}

impl ModelCatalog {
    /// A catalogue for `config`'s endpoints without external ACP probing.
    /// Nothing is fetched yet: [`Self::warm`] does that, so building state
    /// never blocks on the network.
    #[must_use]
    pub fn new(config: &LlmConfig) -> Arc<Self> {
        Self::new_with_discovery(config, None)
    }

    /// A catalogue for `config`'s endpoints, optionally backed by an ACP model
    /// discovery service.
    #[must_use]
    pub fn new_with_discovery(
        config: &LlmConfig,
        discovery: Option<Arc<dyn ModelDiscovery>>,
    ) -> Arc<Self> {
        let client = crate::http_client()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_default();
        let mut endpoints: BTreeMap<String, CatalogEndpoint> = BTreeMap::new();
        let mut acp_endpoints: Vec<AcpCatalogEndpoint> = Vec::new();
        for (name, provider) in &config.providers {
            if provider.protocol() == Protocol::Acp {
                if let Some(acp) = config.acp_provider(name) {
                    acp_endpoints.push(AcpCatalogEndpoint {
                        name: name.clone(),
                        probe_models: acp.probe_models,
                        static_models: acp.models.clone(),
                    });
                }
                continue;
            }
            endpoints.insert(
                name.clone(),
                CatalogEndpoint {
                    name: name.clone(),
                    base_url: provider.base_url.trim_end_matches('/').to_owned(),
                    api_key: provider.api_key.clone().filter(|key| !key.is_empty()),
                    models_path: MODELS_PATH,
                    seeds: &[],
                    builtin: None,
                },
            );
        }
        // Builtin providers list from their own origin: DeepSeek publishes
        // `GET /models` at the root, and its Messages base carries an
        // `/anthropic` prefix that the listing must not inherit.
        for (name, resolved) in &config.builtins {
            endpoints.insert(
                name.clone(),
                CatalogEndpoint {
                    name: name.clone(),
                    base_url: resolved
                        .builtin
                        .models_base_url
                        .trim_end_matches('/')
                        .to_owned(),
                    api_key: resolved
                        .config
                        .api_key
                        .clone()
                        .filter(|key| !key.is_empty()),
                    models_path: BUILTIN_MODELS_PATH,
                    seeds: resolved.builtin.models,
                    builtin: Some(resolved.builtin),
                },
            );
        }
        Arc::new(Self {
            resolver: crate::config::Routes::new(config),
            client,
            endpoints: endpoints.into_values().collect(),
            acp_endpoints,
            discovery,
            routes: config
                .models
                .iter()
                .map(|(id, route)| (id.clone(), route.candidates.clone()))
                .collect(),
            context_caps: config.context_caps.clone(),
            refresh_slot: Arc::new(tokio::sync::Semaphore::new(1)),
            cache: RwLock::new(Snapshot::default()),
        })
    }

    /// A catalogue seeded with `entries` and no fetch — the seam tests use to
    /// pin a model list without a gateway.
    #[must_use]
    pub fn from_entries(entries: Vec<ModelEntry>) -> Self {
        Self {
            resolver: crate::config::Routes::new(&LlmConfig::default()),
            client: crate::http_client().build().unwrap_or_default(),
            endpoints: Vec::new(),
            acp_endpoints: Vec::new(),
            discovery: None,
            routes: BTreeMap::new(),
            context_caps: BTreeMap::new(),
            refresh_slot: Arc::new(tokio::sync::Semaphore::new(1)),
            cache: RwLock::new(Snapshot {
                failed_at: None,
                limits: BTreeMap::new(),
                http_raw_entries: entries.clone(),
                acp_entries: BTreeMap::new(),
                acp_discovered: BTreeSet::new(),
                acp_learned_context: BTreeMap::new(),
                live_acp: BTreeMap::new(),
                entries: Arc::new(entries),
                fetched_at: Some(Instant::now()),
            }),
        }
    }

    /// Fetch now, logging rather than failing: an unreachable gateway must not
    /// stop the server from starting (a request will surface the same error in
    /// the turn that needs a model).
    pub async fn warm(&self) {
        if let Err(error) = self.refresh().await {
            tracing::warn!(error = %error, "model catalogue unavailable; the client will see no models until a refresh succeeds");
        }
    }

    /// The catalogue, refreshing when the snapshot is stale.
    pub async fn entries(&self) -> Arc<Vec<ModelEntry>> {
        if let Err(error) = self.refresh_if_stale().await {
            tracing::warn!(error = %error, "model catalogue refresh failed; serving the previous list");
        }
        self.cached()
    }

    /// Refresh a stale snapshot and report refresh failure to admission callers.
    /// Unlike [`Self::entries`], this never serves stale metadata after a failed
    /// refresh: safety-critical request sizing must fail closed.
    pub async fn refresh_if_stale(&self) -> Result<()> {
        if self.stale() {
            let _permit = self.refresh_slot.acquire().await?;
            if self.stale() {
                return self.run_refresh(RefreshMode::Blocking).await;
            }
        }
        Ok(())
    }

    fn stale(&self) -> bool {
        !(self.endpoints.is_empty() && self.acp_endpoints.is_empty())
            && self
                .cache
                .read()
                .expect("catalog lock")
                .fetched_at
                .is_none_or(|at| at.elapsed() >= CATALOG_TTL)
    }

    fn acp_endpoint(&self, provider: &str) -> Option<&AcpCatalogEndpoint> {
        self.acp_endpoints
            .iter()
            .find(|endpoint| endpoint.name == provider)
    }

    /// Replace the cached entries belonging to one provider (for example when a
    /// live ACP session returns updated `configOptions`) and re-project routes.
    pub fn update_provider_entries(&self, provider: &str, discovered: Vec<ModelEntry>) {
        self.merge_provider_options(provider, None, discovered, true);
    }

    /// Merge updated model options for one provider (for example when a live
    /// ACP session returns `configOptions`) and re-project routes.
    ///
    /// When `full_reasoning` is `true`, `discovered` carries authoritative
    /// per-model reasoning levels for the whole provider. When `false` (such as
    /// a `ConfigOptionUpdate` or `set_config_option` response whose
    /// `thought_level` only applies to `active_model`), cached entries for
    /// other models keep their existing reasoning levels and learned context
    /// windows.
    pub fn merge_provider_options(
        &self,
        provider: &str,
        active_model: Option<&str>,
        discovered: Vec<ModelEntry>,
        full_reasoning: bool,
    ) {
        if discovered.is_empty() {
            return;
        }
        let static_endpoint = self.acp_endpoint(provider);
        let mut cache = self.cache.write().expect("catalog lock");
        let merged = if full_reasoning {
            discovered
        } else {
            let existing = cache
                .live_acp
                .get(provider)
                .map(|(_, entries)| entries.clone())
                .or_else(|| {
                    cache
                        .acp_discovered
                        .contains(provider)
                        .then(|| cache.acp_entries.get(provider).cloned())
                        .flatten()
                })
                .filter(|entries| !entries.is_empty());
            match existing {
                Some(entries) => merge_partial_acp_entries(entries, active_model, discovered),
                None => discovered,
            }
        };
        let mut normalized = match static_endpoint {
            Some(endpoint) => apply_acp_static_models(endpoint, merged),
            None => merged,
        };
        apply_acp_learned_context(&cache.acp_learned_context, static_endpoint, &mut normalized);
        if self.endpoints.is_empty() {
            cache
                .http_raw_entries
                .retain(|entry| entry.provider != provider);
        }
        let live = cache
            .live_acp
            .entry(provider.to_owned())
            .or_insert_with(|| (0, Vec::new()));
        live.0 = live.0.saturating_add(1);
        live.1 = normalized.clone();
        cache.acp_discovered.insert(provider.to_owned());
        cache.acp_entries.insert(provider.to_owned(), normalized);
        self.rebuild_entries(&mut cache);
    }

    /// Record a runtime-observed context window (in tokens) for one ACP
    /// provider model and propagate it into cached entries.
    ///
    /// Returns `true` only when the effective `context` on a cached entry
    /// actually changed. Positive static `AcpModelConfig.context` overrides
    /// take precedence over runtime-observed values.
    pub fn update_provider_model_context(
        &self,
        provider: &str,
        model_id: &str,
        context: i64,
    ) -> bool {
        if context <= 0 {
            return false;
        }
        let static_context = self
            .acp_endpoint(provider)
            .and_then(|endpoint| static_acp_context(endpoint, model_id));
        let effective = static_context.unwrap_or(context);
        let mut cache = self.cache.write().expect("catalog lock");
        cache
            .acp_learned_context
            .insert((provider.to_owned(), model_id.to_owned()), context);
        let mut changed = false;
        if let Some(entries) = cache.acp_entries.get_mut(provider) {
            for entry in entries.iter_mut().filter(|entry| entry.id == model_id) {
                if entry.context != Some(effective) {
                    entry.context = Some(effective);
                    changed = true;
                }
            }
        }
        if let Some((_, live_entries)) = cache.live_acp.get_mut(provider) {
            for entry in live_entries.iter_mut().filter(|entry| entry.id == model_id) {
                if entry.context != Some(effective) {
                    entry.context = Some(effective);
                    changed = true;
                }
            }
        }
        if self.endpoints.is_empty() {
            for entry in cache
                .http_raw_entries
                .iter_mut()
                .filter(|entry| entry.provider == provider && entry.id == model_id)
            {
                if entry.context != Some(effective) {
                    entry.context = Some(effective);
                    changed = true;
                }
            }
        }
        if changed {
            self.rebuild_entries(&mut cache);
        }
        changed
    }

    /// Reserve the one discovery task before registering it with the runner.
    /// No queue, no periodic retry. A failed probe never extends freshness.
    pub fn background_refresh(
        self: &Arc<Self>,
    ) -> Option<impl Future<Output = ()> + Send + 'static + use<>> {
        if !self.stale() {
            return None;
        }
        let permit = Arc::clone(&self.refresh_slot).try_acquire_owned().ok()?;
        if !self.stale()
            || self
                .cache
                .read()
                .expect("catalog lock")
                .failed_at
                .is_some_and(|at| at.elapsed() < Duration::from_secs(5))
        {
            return None;
        }
        let catalog = Arc::clone(self);
        Some(async move {
            let _permit = permit;
            if let Err(error) = catalog.run_refresh(RefreshMode::BackgroundProbe).await {
                catalog.cache.write().expect("catalog lock").failed_at = Some(Instant::now());
                tracing::warn!(
                    %error,
                    "background model discovery failed; keeping previous limits"
                );
            }
        })
    }

    /// The current snapshot without any IO — for paths that must not wait on
    /// the network (a step boundary picking its default model).
    pub fn cached(&self) -> Arc<Vec<ModelEntry>> {
        Arc::clone(&self.cache.read().expect("catalog lock").entries)
    }

    /// The model backing sessions without an explicit selection:
    /// `config.default_model` when it names a chat entry in the catalogue (a
    /// bare id or `provider/id`), else the first chat-capable entry. `None`
    /// when a configured name is unknown or the catalogue has no chat entry.
    pub fn default_entry(&self, config: &LlmConfig) -> Option<ModelEntry> {
        pick_default(&self.cached(), config)
    }

    fn is_chat_compatible(entry: &ModelEntry) -> bool {
        matches!(
            entry.model_type.as_deref().unwrap_or("chat"),
            "chat" | "text"
        )
    }

    /// The context window the gateway reports for `id` (the bare model id, as
    /// the reporting endpoint states it), lowered by the model's
    /// `[context_caps]` entry when one exists: `min(reported, cap)`. A cap
    /// never raises the window, and a cap on a model without a reported
    /// context does nothing — the unknown-window fallback downstream stands.
    /// The min happens in `i64` space before the `u32` conversion, so a cap
    /// stays effective even when the report exceeds `u32::MAX`. `None` when
    /// the catalogue does not know the model or reports no usable context.
    /// Never refreshes: callers on a step boundary must not wait on the
    /// network.
    pub fn window_of(&self, id: &str) -> Option<u32> {
        self.cached()
            .iter()
            .find(|entry| entry.id == id)
            .and_then(|entry| self.window_of_for(&entry.provider, id))
    }

    /// The context window for the exact provider and model identity.
    pub fn window_of_for(&self, provider: &str, id: &str) -> Option<u32> {
        let context = self
            .cached()
            .iter()
            .find(|entry| entry.provider == provider && entry.id == id)?
            .context?;
        let context = match self.context_caps.get(id) {
            Some(cap) => context.min(i64::from(*cap)),
            None => context,
        };
        u32::try_from(context).ok().filter(|window| *window > 0)
    }

    /// Physical limits for the exact logical wire model; never uses UI projection.
    pub fn runtime_limits(&self, model: &str) -> Result<RuntimeLimits, crate::error::ChatError> {
        self.runtime_limits_for(None, model)
    }

    /// Physical limits for a selected provider and logical model identity.
    pub fn runtime_limits_for(
        &self,
        provider: Option<&str>,
        model: &str,
    ) -> Result<RuntimeLimits, crate::error::ChatError> {
        use crate::config::Targets;
        let cache = self.cache.read().expect("catalog lock");
        let mut result = RuntimeLimits {
            stale: cache
                .fetched_at
                .is_none_or(|at| at.elapsed() >= CATALOG_TTL),
            ..RuntimeLimits::default()
        };
        let logical_model_bytes = json_string_len(model);
        let mut model_name_overhead = 0usize;
        let mut add = |provider: &str, wire: &str| {
            model_name_overhead =
                model_name_overhead.max(json_string_len(wire).saturating_sub(logical_model_bytes));
            let candidate = cache
                .limits
                .get(provider)
                .and_then(|models| models.get(wire));
            let unknown = Limit::Unknown {
                reason: "missing_endpoint_model",
            };
            let context = candidate.map_or(unknown, |limits| limits.shared_context);
            // A known shared window is an upper bound on input, but an
            // undisclosed smaller input cap can still cause upstream rejection.
            // Never borrow geometry from a different provider.
            let input = candidate.map_or(unknown, |limits| match limits.input {
                Limit::Unknown { .. } => limits.shared_context,
                input => input,
            });
            let output = candidate.map_or(unknown, |limits| limits.output);
            if let Some(candidate) = candidate {
                tracing::debug!(provider, model = wire, advertised = ?candidate.advertised, "runtime candidate advertised limits");
            }
            result.shared_context = intersect(result.shared_context, context, result.candidates);
            result.input = intersect(result.input, input, result.candidates);
            result.output = intersect(result.output, output, result.candidates);
            result.candidates += 1;
        };
        match self.resolver.resolve(provider, model) {
            Targets::Explicit(candidates) => {
                for candidate in candidates {
                    add(&candidate.provider, &candidate.model);
                }
            }
            Targets::Endpoint { provider, model } => add(provider, model),
            Targets::NoRoute => {
                return Err(crate::error::ChatError::NoRoute {
                    model: model.to_owned(),
                });
            }
        }
        result.model_name_overhead = model_name_overhead;
        // Narrow the two intersections independently: an input-only route
        // remains usable for live turns but has no shared summary window.
        if let Some(&cap) = self.context_caps.get(model) {
            let cap = u64::from(cap);
            for limit in [&mut result.shared_context, &mut result.input] {
                match limit {
                    Limit::Known { tokens, source } if *tokens > cap => {
                        *tokens = cap;
                        *source = "context_cap";
                    }
                    Limit::Partial { tokens, .. } => *tokens = (*tokens).min(cap),
                    _ => {}
                }
            }
        }
        Ok(result)
    }

    /// Fetch `GET /v1/models` from every endpoint and replace the snapshot.
    /// One failing endpoint only warns; the others still serve. When every
    /// endpoint fails the refresh errors, so the previous list is kept
    /// A catalogue with no endpoints (the [`Self::from_entries`] seed) is
    /// returned untouched.
    /// Reload calls this to pre-warm a new catalogue before installing it.
    pub async fn refresh(&self) -> Result<()> {
        let _permit = self.refresh_slot.acquire().await?;
        self.run_refresh(RefreshMode::Blocking).await
    }

    /// Single refresh core shared by blocking refreshes and background probes.
    /// Captures per-provider live ACP revisions before async I/O so stale probe
    /// output cannot clobber concurrent live `configOptions` updates.
    async fn run_refresh(&self, mode: RefreshMode) -> Result<()> {
        if self.endpoints.is_empty() && self.acp_endpoints.is_empty() {
            // `from_entries` seeds a fetchless catalogue; a TTL refresh must
            // not replace the seed with an empty snapshot.
            return Ok(());
        }
        let (captured_revisions, already_discovered_acp): (
            BTreeMap<String, u64>,
            BTreeSet<String>,
        ) = {
            let cache = self.cache.read().expect("catalog lock");
            let revisions: BTreeMap<String, u64> = cache
                .live_acp
                .iter()
                .map(|(provider, (rev, _))| (provider.clone(), *rev))
                .collect();
            let discovered = if mode == RefreshMode::BackgroundProbe {
                cache.acp_discovered.clone()
            } else {
                BTreeSet::new()
            };
            (revisions, discovered)
        };
        let (http_results, acp_results) = match mode {
            RefreshMode::Blocking => {
                let mut lists = Vec::with_capacity(self.endpoints.len());
                for endpoint in &self.endpoints {
                    lists.push(self.fetch_endpoint(endpoint).await);
                }
                let acp = self.resolve_acp_entries(None, None).await;
                (lists, acp)
            }
            RefreshMode::BackgroundProbe => {
                join2(
                    self.probe_http_endpoints(),
                    self.resolve_acp_entries(
                        Some(ACP_BACKGROUND_PROBE_TIMEOUT),
                        Some(&already_discovered_acp),
                    ),
                )
                .await
            }
        };
        self.publish_snapshot(http_results, acp_results, &captured_revisions)
    }

    /// Drive one HTTP probe per configured endpoint concurrently in the
    /// caller's task. Dropping the task cancels every GET; a timeout only fails
    /// its own endpoint. Keeps original order for ties in the stable sort.
    async fn probe_http_endpoints(&self) -> Vec<Result<Vec<ModelRow>>> {
        let mut lists: Vec<Option<Result<Vec<ModelRow>>>> =
            self.endpoints.iter().map(|_| None).collect();
        let probes: Vec<_> = self
            .endpoints
            .iter()
            .zip(&mut lists)
            .map(|(endpoint, list)| {
                Box::pin(async move { *list = Some(self.probe_endpoint(endpoint).await) })
            })
            .collect();
        poll_all(probes).await;
        lists
            .into_iter()
            .map(|list| list.context("missing model list probe result").flatten())
            .collect()
    }

    async fn resolve_acp_entries(
        &self,
        probe_timeout: Option<Duration>,
        skip_discovered: Option<&BTreeSet<String>>,
    ) -> Vec<AcpProbeResult> {
        let Some(limit) = probe_timeout else {
            let mut out = Vec::with_capacity(self.acp_endpoints.len());
            for endpoint in &self.acp_endpoints {
                if skip_discovered.is_some_and(|known| known.contains(&endpoint.name)) {
                    continue;
                }
                out.push(self.resolve_acp_endpoint(endpoint, None).await);
            }
            return out;
        };
        let endpoints: Vec<&AcpCatalogEndpoint> = self
            .acp_endpoints
            .iter()
            .filter(|endpoint| !skip_discovered.is_some_and(|known| known.contains(&endpoint.name)))
            .collect();
        if endpoints.is_empty() {
            return Vec::new();
        }
        let mut results: Vec<Option<AcpProbeResult>> = endpoints.iter().map(|_| None).collect();
        let probes: Vec<_> = endpoints
            .iter()
            .zip(&mut results)
            .map(|(endpoint, slot)| {
                Box::pin(async move {
                    *slot = Some(self.resolve_acp_endpoint(endpoint, Some(limit)).await);
                })
            })
            .collect();
        poll_all(probes).await;
        results.into_iter().flatten().collect()
    }

    async fn resolve_acp_endpoint(
        &self,
        endpoint: &AcpCatalogEndpoint,
        probe_timeout: Option<Duration>,
    ) -> AcpProbeResult {
        let mut discovered: Vec<ModelEntry> = Vec::new();
        if endpoint.probe_models
            && let Some(discovery) = &self.discovery
        {
            let result = match probe_timeout {
                Some(limit) => {
                    match tokio::time::timeout(limit, discovery.discover(&endpoint.name)).await {
                        Ok(res) => res,
                        Err(_) => Err(anyhow::anyhow!("ACP model discovery timed out")),
                    }
                }
                None => discovery.discover(&endpoint.name).await,
            };
            match result {
                Ok(entries) => discovered = entries,
                Err(error) => {
                    tracing::warn!(
                        provider = %endpoint.name,
                        error = %error,
                        "ACP model discovery failed; falling back to static/default entry"
                    );
                }
            }
        }
        let has_discovered = !discovered.is_empty();
        let entries = apply_acp_static_models(endpoint, discovered);
        AcpProbeResult {
            provider: endpoint.name.clone(),
            discovered: has_discovered,
            entries,
        }
    }

    async fn probe_endpoint(&self, endpoint: &CatalogEndpoint) -> Result<Vec<ModelRow>> {
        let rows = tokio::time::timeout(BACKGROUND_PROBE_TIMEOUT, self.fetch_endpoint(endpoint))
            .await
            .context("model list probe timed out")??;
        anyhow::ensure!(
            !rows.is_empty() || !endpoint.seeds.is_empty(),
            "model list probe returned no usable rows"
        );
        Ok(rows)
    }

    fn publish_snapshot(
        &self,
        lists: impl IntoIterator<Item = Result<Vec<ModelRow>>>,
        acp_results: Vec<AcpProbeResult>,
        captured_revisions: &BTreeMap<String, u64>,
    ) -> Result<()> {
        let mut http_entries: Vec<ModelEntry> = Vec::new();
        let mut limits = BTreeMap::new();
        let mut http_failures = 0usize;
        for (endpoint, result) in self.endpoints.iter().zip(lists) {
            match result {
                Ok(rows) if rows.is_empty() && !endpoint.seeds.is_empty() => {
                    record_seed_limits(&mut limits, endpoint);
                    http_entries.extend(seeded_entries(endpoint));
                }
                Ok(rows) => {
                    record_limits(&mut limits, endpoint, &rows);
                    http_entries.extend(rows.into_iter().map(|row| {
                        let mut entry = row.into_entry(&endpoint.name);
                        merge_seed(&mut entry, endpoint.seeds);
                        entry
                    }));
                }
                // A builtin ships its model table, so an unreachable list is a
                // degraded start, not an empty catalogue: the seeds are the
                // same entries the endpoint would have reported, minus any it
                // added since this build.
                Err(error) if !endpoint.seeds.is_empty() => {
                    tracing::warn!(
                        provider = %endpoint.name,
                        error = %error,
                        "model list fetch failed; serving the built-in model seeds"
                    );
                    record_seed_limits(&mut limits, endpoint);
                    http_entries.extend(seeded_entries(endpoint));
                }
                Err(error) => {
                    http_failures += 1;
                    tracing::warn!(
                        provider = %endpoint.name,
                        error = %error,
                        "model list fetch failed; other endpoints are unaffected"
                    );
                }
            }
        }
        let all_http_failed = !self.endpoints.is_empty() && http_failures == self.endpoints.len();
        let count = {
            let mut cache = self.cache.write().expect("catalog lock");
            {
                let Snapshot {
                    acp_entries,
                    acp_discovered,
                    acp_learned_context,
                    live_acp,
                    ..
                } = &mut *cache;
                for probe in acp_results {
                    if probe.discovered {
                        acp_discovered.insert(probe.provider.clone());
                    }
                    let static_endpoint = self.acp_endpoint(&probe.provider);
                    let mut probe_entries = probe.entries;
                    apply_acp_learned_context(
                        acp_learned_context,
                        static_endpoint,
                        &mut probe_entries,
                    );
                    let captured_rev = captured_revisions
                        .get(&probe.provider)
                        .copied()
                        .unwrap_or(0);
                    if let Some((live_rev, live_entries)) = live_acp.get_mut(&probe.provider) {
                        if *live_rev > captured_rev || !probe.discovered {
                            apply_acp_learned_context(
                                acp_learned_context,
                                static_endpoint,
                                live_entries,
                            );
                            acp_entries.insert(probe.provider, live_entries.clone());
                        } else {
                            *live_entries = probe_entries.clone();
                            acp_entries.insert(probe.provider, probe_entries);
                        }
                    } else if probe.discovered || !acp_entries.contains_key(&probe.provider) {
                        acp_entries.insert(probe.provider, probe_entries);
                    }
                }
            }
            if all_http_failed {
                // Preserve previous HTTP entries, limits, and fetched_at so an
                // ACP provider cannot wipe cached HTTP state or mask an
                // all-HTTP outage, while still projecting any ACP updates.
                self.rebuild_entries(&mut cache);
                anyhow::bail!("all {} model-list endpoints failed", http_failures);
            }
            cache.http_raw_entries = http_entries;
            cache.limits = limits;
            cache.fetched_at = Some(Instant::now());
            cache.failed_at = None;
            self.rebuild_entries(&mut cache);
            cache.entries.len()
        };
        // A display entry may omit a direct model or show only the first
        // candidate. Diagnose caps against the same routes as admission.
        for (id, cap) in &self.context_caps {
            let limits = self
                .endpoints
                .iter()
                .filter_map(|endpoint| self.runtime_limits_for(Some(&endpoint.name), id).ok());
            let largest = limits
                .flat_map(|route| [route.shared_context.known_cap(), route.input.known_cap()])
                .flatten()
                .max();
            match largest {
                None => tracing::warn!(
                    model = %id, cap,
                    "context cap cannot establish unknown shared context or input limits"
                ),
                Some(limit) if limit < u64::from(*cap) => tracing::warn!(
                    model = %id, cap, limit,
                    "context cap exceeds all known shared context and input limits"
                ),
                _ => {}
            }
        }
        tracing::debug!(models = count, "model catalogue refreshed");
        Ok(())
    }

    fn rebuild_entries(&self, cache: &mut Snapshot) {
        let builtin_providers: Vec<&BuiltinProvider> = self
            .endpoints
            .iter()
            .filter_map(|endpoint| endpoint.builtin)
            .collect();
        let acp_len: usize = cache.acp_entries.values().map(Vec::len).sum();
        let mut combined = Vec::with_capacity(cache.http_raw_entries.len() + acp_len);
        combined.extend(cache.http_raw_entries.iter().cloned());
        for entries in cache.acp_entries.values() {
            combined.extend(entries.iter().cloned());
        }
        cache.entries = Arc::new(Self::merge_entries(
            &self.routes,
            combined,
            &builtin_providers,
        ));
    }

    /// Fetch and parse one endpoint's model list.
    async fn fetch_endpoint(&self, endpoint: &CatalogEndpoint) -> Result<Vec<ModelRow>> {
        let url = format!("{}{}", endpoint.base_url, endpoint.models_path);
        let mut request = self.client.get(&url);
        if let Some(key) = &endpoint.api_key {
            request = request.bearer_auth(key);
        }
        // These errors are logged for both shared probes and direct refreshes.
        // Never retain the URL, response body, or an untrusted source chain.
        let response = request.send().await.map_err(|error| {
            if error.is_timeout() {
                anyhow::anyhow!("model list request timed out")
            } else {
                anyhow::anyhow!("model list transport failed")
            }
        })?;
        let status = response.status();
        if !status.is_success() {
            anyhow::bail!("model list HTTP {}", status.as_u16());
        }
        let body = response
            .text()
            .await
            .map_err(|_| anyhow::anyhow!("model list read failed"))?;
        parse_list(&body).map_err(|_| anyhow::anyhow!("invalid model list"))
    }

    fn merge_entries(
        routes: &BTreeMap<String, Vec<CandidateConfig>>,
        mut entries: Vec<ModelEntry>,
        builtin_providers: &[&BuiltinProvider],
    ) -> Vec<ModelEntry> {
        entries.sort_by(|left, right| {
            left.id
                .cmp(&right.id)
                .then_with(|| left.provider.cmp(&right.provider))
        });
        entries.dedup_by(|left, right| left.id == right.id && left.provider == right.provider);
        if routes.is_empty() {
            return entries;
        }
        Self::project_routes(routes, entries, builtin_providers)
    }

    /// The served model face when `[models]` is configured: one entry per
    /// route key, provider = the first candidate's provider (the routing
    /// truth). The first candidate donates `context`/`reasoning`/levels from
    /// the endpoint-reported entry of its wire model, but only when exactly
    /// one entry has that id — an id reported by several endpoints is
    /// ambiguous and donates nothing. Best effort: a missing donor leaves a
    /// usable entry with unknown context.
    fn project_routes(
        routes: &BTreeMap<String, Vec<CandidateConfig>>,
        raw: Vec<ModelEntry>,
        builtin_providers: &[&BuiltinProvider],
    ) -> Vec<ModelEntry> {
        let donors = raw;
        let mut entries: Vec<ModelEntry> = donors
            .iter()
            .filter(|entry| is_builtin_entry(entry, builtin_providers))
            .cloned()
            .collect();
        for (id, route) in routes {
            let Some(first) = route.first() else {
                continue;
            };
            let mut matches = donors.iter().filter(|entry| entry.id == first.model);
            let donor = match (matches.next(), matches.next()) {
                (Some(only), None) => Some(only),
                _ => None,
            };
            let projection = ModelEntry {
                id: id.clone(),
                provider: first.provider.clone(),
                context: donor.and_then(|entry| entry.context),
                input: donor.and_then(|entry| entry.input),
                output: donor.and_then(|entry| entry.output),
                input_modalities: donor
                    .map(|entry| entry.input_modalities.clone())
                    .unwrap_or_default(),
                output_modalities: donor
                    .map(|entry| entry.output_modalities.clone())
                    .unwrap_or_default(),
                name: donor.and_then(|entry| entry.name.clone()),
                model_type: donor.and_then(|entry| entry.model_type.clone()),
                temperature: donor.and_then(|entry| entry.temperature),
                reasoning: donor.map(|entry| entry.reasoning).unwrap_or(false),
                supported_reasoning_levels: donor
                    .map(|entry| entry.supported_reasoning_levels.clone())
                    .unwrap_or_default(),
            };
            entries
                .retain(|entry| entry.id != projection.id || entry.provider != projection.provider);
            entries.push(projection);
        }
        entries.retain(|entry| {
            is_builtin_entry(entry, builtin_providers)
                || routes.get(&entry.id).is_some_and(|route| {
                    route
                        .first()
                        .is_some_and(|candidate| candidate.provider == entry.provider)
                })
        });
        entries.sort_by(|left, right| {
            left.id
                .cmp(&right.id)
                .then_with(|| left.provider.cmp(&right.provider))
        });
        entries.dedup_by(|left, right| left.id == right.id && left.provider == right.provider);
        entries
    }
}

fn is_builtin_entry(entry: &ModelEntry, builtins: &[&BuiltinProvider]) -> bool {
    builtins
        .iter()
        .any(|builtin| builtin.id == entry.provider && builtin.owns(&entry.id))
}

fn intersect(previous: Limit, next: Limit, count: usize) -> Limit {
    if count == 0 {
        return next;
    }
    use Limit::*;
    match (previous, next) {
        (Known { tokens: left, .. }, Known { tokens: right, .. }) => Known {
            tokens: left.min(right),
            source: "all_candidates_minimum",
        },
        // Preserve the first missing reason even if later candidates tighten the cap.
        (Unknown { reason } | Partial { reason, .. }, _)
        | (_, Unknown { reason } | Partial { reason, .. }) => {
            let cap = previous
                .known_cap()
                .into_iter()
                .chain(next.known_cap())
                .min();
            cap.map_or(Unknown { reason }, |tokens| Partial { tokens, reason })
        }
    }
}

fn record_limits(
    limits: &mut BTreeMap<String, BTreeMap<String, CandidateLimits>>,
    endpoint: &CatalogEndpoint,
    entries: &[ModelRow],
) {
    for entry in entries {
        let unknown = Limit::Unknown {
            reason: "unverified_geometry",
        };
        let seed = endpoint
            .builtin
            .and_then(|builtin| builtin.models.iter().find(|seed| seed.id == entry.id));
        let known = |tokens: Option<i64>, source| {
            tokens
                .and_then(|tokens| u64::try_from(tokens).ok())
                .filter(|tokens| *tokens > 0)
                .map_or(unknown, |tokens| Limit::Known { tokens, source })
        };
        let context = entry.context_length.or(entry.context_window);
        let candidate = CandidateLimits {
            shared_context: if context.is_some() {
                known(context, "endpoint_advertised")
            } else {
                known(seed.map(|seed| seed.context), "builtin_seed")
            },
            input: known(entry.max_input_tokens, "endpoint_advertised"),
            output: if entry.max_output_tokens.is_some() {
                known(entry.max_output_tokens, "endpoint_advertised")
            } else {
                known(seed.map(|seed| seed.output), "builtin_seed")
            },
            advertised: [context, entry.max_input_tokens, entry.max_output_tokens],
        };
        limits
            .entry(endpoint.name.clone())
            .or_default()
            .entry(entry.id.clone())
            .and_modify(|existing| {
                existing.shared_context = Limit::Unknown {
                    reason: "ambiguous_endpoint_model",
                };
                existing.input = existing.shared_context;
                existing.output = existing.shared_context;
            })
            .or_insert(candidate);
    }
}

fn record_seed_limits(
    limits: &mut BTreeMap<String, BTreeMap<String, CandidateLimits>>,
    endpoint: &CatalogEndpoint,
) {
    let Some(builtin) = endpoint.builtin else {
        return;
    };
    let known = |tokens: i64| {
        u64::try_from(tokens)
            .ok()
            .filter(|tokens| *tokens > 0)
            .map_or(
                Limit::Unknown {
                    reason: "unverified_geometry",
                },
                |tokens| Limit::Known {
                    tokens,
                    source: "builtin_seed",
                },
            )
    };
    let models = limits.entry(endpoint.name.clone()).or_default();
    for seed in builtin.models {
        models.insert(
            seed.id.to_owned(),
            CandidateLimits {
                shared_context: known(seed.context),
                input: Limit::Unknown {
                    reason: "unverified_geometry",
                },
                output: known(seed.output),
                advertised: [None; 3],
            },
        );
    }
}

/// The default-model decision over one catalogue snapshot.
///
/// Pure — no cache and no IO — so the rule can be exercised without a gateway:
/// `config.default_model` only when the snapshot reports a matching chat entry
/// (bare id or `provider/id`), a materialized builtin's first model when
/// nothing is pinned, else the first chat-capable entry. An unknown configured
/// name has no default; no endpoint is invented for it.
fn pick_default(entries: &[ModelEntry], config: &LlmConfig) -> Option<ModelEntry> {
    if let Some(qualified) = &config.default_model {
        let (provider, id) = qualified
            .split_once('/')
            .map_or((None, qualified.as_str()), |(provider, id)| {
                (Some(provider), id)
            });
        if let Some(found) = entries
            .iter()
            .find(|entry| entry.id == id && provider.is_none_or(|name| entry.provider == name))
        {
            if ModelCatalog::is_chat_compatible(found) {
                return Some(found.clone());
            }
            return entries
                .iter()
                .find(|entry| ModelCatalog::is_chat_compatible(entry))
                .cloned();
        }
        return None;
    }
    // A materialized builtin exists only because the operator supplied a
    // credential for it, which is a stronger statement of intent than an
    // arbitrary catalogue entry: its first model wins when nothing is pinned.
    entries
        .iter()
        .find(|entry| ModelCatalog::is_chat_compatible(entry) && config.is_builtin(&entry.provider))
        .or_else(|| {
            entries
                .iter()
                .find(|entry| ModelCatalog::is_chat_compatible(entry))
        })
        .cloned()
}

/// The seed entries that stand in for an endpoint whose list is unreachable.
///
/// The provider label is the builtin's own id, the same string its listing
/// puts in `owned_by`, so the projection and the routing agree about who owns
/// these models.
fn seeded_entries(endpoint: &CatalogEndpoint) -> Vec<ModelEntry> {
    endpoint
        .seeds
        .iter()
        .map(|seed| seed_entry(endpoint, seed))
        .collect()
}

/// One seed rendered as a catalogue entry.
fn seed_entry(endpoint: &CatalogEndpoint, seed: &SeedModel) -> ModelEntry {
    ModelEntry {
        provider: endpoint
            .builtin
            .map_or_else(|| endpoint.name.clone(), |builtin| builtin.id.to_owned()),
        id: seed.id.to_owned(),
        name: None,
        model_type: None,
        context: Some(seed.context),
        input: None,
        output: Some(seed.output),
        input_modalities: Vec::new(),
        output_modalities: Vec::new(),
        temperature: Some(false),
        reasoning: !seed.reasoning.is_empty(),
        supported_reasoning_levels: seed
            .reasoning
            .iter()
            .map(|effort| ReasoningLevel {
                effort: (*effort).to_owned(),
            })
            .collect(),
    }
}

/// Overlay configured `[[providers.<name>.models]]` static overrides and
/// additions onto `discovered` entries, or fall back to static models / the
/// provider's `default` entry when nothing was discovered.
fn apply_acp_static_models(
    endpoint: &AcpCatalogEndpoint,
    mut discovered: Vec<ModelEntry>,
) -> Vec<ModelEntry> {
    if !discovered.is_empty() {
        for static_model in &endpoint.static_models {
            if let Some(existing) = discovered
                .iter_mut()
                .find(|entry| entry.id == static_model.id)
            {
                if let Some(name) = &static_model.name {
                    existing.name = Some(name.clone());
                }
                if !static_model.reasoning.is_empty() {
                    existing.reasoning = true;
                    existing.supported_reasoning_levels = static_model
                        .reasoning
                        .iter()
                        .map(|effort| ReasoningLevel {
                            effort: effort.clone(),
                        })
                        .collect();
                }
                if let Some(context) = static_model.context.filter(|context| *context > 0) {
                    existing.context = Some(context);
                }
            } else {
                discovered.push(acp_static_entry(&endpoint.name, static_model));
            }
        }
        discovered
    } else if !endpoint.static_models.is_empty() {
        endpoint
            .static_models
            .iter()
            .map(|model| acp_static_entry(&endpoint.name, model))
            .collect()
    } else {
        vec![acp_default_entry(&endpoint.name)]
    }
}

async fn poll_all<F: Future<Output = ()>>(mut futures: Vec<Pin<Box<F>>>) {
    use std::task::Poll;
    std::future::poll_fn(move |cx| {
        futures.retain_mut(|fut| fut.as_mut().poll(cx).is_pending());
        if futures.is_empty() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
}

async fn join2<A, B, FA, FB>(fut_a: FA, fut_b: FB) -> (A, B)
where
    FA: Future<Output = A>,
    FB: Future<Output = B>,
{
    use std::task::Poll;
    let mut fut_a = std::pin::pin!(fut_a);
    let mut fut_b = std::pin::pin!(fut_b);
    let mut out_a = None;
    let mut out_b = None;
    std::future::poll_fn(|cx| {
        if out_a.is_none()
            && let Poll::Ready(value) = fut_a.as_mut().poll(cx)
        {
            out_a = Some(value);
        }
        if out_b.is_none()
            && let Poll::Ready(value) = fut_b.as_mut().poll(cx)
        {
            out_b = Some(value);
        }
        match (out_a.take(), out_b.take()) {
            (Some(a), Some(b)) => Poll::Ready((a, b)),
            (a, b) => {
                out_a = a;
                out_b = b;
                Poll::Pending
            }
        }
    })
    .await
}

fn acp_static_entry(provider: &str, model: &AcpModelConfig) -> ModelEntry {
    ModelEntry {
        provider: provider.to_owned(),
        id: model.id.clone(),
        name: model.name.clone(),
        model_type: Some("chat".to_owned()),
        context: model.context.filter(|context| *context > 0),
        input: None,
        output: None,
        input_modalities: vec!["text".to_owned(), "image".to_owned()],
        output_modalities: vec!["text".to_owned()],
        temperature: Some(false),
        reasoning: !model.reasoning.is_empty(),
        supported_reasoning_levels: model
            .reasoning
            .iter()
            .map(|effort| ReasoningLevel {
                effort: effort.clone(),
            })
            .collect(),
    }
}

fn static_acp_context(endpoint: &AcpCatalogEndpoint, model_id: &str) -> Option<i64> {
    endpoint
        .static_models
        .iter()
        .find(|model| model.id == model_id)
        .and_then(|model| model.context)
        .filter(|context| *context > 0)
}

fn learned_acp_context(
    learned: &BTreeMap<(String, String), i64>,
    provider: &str,
    model_id: &str,
) -> Option<i64> {
    learned.iter().find_map(|((p, m), &context)| {
        (p == provider && m == model_id && context > 0).then_some(context)
    })
}

fn apply_acp_learned_context(
    learned: &BTreeMap<(String, String), i64>,
    static_endpoint: Option<&AcpCatalogEndpoint>,
    entries: &mut [ModelEntry],
) {
    if learned.is_empty() && static_endpoint.is_none() {
        return;
    }
    for entry in entries {
        if let Some(context) =
            static_endpoint.and_then(|endpoint| static_acp_context(endpoint, &entry.id))
        {
            entry.context = Some(context);
        } else if let Some(context) = learned_acp_context(learned, &entry.provider, &entry.id) {
            entry.context = Some(context);
        }
    }
}

fn merge_partial_acp_entries(
    mut existing: Vec<ModelEntry>,
    active_model: Option<&str>,
    discovered: Vec<ModelEntry>,
) -> Vec<ModelEntry> {
    for incoming in discovered {
        if let Some(current) = existing.iter_mut().find(|entry| entry.id == incoming.id) {
            if incoming.name.is_some() {
                current.name = incoming.name;
            }
            if incoming.model_type.is_some() {
                current.model_type = incoming.model_type;
            }
            if !incoming.input_modalities.is_empty() {
                current.input_modalities = incoming.input_modalities;
            }
            if !incoming.output_modalities.is_empty() {
                current.output_modalities = incoming.output_modalities;
            }
            if incoming.temperature.is_some() {
                current.temperature = incoming.temperature;
            }
            if current.context.is_none() && incoming.context.is_some_and(|context| context > 0) {
                current.context = incoming.context;
            }
            if active_model.is_some_and(|active| active == current.id) {
                current.reasoning = incoming.reasoning;
                current.supported_reasoning_levels = incoming.supported_reasoning_levels;
            }
        } else {
            existing.push(incoming);
        }
    }
    existing
}

fn acp_default_entry(provider: &str) -> ModelEntry {
    ModelEntry {
        provider: provider.to_owned(),
        id: "default".to_owned(),
        name: Some(format!("{provider} (default)")),
        model_type: Some("chat".to_owned()),
        context: None,
        input: None,
        output: None,
        input_modalities: vec!["text".to_owned(), "image".to_owned()],
        output_modalities: vec!["text".to_owned()],
        temperature: Some(false),
        reasoning: false,
        supported_reasoning_levels: Vec::new(),
    }
}

/// Fill an endpoint-reported entry from the build's seed for the same id.
///
/// The endpoint wins wherever it states something (a newer context window is
/// real); the seed only fills what the listing left out — which, for
/// DeepSeek's short rows, is the output cap and every reasoning level.
fn merge_seed(entry: &mut ModelEntry, seeds: &'static [SeedModel]) {
    let Some(seed) = seeds.iter().find(|seed| seed.id == entry.id) else {
        return;
    };
    entry.context = entry.context.or(Some(seed.context));
    entry.output = entry.output.or(Some(seed.output));
    entry.temperature.get_or_insert(false);
    if !seed.reasoning.is_empty() {
        entry.supported_reasoning_levels =
            merge_levels(&entry.supported_reasoning_levels, seed.reasoning);
        entry.reasoning = !entry.supported_reasoning_levels.is_empty();
    }
}

/// Merge the seed's levels into whatever the endpoint reported.
///
/// The endpoint states which levels it accepts (DeepSeek lists `low`, `high`,
/// `max`); the seed adds the levels only the harness can express — `off` is
/// the absence of thinking, which a listing never mentions. Ordered by a
/// canonical ladder so the picker stays stable when both sources contribute.
fn merge_levels(endpoint: &[ReasoningLevel], seed: &[&'static str]) -> Vec<ReasoningLevel> {
    let mut efforts: Vec<&str> = endpoint.iter().map(|level| level.effort.as_str()).collect();
    for effort in seed {
        if !efforts
            .iter()
            .any(|known| known.eq_ignore_ascii_case(effort))
        {
            efforts.push(effort);
        }
    }
    efforts.sort_by_key(|effort| level_rank(effort));
    efforts
        .into_iter()
        .map(|effort| ReasoningLevel {
            effort: effort.to_owned(),
        })
        .collect()
}

/// Rank a reasoning level on the canonical ladder; unknown levels sort last
/// and keep their relative order.
fn level_rank(effort: &str) -> u8 {
    match effort.to_ascii_lowercase().as_str() {
        "off" | "none" | "disabled" => 0,
        "minimal" => 1,
        "low" => 2,
        "medium" => 3,
        "high" => 4,
        "xhigh" => 5,
        "max" => 6,
        _ => u8::MAX,
    }
}

/// Decode one endpoint's model list, dropping rows this build cannot read.
///
/// A provider may report a field of its own, or change a type under a name we
/// decode; one unreadable row must not cost the rest of the list. Dropped rows
/// are counted and warned so a shape change still shows up in the log rather
/// than silently shrinking the catalogue.
fn parse_list(body: &str) -> Result<Vec<ModelRow>> {
    let value: serde_json::Value = serde_json::from_str(body).context("parse the model list")?;
    let rows = value
        .get("data")
        .and_then(serde_json::Value::as_array)
        .context("the model list has no `data` array")?;
    let mut decoded = Vec::with_capacity(rows.len());
    let mut unreadable = 0usize;
    for row in rows {
        match serde_json::from_value::<ModelRow>(row.clone()) {
            Ok(row) => decoded.push(row),
            Err(_) => unreadable += 1,
        }
    }
    if unreadable > 0 {
        tracing::warn!(
            unreadable,
            decoded = decoded.len(),
            "skipped model rows this build cannot read"
        );
    }
    Ok(decoded)
}

/// One entry of the endpoint's model list. Every field but `id` is optional: a
/// gateway that reports less must not make the list unusable.
#[derive(Deserialize)]
struct ModelRow {
    id: String,
    #[serde(default, rename = "type")]
    model_type: Option<String>,
    #[serde(default)]
    tool_call: serde_json::Value,
    #[serde(default)]
    owned_by: Option<String>,
    /// Some endpoints report all three; others report one.
    #[serde(default)]
    context_length: Option<i64>,
    #[serde(default)]
    context_window: Option<i64>,
    #[serde(default)]
    max_input_tokens: Option<i64>,
    /// Output cap, as DeepSeek's listing reports it.
    #[serde(default)]
    max_output_tokens: Option<i64>,
    #[serde(default)]
    name: Option<String>,
    /// Modalities the listing advertises; DeepSeek reports `["text","image"]`
    /// for its multimodal models and omits the fields entirely for the rest.
    #[serde(default)]
    input_modalities: Vec<String>,
    #[serde(default)]
    output_modalities: Vec<String>,
    /// DeepSeek states effort levels in one object; other endpoints may state
    /// them in `supported_reasoning_levels`. Both are read.
    #[serde(default)]
    effort: Option<ModelEffort>,
    #[serde(default)]
    temperature: Option<bool>,
    /// Reasoning metadata, present only on rows whose upstream members
    /// advertise effort levels (the `supported_reasoning_levels` row field).
    #[serde(default)]
    reasoning: bool,
    #[serde(default)]
    supported_reasoning_levels: Vec<ReasoningLevel>,
}

/// DeepSeek's effort block on a model row: the levels the model accepts.
///
/// `default_level` is ignored rather than parsed: upstream `Model.Info` has no
/// field for it, so the catalogue would have nowhere to publish it.
#[derive(Deserialize)]
struct ModelEffort {
    #[serde(default)]
    supported_levels: Vec<String>,
}

impl ModelRow {
    fn into_entry(self, fallback_provider: &str) -> ModelEntry {
        let mut supported_reasoning_levels = self.supported_reasoning_levels;
        if let Some(effort) = self.effort {
            for level in effort.supported_levels {
                let known = supported_reasoning_levels
                    .iter()
                    .any(|existing| existing.effort.eq_ignore_ascii_case(&level));
                if !known {
                    supported_reasoning_levels.push(ReasoningLevel { effort: level });
                }
            }
        }
        ModelEntry {
            provider: self
                .owned_by
                .unwrap_or_else(|| fallback_provider.to_owned()),
            name: self.name,
            model_type: match self.model_type.as_deref() {
                Some("model") if self.tool_call.as_bool() == Some(true) => Some("chat".to_owned()),
                _ => self.model_type,
            },
            context: self
                .context_length
                .or(self.context_window)
                .or(self.max_input_tokens),
            input: self.max_input_tokens,
            output: self.max_output_tokens,
            input_modalities: self.input_modalities,
            output_modalities: self.output_modalities,
            temperature: self.temperature,
            id: self.id,
            reasoning: self.reasoning || !supported_reasoning_levels.is_empty(),
            supported_reasoning_levels,
        }
    }
}
