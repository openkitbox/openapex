//! SQLite mapping for automations.
//!
//! Mutations use distinct guards: run completions require both the issued
//! `run_count` and `status='active'`; status transitions check the observed
//! `run_count`; snapshot saves check the revision, observed status, update time
//! and last outcome.
//! `finish` is the only settlement writer and refuses stale or completed runs
//! without touching the row. A run's schedule/state updates are dropped when
//! an update replaced the trigger or state while it was in flight.

use std::error::Error as StdError;
use std::fmt;

use anyhow::Result;
use ox_db::Db;
use ox_db::turso::Row;
use serde::Deserialize;
use serde_json::Value;

use crate::types::{Action, Info, Outcome, Status, Target, TimeInfo, Trigger, UnattendedGrant};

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
    /// Scheduler lease fence. `None` identifies a manual claim.
    pub fence: Option<&'a str>,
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
     retry_at, state, time_created, time_updated, timeout, unattended_grant, claim_lease_token, \
     (SELECT CASE WHEN agent IS NULL THEN 'apex' ELSE agent END FROM session_v2 \
      WHERE session_v2.id = automation.session_id) AS owner_agent";

impl<'a> AutomationStore<'a> {
    /// Borrow the database handle; the store never owns or clones it.
    #[must_use]
    pub const fn new(db: &'a Db) -> Self {
        Self { db }
    }

    pub async fn insert(&self, info: &Info) -> Result<()> {
        self.insert_with_grant(info, None).await
    }

    /// Create a row and its authorization receipt in one transaction.
    pub async fn insert_with_grant(
        &self,
        info: &Info,
        grant: Option<&UnattendedGrant>,
    ) -> Result<()> {
        let trigger = serde_json::to_string(&info.trigger)?;
        let action = serde_json::to_string(&info.action)?;
        let state = info.state.as_ref().map(serde_json::to_string).transpose()?;
        let grant = grant.map(serde_json::to_string).transpose()?;
        let tx = self.db.begin().await?;
        tx.execute(
            "INSERT INTO automation
                (id, project_id, session_id, directory, name, trigger, tz, action, status,
                 next_due_at, expires_at, run_count, last_run_at, last_outcome, last_output,
                 state, time_created, time_updated, timeout, unattended_grant)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                     ?16, ?17, ?18, ?19, ?20)",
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
                grant.as_deref(),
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
        self.save_with_grant(info, expected, None).await
    }

