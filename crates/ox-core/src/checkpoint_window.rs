//! The rows a quiet checkpoint stands in for, and a fingerprint of them.
//!
//! A background fold reads a stretch of `session_message` and then spends
//! seconds to minutes summarizing it. By the time it publishes, the session has
//! almost always moved on: assistant rows, idle rows and tool rows all land
//! while the fold runs. Guarding the publish on the session's whole
//! `event_sequence` watermark therefore discarded nearly every fold that was
//! worth doing.
//!
//! The checkpoint already accounts for rows that land mid-fold: the engine
//! re-reads the tail immediately before publishing and carries it verbatim in
//! the fold's `recent` string, refusing to publish when it does not fit. So the
//! invariant the guard needs is both narrower and exact — *the rows this
//! checkpoint stands in for are still the rows it read, and nothing has landed
//! past them*. [`CheckpointWindow`] names those rows and fingerprints them; its
//! end is the last row the fold read, and the guard refuses a publish when any
//! row exists beyond it. That bound is not decoration: a row landing between
//! the tail read and the commit would be in neither the summary nor `recent`,
//! and later requests render from the checkpoint row onward, so the row would
//! vanish from the conversation without a trace.
//!
//! A fold reads twice — the interval it summarizes, then the tail it carries
//! verbatim — so a window holds up to two intervals, and each interval's digest
//! is taken by the very query that read its rows. Fingerprinting afterwards
//! would certify whatever the rows say *then*: a row rewritten in place while
//! the summary streamed (`close_assistant_in_place` does exactly that) would
//! publish a summary of text that no longer exists, and every later incremental
//! fold would build on it.

use anyhow::Context as _;
use ox_db::Db;
use ox_db::WriteTx;
use ox_schema::message::Message;
use sha2::Digest as _;
use sha2::Sha256;

/// The `session_message` rows a quiet checkpoint stands in for.
///
/// Intervals are adjacent and in read order, and the last one ends the window:
/// no row may exist past that end.
pub struct CheckpointWindow {
    /// The interval read first. A window always holds at least one, so this is
    /// a plain field rather than a collection whose emptiness [`Self::range`]
    /// would have to invent an answer for.
    first: Segment,
    /// The intervals read after it — the template path's verbatim tail.
    rest: Vec<Segment>,
}

/// One stretch of `session_message` seq — `(from_exclusive, to_inclusive]` —
/// with a digest of exactly the rows its read returned.
struct Segment {
    from_exclusive: i64,
    to_inclusive: i64,
    digest: [u8; 32],
}

impl CheckpointWindow {
    /// The interval this checkpoint covers: exclusive at the start, inclusive
    /// at the end, the end being the last row the fold read.
    #[must_use]
    pub fn range(&self) -> (i64, i64) {
        (self.first.from_exclusive, self.end())
    }

    /// Read `(from_exclusive, to_inclusive]` and fingerprint exactly the rows
    /// returned, in one query: the summary is built from these rows, so its
    /// digest must describe them and not whatever the table holds afterwards.
    ///
    /// Rows come back in ascending seq order, decoded the way the engine's
    /// request tail decodes them: the `data` JSON with its `id`/`type` columns
    /// merged back in.
    pub async fn read(
        db: &Db,
        session_id: &str,
        from_exclusive: i64,
        to_inclusive: i64,
    ) -> anyhow::Result<(Self, Vec<(i64, serde_json::Value)>)> {
        let conn = db.acquire().await?;
        let mut stmt = conn
            .prepare(SCAN)
            .await
            .context("prepare checkpoint window read")?;
        let mut rows = stmt
            .query((session_id, from_exclusive, to_inclusive))
            .await
            .context("read checkpoint window")?;
        let mut hasher = Sha256::new();
        let mut summarized = Vec::new();
        while let Some(row) = rows.next().await.context("read checkpoint window")? {
            let scanned = Scanned::read(&row)?;
            hash_row(&mut hasher, &scanned);
            summarized.push(scanned.into_message()?);
        }
        Ok((
            Self {
                first: Segment {
                    from_exclusive,
                    to_inclusive,
                    digest: finish(hasher),
                },
                rest: Vec::new(),
            },
            summarized,
        ))
    }

