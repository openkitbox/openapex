use std::convert::Infallible;
use std::fmt;

use anyhow::Result;
use salvo::prelude::*;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use ox_core::event_bus::EventBus;
use ox_db::Db;
use ox_schema::event::SessionEventData;
use ox_schema::inbox::{Delivery, EnqueuedTime, Info, Item, UserPayload};

use super::response::{
    conflict_error, invalid_request, no_content, parse_body, session_not_found, unknown_error,
};
use super::session_row::load_session;
use crate::api::state;

/// Serializes compaction admission process-wide so two concurrent compacts
/// cannot both miss the pending-compaction check and enqueue twice.
static COMPACTION_ADMISSION: Mutex<()> = Mutex::const_new(());

/// Expected inbox item kind for authoritative admission and reconciliation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AdmitKind {
    User,
    Synthetic,
    Compaction,
}

impl AdmitKind {
    #[must_use]
    fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Synthetic => "synthetic",
            Self::Compaction => "compaction",
        }
    }
}

/// Result of [`reconcile_or_admit`].
#[derive(Debug, Clone, PartialEq)]
pub(super) enum AdmitOutcome {
    /// A new inbox item was durably enqueued.
    Admitted(Info),
    /// An existing matching inbox item was returned without re-enqueuing.
    Replayed(Info),
}

impl AdmitOutcome {
    #[must_use]
    pub(super) fn into_info(self) -> Info {
        match self {
            Self::Admitted(info) | Self::Replayed(info) => info,
        }
    }
}

/// Typed admission failure shared by HTTP handlers and internal callers.
#[derive(Debug)]
pub enum AdmitError {
    /// The input ID conflicts with an existing inbox item (different session,
    /// kind, or delivery) or an already-delivered message row.
    Conflict,
    /// Any unexpected database or event-bus failure.
    Other(anyhow::Error),
}

impl fmt::Display for AdmitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conflict => f.write_str("Input ID conflicts with an existing durable record"),
            Self::Other(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for AdmitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Other(error) => Some(error.as_ref()),
            Self::Conflict => None,
        }
    }
}

impl From<anyhow::Error> for AdmitError {
    fn from(error: anyhow::Error) -> Self {
        Self::Other(error)
    }
}

/// Error returned by [`reconcile_or_admit`], separating durable admission
/// failures from lazy caller-side payload preparation failures.
#[derive(Debug)]
pub(super) enum ReconcileError<E> {
    Admit(AdmitError),
    Prepare(E),
}

impl<E> From<AdmitError> for ReconcileError<E> {
    fn from(error: AdmitError) -> Self {
        Self::Admit(error)
    }
}

impl<E> From<anyhow::Error> for ReconcileError<E> {
    fn from(error: anyhow::Error) -> Self {
        Self::Admit(AdmitError::Other(error))
    }
}

