//! The cut primitives: where the rendered head stops covering history, and the
//! bounded digest a cut checkpoint carries.
//!
//! ox folds history two ways: the mctx head (compartments + the budgeted decay
//! render) and the legacy background checkpoint fold, which summarizes the
//! whole unfolded history into one growing summary. The cut makes the
//! checkpoint defer to the head: it may only cut as far as the head already
//! covers. This module owns the two facts that decision needs.
//!
//! - [`covered_through`] is the `materialized_floor` the transform pass froze
//!   into `mc_frozen_state`, the frozen floor below which the head has
//!   materialized history. Quiet-cut coverage may extend past it by deriving
//!   from the latest compartment coverage (the max of floor and compartment
//!   coverage), while the checkpoint digest renderer reads compartment rows
//!   directly in `runner/compaction.rs`.
//! - [`digest`] is the human-readable, budget-bounded summary a cut checkpoint
//!   row carries. The request never re-sends it once the head covers the range;
//!   it exists so the conversation view can show what was cut.

use anyhow::Context as _;
use anyhow::Result;
use ox_db::Db;

use crate::mctx::compartments::Compartment;
use crate::mctx::compartments::Tiers;

/// The highest message ordinal the rendered head has materialized, or `None`
/// when the session has no durable head or its payload carries no floor.
///
/// Read from `mc_frozen_state.state.materialized_floor`, which
/// [`crate::mctx::pass`] freezes alongside the head bytes. A missing row, an
/// unparsable payload and an absent/`null` field all answer `None`: callers
/// treat that as "the head covers nothing", which is the safe direction (the
/// checkpoint then cuts nothing rather than cutting ahead of the head).
pub(crate) async fn covered_through(db: &Db, session_id: &str) -> Result<Option<i64>> {
    let context = || format!("read mc_frozen_state coverage for session {session_id}");
    let conn = db.acquire().await.with_context(context)?;
    let mut stmt = conn
        .prepare("SELECT state FROM mc_frozen_state WHERE session_id = ?1")
        .await
        .with_context(context)?;
    let row = ox_db::optional(&mut stmt, [session_id])
        .await
        .with_context(context)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let json: String = row.get(0).with_context(context)?;
    let Ok(state) = serde_json::from_str::<serde_json::Value>(&json) else {
        tracing::warn!(
            session = %session_id,
            "malformed mc_frozen_state payload; treating head coverage as unknown"
        );
        return Ok(None);
    };
    Ok(state
        .get("materialized_floor")
        .and_then(serde_json::Value::as_i64))
}

/// The densest populated paraphrase tier of one compartment: `p4` (most
/// compressed) first, falling back to the denser tiers. Empty tiers are
/// skipped, so a title-only compartment yields `None`.
fn anchor_text(tiers: &Tiers) -> Option<&str> {
    [
        tiers.p4.as_deref(),
        tiers.p3.as_deref(),
        tiers.p2.as_deref(),
        tiers.p1.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|text| !text.is_empty())
}

/// The line a digest with no qualifying compartment carries, bounded to the
/// budget: the full sentence, else the bare range, else nothing. A budget too
/// small for even the range says nothing rather than overrunning it.
fn fallback_line(covered: i64, limit_tokens: usize, count: &dyn Fn(&str) -> usize) -> String {
    let full = format!("History through {covered} is carried by session memory.\n");
    if count(&full) <= limit_tokens {
        return full;
    }
    let short = format!("History through {covered}.\n");
    if count(&short) <= limit_tokens {
        return short;
    }
    String::new()
}

