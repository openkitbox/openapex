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
//! A baseline is valid only while the synthetic row that carried it is still
//! visible in the request window. A compaction checkpoint or an advanced mctx
//! floor hides that row, so the next request automatically re-delivers the full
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
/// Maximum body bytes one `<context_update>` block aims to carry. A single
/// line longer than this is kept whole in its own block: updates are split at
/// line boundaries, never truncated mid-line.
const BLOCK_BODY_BYTES: usize = 8 * 1024;

/// The durable delivery baseline for one session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Baseline {
    /// The full snapshot the delivered updates add up to.
    snapshot: String,
    /// Marker carried by the synthetic row(s) of the last commit.
    marker: String,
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
/// append-only update. A missing baseline, or one whose marker is no longer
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
    let visible = baseline
        .as_ref()
        .is_some_and(|baseline| marker_visible(rows, &baseline.marker));
    let plan = plan_update(baseline.filter(|_| visible), Some(current))?;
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
            description: Some("Context update".to_owned()),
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

/// Pure decision half of [`preview`]: `baseline` is `Some` only when its marker
/// is still visible, and `current` is `None` when no snapshot is available.
/// No I/O so the diff and reset rules test without a database.
fn plan_update(baseline: Option<Baseline>, current: Option<&str>) -> Option<PurePlan> {
    let current = current?;
    let Some(baseline) = baseline else {
        if current.is_empty() {
            return None;
        }
        let lines: Vec<String> = current.lines().map(str::to_owned).collect();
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
    format!("<context_update>\n{}\n</context_update>", lines.join("\n"))
}

/// Whether `marker` rides a visible context-update row. Rows before the latest
/// completed compaction are outside the request window, and rows before the
/// caller's floor were never loaded, so a hidden marker returns false and the
/// next preview resets to a full snapshot.
fn marker_visible(rows: &[Message], marker: &str) -> bool {
    let start = compaction_boundary(rows.iter());
    rows.iter().skip(start).any(|message| match message {
        Message::Synthetic {
            metadata: Some(metadata),
            ..
        } => {
            metadata.get("source").and_then(Value::as_str) == Some(SOURCE_CONTEXT_UPDATE)
                && metadata.get("marker").and_then(Value::as_str) == Some(marker)
        }
        _ => false,
    })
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
    let conn = db.acquire().await?;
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
            let conn = db.acquire().await?;
            conn.execute("DELETE FROM kv WHERE key = ?1", [key])
                .await
                .context("remove context-update baseline")?;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ox_schema::message::{Compaction, CompactionCompleted, CompactionMessage, TimeCreated};

    fn baseline(snapshot: &str, marker: &str) -> Baseline {
        Baseline {
            snapshot: snapshot.to_owned(),
            marker: marker.to_owned(),
        }
    }

    fn context_row(marker: &str) -> Message {
        let mut metadata = Record::new();
        metadata.insert(
            "source".to_owned(),
            Value::String(SOURCE_CONTEXT_UPDATE.to_owned()),
        );
        metadata.insert("marker".to_owned(), Value::String(marker.to_owned()));
        Message::Synthetic {
            id: "msg_ctx".to_owned(),
            metadata: Some(metadata),
            time: TimeCreated { created: 1 },
            text: "<context_update>\n#1: rule\n</context_update>".to_owned(),
            description: None,
        }
    }

    fn completed_compaction() -> Message {
        Message::Compaction(CompactionMessage {
            id: "msg_cmp".to_owned(),
            metadata: None,
            time: TimeCreated { created: 2 },
            compaction: Compaction::Completed(Box::new(CompactionCompleted {
                reason: ox_schema::message::CompactionReason::Manual,
                model: None,
                provider_state: None,
                summary: "summary".to_owned(),
                recent: String::new(),
                provider_context: None,
                cost: None,
                tokens: None,
            })),
        })
    }

    fn trailing_row(id: &str) -> Message {
        let mut metadata = Record::new();
        metadata.insert("source".to_owned(), Value::String("other".to_owned()));
        Message::Synthetic {
            id: id.to_owned(),
            metadata: Some(metadata),
            time: TimeCreated { created: 3 },
            text: "hello".to_owned(),
            description: None,
        }
    }

    #[test]
    fn unchanged_snapshot_appends_nothing() {
        let current = "<project-memory>\n#1: rule\n</project-memory>";
        assert_eq!(
            plan_update(Some(baseline(current, "m1")), Some(current)),
            None,
            "an unchanged snapshot must not add a duplicate message"
        );
    }

    #[test]
    fn unavailable_snapshot_keeps_baseline_without_clearing() {
        let current = "<project-memory>\n#1: rule\n</project-memory>";
        assert_eq!(
            plan_update(Some(baseline(current, "m1")), None),
            None,
            "an unavailable snapshot must not emit removals that clear the baseline"
        );
    }

    #[test]
    fn empty_snapshot_after_successful_pass_clears_baseline() {
        let old = "<project-memory>\n#1: rule\n</project-memory>";
        let plan = plan_update(Some(baseline(old, "m1")), Some(""))
            .expect("a genuinely empty snapshot clears the delivered memory");
        assert!(!plan.full, "clearing an existing baseline is a delta");
        assert!(
            plan.text.contains("- #1: rule"),
            "clearing removes the previously delivered memory line: {}",
            plan.text
        );
        assert_eq!(
            plan.snapshot, "",
            "baseline tracks the successful empty snapshot"
        );
        assert_eq!(
            plan_update(None, Some("")),
            None,
            "an empty first snapshot delivers nothing"
        );
    }

    #[test]
    fn changed_memory_delivers_one_bounded_update_with_only_changed_lines() {
        let old = "<project-memory>\n#1: keep\n#2: old\n</project-memory>";
        let new = "<project-memory>\n#1: keep\n#2: new\n</project-memory>";
        let plan =
            plan_update(Some(baseline(old, "m1")), Some(new)).expect("change produces an update");
        assert!(!plan.full, "an existing visible baseline delivers a delta");
        assert!(plan.text.starts_with("<context_update>\n"));
        assert!(plan.text.ends_with("\n</context_update>"));
        assert!(plan.text.contains("- #2: old"), "removed line is present");
        assert!(plan.text.contains("+ #2: new"), "added line is present");
        assert!(
            !plan.text.contains("#1: keep"),
            "unchanged lines are omitted: {}",
            plan.text
        );
        assert_eq!(
            plan.snapshot, new,
            "baseline tracks the full current snapshot"
        );
    }

    #[test]
    fn missing_or_hidden_baseline_delivers_full_snapshot() {
        let current = "<project-memory>\n#1: rule\n</project-memory>";
        let plan = plan_update(None, Some(current)).expect("first delivery is full");
        assert!(plan.full, "missing baseline resets to full snapshot");
        assert!(plan.text.contains("#1: rule"));

        let rows = vec![
            context_row("m1"),
            completed_compaction(),
            trailing_row("msg_u"),
        ];
        assert!(
            !marker_visible(&rows, "m1"),
            "a marker before the completed checkpoint is hidden"
        );
        let plan = plan_update(None, Some(current)).expect("hidden marker resets to full snapshot");
        assert!(
            plan.full,
            "hidden baseline resets to the complete current snapshot"
        );
        assert!(plan.text.contains("<context_update>"));
    }

    #[test]
    fn visible_marker_keeps_delta_delivery() {
        let rows = vec![context_row("m1"), trailing_row("msg_u")];
        assert!(
            marker_visible(&rows, "m1"),
            "a marker above the checkpoint is still visible"
        );
        assert!(
            !marker_visible(&rows, "other"),
            "a different marker does not match"
        );
    }

    #[test]
    fn long_update_splits_on_lines_without_truncating() {
        let mut old = String::new();
        let mut new = String::new();
        for index in 0..400 {
            old.push_str(&format!("#{index}: old value {index}\n"));
            new.push_str(&format!("#{index}: new value {index}\n"));
        }
        new.push_str(&format!("#tail: {}\n", "x".repeat(BLOCK_BODY_BYTES + 100)));
        let plan = plan_update(Some(baseline(&old, "m1")), Some(&new)).expect("update");
        let blocks: Vec<&str> = plan
            .text
            .split("<context_update>")
            .filter(|part| !part.is_empty())
            .collect();
        assert!(
            blocks.len() > 1,
            "long update is split into multiple blocks"
        );
        assert!(
            plan.text
                .contains(&format!("#tail: {}", "x".repeat(BLOCK_BODY_BYTES + 100))),
            "an overlong line stays complete in its own block"
        );
        assert_eq!(
            plan.text.matches("<context_update>").count(),
            plan.text.matches("</context_update>").count(),
            "every block is closed"
        );
    }
}