    /// Read every row past `from_exclusive` — the tail `recent` carries
    /// verbatim — and fingerprint exactly the rows returned, in one query.
    ///
    /// The window ends at the last row read, or at `from_exclusive` when the
    /// tail is empty: the read itself proves that nothing exists past that, and
    /// a row landing afterwards must be refused rather than silently covered.
    pub async fn read_to_end(
        db: &Db,
        session_id: &str,
        from_exclusive: i64,
    ) -> anyhow::Result<(Self, Vec<(i64, serde_json::Value)>)> {
        let (window, rows) = Self::read(db, session_id, from_exclusive, i64::MAX).await?;
        // The digest covers every row the read returned, which is exactly the
        // rows up to the last of them: narrowing the end keeps the two in step
        // while making the bound the row that was actually read.
        let to_inclusive = rows.last().map_or(from_exclusive, |(seq, _)| *seq);
        let first = Segment {
            to_inclusive,
            ..window.first
        };
        Ok((
            Self {
                first,
                rest: Vec::new(),
            },
            rows,
        ))
    }

    /// Extend `self` with the interval `next` read right after it: the summary
    /// input followed by the tail carried verbatim.
    #[must_use]
    pub fn followed_by(self, next: Self) -> Self {
        let mut rest = self.rest;
        rest.push(next.first);
        rest.extend(next.rest);
        Self {
            first: self.first,
            rest,
        }
    }

    /// The last row the window covers — the bound the guard enforces.
    fn end(&self) -> i64 {
        self.rest
            .last()
            .map_or(self.first.to_inclusive, |segment| segment.to_inclusive)
    }

    /// Whether the window still holds and nothing has landed past it.
    ///
    /// Runs inside the publishing transaction, so the check and the append see
    /// one snapshot. It refuses three ways, all silent-by-design in the engine:
    /// a row past the bound (the checkpoint would hide it from every later
    /// request), an interval whose rows are no longer the rows the fold read
    /// (rewritten or re-sequenced in place, so the checkpoint would summarize
    /// history that no longer exists), and intervals that are not adjacent (a
    /// gap would hide rows nothing verified).
    pub(crate) async fn matches(&self, tx: &WriteTx<'_>, session_id: &str) -> anyhow::Result<bool> {
        let passes_bound = {
            let mut stmt = tx
                .prepare(
                    "SELECT 1 FROM session_message
                     WHERE session_id = ?1 AND seq > ?2 LIMIT 1",
                )
                .await
                .context("prepare checkpoint window bound")?;
            let mut rows = stmt
                .query((session_id, self.end()))
                .await
                .context("check checkpoint window bound")?;
            rows.next()
                .await
                .context("check checkpoint window bound")?
                .is_none()
        };
        if !passes_bound {
            return Ok(false);
        }
        let mut previous_end: Option<i64> = None;
        for segment in std::iter::once(&self.first).chain(&self.rest) {
            if previous_end.is_some_and(|end| end != segment.from_exclusive) {
                return Ok(false);
            }
            let mut stmt = tx
                .prepare(SCAN)
                .await
                .context("prepare checkpoint window guard")?;
            let mut rows = stmt
                .query((session_id, segment.from_exclusive, segment.to_inclusive))
                .await
                .context("rebuild checkpoint window fingerprint")?;
            let mut hasher = Sha256::new();
            while let Some(row) = rows
                .next()
                .await
                .context("rebuild checkpoint window fingerprint")?
            {
                hash_row(&mut hasher, &Scanned::read(&row)?);
            }
            if finish(hasher) != segment.digest {
                return Ok(false);
            }
            previous_end = Some(segment.to_inclusive);
        }
        Ok(true)
    }
}

