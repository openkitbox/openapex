//! The rows a checkpoint stands in for, and a fingerprint of them.
//!
//! A background fold or visible compaction reads a stretch of `session_message`
//! and then spends seconds to minutes summarizing it. By the time it publishes,
//! the session has almost always moved on: assistant rows, idle rows and tool
//! rows all land while the fold runs. Guarding the publish on the session's
//! whole `event_sequence` watermark therefore discarded nearly every fold that
//! was worth doing.
//!
//! Strict checkpoints replace everything before their physical position. Their
//! guard must still reject *any* row past the last read. A marked checkpoint
//! replaces only a stable prefix. Its predecessor may physically follow some
//! or all of that prefix, so we fingerprint the predecessor separately in the
//! same snapshot. Neither path certifies rows by re-reading them after the
//! summary has streamed.

use anyhow::{Context as _, ensure};
use ox_db::turso::Connection;
use ox_db::{Db, WriteTx};
use ox_schema::message::{Message, ProviderState};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

/// Reserved provider-state key: inclusive physical ordinal of the last
/// ordinary row replaced by this checkpoint.
pub const COVERED_THROUGH: &str = "ox.fold.covered-through.v1";

/// Add a prefix boundary without replacing other provider or pending markers.
pub fn set_covered_through(state: &mut ProviderState, seq: i64) -> anyhow::Result<()> {
    ensure!(seq >= 0, "negative checkpoint coverage");
    state.insert(COVERED_THROUGH.into(), seq.into());
    Ok(())
}

/// Logical boundary of a completed checkpoint (row JSON, with or without
/// merged columns). Legacy checkpoints stand at their physical sequence.
/// A malformed marker must never silently hide the retained tail.
pub fn covered_through(physical: i64, checkpoint: &Value) -> anyhow::Result<i64> {
    let state = &checkpoint["providerState"];
    ensure!(
        state.is_null() || state.is_object(),
        "invalid checkpoint provider state"
    );
    let Some(marker) = state.get(COVERED_THROUGH) else {
        return Ok(physical);
    };
    let seq = marker.as_i64().context("invalid checkpoint coverage")?;
    ensure!(
        checkpoint["status"] == "completed"
            && matches!(
                checkpoint["reason"].as_str(),
                Some("idle" | "manual" | "auto")
            )
            && (0..physical).contains(&seq),
        "invalid checkpoint coverage"
    );
    Ok(seq)
}

/// The `session_message` rows a checkpoint stands in for.
pub struct CheckpointWindow {
    boundary: Boundary,
    /// The interval read first. A window always holds at least one, so this is
    /// a plain field rather than a collection whose emptiness [`Self::range`]
    /// would have to invent an answer for.
    first: Segment,
    /// The intervals read after it — the template path's verbatim tail.
    rest: Vec<Segment>,
}

enum Boundary {
    Strict,
    Prefix {
        session_id: String,
        predecessor: Option<Predecessor>,
        reject_later_users: bool,
    },
    // A prefix cannot be extended or spliced into a strict window.
    Invalid,
}

struct Predecessor {
    digest: [u8; 32],
    marked_at: Option<i64>,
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

    /// The required marker for a prefix, or none for a strict window.
    #[must_use]
    pub fn covered_through(&self) -> Option<i64> {
        matches!(self.boundary, Boundary::Prefix { .. }).then(|| self.end())
    }

    /// Tighten a prefix whose pending prompt cannot be disambiguated if a
    /// user arrives in the raw tail. Strict windows already reject all appends.
    pub fn reject_later_users(&mut self) {
        if let Boundary::Prefix {
            reject_later_users, ..
        } = &mut self.boundary
        {
            *reject_later_users = true;
        }
    }

    /// Read the latest checkpoint and the stable, uncovered rows through
    /// `snapshot` in one read transaction. `floor` is the externally represented
    /// history (e.g. the head), *not* the physical checkpoint sequence. The
    /// previous summary leads the result at its logical boundary unless the
    /// floor already covers it. All other rows retain their physical seq.
    ///
    /// `representable` can stop at the first row the engine cannot carry (e.g.
    /// attachments). No new stable row or a superseded snapshot returns None.
    pub async fn read_prefix(
        db: &Db,
        session_id: &str,
        floor: i64,
        snapshot: i64,
        representable: impl FnMut(&Value) -> bool,
    ) -> anyhow::Result<Option<(Self, Vec<(i64, Value)>)>> {
        let conn = db.acquire().await?;
        // A deferred transaction pins the snapshot without taking the writer
        // gate. Conn rolls back on cancellation or error. Never hold it across
        // a completion request.
        conn.execute("BEGIN DEFERRED", ()).await?;
        let prefix = Self::scan_prefix(&conn, session_id, floor, snapshot, representable).await?;
        conn.execute("COMMIT", ()).await?;
        Ok(prefix)
    }

