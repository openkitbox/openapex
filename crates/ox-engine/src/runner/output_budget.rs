//! The wire's view-only tool-output budget.
//!
//! Live tool outputs enter the outbound request verbatim; one unbounded output
//! (a webfetch, an MCP tool) can blow the context window on its own. This
//! bounds only the *view*: the stored `Message` keeps the full text, so the
//! model can still reach any byte through history / `ctx_search` — the budget
//! trades nothing but this request's bytes (head + marker + tail).
//!
//! Normal requests keep rendered bytes stable across steps for KV prompt-cache
//! reuse. The aggregate total budget below activates either proactively when
//! live input reaches [`RELIEF_WATERMARK_PCT`] and a sweep can reclaim at least
//! [`RELIEF_MIN_RECLAIM_BYTES`], or after a pre-output overflow. Once active,
//! the persisted projection snapshot replays byte-identically on subsequent
//! requests until another watermark sweep monotonically folds newly accumulated
//! outputs or a compaction boundary resets the window. The full text stays in
//! `session_message`; the summary stage tiers old outputs separately in
//! `fold_input`.
//!
//! The cut itself is [`ox_core::text::bound_head_tail`]; what lives here is the
//! tool-output rule: the budget numbers, the proactive watermark policy, and
//! the marker the model reads.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use anyhow::Context as _;
use ox_context::budget::Budget;
use ox_core::text;
use ox_db::Db;
use ox_llm::chat_completions::wire::{ChatMessage, UserContent};
use ox_schema::id::now_millis;
use ox_schema::support::tool_view_relief_key;
use serde::{Deserialize, Serialize};

#[cfg(test)]
mod tests;

/// Task-1 data: p99 = 21.5 KiB, only 0.49% of prod outputs exceed 32 KiB.
pub(crate) const TOOL_OUTPUT_CAP_BYTES: usize = 32 * 1024;
/// Four single-output caps: enough for several full results, but a tool loop
/// cannot fill the window with outputs alone. A constant, not a config knob:
/// the budget is a wire invariant, the same for every session.
pub(crate) const TOOL_OUTPUT_TOTAL_BUDGET_BYTES: usize = 128 * 1024;
/// Effective-window usage percentage at which admission checks whether an
/// aggregate tool-output sweep can reclaim enough space ahead of the 80% fold
/// threshold. A wire invariant, not a config knob.
pub(crate) const RELIEF_WATERMARK_PCT: u64 = 60;
/// Minimum reclaimed bytes required before a proactive sweep mutates the live
/// request and writes a new snapshot, avoiding cache busts for minor savings.
pub(crate) const RELIEF_MIN_RECLAIM_BYTES: usize = 32 * 1024;
const HEAD_BYTES: usize = 16 * 1024;

/// Replacement for an old completed result once the aggregate budget is spent.
/// The full text stays in the durable row: `ctx_search source=transcript`
/// reaches it. The `{"output": ...}` envelope keeps the result shape the
/// model already sees, so no dialect has to learn a new content form.
pub(crate) const AGGREGATE_MARKER: &str = concat!(
    r#"{"output":"[older tool output elided by aggregate budget; "#,
    "full output stored in session history, ctx_search source=transcript]\"}"
);

/// Summary of one committed proactive Relief sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SweepOutcome {
    pub elided_count: usize,
    pub reclaimed_bytes: usize,
}

/// Whether live input has reached the proactive Relief watermark for a known
/// effective window. Fails closed (`false`) when the window is unknown.
#[must_use]
pub(crate) fn should_sweep(budget: &Budget, reported: Option<i64>, estimated: u64) -> bool {
    let Some(window) = budget.window() else {
        return false;
    };
    let threshold = (u64::from(window) * RELIEF_WATERMARK_PCT).div_ceil(100);
    let observed = reported.unwrap_or_default().max(0);
    let input = observed.max(i64::try_from(estimated).unwrap_or(i64::MAX)) as u64;
    input >= threshold
}

/// Persisted Relief projection. A `None` entry is a frozen "kept verbatim"
/// decision; `Some(text)` is the exact elided view committed the first time the
/// output entered Relief. Keys locate one output by call id plus content digest
/// (tools) or content digest plus occurrence ordinal (shell notices), so the
/// durable rows stay the single source of truth for the original text.
#[derive(Debug, Default, Serialize, Deserialize)]
struct ReliefState {
    /// `None` while an activated session has not captured its first request
    /// yet; `Some` is the frozen projection snapshot.
    entries: Option<BTreeMap<String, Option<String>>>,
}

