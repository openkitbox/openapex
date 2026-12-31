//! Completion delivery and startup replay for child notices lost across a restart.

use std::sync::Arc;

use ox_db::Db;
use ox_schema::event::SessionEventData;
use ox_schema::inbox::Item;
use ox_schema::message::Message;

use crate::jobs::JobStatus;

use super::input::{load_session_agent, parent_exists};
use super::output::{
    NoticeDelivery, NoticeSpec, STATUS_CANCELLED, STATUS_COMPLETED, STATUS_ERROR, completion_item,
    completion_state_text,
};
use super::{SubagentHandle, SubagentSpawner};

/// Most completions one startup replays.
const MAX_BACKFILL: usize = 20;

/// One child session's replay candidacy, as the database reports it.
#[derive(Debug)]
pub(super) struct PendingChild {
    pub(super) parent_id: String,
    pub(super) child_id: String,
    pub(super) description: Option<String>,
    pub(super) agent: Option<String>,
    pub(super) settled: bool,
    pub(super) delivered: bool,
    pub(super) parent_exists: bool,
    pub(super) parent_activity: i64,
    pub(super) parent_waiting: bool,
}

/// What one startup replays.
#[derive(Debug, Default)]
pub(super) struct BackfillPlan<'child> {
    pub(super) due: Vec<&'child PendingChild>,
    pub(super) dropped: usize,
    pub(super) orphaned: usize,
    pub(super) not_waiting: usize,
}

/// Pure replay selection over facts read from the database: settled, not yet
/// delivered (nor quietly cancelled), with a living parent still waiting on
/// them, newest parent activity first, capped at [`MAX_BACKFILL`].
#[must_use]
pub(super) fn backfill_plan(children: &[PendingChild]) -> BackfillPlan<'_> {
    let mut orphaned = 0usize;
    let mut not_waiting = 0usize;
    let mut due: Vec<&PendingChild> = Vec::new();
    for child in children {
        if !child.settled || child.delivered {
            continue;
        }
        if !child.parent_exists {
            orphaned += 1;
            continue;
        }
        if !child.parent_waiting {
            not_waiting += 1;
            continue;
        }
        due.push(child);
    }
    due.sort_by(|left, right| {
        right
            .parent_activity
            .cmp(&left.parent_activity)
            .then_with(|| left.child_id.cmp(&right.child_id))
    });
    let dropped = due.len().saturating_sub(MAX_BACKFILL);
    due.truncate(MAX_BACKFILL);
    BackfillPlan {
        due,
        dropped,
        orphaned,
        not_waiting,
    }
}

/// Query every settled child session with its replay candidacy facts.
///
/// `delivered` is satisfied when a synthetic completion row already exists in
/// the parent's transcript or inbox, or when the durable `job` row for this
/// subagent recorded `metadata.quiet = true`.
const PENDING_CHILDREN_SQL: &str = "\
    SELECT c.id, c.parent_id, c.title, c.agent, p.id IS NOT NULL, COALESCE(p.time_updated, 0), \
           COALESCE((SELECT MAX(a.time_created) FROM session_message a \
                      WHERE a.session_id = c.parent_id), 0) \
             < COALESCE((SELECT MAX(s.time_created) FROM session_message s \
                          WHERE s.session_id = c.id AND s.type = 'idle'), 0), \
           EXISTS (SELECT 1 FROM session_message m \
                    WHERE m.session_id = c.id AND m.type = 'idle'), \
           EXISTS (SELECT 1 FROM session_message n \
                    WHERE n.session_id = c.parent_id AND n.type = 'synthetic' \
                      AND json_extract(n.data, '$.metadata.source') = 'subagent' \
                      AND json_extract(n.data, '$.metadata.childID') = c.id) \
        OR EXISTS (SELECT 1 FROM session_inbox i \
                    WHERE i.session_id = c.parent_id AND i.type = 'synthetic' \
                      AND json_extract(i.payload, '$.metadata.source') = 'subagent' \
                      AND json_extract(i.payload, '$.metadata.childID') = c.id) \
        OR EXISTS (SELECT 1 FROM job j \
                    WHERE j.id = c.id AND j.kind = 'subagent' \
                      AND json_extract(j.metadata, '$.quiet') = 1) \
      FROM session_v2 c \
      LEFT JOIN session_v2 p ON p.id = c.parent_id \
     WHERE c.parent_id IS NOT NULL \
       AND EXISTS (SELECT 1 FROM session_message s \
                    WHERE s.session_id = c.id AND s.type = 'idle')";