/// The bounded, human-readable summary of everything the head covers.
///
/// Only compartments whose coverage ends at or before `covered` are included,
/// newest coverage first, so a budget too small for everything keeps the most
/// recent history. "Newest" is a property of coverage, never of insertion:
/// [`crate::mctx::compartments::load`] orders by `created_at, id` and one
/// historian batch shares a `created_at`, so a batch's rows tie-break on an
/// opaque id and load order alone can interleave their coverage. The admitted
/// rows are therefore sorted by [`Compartment::end_ordinal`] here (a borrowed
/// view; the caller's slice is untouched) and walked backwards. The surviving
/// lines are then emitted oldest first, because the digest is read as a
/// chronology. A compartment contributes its heading and, when it fits, its
/// densest paraphrase tier; a line that does not fit their combination falls
/// back to the heading alone, and the walk stops at the first line that fits in
/// neither form.
///
/// `count` is the caller's token estimator (the session-calibrated one), so the
/// digest is bounded in the same unit the request budget is measured in. Each
/// line is measured once and the counts are summed — a `bytes / 4` estimator
/// rounds every piece up, so the sum never understates the concatenated lines.
/// When nothing qualifies, [`fallback_line`] states that session memory carries
/// the range.
#[must_use]
pub(crate) fn digest(
    compartments: &[Compartment],
    covered: i64,
    limit_tokens: usize,
    count: &dyn Fn(&str) -> usize,
) -> String {
    // Malformed coverage skips the row, as it always has; an admitted row keeps
    // its ordinal paired with the borrowed view, so the walk below never parses
    // it twice and cannot see an ordinal the filter did not admit. The sort is
    // stable, so rows that tie keep load order and the backwards walk visits the
    // later-inserted one first.
    let mut admitted: Vec<(i64, &Compartment)> = compartments
        .iter()
        .filter_map(|compartment| compartment.end_ordinal().map(|end| (end, compartment)))
        .filter(|(end, _)| *end <= covered)
        .collect();
    admitted.sort_by_key(|(end, _)| *end);
    // Each piece carries its own line ending, so the pieces ARE the output and
    // `used` is their summed count: no buffer is re-counted on each step.
    let mut kept: Vec<String> = Vec::new();
    let mut used: usize = 0;
    for (end, compartment) in admitted.iter().rev() {
        let base = format!(
            "- [{}-{}] {}",
            compartment.tiers.start_message, end, compartment.tiers.title
        );
        let mut line = None;
        if let Some(anchor) = anchor_text(&compartment.tiers) {
            let with_anchor = format!("{base}: {anchor}\n");
            let cost = count(&with_anchor);
            if used + cost <= limit_tokens {
                used += cost;
                line = Some(with_anchor);
            }
        }
        let piece = if let Some(piece) = line {
            piece
        } else {
            let heading = format!("{base}\n");
            let cost = count(&heading);
            if used + cost > limit_tokens {
                break;
            }
            used += cost;
            heading
        };
        kept.push(piece);
    }
    if kept.is_empty() {
        return fallback_line(covered, limit_tokens, count);
    }
    kept.reverse();
    kept.concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compartment(ordinal: i64, title: &str, anchor: &str) -> Compartment {
        Compartment {
            id: format!("cmp_{ordinal}"),
            session_id: "ses_test".to_owned(),
            coverage_end: ordinal.to_string(),
            importance: 50.0,
            tiers: Tiers {
                title: title.to_owned(),
                start_message: ordinal - 1,
                end_message: ordinal,
                start_date: None,
                end_date: None,
                p1: Some(format!("p1 body for {ordinal}")),
                p2: None,
                p3: None,
                p4: Some(anchor.to_owned()),
            },
            created_at: ordinal,
        }
    }

    #[test]
    fn digest_is_bounded() {
        let count = |text: &str| text.len().div_ceil(4);
        let compartments: Vec<Compartment> = (1..=1_000)
            .map(|index| compartment(index * 2, &format!("Heading {index}"), "anchor body text"))
            .collect();
        let limit_tokens = 24;

        let summary = digest(&compartments, 2_000, limit_tokens, &count);
        assert!(
            !summary.is_empty(),
            "a covered range must render at least one line"
        );
        assert!(
            count(&summary) <= limit_tokens,
            "digest of {} tokens exceeds the {limit_tokens}-token budget: {summary}",
            count(&summary)
        );
        assert!(
            summary.ends_with("Heading 1000: anchor body text\n"),
            "the digest reads chronologically, so the newest kept line comes last: {summary}"
        );
        assert!(
            !summary.contains("[1-2] Heading 1:"),
            "the oldest compartments fall off the budget first: {summary}"
        );

        // One historian batch shares a `created_at`, so its load order ties on
        // an opaque id: the digest must order by coverage, not by insertion.
        let mut batch: Vec<Compartment> = (1..=3)
            .map(|index| compartment(index * 2, &format!("Batch {index}"), "batch anchor"))
            .collect();
        for entry in &mut batch {
            entry.created_at = 7;
        }
        batch.reverse();
        assert_eq!(
            digest(&batch, 6, 64, &count),
            "- [1-2] Batch 1: batch anchor\n\
             - [3-4] Batch 2: batch anchor\n\
             - [5-6] Batch 3: batch anchor\n",
            "a shared created_at must not leak insertion order into the digest"
        );

        let fallback = digest(&compartments, 0, limit_tokens, &count);
        assert_eq!(
            fallback, "History through 0 is carried by session memory.\n",
            "nothing is covered, so the fallback line states where the head stands"
        );
        assert_eq!(
            digest(&compartments, 0, 5, &count),
            "History through 0.\n",
            "a budget too small for the full sentence keeps the bare range"
        );
        assert_eq!(
            digest(&compartments, 0, 0, &count),
            "",
            "a budget too small for even the bare range yields nothing"
        );
    }

    #[tokio::test]
    async fn covered_through_absent_is_none() {
        let db = Db::open_in_memory().await.expect("memory db");
        let covered = covered_through(&db, "ses_absent")
            .await
            .expect("absent frozen state is not an error");
        assert_eq!(
            covered, None,
            "a session with no mc_frozen_state row covers nothing"
        );
    }
}