    /// Persist a definition and authorization receipt atomically under the CAS guard.
    pub async fn save_with_grant(
        &self,
        info: &Info,
        expected: &Info,
        grant: Option<&UnattendedGrant>,
    ) -> Result<bool> {
        let trigger = serde_json::to_string(&info.trigger)?;
        let action = serde_json::to_string(&info.action)?;
        let state = info.state.as_ref().map(serde_json::to_string).transpose()?;
        let grant = grant.map(serde_json::to_string).transpose()?;
        let tx = self.db.begin().await?;
        let changed = tx
            .execute(
                "UPDATE automation SET name = ?1, trigger = ?2, tz = ?3, action = ?4,
                    status = ?5, next_due_at = ?6, expires_at = ?7, timeout = ?8,
                    state = ?9, unattended_grant = ?10, retry_at = NULL, failures = 0, time_updated = ?11
                 WHERE id = ?12 AND run_count = ?13 AND status = ?14
                   AND time_updated = ?15 AND last_outcome IS ?16",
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
                    grant.as_deref(),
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
        fence: Option<&str>,
        lease_name: Option<&str>,
    ) -> Result<Option<Info>> {
        let sql = if require_due {
            "UPDATE automation SET run_count = run_count + 1, last_run_at = ?1,
                last_outcome = NULL, last_output = NULL, retry_at = NULL,
                claim_lease_token = ?4
             WHERE id = ?2 AND status = 'active' AND run_count = ?3
               AND (next_due_at IS NULL OR next_due_at <= ?1)
               AND (retry_at IS NULL OR retry_at <= ?1)
               AND EXISTS (
                   SELECT 1 FROM automation_lease
                   WHERE name = ?5 AND token = ?4 AND expires_at > ?1
               )"
        } else {
            "UPDATE automation SET run_count = run_count + 1, last_run_at = ?1,
                last_outcome = NULL, last_output = NULL, retry_at = NULL,
                claim_lease_token = NULL
             WHERE id = ?2 AND status = 'active' AND run_count = ?3"
        };
        let tx = self.db.begin().await?;
        let changed = if require_due {
            tx.execute(
                sql,
                ox_db::turso::params![
                    now_ms,
                    id,
                    i64::try_from(expected_run_count)?,
                    fence,
                    lease_name
                ],
            )
            .await?
        } else {
            tx.execute(
                sql,
                ox_db::turso::params![now_ms, id, i64::try_from(expected_run_count)?],
            )
            .await?
        };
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
        self.claim_row(id, now_ms, expected_run_count, false, None, None)
            .await
    }

    /// Atomically issue one scheduled run to a caller holding
    /// `expected_run_count`, returning the claimed snapshot with the new
    /// ticket number from the same transaction.
    pub async fn claim_due(
        &self,
        id: &str,
        now_ms: i64,
        expected_run_count: u64,
        lease_name: &str,
        fence: &str,
    ) -> Result<Option<Info>> {
        self.claim_row(
            id,
            now_ms,
            expected_run_count,
            true,
            Some(fence),
            Some(lease_name),
        )
        .await
    }

    /// Atomically issue one run to a caller holding `expected_run_count`.
    pub async fn claim(
        &self,
        id: &str,
        now_ms: i64,
        expected_run_count: u64,
        fence: &str,
    ) -> Result<bool> {
        Ok(self
            .claim_due(id, now_ms, expected_run_count, "automation", fence)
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

    /// Finish a claimed run while proving that the scheduler still owns its
    /// durable lease fence.
    pub async fn finish_fenced(
        &self,
        completion: &Completion<'_>,
        lease_name: &str,
    ) -> Result<FinishResult> {
        self.finish_inner(completion, Some(lease_name)).await
    }

    /// Finish a manual run or an explicitly un-fenced completion.
    pub async fn finish(&self, completion: &Completion<'_>) -> Result<FinishResult> {
        self.finish_inner(completion, None).await
    }

    async fn finish_inner(
        &self,
        completion: &Completion<'_>,
        lease_name: Option<&str>,
    ) -> Result<FinishResult> {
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
        let sql = "UPDATE automation SET
                    status = CASE WHEN trigger = ?1 AND expires_at IS ?13 THEN ?2 ELSE status END,
                    next_due_at = CASE WHEN trigger = ?1 AND expires_at IS ?13
                        THEN ?3 ELSE next_due_at END,
                    retry_at = CASE WHEN trigger = ?1 AND expires_at IS ?13
                        THEN ?4 ELSE retry_at END,
                    last_outcome = ?5,
                    last_output = COALESCE(?6, last_output),
                    claim_lease_token = NULL,
                    state = CASE WHEN state IS ?7 THEN COALESCE(?8, state) ELSE state END,
                    failures = failures + ?9,
                    time_updated = ?10
                 WHERE id = ?11 AND run_count = ?12 AND status = 'active'
                   AND (claim_lease_token IS NULL OR claim_lease_token = ?14)
                   AND (?15 IS NULL OR EXISTS (
                       SELECT 1 FROM automation_lease
                       WHERE name = ?15 AND token = ?14 AND expires_at > ?10
                   ))";
        let changed = tx
            .execute(
                sql,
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
                    completion.fence,
                    lease_name,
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

#[derive(Debug)]
struct InvalidAutomationRow {
    id: String,
    message: String,
}

impl fmt::Display for InvalidAutomationRow {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "automation row {} is invalid: {}",
            self.id, self.message
        )
    }
}

impl StdError for InvalidAutomationRow {}

fn invalid_row(id: &str, error: impl fmt::Display) -> anyhow::Error {
    anyhow::Error::new(InvalidAutomationRow {
        id: id.to_owned(),
        message: error.to_string(),
    })
}

pub(crate) fn is_invalid_row(error: &anyhow::Error) -> bool {
    error.downcast_ref::<InvalidAutomationRow>().is_some()
}

fn row_to_info(row: &Row) -> Result<Info> {
    // Positions follow COLUMNS exactly: id, project, session, directory, name,
    // trigger, tz, action, status, next_due, expires, runs, last_run,
    // last_outcome, last_output, retry_at, state, created, updated, timeout,
    // unattended_grant and the current owner agent subquery.
    let id: String = row.get(0)?;
    let project_id: String = row.get(1)?;
    let session_id: Option<String> = row.get(2)?;
    let directory: String = row.get(3)?;
    let name: String = row.get(4)?;
    let raw_trigger: String = row.get(5)?;
    let tz: String = row.get(6)?;
    let raw_action: String = row.get(7)?;
    let raw_status: String = row.get(8)?;
    let next_due_at: Option<i64> = row.get(9)?;
    let expires_at: Option<i64> = row.get(10)?;
    let raw_run_count = row.get::<i64>(11)?;
    let last_run_at: Option<i64> = row.get(12)?;
    let raw_outcome: Option<String> = row.get(13)?;
    let last_output: Option<String> = row.get(14)?;
    let timeout: Option<String> = row.get(19)?;
    let raw_state: Option<String> = row.get(16)?;
    let raw_grant: Option<String> = row
        .get(20)
        .map_err(|error| invalid_row(&id, format!("invalid unattended grant column: {error}")))?;
    let owner_agent: Option<String> = row.get(22)?;
    let created: i64 = row.get(17)?;
    let updated: i64 = row.get(18)?;

    if raw_run_count < 0 {
        return Err(invalid_row(
            &id,
            format!("negative automation run_count: {raw_run_count}"),
        ));
    }
    let status = Status::parse(&raw_status)
        .ok_or_else(|| invalid_row(&id, format!("unknown status: {raw_status}")))?;
    let last_outcome = match raw_outcome {
        None => None,
        Some(value) => Some(
            Outcome::parse(&value)
                .ok_or_else(|| invalid_row(&id, format!("unknown outcome: {value}")))?,
        ),
    };
    let grant = match raw_grant {
        None => None,
        Some(raw) => {
            let session = session_id
                .as_deref()
                .ok_or_else(|| invalid_row(&id, "unattended grant has no owner session"))?;
            let agent = owner_agent.as_deref().unwrap_or("apex");
            Some(
                UnattendedGrant::parse(&raw, session, agent)
                    .map_err(|error| invalid_row(&id, error))?,
            )
        }
    };
    let action = stored_action(&raw_action)
        .map_err(|error| invalid_row(&id, error))?
        .with_default_target(session_id.as_deref());
    let trigger =
        serde_json::from_str::<Trigger>(&raw_trigger).map_err(|error| invalid_row(&id, error))?;
    let state = raw_state
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|error| invalid_row(&id, error))?;
    let run_count = u64::try_from(raw_run_count).map_err(|error| invalid_row(&id, error))?;

    Ok(Info {
        id,
        name,
        project_id,
        session_id,
        directory,
        trigger,
        tz,
        action,
        expires_at,
        status,
        next_due_at,
        run_count,
        last_run_at,
        last_outcome,
        last_output,
        timeout,
        running: None,
        grant,
        state,
        time: TimeInfo { created, updated },
    })
}
