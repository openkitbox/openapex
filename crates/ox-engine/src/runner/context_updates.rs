//! Append-only delivery of the memory context snapshot.
//!
//! The magic-context pass renders the current memory/profile/index/notes
//! snapshot. Re-sending that snapshot at the tail of every request moves the
//! provider prefix on every step and re-prefills the whole tail. This module
//! keeps the delivered baseline in the session's `kv` row and turns each changed
//! snapshot into a bounded `<context_update>` block appended to the transcript
//! through a durable `SessionSynthetic` row. The first delivery and every reset
//! carry the complete snapshot; later deliveries carry only changed lines.
//!
//! A baseline is valid only while its full delivery and subsequent deltas are
//! visible in the request window. If a checkpoint or an advanced mctx floor
//! hides any link, the next request automatically re-delivers the full
//! snapshot. The module owns the snapshot diff, the bounded block rendering, the
//! baseline store and the one-shot commit; request assembly only appends the
//! text `commit` returns.

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use ox_core::event_bus::EventBus;
use ox_db::{Db, optional};
use ox_schema::event::SessionEventData;
use ox_schema::id;
use ox_schema::message::Message;
use ox_schema::support::Record;

use super::step::compaction_boundary;

/// Metadata `source` of every synthetic context-update row.
const SOURCE_CONTEXT_UPDATE: &str = "context_update";
const DESCRIPTION: &str = "Context update";
const BLOCK_START: &str = "<context_update>\n";
const BLOCK_END: &str = "\n</context_update>";
/// Maximum body bytes one `<context_update>` block aims to carry. A single
/// line longer than this is kept whole in its own block: updates are split at
/// line boundaries, never truncated mid-line.
const BLOCK_BODY_BYTES: usize = 8 * 1024;

/// The durable delivery baseline for one session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Baseline {
    /// The full snapshot the delivered updates add up to.
    snapshot: String,
    /// Marker carried by the synthetic row of the last commit.
    marker: String,
    /// Number of rows since and including the last full delivery. Legacy
    /// baselines cannot prove the chain is intact; re-anchor them once.
    #[serde(default)]
    required_rows: usize,
}

/// A planned context update ready to commit and append.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ContextUpdatePlan {
    /// Complete message text: one or more `<context_update>` blocks.
    pub text: String,
    /// Snapshot the delivered baseline becomes after this update.
    snapshot: String,
    /// Whether this update carries the complete snapshot rather than a delta.
    pub full: bool,
    previous: Option<Baseline>,
}

/// Read the current snapshot against the delivered baseline and plan the next
/// append-only update. A missing baseline, or one whose chain is no longer
/// visible in `rows` (hidden by the mctx floor or a completed compaction), forces
/// a full snapshot delivery. An unavailable snapshot (`None`, when mctx is
/// disabled or the pass failed) produces no update and leaves the baseline
/// untouched; only a successful pass with an empty snapshot (`Some("")`) may
/// clear the baseline.
pub(crate) async fn preview(
    db: &Db,
    session_id: &str,
    current_snapshot: Option<&str>,
    rows: &[Message],
) -> Option<ContextUpdatePlan> {
    let current = current_snapshot?;
    let baseline = match load_baseline(db, session_id).await {
        Ok(baseline) => baseline,
        Err(error) => {
            tracing::warn!(session = %session_id, error = %error, "context-update baseline read failed; delivering full snapshot");
            None
        }
    };
    let mut markers = visible_markers(rows);
    let tip = markers.next();
    let intact = baseline.filter(|base| {
        base.required_rows > 0
            && tip == Some(base.marker.as_str())
            && markers.take(base.required_rows - 1).count() == base.required_rows - 1
    });
    let plan = plan_update(intact, current, tip.is_some())?;
    Some(ContextUpdatePlan {
        text: plan.text,
        snapshot: plan.snapshot,
        full: plan.full,
        previous: plan.previous,
    })
}

