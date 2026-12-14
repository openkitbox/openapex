//! Settled token usage for one attempt, and the process-wide prompt-cache
//! ledger the diagnostics read.
//!
//! The provider's own numbers are the only truth about what a prompt cost
//! (`prompt_tokens`) and how much of it its prefix cache served
//! (`cached_tokens`). Both land in [`TokenUsage`] and are accumulated per
//! session in a [`CacheLedger`], so a diagnostic log line can report the cache
//! hit ratio without any request byte depending on it.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use ox_llm::chat_completions::wire::{ChatRequest, Usage};
use ox_schema::support::{TokenCache, TokenUsage};

use crate::mctx::cache::{BUST_REASON_COUNT, CacheBustReason, bust_reason_index};
use crate::runner::wire_prefix::{WireDrift, WireFingerprint, WireLayout};

use super::super::drain::DrainCtx;

/// The prompt split the provider reported: `(cache read, uncached input)`,
/// where cache reads and writes are excluded from the input half. The uncached
/// half is what it had to prefill. The token shape and the
/// session ledger both derive from this one place, so a reported prompt is
/// accounted identically in the row and in the aggregate.
fn prompt_split(usage: &Usage) -> (i64, i64) {
    let cached = usage.cached_tokens.unwrap_or(0);
    let cache_write = usage.cache_write_tokens.unwrap_or(0);
    (
        cached as i64,
        usage
            .prompt_tokens
            .saturating_sub(cached)
            .saturating_sub(cache_write) as i64,
    )
}

/// How one session's prompts were served, accumulated over its settled
/// attempts.
///
/// Bust counters are recorded by the commit pass from `PassOutcome` (which now
/// carries both the hard/soft distinction and the reason), not from provider
/// usage: a cache miss does not imply a local bust and vice versa.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionCache {
    /// Prompt tokens the provider served from its prefix cache.
    pub read: i64,
    /// Input tokens the provider had to prefill (`prompt_tokens - cached`).
    pub uncached: i64,
    /// Bust passes committed for this session.
    pub busts: u64,
    /// Bust passes that rebuilt the whole baseline (`Action::Hard`).
    pub hard_busts: u64,
    /// Busts per reason, indexed by [`bust_reason_index`].
    pub bust_reasons: [u32; BUST_REASON_COUNT],
}

/// Which request path produced a wire fingerprint.
///
/// Hidden shapes get distinct kinds so a flat or background request never
/// overwrites or claims the live-prefix comparison slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum RequestKind {
    /// The live session step request.
    Live,
    /// The transient session generate request.
    Generate,
    /// A blocking same-model compaction summary claiming the live prefix.
    CompactionPrefixed,
    /// A flat compaction summary or hierarchical segment summarization.
    CompactionFlat,
    /// The background global consolidation over synthetic segments.
    CompactionGlobal,
    /// A historian fold continuing the live prefix.
    HistorianPrefixed,
    /// A historian fold rendered as its own flat prompt.
    HistorianFlat,
}

impl RequestKind {
    /// Stable path name for diagnostic logs.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Generate => "generate",
            Self::CompactionPrefixed => "compaction_prefixed",
            Self::CompactionFlat => "compaction_flat",
            Self::CompactionGlobal => "compaction_global",
            Self::HistorianPrefixed => "historian_prefixed",
            Self::HistorianFlat => "historian_flat",
        }
    }

    /// The previously recorded kind this request compares its prefix against.
    fn comparison_target(self) -> Option<Self> {
        match self {
            Self::Live | Self::CompactionPrefixed => Some(Self::Live),
            Self::Generate
            | Self::CompactionFlat
            | Self::CompactionGlobal
            | Self::HistorianPrefixed
            | Self::HistorianFlat => None,
        }
    }
}

/// One wire-prefix diagnostic observation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WireDiagnostic {
    /// The current request's fingerprints.
    pub(crate) fingerprint: WireFingerprint,
    /// Drift against the comparison target, when one was stored.
    pub(crate) drift: Option<WireDrift>,
}

/// Process-wide prompt-cache accounting, per session.
///
/// The sibling of [`crate::mctx::calibration`]'s store: held by the runner, one
/// entry per session, dropped with the rest of that session's process state
/// (`Inner::forget` in the runner). Only provider-reported numbers are folded
/// in — an attempt whose stream carried no usage reported an estimate, and an
/// estimate in this table would be indistinguishable from a cache miss the
/// provider never saw. Wire fingerprints are diagnostics only: one per hidden
/// request kind and session, cleared by [`CacheLedger::forget`].
#[derive(Debug, Default)]
pub(crate) struct CacheLedger {
    sessions: Mutex<HashMap<String, SessionCache>>,
    wire: Mutex<HashMap<String, HashMap<RequestKind, WireFingerprint>>>,
}