/// Historical foreground-call delivery check for one child.
///
/// `'incomplete'` is retained alongside `'completed'`, `'error'`, and
/// `'cancelled'` for read-only backwards compatibility with pre-`98e3a7a`
/// databases whose persisted foreground tool parts recorded that literal.
const FOREGROUND_DELIVERY_SQL: &str = "\
    SELECT 1 FROM session_message t, json_each(t.data, '$.content') AS part \
     WHERE t.session_id = ?1 AND t.type = 'assistant' \
       AND json_extract(part.value, '$.type') = 'tool' \
       AND json_extract(part.value, '$.state.metadata.sessionID') = ?2 \
       AND json_extract(part.value, '$.state.metadata.status') \
           IN ('completed', 'error', 'cancelled', 'incomplete') \
     LIMIT 1";

pub(super) async fn pending_children(db: &Db) -> Result<Vec<PendingChild>, String> {
    let conn = db.acquire().await.map_err(|error| error.to_string())?;
    let mut stmt = conn
        .prepare(PENDING_CHILDREN_SQL)
        .await
        .map_err(|error| error.to_string())?;
    let mut rows = stmt.query(()).await.map_err(|error| error.to_string())?;
    let mut children: Vec<PendingChild> = Vec::new();
    while let Some(row) = rows.next().await.map_err(|error| error.to_string())? {
        children.push(PendingChild {
            child_id: row.get::<String>(0).map_err(|error| error.to_string())?,
            parent_id: row.get::<String>(1).map_err(|error| error.to_string())?,
            description: row
                .get::<Option<String>>(2)
                .map_err(|error| error.to_string())?,
            agent: row
                .get::<Option<String>>(3)
                .map_err(|error| error.to_string())?,
            parent_exists: row.get::<i64>(4).map_err(|error| error.to_string())? != 0,
            parent_activity: row.get::<i64>(5).map_err(|error| error.to_string())?,
            parent_waiting: row.get::<i64>(6).map_err(|error| error.to_string())? != 0,
            settled: row.get::<i64>(7).map_err(|error| error.to_string())? != 0,
            delivered: row.get::<i64>(8).map_err(|error| error.to_string())? != 0,
        });
    }
    let mut foreground = conn
        .prepare(FOREGROUND_DELIVERY_SQL)
        .await
        .map_err(|error| error.to_string())?;
    for child in &mut children {
        if !child.settled || child.delivered || !child.parent_exists || !child.parent_waiting {
            continue;
        }
        child.delivered = ox_db::optional(
            &mut foreground,
            (child.parent_id.clone(), child.child_id.clone()),
        )
        .await
        .map_err(|error| error.to_string())?
        .is_some();
    }
    Ok(children)
}

pub(super) struct LiveNotice<'a> {
    pub(super) parent_id: &'a str,
    pub(super) child_id: &'a str,
    pub(super) description: &'a str,
    pub(super) state: &'a str,
    pub(super) text: &'a str,
    pub(super) registration: u64,
    pub(super) cancelled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CompletionDelivery {
    EnqueuedAndDispatched,
    EnqueuedWakeFailed,
}