/// Single authoritative inbox admission and reconciliation path.
///
/// - Checks `session_inbox` and `session_message` globally by `inbox_id`:
///   - Exact inbox match (same `session_id`, `kind`, and `delivery`) returns
///     [`AdmitOutcome::Replayed`] without invoking `prepare`.
///   - Any cross-session, cross-kind, delivery-mismatch, or already-delivered
///     `session_message` match fails with [`AdmitError::Conflict`].
/// - For [`AdmitKind::Compaction`], serializes under [`COMPACTION_ADMISSION`]
///   and returns any already-pending compaction for `session_id`.
/// - Otherwise prepares the item lazily, publishes through
///   [`EventBus::publish_with_created`], and constructs [`Info`] with the
///   authoritative committed `created` timestamp.
/// - On a concurrent publish race (`"already admitted"` / `"LifecycleConflict"`),
///   re-checks the database to return either an exact replay or
///   [`AdmitError::Conflict`].
pub(super) async fn reconcile_or_admit<F, Fut, E>(
    db: &Db,
    bus: &EventBus,
    session_id: &str,
    inbox_id: &str,
    kind: AdmitKind,
    delivery: Delivery,
    prepare: F,
) -> Result<AdmitOutcome, ReconcileError<E>>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Item, E>>,
{
    let _compaction_guard = if kind == AdmitKind::Compaction {
        Some(COMPACTION_ADMISSION.lock().await)
    } else {
        None
    };

    if let Some(replayed) = reconcile_existing(db, session_id, inbox_id, kind, delivery).await? {
        return Ok(AdmitOutcome::Replayed(replayed));
    }

    if kind == AdmitKind::Compaction
        && let Some(pending) = load_pending_compaction(db, session_id).await?
    {
        return Ok(AdmitOutcome::Replayed(pending));
    }

    let item = prepare().await.map_err(ReconcileError::Prepare)?;
    debug_assert_eq!(item.kind(), kind.as_str());
    debug_assert_eq!(item.delivery(), delivery);

    // Attachment data inside `UserPayload` is `Arc<str>`, so cloning shares the
    // large buffer while moving the original into the durable event.
    let item_for_info = item.clone();
    match bus
        .publish_with_created(SessionEventData::InboxEnqueued {
            session_id: session_id.to_owned(),
            inbox_id: inbox_id.to_owned(),
            item,
        })
        .await
    {
        Ok(created) => Ok(AdmitOutcome::Admitted(item_into_info(
            inbox_id.to_owned(),
            session_id.to_owned(),
            created,
            item_for_info,
        ))),
        Err(error) => {
            if is_admit_race_error(&error) {
                return match reconcile_existing(db, session_id, inbox_id, kind, delivery).await {
                    Ok(Some(replayed)) => Ok(AdmitOutcome::Replayed(replayed)),
                    Ok(None) => Err(ReconcileError::Admit(AdmitError::Conflict)),
                    Err(admit_error) => Err(ReconcileError::Admit(admit_error)),
                };
            }
            Err(ReconcileError::Admit(AdmitError::Other(error)))
        }
    }
}

/// Admit a user prompt through the single authoritative reconcile-or-admit path.
pub async fn admit_user_prompt(
    app: &crate::api::AppState,
    session_id: &str,
    inbox_id: &str,
    delivery: Delivery,
    payload: UserPayload,
) -> Result<Info, AdmitError> {
    match reconcile_or_admit(
        &app.db,
        &app.bus,
        session_id,
        inbox_id,
        AdmitKind::User,
        delivery,
        || async move { Ok::<_, Infallible>(Item::User { payload, delivery }) },
    )
    .await
    {
        Ok(outcome) => Ok(outcome.into_info()),
        Err(ReconcileError::Admit(error)) => Err(error),
        Err(ReconcileError::Prepare(never)) => match never {},
    }
}

/// The inbox id of an admitted item.
pub(super) fn info_id(info: &Info) -> &str {
    match info {
        Info::User { id, .. }
        | Info::Synthetic { id, .. }
        | Info::Compaction { id, .. }
        | Info::Move { id, .. } => id,
    }
}

/// `session_inbox` columns of a global single-row lookup.
type GlobalInboxTuple = (String, String, String, String, i64);

async fn reconcile_existing(
    db: &Db,
    session_id: &str,
    inbox_id: &str,
    expected_kind: AdmitKind,
    expected_delivery: Delivery,
) -> Result<Option<Info>, AdmitError> {
    let existing: Option<GlobalInboxTuple> = {
        let conn = db.acquire().await?;
        let mut stmt = conn
            .prepare(
                "SELECT session_id, type, payload, delivery, time_created
                 FROM session_inbox WHERE id = ?1",
            )
            .await
            .map_err(anyhow::Error::from)?;
        match ox_db::optional(&mut stmt, [inbox_id]).await? {
            Some(row) => Some((
                row.get::<String>(0).map_err(anyhow::Error::from)?,
                row.get::<String>(1).map_err(anyhow::Error::from)?,
                row.get::<String>(2).map_err(anyhow::Error::from)?,
                row.get::<String>(3).map_err(anyhow::Error::from)?,
                row.get::<i64>(4).map_err(anyhow::Error::from)?,
            )),
            None => None,
        }
    };

    if let Some((owner_session, kind, payload, delivery, created)) = existing {
        if owner_session != session_id
            || kind != expected_kind.as_str()
            || delivery != delivery_str(expected_delivery)
        {
            return Err(AdmitError::Conflict);
        }
        let info = decode_inbox_info(
            &owner_session,
            inbox_id,
            &kind,
            &payload,
            &delivery,
            created,
        )?;
        return Ok(Some(info));
    }

    if message_exists(db, inbox_id).await? {
        return Err(AdmitError::Conflict);
    }

    Ok(None)
}

