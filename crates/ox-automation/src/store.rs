//! SQLite mapping for automations.
//!
//! Mutations use distinct guards: run completions require both the issued
//! `run_count` and `status='active'`; status transitions check the observed
//! `run_count`; snapshot saves check the revision, observed status, update time
//! and last outcome.
//! `finish` is the only settlement writer and refuses stale or completed runs
//! without touching the row. A run's schedule/state updates are dropped when
//! an update replaced the trigger or state while it was in flight.

use anyhow::{Result, ensure};
use ox_db::Db;
use ox_db::turso::Row;
use serde::Deserialize;
use serde_json::Value;

use crate::types::{Action, Info, Outcome, Status, Target, TimeInfo, Trigger};

/// Borrowed handle to the automation tables.
#[derive(Clone, Copy)]
pub struct AutomationStore<'a> {
    db: &'a Db,
}

/// Outcome written when a run finishes. `run_count` is the ticket issued by
/// [`AutomationStore::claim_due`] or [`AutomationStore::claim_manual`]; a stale
/// or already-completed ticket writes nothing.
pub struct Completion<'a> {
    pub id: &'a str,
    pub run_count: u64,
    pub status: Status,
    pub next_due_at: Option<i64>,
    pub retry_at: Option<i64>,
    pub outcome: Outcome,
    pub output: Option<String>,
    pub state: Option<Value>,
    pub now_ms: i64,
    /// Whether this result counts toward `failures`. Diagnostics such as
    /// cancelled/missed/expired and non-counting notes pass `false`.
    pub count_failure: bool,
    /// Trigger snapshot taken when the run started; schedule fields only
    /// change while the row still has this trigger.
    pub trigger: &'a Trigger,
    /// State snapshot taken when the run started; a run may only replace state
    /// that is still the state it observed.
    pub state_snapshot: Option<&'a Value>,
    /// Expiry snapshot taken when the run started; schedule fields only change
    /// while the row still has this expiry deadline.
    pub expires_snapshot: Option<i64>,
}

/// Explicit result of settling a run ticket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinishResult {
    /// The active row matched the ticket and was updated.
    Applied,
    /// The row is gone, paused, done, or its run count moved on; nothing was
    /// written.
    MissingTicket,
}

const COLUMNS: &str = "id, project_id, session_id, directory, name, trigger, tz, action, \
     status, next_due_at, expires_at, run_count, last_run_at, last_outcome, last_output, \
     retry_at, state, time_created, time_updated, timeout";

impl<'a> AutomationStore<'a> {
    /// Borrow the database handle; the store never owns or clones it.
    #[must_use]
    pub const fn new(db: &'a Db) -> Self {
        Self { db }
    }