impl CacheLedger {
    /// Fold one settled attempt's reported split into its session.
    pub(crate) fn record_attempt(&self, session: &str, read: i64, uncached: i64) {
        let mut sessions = lock(&self.sessions);
        let entry = sessions.entry(session.to_owned()).or_default();
        entry.read = entry.read.saturating_add(read);
        entry.uncached = entry.uncached.saturating_add(uncached);
    }

    /// Record one committed bust. Previews never call this; `attempt_tokens`
    /// remains the only writer of the provider-reported token counters.
    pub(crate) fn record_bust(&self, session: &str, reason: CacheBustReason, hard: bool) {
        let mut sessions = lock(&self.sessions);
        let entry = sessions.entry(session.to_owned()).or_default();
        entry.busts = entry.busts.saturating_add(1);
        if hard {
            entry.hard_busts = entry.hard_busts.saturating_add(1);
        }
        let index = bust_reason_index(reason);
        entry.bust_reasons[index] = entry.bust_reasons[index].saturating_add(1);
    }

    /// Every session `keep` accepts, sorted by session id so a periodic log
    /// line stays stable while unrelated sessions come and go.
    pub(crate) fn snapshot(&self, keep: impl Fn(&str) -> bool) -> Vec<(String, SessionCache)> {
        let mut rows: Vec<(String, SessionCache)> = lock(&self.sessions)
            .iter()
            .filter(|(session, _)| keep(session))
            .map(|(session, cache)| (session.clone(), *cache))
            .collect();
        rows.sort_by(|left, right| left.0.cmp(&right.0));
        rows
    }

    /// Hash `request`, compare it with the last stored fingerprint of the
    /// comparison target (live for live and blocking prefixed compaction
    /// requests), and store it for `kind`. Hashing happens outside the ledger
    /// lock; the lock only looks up the previous fingerprint and stores the
    /// current one.
    pub(crate) fn observe_wire(
        &self,
        session: &str,
        kind: RequestKind,
        request: &ChatRequest,
        layout: &WireLayout,
    ) -> WireDiagnostic {
        let previous = kind.comparison_target().and_then(|target| {
            let wire = lock(&self.wire);
            wire.get(session)
                .and_then(|entries| entries.get(&target))
                .copied()
        });
        let fingerprint = WireFingerprint::of(request, layout);
        let drift =
            previous.map(|previous| WireDrift::compare(&previous, &fingerprint, request, layout));
        let mut wire = lock(&self.wire);
        wire.entry(session.to_owned())
            .or_default()
            .insert(kind, fingerprint);
        WireDiagnostic { fingerprint, drift }
    }

    /// Drop a session's entry along with the rest of its runner state.
    pub(crate) fn forget(&self, session: &str) {
        lock(&self.sessions).remove(session);
        lock(&self.wire).remove(session);
    }
}

