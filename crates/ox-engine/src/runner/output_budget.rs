//! The wire's view-only tool-output budget.
//!
//! Live tool outputs enter the outbound request verbatim; one unbounded output
//! (a webfetch, an MCP tool) can blow the context window on its own. This
//! bounds only the *view*: the stored `Message` keeps the full text, so the
//! model can still reach any byte through history / `ctx_search` — the budget
//! trades nothing but this request's bytes (head + marker + tail).
//!
//! Normal requests use [`ToolView::Full`]: the single-output cut is byte-stable
//! across requests, and a rendered tool result is never rewritten by a later
//! request. The aggregate total budget below is enabled only in
//! [`ToolView::Relief`], after an overflow. The full text stays in
//! `session_message`; the summary stage tiers old outputs separately in
//! `fold_input`.
//!
//! The cut itself is [`ox_core::text::bound_head_tail`]; what lives here is the
//! tool-output rule: the budget numbers and the marker the model reads.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use anyhow::Context as _;
use ox_core::text;
use ox_db::Db;
use ox_llm::chat_completions::wire::{ChatMessage, UserContent};
use ox_schema::id::now_millis;
use serde::{Deserialize, Serialize};

/// Task-1 data: p99 = 21.5 KiB, only 0.49% of prod outputs exceed 32 KiB.
pub(crate) const TOOL_OUTPUT_CAP_BYTES: usize = 32 * 1024;
/// Four single-output caps: enough for several full results, but a tool loop
/// cannot fill the window with outputs alone. A constant, not a config knob:
/// the budget is a wire invariant, the same for every session.
pub(crate) const TOOL_OUTPUT_TOTAL_BUDGET_BYTES: usize = 128 * 1024;
const HEAD_BYTES: usize = 16 * 1024;

/// Replacement for an old completed result once the aggregate budget is spent.
/// The full text stays in the durable row: `ctx_search source=transcript`
/// reaches it. The `{"output": ...}` envelope keeps the result shape the
/// model already sees, so no dialect has to learn a new content form.
pub(crate) const AGGREGATE_MARKER: &str = concat!(
    r#"{"output":"[older tool output elided by aggregate budget; "#,
    "full output stored in session history, ctx_search source=transcript]\"}"
);

/// Which tool-result view an outbound request renders.
///
/// `Full` is the live default and keeps request bytes stable; `Relief` applies
/// the persisted projection snapshot created once an overflow has happened.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum ToolView {
    #[default]
    Full,
    Relief,
}