/// Pure plan returned by [`plan_proactive_sweep`] before persistence and
/// in-place mutation.
struct SweepPlan {
    state: ReliefState,
    patches: Vec<(usize, String)>,
    outcome: SweepOutcome,
}

#[derive(Debug)]
struct Candidate {
    index: usize,
    key: String,
}

#[must_use]
pub(crate) fn bound_tool_output(text: &str) -> Cow<'_, str> {
    // Under the cap the bytes go out verbatim and nothing is allocated; over
    // it, the head of the output (what the tool started saying) and the tail
    // (how it ended) survive, with the marker's counts telling the model
    // exactly what is missing and where the full text lives.
    text::bound_head_tail(text, TOOL_OUTPUT_CAP_BYTES, HEAD_BYTES, |kept| {
        format!(
            "[output truncated: {} bytes total; showing first {} and last {} bytes; full output stored in session history, ctx_search source=transcript]",
            text.len(),
            kept.head.len(),
            kept.tail.len(),
        )
    })
}

const RELIEF_UNKNOWN: u8 = 0;
const RELIEF_INACTIVE: u8 = 1;
const RELIEF_ACTIVE: u8 = 2;

/// Per-session cache of whether the durable Relief activation row exists.
///
/// The DB stays authoritative: a fresh handle starts unknown and reads the row
/// once on first use, so a restart or an evicted session recovers the persisted
/// state. A read only transitions out of the unknown state with a
/// compare-exchange, so it cannot overwrite a concurrent [`Self::activate`].
#[derive(Debug)]
pub(crate) struct ReliefActive {
    state: Arc<AtomicU8>,
}

impl ReliefActive {
    pub(crate) fn new() -> Self {
        Self {
            state: Arc::new(AtomicU8::new(RELIEF_UNKNOWN)),
        }
    }