/// Check that `parent_id` exists, assemble the live completion notice, and
/// enqueue + dispatch it into the parent's inbox.
pub(super) async fn deliver_live_notice(
    handle: &SubagentHandle,
    spawner: &Arc<dyn SubagentSpawner>,
    notice: &LiveNotice<'_>,
) -> Result<CompletionDelivery, &'static str> {
    match parent_exists(&handle.db, notice.parent_id).await {
        Ok(true) => {}
        Ok(false) => {
            tracing::warn!(parent = %notice.parent_id, child = %notice.child_id, "parent session gone; dropping subagent completion");
            return Err("parent session gone");
        }
        Err(error) => {
            tracing::warn!(parent = %notice.parent_id, error = %error, "unable to check parent session; dropping subagent completion");
            return Err("unable to check parent session");
        }
    }
    let agent = match load_session_agent(&handle.db, notice.child_id).await {
        Ok(agent) => agent,
        Err(error) => {
            tracing::warn!(parent = %notice.parent_id, child = %notice.child_id, error = %error, "unable to load child agent; dropping subagent completion");
            return Err("unable to load child agent");
        }
    };
    let item = build_notice(
        handle,
        notice.parent_id,
        NoticeBody {
            child_id: notice.child_id,
            agent: agent.as_deref(),
            description: notice.description,
            state: notice.state,
            text: notice.text,
        },
        NoticeDelivery::Live(notice.registration),
    );
    match enqueue_completion(handle, spawner, notice.parent_id, notice.child_id, item).await {
        Ok(delivery) => {
            if delivery == CompletionDelivery::EnqueuedWakeFailed {
                tracing::warn!(
                    parent = %notice.parent_id,
                    child = %notice.child_id,
                    "subagent completion remains in the durable inbox after parent wake failure"
                );
            }
            Ok(delivery)
        }
        Err(error) => Err(error),
    }
}

/// Deliver a live watcher notice and settle the durable job row when `is_quiet()`
/// remains false.
pub(super) async fn settle_live_notice(
    handle: &SubagentHandle,
    spawner: &Arc<dyn SubagentSpawner>,
    generation: i64,
    is_quiet: impl Fn() -> bool,
    notice: LiveNotice<'_>,
) {
    if is_quiet() {
        handle.jobs.complete_with_quiet(
            notice.child_id,
            generation,
            JobStatus::Cancelled,
            Some("subagent cancelled"),
            true,
        );
        return;
    }
    match deliver_live_notice(handle, spawner, &notice).await {
        Ok(CompletionDelivery::EnqueuedWakeFailed | CompletionDelivery::EnqueuedAndDispatched) => {
            let reason = if notice.state == STATUS_ERROR {
                Some(notice.text)
            } else if notice.cancelled {
                Some("subagent cancelled")
            } else {
                None
            };
            let status = match notice.state {
                STATUS_COMPLETED => JobStatus::Completed,
                STATUS_CANCELLED => JobStatus::Cancelled,
                _ => JobStatus::Error,
            };
            handle
                .jobs
                .complete_with_quiet(notice.child_id, generation, status, reason, false);
        }
        Err(reason) => {
            if is_quiet() {
                handle.jobs.complete_with_quiet(
                    notice.child_id,
                    generation,
                    JobStatus::Cancelled,
                    Some("subagent cancelled"),
                    true,
                );
            } else {
                handle
                    .jobs
                    .complete(notice.child_id, generation, JobStatus::Error, Some(reason));
            }
        }
    }
}

struct NoticeBody<'a> {
    child_id: &'a str,
    agent: Option<&'a str>,
    description: &'a str,
    state: &'a str,
    text: &'a str,
}

fn build_notice(
    handle: &SubagentHandle,
    parent_id: &str,
    body: NoticeBody<'_>,
    delivery: NoticeDelivery,
) -> Item {
    let exclude = match delivery {
        NoticeDelivery::Live(registration) => Some(registration),
        NoticeDelivery::Backfilled => None,
    };
    completion_item(NoticeSpec {
        child_id: body.child_id,
        agent: body.agent,
        description: body.description,
        state: body.state,
        text: body.text,
        outstanding: handle.in_flight.outstanding(parent_id, exclude),
        backfilled: delivery == NoticeDelivery::Backfilled,
    })
}