const RELIEF_KEY_PREFIX: &str = "tool_view_relief:";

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

    /// Whether this session has ever overflowed into Relief.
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

    /// Mark a session's Relief view active before its first overflowing retry.
    /// Idempotent: an already active projection is never reset here.
    pub(crate) async fn activate(&self, db: &Db, session_id: &str) -> anyhow::Result<()> {
        Self::write_active(db, session_id).await?;
        self.state.store(RELIEF_ACTIVE, Ordering::Release);
        Ok(())
    }

    async fn read_active(db: &Db, session_id: &str) -> anyhow::Result<bool> {
        let key = relief_key(session_id);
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
        let key = relief_key(session_id);
        let value = serde_json::to_string(&ReliefState::default())?;
        let now = now_millis();
        let conn = db
            .acquire()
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

/// Test-only fixture hook for cross-module tests that need a session marked
/// Relief-active without a live session handle.
#[cfg(test)]
pub(crate) async fn activate_relief(db: &Db, session_id: &str) -> anyhow::Result<()> {
    ReliefActive::new().activate(db, session_id).await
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

fn relief_key(session_id: &str) -> String {
    format!("{RELIEF_KEY_PREFIX}{session_id}")
}

async fn load_relief(db: &Db, session_id: &str) -> anyhow::Result<Option<ReliefState>> {
    let key = relief_key(session_id);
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
    let key = relief_key(session_id);
    let encoded = serde_json::to_string(state)?;
    let now = now_millis();
    let conn = db
        .acquire()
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
    let candidates = candidates(messages);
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
fn candidates(messages: &[ChatMessage]) -> Vec<Candidate> {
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
                let key = format!("shell:{digest}:{ordinal}");
                *ordinal += 1;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn tool_messages(ids: &[&str], bytes: usize) -> Vec<ChatMessage> {
        let text = "x".repeat(bytes);
        ids.iter()
            .map(|id| ChatMessage::Tool {
                tool_call_id: (*id).to_owned(),
                content: format!(r#"{{"output":"{text}"}}"#),
            })
            .collect()
    }

    #[tokio::test]
    async fn relief_projection_freezes_old_outputs_and_rebuilds_after_reset() {
        let db = Db::open_in_memory().await.expect("in-memory database");
        let session = "session-relief-freeze";
        activate_relief(&db, session)
            .await
            .expect("activate relief");

        let mut first = tool_messages(&["c1", "c2", "c3", "c4", "c5"], 32_000);
        apply_relief_commit(&db, session, &mut first)
            .await
            .expect("first relief commit");
        let first_bytes = serde_json::to_vec(&first).expect("serialize first view");
        assert!(
            matches!(&first[0], ChatMessage::Tool { content, .. } if content == AGGREGATE_MARKER),
            "fixture must elide the oldest output on activation"
        );

        let mut second = tool_messages(&["c1", "c2", "c3", "c4", "c5", "c6"], 32_000);
        apply_relief_commit(&db, session, &mut second)
            .await
            .expect("second relief commit");
        assert_eq!(
            serde_json::to_vec(&second[..first.len()]).expect("serialize kept prefix"),
            first_bytes,
            "old Relief outputs must stay byte-identical when a new output is appended"
        );
        assert!(
            matches!(&second[5], ChatMessage::Tool { content, .. } if content.contains("xxxx")),
            "the new output stays verbatim"
        );

        let mut after_reset = tool_messages(&["c2", "c3", "c4", "c5", "c6"], 32_000);
        apply_relief_commit(&db, session, &mut after_reset)
            .await
            .expect("reset relief commit");
        let state = load_relief(&db, session)
            .await
            .expect("load relief")
            .expect("relief state");
        assert_eq!(
            state.entries.as_ref().map(BTreeMap::len),
            Some(5),
            "a checkpoint/hard-reset view rebuilds entries for only visible outputs"
        );
    }

    #[tokio::test]
    async fn relief_preview_matches_commit_for_uninitialized_and_stale_state() {
        let db = Db::open_in_memory().await.expect("in-memory database");
        let session = "session-relief-preview";
        activate_relief(&db, session)
            .await
            .expect("activate relief");

        let mut preview = tool_messages(&["c1", "c2", "c3", "c4", "c5"], 32_000);
        apply_relief_preview(&db, session, &mut preview)
            .await
            .expect("uninitialized preview");
        let state = load_relief(&db, session)
            .await
            .expect("load relief")
            .expect("relief state");
        assert!(
            state.entries.is_none(),
            "preview must remain read-only for an uninitialized activation"
        );
        let mut live = tool_messages(&["c1", "c2", "c3", "c4", "c5"], 32_000);
        apply_relief_commit(&db, session, &mut live)
            .await
            .expect("uninitialized commit");
        assert_eq!(
            serde_json::to_vec(&preview).expect("serialize preview"),
            serde_json::to_vec(&live).expect("serialize live"),
            "preview and commit must produce the same uninitialized projection"
        );

        let mut stale_preview = tool_messages(&["c2", "c3", "c4", "c5", "c6"], 32_000);
        apply_relief_preview(&db, session, &mut stale_preview)
            .await
            .expect("stale preview");
        let mut stale_live = tool_messages(&["c2", "c3", "c4", "c5", "c6"], 32_000);
        apply_relief_commit(&db, session, &mut stale_live)
            .await
            .expect("stale commit");
        assert_eq!(
            serde_json::to_vec(&stale_preview).expect("serialize stale preview"),
            serde_json::to_vec(&stale_live).expect("serialize stale live"),
            "preview and commit must produce the same stale-state rebuild"
        );
    }

    #[tokio::test]
    async fn relief_state_reads_from_db_and_shares_activation() {
        let db = Db::open_in_memory().await.expect("in-memory database");
        let session = "session-relief-cache";
        let current = ReliefActive::new();
        assert!(
            !current
                .is_active(&db, session)
                .await
                .expect("initial relief check"),
            "a session without a persisted row must start inactive"
        );
        assert!(
            !ReliefActive::new()
                .is_active(&db, session)
                .await
                .expect("fresh handle relief check"),
            "a fresh handle must read the persisted inactive state"
        );

        current
            .activate(&db, session)
            .await
            .expect("activate relief");
        assert!(
            current
                .is_active(&db, session)
                .await
                .expect("current check"),
            "activation must mark the current handle active"
        );
        assert!(
            ReliefActive::new()
                .is_active(&db, session)
                .await
                .expect("new handle check"),
            "a new handle must recover the persisted active state from the DB"
        );
    }
}