    /// Whether this session has an active persisted Relief view.
    pub(crate) async fn is_active(&self, db: &Db, session_id: &str) -> anyhow::Result<bool> {
        match self.state.load(Ordering::Acquire) {
            RELIEF_ACTIVE => return Ok(true),
            RELIEF_INACTIVE => return Ok(false),
            _ => {}
        }
        let observed = if Self::read_active(db, session_id).await? {
            RELIEF_ACTIVE
        } else {
            RELIEF_INACTIVE
        };
        let _ = self.state.compare_exchange(
            RELIEF_UNKNOWN,
            observed,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        Ok(self.state.load(Ordering::Acquire) == RELIEF_ACTIVE)
    }

    /// Record in memory that a durable Relief row has been persisted for this
    /// session. Callers must persist to `kv` before calling this.
    pub(crate) fn mark_active(&self) {
        self.state.store(RELIEF_ACTIVE, Ordering::Release);
    }

    /// Mark a session's Relief view active before its first overflowing retry.
    /// Idempotent: an already active projection is never reset here.
    pub(crate) async fn activate(&self, db: &Db, session_id: &str) -> anyhow::Result<()> {
        Self::write_active(db, session_id).await?;
        self.mark_active();
        Ok(())
    }

    async fn read_active(db: &Db, session_id: &str) -> anyhow::Result<bool> {
        let key = tool_view_relief_key(session_id);
        let conn = db
            .acquire()
            .await
            .context("acquire db for relief activation check")?;
        let mut stmt = conn
            .prepare("SELECT 1 FROM kv WHERE key = ?1 LIMIT 1")
            .await
            .context("prepare relief activation check")?;
        let mut rows = stmt
            .query([key.as_str()])
            .await
            .context("query relief activation")?;
        Ok(rows
            .next()
            .await
            .context("read relief activation row")?
            .is_some())
    }

    async fn write_active(db: &Db, session_id: &str) -> anyhow::Result<()> {
        let key = tool_view_relief_key(session_id);
        let value = serde_json::to_string(&ReliefState::default())?;
        let now = now_millis();
        let conn = db
            .acquire_write()
            .await
            .context("acquire db for relief activation")?;
        conn.execute(
            "INSERT OR IGNORE INTO kv (key, value, time_created, time_updated) VALUES (?1, ?2, ?3, ?3)",
            (key.as_str(), value.as_str(), now),
        )
        .await
        .context("persist relief activation")?;
        Ok(())
    }
}

/// Attempt one monotonic proactive Relief sweep on `messages`.
///
/// Persists the updated snapshot to `kv` and flips `relief` active before
/// mutating `messages` in place, so a storage failure never leaves in-memory
/// state ahead of durable state. Returns `Ok(None)` when savings fall below
/// [`RELIEF_MIN_RECLAIM_BYTES`] or nothing is elided.
pub(crate) async fn try_proactive_sweep(
    db: &Db,
    session_id: &str,
    relief: &ReliefActive,
    messages: &mut [ChatMessage],
) -> anyhow::Result<Option<SweepOutcome>> {
    let persisted = load_relief(db, session_id).await?;
    let Some(plan) = plan_proactive_sweep(persisted, messages) else {
        return Ok(None);
    };
    save_relief(db, session_id, &plan.state).await?;
    relief.mark_active();
    for (index, text) in plan.patches {
        set_elided(&mut messages[index], &text);
    }
    Ok(Some(plan.outcome))
}

/// Apply the persisted Relief projection for a live request. A session that
/// has no projection yet captures the current request as its initial snapshot;
/// otherwise existing entries are reused byte-identically, new outputs freeze
/// their decision once, and a snapshot whose old entries are no longer visible
/// is rebuilt at this cache-reset boundary.
pub(crate) async fn apply_relief_commit(
    db: &Db,
    session_id: &str,
    messages: &mut [ChatMessage],
) -> anyhow::Result<()> {
    let persisted = load_relief(db, session_id).await?;
    let (state, changed) = derive_relief_projection(persisted, messages);
    if changed {
        save_relief(db, session_id, &state).await?;
    }
    Ok(())
}

/// Apply the same persisted-state derivation read-only for a prefixed
/// compaction summary so its leading bytes match the live request without
/// writing Relief state.
pub(crate) async fn apply_relief_preview(
    db: &Db,
    session_id: &str,
    messages: &mut [ChatMessage],
) -> anyhow::Result<()> {
    let Some(persisted) = load_relief(db, session_id).await? else {
        return Ok(());
    };
    let _ = derive_relief_projection(Some(persisted), messages);
    Ok(())
}

async fn load_relief(db: &Db, session_id: &str) -> anyhow::Result<Option<ReliefState>> {
    let key = tool_view_relief_key(session_id);
    let conn = db
        .acquire()
        .await
        .context("acquire db for relief projection")?;
    let mut stmt = conn
        .prepare("SELECT value FROM kv WHERE key = ?1")
        .await
        .context("load relief projection")?;
    let mut rows = stmt
        .query([key.as_str()])
        .await
        .context("query relief projection")?;
    let Some(row) = rows.next().await.context("read relief projection row")? else {
        return Ok(None);
    };
    let raw: String = row.get(0).context("decode relief projection column")?;
    let state = serde_json::from_str(&raw).context("decode relief projection")?;
    Ok(Some(state))
}

async fn save_relief(db: &Db, session_id: &str, state: &ReliefState) -> anyhow::Result<()> {
    let key = tool_view_relief_key(session_id);
    let encoded = serde_json::to_string(state)?;
    let now = now_millis();
    let conn = db
        .acquire_write()
        .await
        .context("acquire db for relief projection write")?;
    conn.execute(
        "INSERT INTO kv (key, value, time_created, time_updated) VALUES (?1, ?2, ?3, ?3)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, time_updated = ?3",
        (key.as_str(), encoded.as_str(), now),
    )
    .await
    .context("persist relief projection")?;
    Ok(())
}

/// Pure planning pass for a proactive Relief sweep without cloning messages.
///
/// Monotonically preserves all existing `Some(marker)` entries from `persisted`
/// so previously elided outputs never resurrect, then re-evaluates all
/// currently verbatim completed tool outputs and background shell notices
/// backward against [`TOOL_OUTPUT_TOTAL_BUDGET_BYTES`], always keeping the
/// newest item of each class verbatim. Returns `None` when nothing is elided
/// or reclaimed bytes fall below [`RELIEF_MIN_RECLAIM_BYTES`].
fn plan_proactive_sweep(
    persisted: Option<ReliefState>,
    messages: &[ChatMessage],
) -> Option<SweepPlan> {
    let mut next_entries: BTreeMap<String, Option<String>> = persisted
        .and_then(|state| state.entries)
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, value)| value.is_some())
        .collect();
    let candidates = candidates(messages, Some(&next_entries));
    let mut patches: Vec<(usize, String)> = Vec::new();
    let mut elided_count = 0_usize;
    let mut reclaimed_bytes = 0_usize;

    let mut counted = 0_usize;
    let mut newest = true;
    for (index, message) in messages.iter().enumerate().rev() {
        let ChatMessage::Tool { content, .. } = message else {
            continue;
        };
        if !is_tool_result_envelope(content) || content == AGGREGATE_MARKER {
            continue;
        }
        let is_newest = newest;
        newest = false;
        counted += content.len();
        let Some(candidate) = candidate_at(&candidates, index) else {
            continue;
        };
        if is_newest || counted <= TOOL_OUTPUT_TOTAL_BUDGET_BYTES {
            next_entries.insert(candidate.key.clone(), None);
            continue;
        }
        let elided = AGGREGATE_MARKER.to_owned();
        reclaimed_bytes += content.len().saturating_sub(elided.len());
        elided_count += 1;
        patches.push((index, elided.clone()));
        next_entries.insert(candidate.key.clone(), Some(elided));
    }

    let mut counted = 0_usize;
    let mut newest = true;
    for (index, message) in messages.iter().enumerate().rev() {
        let ChatMessage::User {
            content: UserContent::Text(text),
        } = message
        else {
            continue;
        };
        if !text.starts_with("<shell id=") || text.contains(AGGREGATE_MARKER) {
            continue;
        }
        let is_newest = newest;
        newest = false;
        counted += text.len();
        let Some(candidate) = candidate_at(&candidates, index) else {
            continue;
        };
        if is_newest || counted <= TOOL_OUTPUT_TOTAL_BUDGET_BYTES {
            next_entries.insert(candidate.key.clone(), None);
            continue;
        }
        let header = text
            .split_once('\n')
            .map_or(text.as_str(), |(line, _)| line);
        let elided = format!("{header}\n{AGGREGATE_MARKER}");
        reclaimed_bytes += text.len().saturating_sub(elided.len());
        elided_count += 1;
        patches.push((index, elided.clone()));
        next_entries.insert(candidate.key.clone(), Some(elided));
    }

    if elided_count == 0 || reclaimed_bytes < RELIEF_MIN_RECLAIM_BYTES {
        return None;
    }

    Some(SweepPlan {
        state: ReliefState {
            entries: Some(next_entries),
        },
        patches,
        outcome: SweepOutcome {
            elided_count,
            reclaimed_bytes,
        },
    })
}