/// Commit one planned update: persist the new baseline and publish its
/// `SessionSynthetic` row. Returns the text to append to the current request
/// only when both the baseline write and the event publish succeeded. A publish
/// failure restores the previous baseline so the next request retries instead of
/// vanishing the update.
pub(crate) async fn commit(
    bus: &EventBus,
    db: &Db,
    session_id: &str,
    plan: ContextUpdatePlan,
) -> Option<String> {
    let ContextUpdatePlan {
        text,
        snapshot,
        full: _,
        previous,
    } = plan;
    let marker = id::id("ctx");
    let baseline = Baseline {
        snapshot,
        marker: marker.clone(),
        required_rows: previous
            .as_ref()
            .map_or(1, |base| base.required_rows.saturating_add(1)),
    };
    if let Err(error) = save_baseline(db, session_id, &baseline).await {
        tracing::warn!(session = %session_id, error = %error, "context-update baseline write failed; skipping append");
        return None;
    }
    let mut metadata = Record::new();
    metadata.insert(
        "source".to_owned(),
        Value::String(SOURCE_CONTEXT_UPDATE.to_owned()),
    );
    metadata.insert("marker".to_owned(), Value::String(marker));
    let published = bus
        .publish(SessionEventData::SessionSynthetic {
            session_id: session_id.to_owned(),
            text: text.clone(),
            description: Some(DESCRIPTION.to_owned()),
            metadata: Some(metadata),
        })
        .await;
    if let Err(error) = published {
        tracing::warn!(session = %session_id, error = %error, "context-update publish failed; rolling back baseline");
        if let Err(rollback) = restore_baseline(db, session_id, previous.as_ref()).await {
            tracing::warn!(session = %session_id, error = %rollback, "context-update baseline rollback failed; next request resets");
        }
        return None;
    }
    Some(text)
}

#[derive(Debug, PartialEq, Eq)]
struct PurePlan {
    text: String,
    snapshot: String,
    full: bool,
    previous: Option<Baseline>,
}