/// Log one wire-prefix observation: unchanged paths at debug, unexpected drift
/// at warn with the drifting layer names. The volatile tail change is a field,
/// not old-prefix drift.
pub(crate) fn log_wire_diagnostic(session: &str, kind: RequestKind, diagnostic: &WireDiagnostic) {
    let fingerprint = &diagnostic.fingerprint;
    let drift = diagnostic.drift.as_ref();
    let tail_changed = drift.is_some_and(|drift| drift.tail_changed);
    let live_prefix_match = drift.map(WireDrift::live_prefix_match);
    if let Some(drift) = drift.filter(|drift| !drift.live_prefix_match()) {
        let labels = drift.labels();
        tracing::warn!(
            session = %session,
            kind = kind.as_str(),
            prefix_hash = fingerprint.prefix,
            prefix_len = fingerprint.prefix_len,
            tools_hash = fingerprint.tools,
            system_hash = fingerprint.system_static,
            instructions_hash = fingerprint.instructions,
            m0_hash = fingerprint.m0,
            m1_hash = fingerprint.m1,
            body_hash = fingerprint.body,
            body_len = fingerprint.body_len,
            tail_hash = fingerprint.tail,
            tail_changed,
            live_prefix_match = false,
            drift = %labels,
            "wire prefix drift"
        );
    } else {
        tracing::debug!(
            session = %session,
            kind = kind.as_str(),
            prefix_hash = fingerprint.prefix,
            prefix_len = fingerprint.prefix_len,
            tools_hash = fingerprint.tools,
            system_hash = fingerprint.system_static,
            instructions_hash = fingerprint.instructions,
            m0_hash = fingerprint.m0,
            m1_hash = fingerprint.m1,
            body_hash = fingerprint.body,
            body_len = fingerprint.body_len,
            tail_hash = fingerprint.tail,
            tail_changed,
            live_prefix_match = ?live_prefix_match,
            drift = "none",
            "wire prefix diagnostic"
        );
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Record one settled attempt in the session ledger. `usage` is the provider's
/// report; `None` means the stream carried none, which is an estimate and
/// therefore records nothing.
fn record_attempt(ledger: &CacheLedger, session: &str, usage: Option<Usage>) {
    let Some(usage) = usage else {
        return;
    };
    let (read, uncached) = prompt_split(&usage);
    ledger.record_attempt(session, read, uncached);
}

/// Upstream token shape (`SessionUsage.tokens`): input excludes cached
/// prompt tokens, cache write is not reported by the Chat Completions dialect.
/// A stream that never carried usage stores `estimate()` as `input` and
/// zeros elsewhere; the estimate is not evaluated when usage was reported.
fn tokens_for(usage: Option<Usage>, estimate: impl FnOnce() -> i64) -> TokenUsage {
    let Some(usage) = usage else {
        return TokenUsage {
            input: estimate(),
            output: 0,
            reasoning: 0,
            cache: TokenCache { read: 0, write: 0 },
            estimated: Some(true),
            reasoning_reported: Some(false),
        };
    };
    usage_to_tokens(usage)
}

/// Convert one provider usage report to the session's canonical token shape.
pub(crate) fn usage_to_tokens(usage: Usage) -> TokenUsage {
    let (read, input) = prompt_split(&usage);
    let (output, reasoning, reasoning_reported) = match (
        usage.reasoning_tokens_included(),
        usage.reasoning_tokens,
    ) {
        (Some(true), Some(reasoning)) if reasoning <= usage.completion_tokens => (
            (usage.completion_tokens - reasoning) as i64,
            reasoning as i64,
            Some(true),
        ),
        (Some(true), Some(_)) => {
            tracing::warn!(
                "endpoint reported reasoning tokens greater than completion tokens; ignoring reasoning"
            );
            (usage.completion_tokens as i64, 0, Some(false))
        }
        (_, Some(reasoning)) => (
            usage.completion_tokens as i64,
            reasoning as i64,
            Some(false),
        ),
        (_, None) => (usage.completion_tokens as i64, 0, Some(false)),
    };
    TokenUsage {
        input,
        output,
        reasoning,
        cache: TokenCache {
            read,
            write: usage.cache_write_tokens.unwrap_or(0) as i64,
        },
        estimated: None,
        reasoning_reported,
    }
}

/// Prompt-size estimate for a request body of `body_len` bytes.
fn estimate_prompt_tokens(body_len: usize, ratio: f64) -> i64 {
    let ratio = if ratio.is_finite() && ratio >= 0.0 {
        ratio
    } else {
        1.0
    };
    let raw = crate::mctx::tokens::heuristic_bytes(body_len) as f64 * ratio;
    raw.ceil() as i64
}

/// Settled token usage for one request. When the stream carried no usage the
/// prompt size is estimated from the request that was sent (its serialized
/// length is measured, not built); a serialization failure falls back to 0.
///
/// The estimate branch sets `estimated: Some(true)` so estimated rows can be
/// told from reported ones (`json_extract(data, '$.tokens.estimated')`); the
/// reported branch leaves it `None`.
pub(crate) fn tokens_for_request(
    ctx: &DrainCtx,
    provider_id: &str,
    model_id: &str,
    request: &ChatRequest,
    usage: Option<Usage>,
) -> TokenUsage {
    tokens_for(usage, || {
        tracing::debug!(
            session = %ctx.session_id,
            provider = %provider_id,
            model = %model_id,
            "provider stream carried no usage; estimating prompt tokens"
        );
        estimate_request_tokens(ctx, provider_id, model_id, request)
    })
}

/// Estimate input tokens using the exact request bytes and the session's
/// provider/model calibration ratio.
fn estimate_request_tokens(
    ctx: &DrainCtx,
    provider_id: &str,
    model_id: &str,
    request: &ChatRequest,
) -> i64 {
    let body_len = match ox_llm::chat_completions::wire::serialized_len(request) {
        Ok(len) => len,
        Err(error) => {
            tracing::warn!(session = %ctx.session_id, error = %error, "prompt estimate skipped");
            return 0;
        }
    };
    let ratio = crate::mctx::calibration::ratio_for(
        &ctx.calibrations,
        &ctx.session_id,
        provider_id,
        model_id,
    );
    estimate_prompt_tokens(body_len, ratio)
}

/// Settled token usage for one attempt. When the stream carried no usage the
/// prompt size is estimated from the request that was sent (its serialized
/// length is measured, not built); a serialization failure falls back to 0.
///
/// The same settled numbers feed the session's prompt-cache ledger: exactly one
/// accumulation per settled attempt, reported usage only.
pub(super) fn attempt_tokens(
    ctx: &DrainCtx,
    provider_id: &str,
    model_id: &str,
    request: &ChatRequest,
    usage: Option<Usage>,
) -> TokenUsage {
    record_attempt(&ctx.cache_ledger, &ctx.session_id, usage);
    tokens_for_request(ctx, provider_id, model_id, request, usage)
}

/// Settle a successful generate request using the same usage owner as a normal
/// attempt. Provider usage is recorded and calibrates once; estimated usage is
/// intentionally neither recorded nor used as a calibration sample.
pub(crate) fn generated_attempt_tokens(
    ctx: &DrainCtx,
    provider_id: &str,
    model_id: &str,
    request: &ChatRequest,
    usage: Option<Usage>,
) -> TokenUsage {
    let tokens = tokens_for_request(ctx, provider_id, model_id, request, usage);
    if let Some(reported) = usage {
        record_attempt(&ctx.cache_ledger, &ctx.session_id, Some(reported));
        observe_request_cost(ctx, provider_id, model_id, request, reported.prompt_tokens);
    }
    tokens
}

/// Fold the provider's own count for this request into the session's token
/// calibration ([`crate::mctx::calibration`]).
///
/// The local side is `bytes / 4` over the exact JSON the wire carried, so the
/// ratio absorbs everything a local counter cannot see: the chat template, the
/// tool framing, the vendor's own tokenizer and the cache accounting. The
/// request is post pairing-guard and post every message push, i.e. the bytes the
/// provider was billed for.
///
/// Best effort, and only while it can still move the ratio: the session asks
/// for at most [`crate::mctx::calibration`]'s freeze window of samples, so the
/// per-chunk usage events after that cost a map lookup and nothing else. A
/// serialization failure only skips the sample; the observation never fails or
/// blocks the step.
pub(super) fn observe_request_cost(
    ctx: &DrainCtx,
    provider_id: &str,
    model_id: &str,
    request: &ChatRequest,
    prompt_tokens: u64,
) {
    if !crate::mctx::calibration::wants_sample(
        &ctx.calibrations,
        &ctx.session_id,
        provider_id,
        model_id,
    ) {
        return;
    }
    // Only the body's size is needed, so it is measured rather than built: a
    // transcript-sized copy per sampled step buys nothing here.
    let Ok(body_len) = ox_llm::chat_completions::wire::serialized_len(request) else {
        return;
    };
    crate::mctx::calibration::observe(
        &ctx.calibrations,
        &ctx.session_id,
        provider_id,
        model_id,
        prompt_tokens,
        crate::mctx::tokens::heuristic_bytes(body_len),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    use ox_llm::chat_completions::wire::ChatMessage;

    fn live_request() -> (ChatRequest, WireLayout) {
        let request = ChatRequest::new(
            "model",
            vec![
                ChatMessage::system("system"),
                ChatMessage::user("body"),
                ChatMessage::user("tail"),
            ],
        );
        let layout = WireLayout::new(1, 0, Some(2), 3);
        (request, layout)
    }

    #[test]
    fn compaction_prefixed_compares_last_live_and_forget_clears_wire_entries() {
        let ledger = CacheLedger::default();
        let (live, live_layout) = live_request();
        let first = ledger.observe_wire("session", RequestKind::Live, &live, &live_layout);
        assert!(
            first.drift.is_none(),
            "the first live request has no previous live fingerprint"
        );

        let mut summary_messages = live.messages.clone();
        summary_messages.push(ChatMessage::user("summarize"));
        let summary = ChatRequest::new("model", summary_messages);
        let summary_layout = WireLayout::prefixed(summary.messages.len(), false, 0, true);
        let compaction = ledger.observe_wire(
            "session",
            RequestKind::CompactionPrefixed,
            &summary,
            &summary_layout,
        );
        let drift = compaction
            .drift
            .expect("prefixed compaction compares against the stored live fingerprint");
        assert!(
            drift.live_prefix_match(),
            "the summary starts with the live prefix: {:?}",
            drift.drift
        );

        ledger.observe_wire("session", RequestKind::Generate, &live, &live_layout);
        let entries = lock(&ledger.wire);
        assert_eq!(
            entries.get("session").map_or(0, HashMap::len),
            3,
            "live, compaction and generate fingerprints are stored per kind"
        );
        drop(entries);

        ledger.forget("session");
        assert!(
            !lock(&ledger.wire).contains_key("session"),
            "forget must drop every wire fingerprint for the session"
        );
        let after_forget = ledger.observe_wire("session", RequestKind::Live, &live, &live_layout);
        assert!(
            after_forget.drift.is_none(),
            "a forgotten live fingerprint cannot become a comparison target"
        );
    }
}