/// Derive one Relief transition from the persisted state and the request
/// messages. Live commit and compaction preview both call this, so an
/// uninitialized or stale snapshot projects to the same bytes on both paths.
fn derive_relief_projection(
    persisted: Option<ReliefState>,
    messages: &mut [ChatMessage],
) -> (ReliefState, bool) {
    let mut state = persisted.unwrap_or_default();
    let changed = project(&mut state, messages);
    (state, changed)
}

/// Pure projection transition: mutate `messages` to the frozen Relief view and
/// update `state`. Returns whether the persisted state changed.
fn project(state: &mut ReliefState, messages: &mut [ChatMessage]) -> bool {
    let candidates = candidates(messages, None);
    let reset = match state.entries.as_ref() {
        None => true,
        Some(entries) => entries
            .keys()
            .any(|key| !candidates.iter().any(|candidate| &candidate.key == key)),
    };
    if reset {
        state.entries = Some(BTreeMap::new());
    }
    let Some(entries) = state.entries.as_mut() else {
        return reset;
    };
    if !reset {
        for candidate in &candidates {
            let Some(Some(text)) = entries.get(&candidate.key) else {
                continue;
            };
            set_elided(&mut messages[candidate.index], text);
        }
    }
    let mut changed = reset;
    changed |= project_tool_outputs(messages, &candidates, entries);
    changed |= project_shell_notices(messages, &candidates, entries);
    changed
}

/// Apply the backward tool-output budget to decisions that are not frozen in
/// `entries`. Pairing placeholders are skipped entirely: they are synthesized
/// after live projection and must not count toward the budget or shift which
/// real result is newest.
fn project_tool_outputs(
    messages: &mut [ChatMessage],
    candidates: &[Candidate],
    entries: &mut BTreeMap<String, Option<String>>,
) -> bool {
    let mut changed = false;
    let mut counted = 0_usize;
    let mut newest = true;
    for (index, message) in messages.iter_mut().enumerate().rev() {
        let ChatMessage::Tool { content, .. } = message else {
            continue;
        };
        if !is_tool_result_envelope(content) {
            continue;
        }
        let is_newest = newest;
        newest = false;
        counted += content.len();
        let Some(candidate) = candidate_at(candidates, index) else {
            continue;
        };
        if entries.contains_key(&candidate.key) {
            continue;
        }
        if is_newest
            || counted <= TOOL_OUTPUT_TOTAL_BUDGET_BYTES
            || content == AGGREGATE_MARKER
            || !is_completed_output(content)
        {
            entries.insert(candidate.key.clone(), None);
            changed = true;
            continue;
        }
        let elided = AGGREGATE_MARKER.to_owned();
        *content = elided.clone();
        entries.insert(candidate.key.clone(), Some(elided));
        changed = true;
    }
    changed
}