/// Whether any session already has a delivered message with this id.
async fn message_exists(db: &Db, message_id: &str) -> Result<bool> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare("SELECT id FROM session_message WHERE id = ?1")
        .await?;
    Ok(ox_db::optional(&mut stmt, [message_id]).await?.is_some())
}

/// The session's first pending compaction inbox item, if any.
async fn load_pending_compaction(db: &Db, session_id: &str) -> Result<Option<Info>> {
    let pending: Option<(String, String, String, String, i64)> = {
        let conn = db.acquire().await?;
        let mut stmt = conn
            .prepare(
                "SELECT id, type, payload, delivery, time_created
                 FROM session_inbox WHERE session_id = ?1 AND type = 'compaction'
                 ORDER BY enqueued_seq ASC LIMIT 1",
            )
            .await?;
        match ox_db::optional(&mut stmt, [session_id]).await? {
            Some(row) => Some((
                row.get::<String>(0)?,
                row.get::<String>(1)?,
                row.get::<String>(2)?,
                row.get::<String>(3)?,
                row.get::<i64>(4)?,
            )),
            None => None,
        }
    };
    pending
        .map(|(inbox_id, kind, payload, delivery, created)| {
            decode_inbox_info(session_id, &inbox_id, &kind, &payload, &delivery, created)
        })
        .transpose()
}

fn delivery_str(delivery: Delivery) -> &'static str {
    match delivery {
        Delivery::Steer => "steer",
        Delivery::Queue => "queue",
    }
}

fn is_admit_race_error(error: &anyhow::Error) -> bool {
    let message = error.to_string();
    message.contains("already admitted") || message.contains("LifecycleConflict")
}

fn item_into_info(id: String, session_id: String, created: i64, item: Item) -> Info {
    let time = EnqueuedTime { created };
    match item {
        Item::User { payload, delivery } => Info::User {
            id,
            session_id,
            time,
            payload,
            delivery,
        },
        Item::Synthetic { payload, delivery } => Info::Synthetic {
            id,
            session_id,
            time,
            payload,
            delivery,
        },
        Item::Compaction { payload, delivery } => Info::Compaction {
            id,
            session_id,
            time,
            payload,
            delivery,
        },
        Item::Move { payload, delivery } => Info::Move {
            id,
            session_id,
            time,
            payload,
            delivery,
        },
    }
}

/// Decode `session_inbox` columns into the [`Info`] wire enum.
fn decode_inbox_info(
    session_id: &str,
    inbox_id: &str,
    kind: &str,
    payload: &str,
    delivery: &str,
    created: i64,
) -> Result<Info> {
    let payload: Value = serde_json::from_str(payload)?;
    serde_json::from_value(json!({
        "type": kind,
        "id": inbox_id,
        "sessionID": session_id,
        "time": { "created": created },
        "payload": payload,
        "delivery": delivery,
    }))
    .map_err(|error| anyhow::Error::from(error).context("decoding inbox row"))
}

// ---------------------------------------------------------------------------
// session.inbox.list — GET /api/session/{sessionID}/inbox
// ---------------------------------------------------------------------------

#[handler] // operation_id: session.inbox.list
pub(crate) async fn inbox_list(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(app) = state(depot, res) else {
        return;
    };
    let Some(session_id) = req.param::<String>("sessionID") else {
        invalid_request(res, "Missing sessionID");
        return;
    };
    match load_session(&app.db, &session_id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            session_not_found(res, &session_id);
            return;
        }
        Err(error) => {
            unknown_error(res, &error);
            return;
        }
    }
    // Rows decode as they stream: the wire shape is built once, with no
    // intermediate tuple vector to unpack.
    let data: anyhow::Result<Vec<_>> = async {
        let conn = app.db.acquire().await?;
        let mut stmt = conn
            .prepare(
                "SELECT id, type, payload, delivery, time_created, session_id
                 FROM session_inbox WHERE session_id = ?1
                 ORDER BY enqueued_seq ASC",
            )
            .await?;
        let mut rows = stmt.query([session_id.as_str()]).await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(decode_inbox_info(
                &row.get::<String>(5)?,
                &row.get::<String>(0)?,
                &row.get::<String>(1)?,
                &row.get::<String>(2)?,
                &row.get::<String>(3)?,
                row.get::<i64>(4)?,
            )?);
        }
        Ok(out)
    }
    .await;
    let data = match data {
        Ok(data) => data,
        Err(error) => {
            unknown_error(res, &error);
            return;
        }
    };
    res.render(Json(json!({ "data": data })));
}

