//! Adapt the engine's physical routes and provider usage to `ox-context` budgets.
//!
//! Like magic-context `mc-module/src/transform.rs::Status::usage`, sum fresh
//! input, cache reads and separate writes, never generated tokens. Ox stores
//! these as disjoint counts. Unlike that reference, accept legacy rows without
//! cache fields and keep the measurement separate from the current estimate:
//! an older report must not mask a burst on this request.
//!
//! Keep shared and input limits distinct as in magic-context `historian.rs`.
//! Unlike its `attempt_producer_input_limit`, ox never substitutes a fallback
//! for an unknown shared window when admitting a summary.

use ox_llm::model_catalog::RuntimeLimits;
use serde_json::Value;

pub use ox_context::budget::{
    Budget, MAX_EXECUTE_PCT, MAX_FOLD_TARGET_PCT, MAX_HISTORY_SHARE, MEMORY_BUDGET_MAX,
    MEMORY_BUDGET_MIN, MEMORY_BUDGET_SHARE, MIN_EXECUTE_PCT, MIN_FOLD_TARGET_PCT,
    MIN_HISTORY_SHARE, USER_PROFILE_BUDGET_MAX, USER_PROFILE_BUDGET_MIN, USER_PROFILE_BUDGET_SHARE,
    memory_budget, user_profile_budget,
};

/// Pressure uses the tighter of the catalogue's already capped limits.
/// An input-only bound is enough for pressure, not for summary admission.
pub(super) fn fold_window(limits: RuntimeLimits) -> Option<u32> {
    if limits.stale || limits.candidates == 0 {
        return None;
    }
    let window = limits
        .shared_context
        .tokens()
        .into_iter()
        .chain(limits.input.tokens())
        .min()?;
    u32::try_from(window).ok().filter(|window| *window > 0)
}

/// Only provider readings supplement the current calibrated estimate. A
/// corrupt negative count cannot cancel part of a valid count or overflow.
pub(crate) fn reported_input(
    input: i64,
    read: i64,
    write: i64,
    estimated: Option<bool>,
) -> Option<i64> {
    if estimated == Some(true) || input < 0 || read < 0 || write < 0 {
        return None;
    }
    Some(input.saturating_add(read).saturating_add(write))
}

/// Read the same boundary for history replay, pressure and the frozen head.
/// Physical order identifies the newest checkpoint; only `covered` determines
/// which messages and reports it replaces. Keep the row for callers rendering
/// that same snapshot, not a second copy of its summary.
pub(crate) struct Checkpoint {
    pub id: String,
    pub physical: i64,
    pub covered: i64,
    pub row: Value,
}

pub(crate) async fn latest_checkpoint(
    conn: &ox_db::turso::Connection,
    session: &str,
) -> anyhow::Result<Option<Checkpoint>> {
    let mut stmt = conn.prepare(
        "SELECT id, seq, data FROM session_message WHERE session_id = ?1 AND type = 'compaction'
         AND json_extract(data, '$.status') = 'completed' ORDER BY seq DESC, id DESC LIMIT 1"
    ).await?;
    let Some(item) = ox_db::optional(&mut stmt, [session]).await? else {
        return Ok(None);
    };
    let physical = item.get(1)?;
    let row: Value = serde_json::from_str(&item.get::<String>(2)?)?;
    let covered = ox_core::checkpoint_window::covered_through(physical, &row)?;
    if covered < physical {
        let mut target = conn.prepare(
            "SELECT 1 FROM session_message WHERE session_id = ?1 AND seq = ?2 AND type != 'compaction'"
        ).await?;
        anyhow::ensure!(
            ox_db::optional(&mut target, (session, covered))
                .await?
                .is_some(),
            "checkpoint coverage does not name a message"
        );
    }
    Ok(Some(Checkpoint {
        id: item.get(0)?,
        physical,
        covered,
        row,
    }))
}

/// `step.ended` moves an assistant past a checkpoint even when its input
/// predates that checkpoint. Keep only the latest admitted request's origin,
/// never its usage or prompt. The same prepared retry keeps the same id;
/// a rebuilt continuation replaces the origin before it can settle usage.
#[derive(serde::Serialize, serde::Deserialize, PartialEq)]
pub(crate) struct InputOrigin<'a> {
    pub assistant: &'a str,
    pub floor: i64,
    pub checkpoint: Option<&'a str>,
}