    /// Create a row. An existing id is an error rather than an overwrite.
    pub async fn insert(&self, info: &Info) -> Result<()> {
        let trigger = serde_json::to_string(&info.trigger)?;
        let action = serde_json::to_string(&info.action)?;
        let state = info.state.as_ref().map(serde_json::to_string).transpose()?;
        let tx = self.db.begin().await?;
        tx.execute(
            "INSERT INTO automation
                (id, project_id, session_id, directory, name, trigger, tz, action, status,
                 next_due_at, expires_at, run_count, last_run_at, last_outcome, last_output,
                 state, time_created, time_updated, timeout)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                     ?16, ?17, ?18, ?19)",
            ox_db::turso::params![
                info.id.as_str(),
                info.project_id.as_str(),
                info.session_id.as_deref(),
                info.directory.as_str(),
                info.name.as_str(),
                trigger.as_str(),
                info.tz.as_str(),
                action.as_str(),
                info.status.as_str(),
                info.next_due_at,
                info.expires_at,
                i64::try_from(info.run_count)?,
                info.last_run_at,
                info.last_outcome.map(Outcome::as_str),
                info.last_output.as_deref(),
                state.as_deref(),
                info.time.created,
                info.time.updated,
                info.timeout.as_deref(),
            ],
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Delete a project-checked automation, returning false if it was already gone.
    pub async fn delete(&self, id: &str) -> Result<bool> {
        let conn = self.db.acquire_write().await?;
        let changed = conn
            .execute("DELETE FROM automation WHERE id = ?1", (id,))
            .await?;
        Ok(changed > 0)
    }

    /// Read one snapshot by id.
    pub async fn get(&self, id: &str) -> Result<Option<Info>> {
        let conn = self.db.acquire().await?;
        let mut stmt = conn
            .prepare(&format!("SELECT {COLUMNS} FROM automation WHERE id = ?1"))
            .await?;
        match ox_db::optional(&mut stmt, [id]).await? {
            Some(row) => Ok(Some(row_to_info(&row)?)),
            None => Ok(None),
        }
    }

    /// All automations owned by one project, oldest first.
    pub async fn list(&self, project_id: &str) -> Result<Vec<Info>> {
        let conn = self.db.acquire().await?;
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {COLUMNS} FROM automation WHERE project_id = ?1 ORDER BY time_created, id"
            ))
            .await?;
        let mut cursor = stmt.query([project_id]).await?;
        let mut infos = Vec::new();
        while let Some(row) = cursor.next().await? {
            infos.push(row_to_info(&row)?);
        }
        Ok(infos)
    }

    /// All automations across all projects, newest first.
    pub async fn list_all(&self) -> Result<Vec<Info>> {
        let conn = self.db.acquire().await?;
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {COLUMNS} FROM automation ORDER BY time_created DESC, id DESC"
            ))
            .await?;
        let mut cursor = stmt.query([] as [String; 0]).await?;
        let mut infos = Vec::new();
        while let Some(row) = cursor.next().await? {
            infos.push(row_to_info(&row)?);
        }
        Ok(infos)
    }

    /// Project ids that own at least one active automation.
    pub async fn active_projects(&self) -> Result<Vec<String>> {
        let conn = self.db.acquire().await?;
        let mut stmt = conn
            .prepare("SELECT DISTINCT project_id FROM automation WHERE status = 'active'")
            .await?;
        let mut cursor = stmt.query([] as [String; 0]).await?;
        let mut projects = Vec::new();
        while let Some(row) = cursor.next().await? {
            projects.push(row.get::<String>(0)?);
        }
        Ok(projects)
    }

    /// Persist an update snapshot only if its revision, observed status,
    /// update time and last outcome are still current. `expected` is the
    /// snapshot the caller read; a late writer cannot overwrite a concurrent
    /// finish settlement or another update it did not observe. The update may
    /// target `active`, `paused` or `done` (editing a done row can revive or
    /// keep it done). Identity, ownership, creation time and run history are
    /// preserved; scheduling is refreshed and failures/retry reset, as an edit
    /// starts the updated definition cleanly.
    pub async fn save(&self, info: &Info, expected: &Info) -> Result<bool> {
        let trigger = serde_json::to_string(&info.trigger)?;
        let action = serde_json::to_string(&info.action)?;
        let state = info.state.as_ref().map(serde_json::to_string).transpose()?;
        let tx = self.db.begin().await?;
        let changed = tx
            .execute(
                "UPDATE automation SET name = ?1, trigger = ?2, tz = ?3, action = ?4,
                    status = ?5, next_due_at = ?6, expires_at = ?7, timeout = ?8,
                    state = ?9, retry_at = NULL, failures = 0, time_updated = ?10
                 WHERE id = ?11 AND run_count = ?12 AND status = ?13
                   AND time_updated = ?14 AND last_outcome IS ?15",
                ox_db::turso::params![
                    info.name.as_str(),
                    trigger.as_str(),
                    info.tz.as_str(),
                    action.as_str(),
                    info.status.as_str(),
                    info.next_due_at,
                    info.expires_at,
                    info.timeout.as_deref(),
                    state.as_deref(),
                    info.time.updated,
                    expected.id.as_str(),
                    i64::try_from(expected.run_count)?,
                    expected.status.as_str(),
                    expected.time.updated,
                    expected.last_outcome.map(Outcome::as_str),
                ],
            )
            .await?;
        tx.commit().await?;
        Ok(changed == 1)
    }

    async fn claim_row(
        &self,
        id: &str,
        now_ms: i64,
        expected_run_count: u64,
        require_due: bool,
    ) -> Result<Option<Info>> {
        let sql = if require_due {
            "UPDATE automation SET run_count = run_count + 1, last_run_at = ?1,
                last_outcome = NULL, last_output = NULL, retry_at = NULL
             WHERE id = ?2 AND status = 'active' AND run_count = ?3
               AND (next_due_at IS NULL OR next_due_at <= ?1)
               AND (retry_at IS NULL OR retry_at <= ?1)"
        } else {
            "UPDATE automation SET run_count = run_count + 1, last_run_at = ?1,
                last_outcome = NULL, last_output = NULL, retry_at = NULL
             WHERE id = ?2 AND status = 'active' AND run_count = ?3"
        };
        let tx = self.db.begin().await?;
        let changed = tx
            .execute(sql, (now_ms, id, i64::try_from(expected_run_count)?))
            .await?;
        if changed != 1 {
            tx.commit().await?;
            return Ok(None);
        }
        let info = {
            let mut stmt = tx
                .prepare(&format!("SELECT {COLUMNS} FROM automation WHERE id = ?1"))
                .await?;
            match ox_db::optional(&mut stmt, [id]).await? {
                Some(row) => Some(row_to_info(&row)?),
                None => None,
            }
        };
        tx.commit().await?;
        Ok(info)
    }

    /// Claim a manual run. Only an active row at `expected_run_count` is
    /// eligible: neither the schedule due time nor expiry is checked here
    /// (expiry and pause eligibility are decided by the caller). Returns the
    /// claimed snapshot with the new ticket number.
    pub async fn claim_manual(
        &self,
        id: &str,
        now_ms: i64,
        expected_run_count: u64,
    ) -> Result<Option<Info>> {
        self.claim_row(id, now_ms, expected_run_count, false).await
    }

    /// Atomically issue one scheduled run to a caller holding
    /// `expected_run_count`, returning the claimed snapshot with the new
    /// ticket number from the same transaction.
    pub async fn claim_due(
        &self,
        id: &str,
        now_ms: i64,
        expected_run_count: u64,
    ) -> Result<Option<Info>> {
        self.claim_row(id, now_ms, expected_run_count, true).await
    }

    /// Atomically issue one run to a caller holding `expected_run_count`.
    pub async fn claim(&self, id: &str, now_ms: i64, expected_run_count: u64) -> Result<bool> {
        Ok(self
            .claim_due(id, now_ms, expected_run_count)
            .await?
            .is_some())
    }

    /// Move an event automation's due time while the caller still holds the
    /// observed revision. Returns `false` for a missing, inactive, or advanced row.
    pub async fn queue_event_due(
        &self,
        id: &str,
        now_ms: i64,
        expected_run_count: u64,
    ) -> Result<bool> {
        let tx = self.db.begin().await?;
        let changed = tx
            .execute(
                "UPDATE automation SET next_due_at = ?1
                 WHERE id = ?2 AND status = 'active' AND run_count = ?3",
                (now_ms, id, i64::try_from(expected_run_count)?),
            )
            .await?;
        tx.commit().await?;
        Ok(changed == 1)
    }

    /// Settle a claimed run. Returns [`FinishResult::MissingTicket`] without
    /// writing when the row is gone, paused, completed, or its run number has
    /// advanced since the claim. Schedule fields are only applied while the
    /// trigger and expiry still match the run-start snapshot; state is only
    /// replaced while it still matches the run-start state. Outcome, output,
    /// failures and update time are always recorded for the live ticket.
    pub async fn finish(&self, completion: &Completion<'_>) -> Result<FinishResult> {
        let trigger = serde_json::to_string(completion.trigger)?;
        let state_snapshot = completion
            .state_snapshot
            .map(serde_json::to_string)
            .transpose()?;
        let state = completion
            .state
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let failure_increment = i64::from(completion.count_failure);
        let tx = self.db.begin().await?;
        let changed = tx
            .execute(
                "UPDATE automation SET
                    status = CASE WHEN trigger = ?1 AND expires_at IS ?13 THEN ?2 ELSE status END,
                    next_due_at = CASE WHEN trigger = ?1 AND expires_at IS ?13
                        THEN ?3 ELSE next_due_at END,
                    retry_at = CASE WHEN trigger = ?1 AND expires_at IS ?13
                        THEN ?4 ELSE retry_at END,
                    last_outcome = ?5,
                    last_output = COALESCE(?6, last_output),
                    state = CASE WHEN state IS ?7 THEN COALESCE(?8, state) ELSE state END,
                    failures = failures + ?9,
                    time_updated = ?10
                 WHERE id = ?11 AND run_count = ?12 AND status = 'active'",
                ox_db::turso::params![
                    trigger.as_str(),
                    completion.status.as_str(),
                    completion.next_due_at,
                    completion.retry_at,
                    completion.outcome.as_str(),
                    completion.output.as_deref(),
                    state_snapshot.as_deref(),
                    state.as_deref(),
                    failure_increment,
                    completion.now_ms,
                    completion.id,
                    i64::try_from(completion.run_count)?,
                    completion.expires_snapshot,
                ],
            )
            .await?;
        tx.commit().await?;
        Ok(if changed == 1 {
            FinishResult::Applied
        } else {
            FinishResult::MissingTicket
        })
    }

    /// Pause or resume a row at a known revision. `done` is terminal.
    pub async fn set_status(
        &self,
        id: &str,
        status: Status,
        now_ms: i64,
        expected_run_count: u64,
    ) -> Result<bool> {
        let tx = self.db.begin().await?;
        let changed = tx
            .execute(
                "UPDATE automation SET status = ?1, time_updated = ?2
                 WHERE id = ?3 AND run_count = ?4 AND status <> 'done'",
                (
                    status.as_str(),
                    now_ms,
                    id,
                    i64::try_from(expected_run_count)?,
                ),
            )
            .await?;
        tx.commit().await?;
        Ok(changed == 1)
    }
}