// ---------------------------------------------------------------------------
// session.inbox.update — PATCH /api/session/{sessionID}/inbox/{inboxID}
// ---------------------------------------------------------------------------

#[derive(Default, Deserialize)]
struct InboxUpdateBody {
    #[serde(default)]
    delivery: Option<ox_schema::inbox::Delivery>,
}

#[handler] // operation_id: session.inbox.update
pub(crate) async fn inbox_update(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(app) = state(depot, res) else {
        return;
    };
    let Some(session_id) = req.param::<String>("sessionID") else {
        invalid_request(res, "Missing sessionID");
        return;
    };
    let Some(inbox_id) = req.param::<String>("inboxID") else {
        invalid_request(res, "Missing inboxID");
        return;
    };
    let Some(body) = parse_body::<InboxUpdateBody>(req, res).await else {
        return;
    };
    let Some(delivery) = body.delivery else {
        invalid_request(res, "Missing delivery");
        return;
    };
    match load_session(&app.db, &session_id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            session_not_found(res, &session_id);
            return;
        }
        Err(error) => {
            unknown_error(res, &error);
            return;
        }
    }

    if let Err(error) = app
        .bus
        .publish(SessionEventData::InboxDeliveryChanged {
            session_id: session_id.clone(),
            inbox_id: inbox_id.clone(),
            delivery,
        })
        .await
    {
        // Upstream `pendingMutation`: any lifecycle conflict on a pending
        // row surfaces as 409 (including an unknown inbox id). The wire
        // message is `Pending input cannot change to ${delivery}: ${inboxID}`
        // with the literal delivery string (session.ts:47-53 + :535).
        conflict_error(
            res,
            &format!(
                "Pending input cannot change to {}: {inbox_id}",
                match delivery {
                    ox_schema::inbox::Delivery::Steer => "steer",
                    ox_schema::inbox::Delivery::Queue => "queue",
                }
            ),
            &inbox_id,
        );
        tracing::debug!(session = %session_id, inbox = %inbox_id, error = %error, "inbox update rejected");
        return;
    }
    // Upstream `steerInbox` wakes the session; `queueInbox` does not.
    if delivery == ox_schema::inbox::Delivery::Steer
        && let Err(error) = app.runner.dispatch(&session_id, &inbox_id).await
    {
        unknown_error(res, &error);
        return;
    }
    no_content(res);
}

// ---------------------------------------------------------------------------
// session.inbox.cancel — DELETE /api/session/{sessionID}/inbox/{inboxID}
// ---------------------------------------------------------------------------

#[handler] // operation_id: session.inbox.cancel
pub(crate) async fn inbox_cancel(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(app) = state(depot, res) else {
        return;
    };
    let Some(session_id) = req.param::<String>("sessionID") else {
        invalid_request(res, "Missing sessionID");
        return;
    };
    let Some(inbox_id) = req.param::<String>("inboxID") else {
        invalid_request(res, "Missing inboxID");
        return;
    };
    match load_session(&app.db, &session_id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            session_not_found(res, &session_id);
            return;
        }
        Err(error) => {
            unknown_error(res, &error);
            return;
        }
    }

    // Upstream swallows inbox lifecycle conflicts here: cancelling an
    // already-delivered/absent item is still a 204.
    if let Err(error) = app
        .bus
        .publish(SessionEventData::InboxCancelled {
            session_id: session_id.clone(),
            inbox_id: inbox_id.clone(),
        })
        .await
    {
        tracing::debug!(session = %session_id, inbox = %inbox_id, error = %error, "inbox cancel was a no-op");
    }
    no_content(res);
}