impl InputOrigin<'_> {
    pub async fn record(&self, db: &ox_db::Db, session: &str) -> anyhow::Result<()> {
        let key = format!("fold-input:{session}");
        let value = serde_json::to_string(self)?;
        let now = ox_schema::id::now_millis();
        let conn = db.acquire_write().await?;
        conn.execute(
            "INSERT INTO kv (key, value, time_created, time_updated) VALUES (?1, ?2, ?3, ?3)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, time_updated = ?3",
            (key, value, now),
        )
        .await?;
        Ok(())
    }

    /// Only a missing record permits the compatibility path for legacy usage.
    /// Replay uses the history reader's connection and requires a positive match.
    pub(crate) async fn recorded_match(
        &self,
        conn: &ox_db::turso::Connection,
        session: &str,
    ) -> anyhow::Result<Option<bool>> {
        let mut stmt = conn.prepare("SELECT value FROM kv WHERE key = ?1").await?;
        let Some(row) = ox_db::optional(&mut stmt, [format!("fold-input:{session}")]).await? else {
            return Ok(None);
        };
        let data: String = row.get(0)?;
        match serde_json::from_str::<InputOrigin<'_>>(&data) {
            Ok(previous) => Ok(Some(previous == *self)),
            Err(error) => {
                tracing::warn!(session, %error, "invalid fold input origin");
                Ok(Some(false))
            }
        }
    }

    pub async fn accepts(&self, db: &ox_db::Db, session: &str) -> anyhow::Result<bool> {
        let conn = db.acquire().await?;
        if let Some(matches) = self.recorded_match(&conn, session).await? {
            return Ok(matches);
        }
        // Fork/import copy messages, not origins. StepEnded can move an old
        // request past publication, even if the floor now hides the prefix.
        // Only unmarked histories retain the physical-order fallback.
        let Some(latest) = latest_checkpoint(&conn, session).await? else {
            return Ok(true);
        };
        if latest.covered < latest.physical {
            return Ok(false);
        }
        let mut stmt = conn
            .prepare("SELECT 1 FROM session_message WHERE session_id = ?1 AND id = ?2 AND seq > ?3")
            .await?;
        let params = (session, self.assistant, latest.physical);
        Ok(ox_db::optional(&mut stmt, params).await?.is_some())
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct Report {
    pub model: Option<ox_schema::support::ModelRef>,
    pub input: i64,
}

/// Stream only assistant rows above the actual rendered boundary. Do not
/// search past a different request origin for a more convenient reading.
pub(crate) async fn live_report(
    db: &ox_db::Db,
    session: &str,
    floor: i64,
    checkpoint: Option<(i64, &str)>,
) -> anyhow::Result<Option<Report>> {
    live_report_after(db, session, floor, floor, checkpoint).await
}

/// Pending compartments exclude covered reports, but do not advance the
/// served floor or hide a checkpoint that was present in the request.
pub(super) async fn live_report_after(
    db: &ox_db::Db,
    session: &str,
    floor: i64,
    coverage: i64,
    checkpoint: Option<(i64, &str)>,
) -> anyhow::Result<Option<Report>> {
    #[derive(serde::Deserialize)]
    struct UsageRow {
        tokens: Option<Value>,
        model: Option<ox_schema::support::ModelRef>,
    }
    // Identity follows the served checkpoint, even if pending compartments
    // already cover it. Only its logical boundary excludes raw tail reports;
    // InputOrigin below rejects a report measured against the previous prefix.
    let checkpoint = checkpoint.filter(|(covered, _)| *covered > floor);
    let after = coverage.max(checkpoint.map_or(floor, |(covered, _)| covered));
    let candidate = {
        let conn = db.acquire().await?;
        let mut rows = conn.query("SELECT id, data FROM session_message WHERE session_id = ?1 AND type = 'assistant' AND seq > ?2 ORDER BY seq DESC", (session,after)).await?;
        loop {
            let Some(row) = rows.next().await? else {
                return Ok(None);
            };
            let usage: UsageRow = serde_json::from_str(&row.get::<String>(1)?)?;
            if let Some(input) = usage.tokens.as_ref().and_then(reported_tokens) {
                break (
                    row.get::<String>(0)?,
                    Report {
                        model: usage.model,
                        input,
                    },
                );
            }
        }
    };
    let origin = InputOrigin {
        assistant: &candidate.0,
        floor,
        checkpoint: checkpoint.map(|(_, id)| id),
    };
    Ok(origin.accepts(db, session).await?.then_some(candidate.1))
}

/// Read the small `tokens` subtree without decoding the whole assistant.
pub(crate) fn reported_tokens(tokens: &Value) -> Option<i64> {
    let estimated = match tokens.get("estimated") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_bool()?),
    };
    let cache = match tokens.get("cache") {
        None => None,
        Some(value) => Some(value.as_object()?),
    };
    let count = |key: &str| match cache.and_then(|cache| cache.get(key)) {
        Some(value) => value.as_i64(),
        None => Some(0),
    };
    reported_input(
        tokens.get("input")?.as_i64()?,
        count("read")?,
        count("write")?,
        estimated,
    )
}