// Earlier writes wrapped prompt targets in a Session or Subagent tag. Only
// accept that representation when reading the database, never on the wire.
fn stored_action(raw: &str) -> serde_json::Result<Action> {
    #[derive(Deserialize)]
    #[serde(remote = "Target", deny_unknown_fields)]
    enum LegacyTarget {
        Session { session: String },
        Subagent { subagent: String },
    }

    #[derive(Deserialize)]
    #[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
    enum LegacyAction {
        Prompt {
            prompt: String,
            #[serde(with = "LegacyTarget")]
            to: Target,
        },
    }

    serde_json::from_str(raw).or_else(|error| {
        let LegacyAction::Prompt { prompt, to } = serde_json::from_str(raw).map_err(|_| error)?;
        Ok(Action::Prompt {
            prompt,
            to: Some(to),
        })
    })
}

fn row_to_info(row: &Row) -> Result<Info> {
    // Positions follow COLUMNS exactly: id, project, session, directory, name,
    // trigger, tz, action, status, next_due, expires, runs, last_run,
    // last_outcome, last_output, retry_at, state, created, updated, timeout.
    let status: String = row.get(8)?;
    let outcome: Option<String> = row.get(13)?;
    let raw_trigger: String = row.get(5)?;
    let raw_action: String = row.get(7)?;
    let raw_state: Option<String> = row.get(16)?;
    let session_id: Option<String> = row.get(2)?;
    let run_count = row.get::<i64>(11)?;
    ensure!(run_count >= 0, "negative automation run_count: {run_count}");
    let status =
        Status::parse(&status).ok_or_else(|| anyhow::anyhow!("unknown status: {status}"))?;
    let outcome = match outcome {
        None => None,
        Some(value) => Some(
            Outcome::parse(&value).ok_or_else(|| anyhow::anyhow!("unknown outcome: {value}"))?,
        ),
    };
    let action = stored_action(&raw_action)?.with_default_target(session_id.as_deref());
    Ok(Info {
        id: row.get(0)?,
        name: row.get(4)?,
        project_id: row.get(1)?,
        session_id,
        directory: row.get(3)?,
        trigger: serde_json::from_str::<Trigger>(&raw_trigger)?,
        tz: row.get(6)?,
        action,
        expires_at: row.get(10)?,
        status,
        next_due_at: row.get(9)?,
        run_count: u64::try_from(run_count)?,
        last_run_at: row.get(12)?,
        last_outcome: outcome,
        last_output: row.get(14)?,
        timeout: row.get(19)?,
        running: None,
        state: raw_state.as_deref().map(serde_json::from_str).transpose()?,
        time: TimeInfo {
            created: row.get(17)?,
            updated: row.get(18)?,
        },
    })
}