/// An orphaned update remains model-visible. Revoke it before restating the
/// snapshot, even if the new snapshot contains no lines at all.
fn plan_update(baseline: Option<Baseline>, current: &str, has_updates: bool) -> Option<PurePlan> {
    let Some(baseline) = baseline else {
        let mut lines = Vec::new();
        if has_updates {
            let reset = if current.is_empty() {
                "Discard all previous context updates. The current snapshot is empty."
            } else {
                "Discard all previous context updates. This is the complete current snapshot:"
            };
            lines.push(reset.to_owned());
        }
        lines.extend(current.lines().map(str::to_owned));
        let text = render_blocks(&lines);
        return (!text.is_empty()).then_some(PurePlan {
            text,
            snapshot: current.to_owned(),
            full: true,
            previous: None,
        });
    };
    if baseline.snapshot == current {
        return None;
    }
    let old: Vec<&str> = baseline.snapshot.lines().collect();
    let new: Vec<&str> = current.lines().collect();
    let diff = diff_lines(&old, &new);
    let lines: Vec<String> = diff
        .into_iter()
        .map(|change| match change {
            LineChange::Removed(line) => format!("- {line}"),
            LineChange::Added(line) => format!("+ {line}"),
        })
        .collect();
    let text = render_blocks(&lines);
    if text.is_empty() {
        return None;
    }
    Some(PurePlan {
        text,
        snapshot: current.to_owned(),
        full: false,
        previous: Some(baseline),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineChange<'a> {
    Removed(&'a str),
    Added(&'a str),
}

/// Minimal pure diff: unchanged lines are omitted; changed lines are delivered
/// as removals followed by additions. The common prefix/suffix are stripped
/// first and a bounded LCS handles the middle (falling back to remove-all then
/// add-all when a middle is too large for the table).
fn diff_lines<'a>(old: &[&'a str], new: &[&'a str]) -> Vec<LineChange<'a>> {
    let prefix = old
        .iter()
        .zip(new.iter())
        .take_while(|(old, new)| old == new)
        .count();
    let max_suffix = old.len().min(new.len()) - prefix;
    let suffix = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take(max_suffix)
        .take_while(|(old, new)| old == new)
        .count();
    let old_mid = &old[prefix..old.len() - suffix];
    let new_mid = &new[prefix..new.len() - suffix];
    let mut changes = Vec::new();
    let product = old_mid.len().saturating_mul(new_mid.len());
    if product > 1_000_000 {
        changes.extend(old_mid.iter().map(|line| LineChange::Removed(line)));
        changes.extend(new_mid.iter().map(|line| LineChange::Added(line)));
        return changes;
    }
    let rows = old_mid.len() + 1;
    let cols = new_mid.len() + 1;
    let mut lcs = vec![0u32; rows * cols];
    for old_index in 0..old_mid.len() {
        for new_index in 0..new_mid.len() {
            let at = (old_index + 1) * cols + new_index + 1;
            lcs[at] = if old_mid[old_index] == new_mid[new_index] {
                lcs[old_index * cols + new_index] + 1
            } else {
                lcs[old_index * cols + new_index + 1].max(lcs[(old_index + 1) * cols + new_index])
            };
        }
    }
    let mut old_index = old_mid.len();
    let mut new_index = new_mid.len();
    let mut reversed = Vec::new();
    while old_index > 0 || new_index > 0 {
        if old_index > 0 && new_index > 0 && old_mid[old_index - 1] == new_mid[new_index - 1] {
            old_index -= 1;
            new_index -= 1;
        } else if new_index > 0
            && (old_index == 0
                || lcs[(old_index) * cols + new_index - 1]
                    >= lcs[(old_index - 1) * cols + new_index])
        {
            new_index -= 1;
            reversed.push(LineChange::Added(new_mid[new_index]));
        } else {
            old_index -= 1;
            reversed.push(LineChange::Removed(old_mid[old_index]));
        }
    }
    reversed.reverse();
    changes.extend(reversed);
    changes
}

/// Wrap body lines into `<context_update>` blocks bounded by
/// [`BLOCK_BODY_BYTES`]. Blocks split only at line boundaries; a line longer
/// than the bound still rides a block by itself, complete.
fn render_blocks(lines: &[String]) -> String {
    let mut blocks: Vec<String> = Vec::new();
    let mut body: Vec<&str> = Vec::new();
    let mut body_bytes = 0usize;
    for line in lines {
        let candidate = body_bytes + line.len() + usize::from(!body.is_empty());
        if !body.is_empty() && candidate > BLOCK_BODY_BYTES {
            blocks.push(wrap_block(&body));
            body.clear();
            body_bytes = 0;
        }
        body_bytes += line.len() + usize::from(!body.is_empty());
        body.push(line.as_str());
    }
    if !body.is_empty() {
        blocks.push(wrap_block(&body));
    }
    blocks.join("\n\n")
}

fn wrap_block(lines: &[&str]) -> String {
    format!("{BLOCK_START}{}{BLOCK_END}", lines.join("\n"))
}

/// Clients can supply synthetic metadata too. Only treat a row as
/// regenerable when it matches the delivery shape written by `commit`.
fn delivery_marker<'a>(
    source: &str,
    marker: &'a str,
    description: &str,
    text: &str,
) -> Option<&'a str> {
    if source != SOURCE_CONTEXT_UPDATE || description != DESCRIPTION {
        return None;
    }
    // ox_schema::id encodes time and counter as 12 lowercase hex digits.
    let body = marker.strip_prefix("ctx_")?;
    let (time, suffix) = body.as_bytes().split_at_checked(12)?;
    let valid_id = body.len() == id::BODY_LENGTH
        && time.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && suffix.iter().all(u8::is_ascii_alphanumeric);
    let content = text.strip_prefix(BLOCK_START)?.strip_suffix(BLOCK_END)?;
    (valid_id && !content.is_empty()).then_some(marker)
}

pub(super) fn message_marker(message: &Message) -> Option<&str> {
    let Message::Synthetic {
        metadata: Some(metadata),
        description: Some(description),
        text,
        ..
    } = message
    else {
        return None;
    };
    delivery_marker(
        metadata.get("source")?.as_str()?,
        metadata.get("marker")?.as_str()?,
        description,
        text,
    )
}

pub(super) fn row_marker(row: &Value) -> Option<&str> {
    if row["type"] != "synthetic" {
        return None;
    }
    let metadata = &row["metadata"];
    delivery_marker(
        metadata["source"].as_str()?,
        metadata["marker"].as_str()?,
        row["description"].as_str()?,
        row["text"].as_str()?,
    )
}

/// Both the floor and the logical checkpoint trim a prefix. The last marker
/// must still be the tip, with at least the entire delivery chain behind it.
fn visible_markers(rows: &[Message]) -> impl Iterator<Item = &str> {
    let start = compaction_boundary(rows.iter());
    rows.iter().skip(start).rev().filter_map(message_marker)
}

#[test]
fn client_metadata_cannot_extend_the_delivery_chain_by_source_alone() -> Result<()> {
    let marker = id::id("ctx");
    let block = "<context_update>\nclient\n</context_update>";
    for (candidate, description, text) in [
        ("ctx_short", "Context update", block),
        ("ctx_zzzzzzzzzzzzabcdefghijklmn", "Context update", block),
        (&marker, "Client", block),
        (&marker, "Context update", "client"),
    ] {
        let row = serde_json::json!({
            "type":"synthetic", "id":"client", "time":{"created":1}, "text":text,
            "description":description, "metadata":{"source":"context_update", "marker":candidate}
        });
        assert_eq!(row_marker(&row), None, "{candidate}");
        let message = serde_json::from_value(row)?;
        assert_eq!(visible_markers(&[message]).next(), None, "{candidate}");
    }
    Ok(())
}

#[tokio::test]
async fn folded_base_resends_context_once_per_cut() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let bus = EventBus::new(db.clone());
    db.acquire().await?.execute(
        "INSERT INTO session_v2 (id, project_id, slug, directory, version, time_created, time_updated)
         VALUES ('s','p','s','/test','1',1,1)",
        (),
    ).await?;
    assert!(
        preview(&db, "s", Some(""), &[]).await.is_none(),
        "nothing to revoke on a fresh session"
    );
    let mut floor = -1;
    for (snapshot, full) in [
        ("A", true),
        ("A\nB", false),
        ("A\nB", true),
        ("A\nB\nC", false),
        ("", true),
        ("D", false),
        ("E", true),
    ] {
        let rows = super::step::load_history_after(&db, "s", floor).await?;
        if full && floor >= 0 {
            assert_eq!(
                rows.len(),
                1,
                "only the latest delta should survive the cut"
            );
        }
        assert!(
            preview(&db, "s", None, &rows).await.is_none(),
            "an unavailable pass must not clear the snapshot"
        );
        let plan = preview(&db, "s", Some(snapshot), &rows)
            .await
            .expect("deliver even when only the base was folded");
        assert_eq!(plan.full, full, "snapshot {snapshot}");
        if full && floor >= 0 {
            assert!(
                plan.text.contains("Discard all previous context updates"),
                "orphan not revoked: {}",
                plan.text
            );
            let body = if snapshot.is_empty() {
                "snapshot is empty."
            } else {
                snapshot
            };
            assert!(
                plan.text.ends_with(&format!("{body}\n</context_update>")),
                "incomplete replacement: {}",
                plan.text
            );
        } else if full {
            assert_eq!(
                plan.text,
                format!("<context_update>\n{snapshot}\n</context_update>")
            );
        }
        commit(&bus, &db, "s", plan).await.expect("publish update");
        let rows = super::step::load_history_after(&db, "s", floor).await?;
        assert!(
            preview(&db, "s", Some(snapshot), &rows).await.is_none(),
            "an intact chain must not be resent"
        );
        if !full {
            // Hide the full delivery but keep the delta appended during the fold.
            floor += i64::try_from(rows.len() - 1)?;
        }
    }
    Ok(())
}

fn baseline_key(session_id: &str) -> String {
    format!("context_update:{session_id}")
}

async fn load_baseline(db: &Db, session_id: &str) -> Result<Option<Baseline>> {
    let key = baseline_key(session_id);
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare("SELECT value FROM kv WHERE key = ?1")
        .await
        .context("load context-update baseline")?;
    let row = optional(&mut stmt, [key])
        .await
        .context("load context-update baseline")?;
    let Some(row) = row else {
        return Ok(None);
    };
    let value: String = row.get(0).context("load context-update baseline")?;
    serde_json::from_str(&value)
        .context("decode context-update baseline")
        .map(Some)
}

async fn save_baseline(db: &Db, session_id: &str, baseline: &Baseline) -> Result<()> {
    let key = baseline_key(session_id);
    let value = serde_json::to_string(baseline).context("encode context-update baseline")?;
    let now = id::now_millis();
    let conn = db.acquire_write().await?;
    conn.execute(
        "INSERT INTO kv (key, value, time_created, time_updated) VALUES (?1, ?2, ?3, ?3)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, time_updated = ?3",
        (key, value, now),
    )
    .await
    .context("save context-update baseline")?;
    Ok(())
}

async fn restore_baseline(db: &Db, session_id: &str, previous: Option<&Baseline>) -> Result<()> {
    match previous {
        Some(previous) => save_baseline(db, session_id, previous).await,
        None => {
            let key = baseline_key(session_id);
            let conn = db.acquire_write().await?;
            conn.execute("DELETE FROM kv WHERE key = ?1", [key])
                .await
                .context("remove context-update baseline")?;
            Ok(())
        }
    }
}