/// The one window scan, shared by the read and the guard so the two can never
/// disagree about which rows an interval holds.
const SCAN: &str = "SELECT id, type, data, seq FROM session_message
     WHERE session_id = ?1 AND seq > ?2 AND seq <= ?3 ORDER BY seq ASC";

/// One scanned row: the columns the fingerprint and the summary input both
/// need, read once so neither can drift from the other.
struct Scanned {
    id: String,
    kind: String,
    data: String,
    seq: i64,
}

impl Scanned {
    fn read(row: &ox_db::turso::Row) -> anyhow::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            kind: row.get(1)?,
            data: row.get(2)?,
            seq: row.get(3)?,
        })
    }

    /// The row as the decoded message JSON a summary is built from, exactly the
    /// columns [`hash_row`] fingerprints.
    fn into_message(self) -> anyhow::Result<(i64, serde_json::Value)> {
        let mut value: serde_json::Value =
            serde_json::from_str(&self.data).context("decode session_message.data")?;
        Message::merge_row_columns(&self.id, &self.kind, &mut value);
        Ok((self.seq, value))
    }
}

/// Fold one row into the running fingerprint: everything the decode feeds into
/// the summary (id, type), its seq, and its `data` text, each closed by a
/// separator byte so that no two different row runs can hash alike.
fn hash_row(hasher: &mut Sha256, row: &Scanned) {
    hasher.update(row.id.as_bytes());
    hasher.update([0x00]);
    hasher.update(row.kind.as_bytes());
    hasher.update([0x00]);
    hasher.update(row.seq.to_le_bytes());
    hasher.update(row.data.as_bytes());
    hasher.update([0x00]);
}

fn finish(hasher: Sha256) -> [u8; 32] {
    hasher.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest_of<'row>(
        rows: impl Iterator<Item = (&'row str, &'row str, i64, &'row str)>,
    ) -> [u8; 32] {
        let mut hasher = Sha256::new();
        for (id, kind, seq, data) in rows {
            hash_row(
                &mut hasher,
                &Scanned {
                    id: id.to_owned(),
                    kind: kind.to_owned(),
                    data: data.to_owned(),
                    seq,
                },
            );
        }
        finish(hasher)
    }

    #[test]
    fn identical_rows_digest_identically() {
        let first = digest_of(
            [
                ("m0", "user", 0, "{\"a\":1}"),
                ("m1", "assistant", 1, "{\"b\":2}"),
            ]
            .into_iter(),
        );
        let second = digest_of(
            [
                ("m0", "user", 0, "{\"a\":1}"),
                ("m1", "assistant", 1, "{\"b\":2}"),
            ]
            .into_iter(),
        );
        assert_eq!(
            first, second,
            "the fingerprint must depend only on the rows' columns and data text"
        );
    }

    #[test]
    fn an_appended_row_changes_the_digest() {
        let before = digest_of([("m0", "user", 0, "{\"a\":1}")].into_iter());
        let after = digest_of(
            [
                ("m0", "user", 0, "{\"a\":1}"),
                ("m1", "assistant", 1, "{\"b\":2}"),
            ]
            .into_iter(),
        );
        assert_ne!(
            before, after,
            "a row inside the window is part of what the checkpoint stands in for"
        );
    }

    #[test]
    fn rewritten_data_changes_the_digest() {
        let before = digest_of([("m0", "user", 3, "{\"a\":1}")].into_iter());
        let after = digest_of([("m0", "user", 3, "{\"a\":2}")].into_iter());
        assert_ne!(
            before, after,
            "a rewritten row must invalidate a fold that summarized the old text"
        );
    }

    #[test]
    fn a_moved_row_changes_the_digest() {
        let before = digest_of([("m0", "assistant", 3, "{\"a\":1}")].into_iter());
        let after = digest_of([("m0", "assistant", 4, "{\"a\":1}")].into_iter());
        assert_ne!(
            before, after,
            "the projector can reassign a row's seq in place; the digest must see it"
        );
    }
}