pub(super) async fn enqueue_completion(
    handle: &SubagentHandle,
    spawner: &Arc<dyn SubagentSpawner>,
    parent_id: &str,
    child_id: &str,
    item: Item,
) -> Result<CompletionDelivery, &'static str> {
    let inbox_id = ox_schema::id::id("msg");
    if let Err(error) = handle
        .bus
        .publish(SessionEventData::InboxEnqueued {
            session_id: parent_id.to_owned(),
            inbox_id: inbox_id.clone(),
            item,
        })
        .await
    {
        tracing::warn!(parent = %parent_id, child = %child_id, error = %error, "unable to enqueue subagent completion");
        return Err("unable to enqueue subagent completion");
    }
    if handle.stop.is_cancelled() || spawner.is_closing() {
        return Ok(CompletionDelivery::EnqueuedWakeFailed);
    }
    if let Err(error) = spawner.dispatch(parent_id, &inbox_id).await {
        tracing::warn!(parent = %parent_id, child = %child_id, inbox = %inbox_id, error = %error, "unable to wake parent for subagent completion");
        return Ok(CompletionDelivery::EnqueuedWakeFailed);
    }
    Ok(CompletionDelivery::EnqueuedAndDispatched)
}

impl SubagentHandle {
    /// Replay the child completions a restart lost.
    pub async fn backfill_completions(&self) {
        if let Err(error) = self.jobs.flush().await {
            tracing::warn!(%error, "unable to flush durable job snapshots before completion replay");
        }
        let Some(spawner) = self.spawner().cloned() else {
            tracing::warn!("subagent runner not attached; skipping the completion replay");
            return;
        };
        let children = match pending_children(&self.db).await {
            Ok(children) => children,
            Err(error) => {
                tracing::warn!(error = %error, "unable to read child sessions; skipping the completion replay");
                return;
            }
        };
        let plan = backfill_plan(&children);
        if plan.dropped > 0 {
            tracing::warn!(
                dropped = plan.dropped,
                cap = MAX_BACKFILL,
                "more subagent completions are owed than one startup replays"
            );
        }
        if plan.orphaned > 0 {
            tracing::warn!(
                orphaned = plan.orphaned,
                "settled subagents have no parent session left; their notices are unreachable"
            );
        }
        if plan.not_waiting > 0 {
            tracing::info!(
                moved_on = plan.not_waiting,
                "settled subagents whose parent already moved on; not replaying their notices"
            );
        }
        let mut replayed = 0usize;
        for child in plan.due {
            let Ok(tail) = spawner.settled_tail(&child.child_id).await else {
                tracing::warn!(parent = %child.parent_id, child = %child.child_id, "unable to read the settled subagent's tail; skipping its replay");
                continue;
            };
            if !tail
                .iter()
                .any(|message| matches!(message, Message::Idle { .. }))
            {
                tracing::warn!(child = %child.child_id, "settled subagent has no terminal row; skipping its replay");
                continue;
            }
            let (state, text) = completion_state_text(&tail);
            let description = child
                .description
                .clone()
                .unwrap_or_else(|| child.child_id.clone());
            let item = build_notice(
                self,
                &child.parent_id,
                NoticeBody {
                    child_id: &child.child_id,
                    agent: child.agent.as_deref(),
                    description: &description,
                    state,
                    text: &text,
                },
                NoticeDelivery::Backfilled,
            );
            match enqueue_completion(self, &spawner, &child.parent_id, &child.child_id, item).await
            {
                Ok(CompletionDelivery::EnqueuedAndDispatched) => replayed += 1,
                Ok(CompletionDelivery::EnqueuedWakeFailed) => {
                    tracing::warn!(
                        parent = %child.parent_id,
                        child = %child.child_id,
                        "backfilled completion enqueued but parent wake failed; leaving it durable"
                    );
                }
                Err(error) => {
                    tracing::warn!(
                        parent = %child.parent_id,
                        child = %child.child_id,
                        error,
                        "unable to enqueue backfilled subagent completion"
                    );
                }
            }
        }
        if replayed > 0 {
            tracing::info!(replayed, "replayed subagent completions a restart lost");
        }
    }
}