    async fn scan_prefix(
        conn: &Connection,
        session_id: &str,
        floor: i64,
        snapshot: i64,
        mut representable: impl FnMut(&Value) -> bool,
    ) -> anyhow::Result<Option<(Self, Vec<(i64, Value)>)>> {
        let mut input = Vec::new();
        let mut start = floor;
        let mut predecessor = None;
        if let Some(previous) = latest_checkpoint(conn, session_id).await? {
            if previous.seq > snapshot {
                return Ok(None);
            }
            let digest = previous.fingerprint();
            let (physical, row) = previous.into_message()?;
            let covered = covered_through(physical, &row)?;
            let marked_at = (covered < physical).then_some(covered);
            if let Some(seq) = marked_at {
                ensure!(
                    coverage_exists(conn, session_id, seq).await?,
                    "checkpoint coverage does not name a message"
                );
            }
            predecessor = Some(Predecessor { digest, marked_at });
            if covered > floor {
                input.push((covered, row));
                start = covered;
            }
        }
        let mut rows = conn
            .query(PREFIX_SCAN, (session_id, start, snapshot))
            .await?;
        let mut hasher = Sha256::new();
        let mut end = start;
        while let Some(row) = rows.next().await? {
            let scanned = Scanned::read(&row)?;
            let value = scanned.message()?;
            if !settled(&value) || !representable(&value) {
                break;
            }
            hash_row(&mut hasher, &scanned);
            end = scanned.seq;
            input.push((end, value));
        }
        if end <= start {
            return Ok(None);
        }
        let window = Self {
            boundary: Boundary::Prefix {
                session_id: session_id.to_owned(),
                predecessor,
                reject_later_users: false,
            },
            first: Segment {
                from_exclusive: start,
                to_inclusive: end,
                digest: finish(hasher),
            },
            rest: Vec::new(),
        };
        Ok(Some((window, input)))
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
                boundary: Boundary::Strict,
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
        Ok((Self { first, ..window }, rows))
    }