/// Apply the backward background-shell budget to decisions not frozen in
/// `entries`.
fn project_shell_notices(
    messages: &mut [ChatMessage],
    candidates: &[Candidate],
    entries: &mut BTreeMap<String, Option<String>>,
) -> bool {
    let mut changed = false;
    let mut counted = 0_usize;
    let mut newest = true;
    for (index, message) in messages.iter_mut().enumerate().rev() {
        let ChatMessage::User {
            content: UserContent::Text(text),
        } = message
        else {
            continue;
        };
        if !text.starts_with("<shell id=") {
            continue;
        }
        let is_newest = newest;
        newest = false;
        counted += text.len();
        let Some(candidate) = candidate_at(candidates, index) else {
            continue;
        };
        if entries.contains_key(&candidate.key) {
            continue;
        }
        if is_newest || counted <= TOOL_OUTPUT_TOTAL_BUDGET_BYTES || text.contains(AGGREGATE_MARKER)
        {
            entries.insert(candidate.key.clone(), None);
            changed = true;
            continue;
        }
        let header = text
            .split_once('\n')
            .map_or(text.as_str(), |(line, _)| line);
        let elided = format!("{header}\n{AGGREGATE_MARKER}");
        *text = elided.clone();
        entries.insert(candidate.key.clone(), Some(elided));
        changed = true;
    }
    changed
}

/// Filter the current request's completed tool outputs and shell notices,
/// located by call id plus content digest or content digest plus occurrence.
/// When `preserved` is supplied (during a subsequent proactive sweep whose
/// earlier elided shell notices already carry [`AGGREGATE_MARKER`]), shell
/// ordinals skip keys already frozen in `preserved` so identical notices keep
/// their original raw-history ordinals.
fn candidates(
    messages: &[ChatMessage],
    preserved: Option<&BTreeMap<String, Option<String>>>,
) -> Vec<Candidate> {
    let mut shell_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut out = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        match message {
            ChatMessage::Tool {
                tool_call_id,
                content,
            } if is_completed_output(content) && content != AGGREGATE_MARKER => {
                out.push(Candidate {
                    index,
                    key: format!("tool:{tool_call_id}:{}", digest_text(content)),
                });
            }
            ChatMessage::User {
                content: UserContent::Text(text),
            } if text.starts_with("<shell id=") && !text.contains(AGGREGATE_MARKER) => {
                let digest = digest_text(text);
                let ordinal = shell_counts.entry(digest.clone()).or_insert(0);
                let key = loop {
                    let candidate_key = format!("shell:{digest}:{ordinal}");
                    *ordinal += 1;
                    if preserved.is_none_or(|map| !map.contains_key(&candidate_key)) {
                        break candidate_key;
                    }
                };
                out.push(Candidate { index, key });
            }
            _ => {}
        }
    }
    out
}

fn candidate_at(candidates: &[Candidate], index: usize) -> Option<&Candidate> {
    candidates
        .binary_search_by_key(&index, |candidate| candidate.index)
        .ok()
        .map(|at| &candidates[at])
}

fn set_elided(message: &mut ChatMessage, text: &str) {
    match message {
        ChatMessage::Tool { content, .. } => set_if_changed(content, text),
        ChatMessage::User {
            content: UserContent::Text(current),
        } => set_if_changed(current, text),
        _ => {}
    }
}

fn set_if_changed(slot: &mut String, text: &str) {
    if slot != text {
        *slot = text.to_owned();
    }
}

fn digest_text(text: &str) -> String {
    use sha2::Digest as _;
    super::instructions::digest_hex(&sha2::Sha256::digest(text.as_bytes()))
}

/// Durable tool results are the `{"output": ...}` or `{"error": ...}` envelope
/// written by `step::context::tool_result_message`; the pairing pass inserts
/// plain-text placeholders for unanswered calls, which are not durable results.
fn is_tool_result_envelope(content: &str) -> bool {
    content.starts_with(r#"{"output":""#) || content.starts_with(r#"{"error":"#)
}

/// Completed results are exactly the `{"output": ...}` envelope written by
/// `step::context::tool_result_message`; errors and never-settled calls use
/// the `{"error": ...}` envelope and must pass through untouched.
fn is_completed_output(content: &str) -> bool {
    content.starts_with(r#"{"output":""#) && content.ends_with("\"}")
}