    /// Extend `self` with the interval `next` read right after it: the summary
    /// input followed by the tail carried verbatim.
    #[must_use]
    pub fn followed_by(self, next: Self) -> Self {
        let mut rest = self.rest;
        rest.push(next.first);
        rest.extend(next.rest);
        Self {
            boundary: match (self.boundary, next.boundary) {
                (Boundary::Strict, Boundary::Strict) => Boundary::Strict,
                _ => Boundary::Invalid,
            },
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

    /// Match both the event marker and the exact input rows in the writer's
    /// snapshot. No path from a strict window can relax its upper bound.
    pub(crate) async fn matches(
        &self,
        tx: &WriteTx<'_>,
        session_id: &str,
        marker: Option<&Value>,
    ) -> anyhow::Result<bool> {
        let scan = match &self.boundary {
            Boundary::Strict if marker.is_none() => {
                let mut rows = tx
                    .query(
                        "SELECT 1 FROM session_message
                     WHERE session_id = ?1 AND seq > ?2 LIMIT 1",
                        (session_id, self.end()),
                    )
                    .await
                    .context("check checkpoint window bound")?;
                if rows.next().await?.is_some() {
                    return Ok(false);
                }
                SCAN
            }
            Boundary::Prefix {
                session_id: origin,
                predecessor,
                reject_later_users,
            } => {
                if session_id != origin || marker.and_then(Value::as_i64) != Some(self.end()) {
                    return Ok(false);
                }
                if *reject_later_users {
                    let mut users = tx.query(
                        "SELECT 1 FROM session_message WHERE session_id = ?1 AND seq > ?2 AND type = 'user' LIMIT 1",
                        (session_id, self.end()),
                    ).await?;
                    if users.next().await?.is_some() {
                        return Ok(false);
                    }
                }
                if !matches_predecessor(tx, session_id, predecessor.as_ref()).await? {
                    return Ok(false);
                }
                PREFIX_SCAN
            }
            _ => return Ok(false),
        };
        self.matches_rows(tx, session_id, scan).await
    }

    async fn matches_rows(
        &self,
        tx: &WriteTx<'_>,
        session_id: &str,
        scan: &str,
    ) -> anyhow::Result<bool> {
        let mut previous_end: Option<i64> = None;
        for segment in std::iter::once(&self.first).chain(&self.rest) {
            if previous_end.is_some_and(|end| end != segment.from_exclusive) {
                return Ok(false);
            }
            let mut stmt = tx
                .prepare(scan)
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

/// The stable prefix contains no checkpoints. Even a prior summary that
/// landed inside this range is verified separately, never as a tail row.
const PREFIX_SCAN: &str = "SELECT id, type, data, seq FROM session_message
     WHERE session_id = ?1 AND seq > ?2 AND seq <= ?3 AND type != 'compaction' ORDER BY seq ASC";

async fn latest_checkpoint(conn: &Connection, session_id: &str) -> anyhow::Result<Option<Scanned>> {
    let mut rows = conn.query(
        "SELECT id, type, data, seq FROM session_message
         WHERE session_id = ?1 AND type = 'compaction' AND json_extract(data, '$.status') = 'completed'
         ORDER BY seq DESC LIMIT 1",
        [session_id],
    ).await?;
    rows.next().await?.as_ref().map(Scanned::read).transpose()
}

async fn matches_predecessor(
    tx: &WriteTx<'_>,
    session_id: &str,
    expected: Option<&Predecessor>,
) -> anyhow::Result<bool> {
    // The new event must land after the retained tail as well as the
    // predecessor. Reject a stale or missing allocation watermark rather than
    // minting an invalid marker or inserting ahead of a newer checkpoint.
    let mut rows = tx
        .query(
            "SELECT 1 FROM event_sequence WHERE aggregate_id = ?1
             AND seq >= (SELECT MAX(seq) FROM session_message WHERE session_id = ?1)
             AND seq < ?2",
            (session_id, i64::MAX),
        )
        .await?;
    if rows.next().await?.is_none() {
        return Ok(false);
    }
    let current = latest_checkpoint(tx, session_id).await?;
    if current.as_ref().map(Scanned::fingerprint) != expected.map(|row| row.digest) {
        return Ok(false);
    }
    if let Some(seq) = expected.and_then(|row| row.marked_at) {
        return coverage_exists(tx, session_id, seq).await;
    }
    Ok(true)
}

async fn coverage_exists(conn: &Connection, session_id: &str, seq: i64) -> anyhow::Result<bool> {
    let mut rows = conn.query(
        "SELECT 1 FROM session_message WHERE session_id = ?1 AND seq = ?2 AND type != 'compaction'",
        (session_id, seq),
    ).await?;
    Ok(rows.next().await?.is_some())
}

/// Whether a merged, non-compaction row is stable for prefix selection and
/// transfer validation. The projector can still update assistant and shell rows
/// in place; tool results live inside their assistant, not in separate rows.
#[must_use]
pub fn settled(row: &Value) -> bool {
    match row["type"].as_str() {
        Some("assistant") => {
            row["time"]["completed"].is_i64()
                && row["content"].as_array().is_some_and(|parts| {
                    parts.iter().all(|part| {
                        part["type"] != "tool"
                            || matches!(
                                part["state"]["status"].as_str(),
                                Some("completed" | "error")
                            )
                    })
                })
        }
        Some("shell") => matches!(
            row["status"].as_str(),
            Some("exited" | "timeout" | "killed")
        ),
        _ => true,
    }
}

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

    fn fingerprint(&self) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hash_row(&mut hasher, self);
        finish(hasher)
    }

    fn into_message(self) -> anyhow::Result<(i64, Value)> {
        Ok((self.seq, self.message()?))
    }

    /// Decode exactly the columns [`hash_row`] fingerprints.
    fn message(&self) -> anyhow::Result<Value> {
        let mut value: Value =
            serde_json::from_str(&self.data).context("decode session_message.data")?;
        Message::merge_row_columns(&self.id, &self.kind, &mut value);
        Ok(value)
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
