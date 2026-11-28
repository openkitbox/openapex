//! `event.subscribe` — GET /api/event, SSE stream of the global event bus.
//!
//! Port of `packages/server/src/handlers/event.ts` + `event-feed.ts`:
//! - an immediate `server.connected` frame (`{id, type, data}` — upstream
//!   sends no `created` field on this one);
//! - every committed bus event (durable + ephemeral) as `data: {json}\n\n`;
//! - a `: heartbeat` comment every 15s (upstream `Stream.tick("15 seconds")`,
//!   merged into the event stream; configurable via
//!   `Config::event_heartbeat_ms`, default identical);
//! - response headers `Content-Type: text/event-stream`,
//!   `Cache-Control: no-cache, no-transform`, `X-Accel-Buffering: no`,
//!   `X-Content-Type-Options: nosniff`.
//!
//! The wire envelope is the flattened upstream `V2Event`:
//! `{id, created, type, data, durable?: {aggregateID, seq, version}}`.
//! Durable events carry `durable`; ephemeral events never do.
//!
//! ## Cursor replay (ox extension)
//!
//! Upstream `/api/event` has **no** cursor: the endpoint is volatile by
//! contract ("a slow consumer overflows and fails the stream, and events
//! during disconnection are missed") and the TUI subscribes with no
//! parameters. ox adds an opt-in replay, reusing the cursor vocabulary of
//! the upstream `session.log` endpoint (`after` = exclusive per-aggregate
//! `Event.Seq`):
//!
//! ```text
//! GET /api/event?session=<sessionID>&after=<seq>
//! ```
//!
//! replays that session's durable log (`seq > after`, ordered by seq) after
//! the `server.connected` frame, then continues live. Both parameters must
//! be given together; without them the stream is pure live (upstream
//! behavior).
//!
//! ## No-dup discipline / backpressure / lag
//!
//! Replay, dedup, heartbeat timing and lag handling live in the shared
//! [`crate::rpc::stream::event_feed`]; this module only frames its items as
//! SSE bytes. That keeps the wire identical while the RPC subscription uses
//! the same cursor and replay rules. Publishers never block on slow clients;
//! a lagged subscriber closes so the client can reconnect with its cursor.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use futures_core::Stream;
use salvo::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use salvo::http::{HeaderName, HeaderValue, StatusCode};
use salvo::prelude::*;
use serde_json::json;
use tokio::sync::mpsc;

use super::state;
use crate::rpc::stream::FeedItem;
use crate::rpc::stream::FeedOptions;
use crate::rpc::stream::FeedSink;
use crate::rpc::stream::ReplayCursor;
use crate::rpc::stream::event_feed;
use ox_core::event_bus::EventBus;

/// RPC-side subscription API lives beside the shared feed; re-exported here so
/// the local socket wiring consumes the same module path as `/api/event`.
pub use crate::rpc::stream::EndReason;
pub use crate::rpc::stream::REBUILD_EVENT_KINDS;
pub use crate::rpc::stream::REBUILD_READ_METHODS;
pub use crate::rpc::stream::SUBSCRIPTION_MAX_BYTES;
pub use crate::rpc::stream::SUBSCRIPTION_MAX_FRAMES;
pub use crate::rpc::stream::Subscription;
pub use crate::rpc::stream::is_ephemeral_delta;
pub use crate::rpc::stream::is_rebuild_event;
pub use crate::rpc::stream::subscription_ended_frame;

/// Capacity of the per-connection channel feeding the HTTP body. When a
/// client stalls, the producer parks here (backpressure) without blocking
/// publishers.
const BODY_CHANNEL_CAPACITY: usize = 64;

pub(crate) struct StreamOptions {
    pub(crate) period: Duration,
    pub(crate) cursor: Option<ReplayCursor>,
    pub(crate) only: Option<String>,
    pub(crate) types: Option<Vec<String>>,
    pub(crate) connected: bool,
    pub(crate) follow: bool,
    pub(crate) runtime: Arc<crate::runtime::Runtime>,
}

#[handler] // operation_id: event.subscribe
pub(crate) async fn subscribe(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(state) = state(depot, res) else {
        return;
    };

    // Cursor: `session` + `after`, both or neither (upstream clients send
    // neither). `after` mirrors upstream `session.log`: NumberFromString,
    // exclusive, per-aggregate seq.
    let session = req.query::<String>("session");
    let after = match req.query::<String>("after") {
        None => None,
        Some(raw) => match raw.parse::<i64>() {
            Ok(n) if n >= 0 => Some(n),
            _ => {
                invalid_cursor(res, "`after` must be a non-negative integer sequence");
                return;
            }
        },
    };
    let cursor = match (session, after) {
        (Some(session), Some(after)) => Some((session, after)),
        (None, None) => None,
        (None, Some(_)) => {
            invalid_cursor(
                res,
                "`after` requires `session` naming the aggregate to replay",
            );
            return;
        }
        (Some(_), None) => {
            invalid_cursor(
                res,
                "`session` without `after` replays from the beginning; pass `after=0`",
            );
            return;
        }
    };

    let bus: EventBus = state.bus.clone();
    let types = req.query::<Vec<String>>("types");
    // Guard against a zero interval spinning the select loop.
    let period = Duration::from_millis(state.services().config.event_heartbeat_ms.max(1));
    stream(
        res,
        bus,
        StreamOptions {
            period,
            cursor,
            only: None,
            types,
            connected: true,
            follow: true,
            runtime: state.runtime.clone(),
        },
    )
    .await;
}

/// `GET /api/experimental/session/{sessionID}/log` — the session-scoped durable
/// log the TUI's devtools bar reads (`session.log`, `follow=false` by default).
///
/// Upstream streams `SessionEvent.Durable | EventLog.Synced` items; ox reuses
/// the `/api/event` frame vocabulary (envelopes carrying `type`, `created`,
/// `data` and `durable`), which is what the devtools consumer reads
/// (`component/devtools-bar.tsx:165`). `after` is the exclusive per-aggregate
/// sequence and defaults to 0, so the first call replays the whole log.
///
/// Documented deviations: no `log.synced` marker (the only consumer skips it),
/// and no heartbeats when streaming a finite log (`follow=false` ends after the
/// replay, so there is nothing to keep alive).
#[handler] // operation_id: session.log
pub(crate) async fn log(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(state) = state(depot, res) else {
        return;
    };
    let Some(session_id) = req.param::<String>("sessionID") else {
        return invalid_cursor(res, "Missing sessionID");
    };
    if !session_exists(&state.db, &session_id).await {
        res.status_code(StatusCode::NOT_FOUND);
        return res.render(Json(json!({
            "_tag": "SessionNotFoundError",
            "sessionID": session_id,
            "message": format!("Session not found: {session_id}"),
        })));
    }
    // Absent `after` means "the whole log", and aggregate sequences start at
    // 0 (`session.created`), so the inclusive start is -1; a supplied `after`
    // stays exclusive.
    let after = match req.query::<String>("after") {
        None => -1,
        Some(raw) => match raw.parse::<i64>() {
            Ok(n) if n >= 0 => n,
            _ => return invalid_cursor(res, "`after` must be a non-negative integer sequence"),
        },
    };
    let follow = req
        .query::<String>("follow")
        .map(|raw| raw == "true" || raw == "1")
        .unwrap_or(false);
    let bus: EventBus = state.bus.clone();
    let period = Duration::from_millis(state.services().config.event_heartbeat_ms.max(1));
    stream(
        res,
        bus,
        StreamOptions {
            period,
            cursor: Some((session_id.clone(), after)),
            only: Some(session_id),
            types: None,
            connected: false,
            follow,
            runtime: state.runtime.clone(),
        },
    )
    .await;
}

async fn session_exists(db: &ox_db::Db, session_id: &str) -> bool {
    let Ok(conn) = db.acquire().await else {
        return false;
    };
    let Ok(mut stmt) = conn.prepare("SELECT 1 FROM session_v2 WHERE id = ?1").await else {
        return false;
    };
    match stmt.query((session_id,)).await {
        Ok(mut rows) => matches!(rows.next().await, Ok(Some(_))),
        Err(_) => false,
    }
}

/// SSE plumbing: the shared feed emits items; this adapter only frames them.
pub(crate) async fn stream(res: &mut Response, bus: EventBus, options: StreamOptions) {
    let StreamOptions {
        period,
        cursor,
        only,
        types,
        connected,
        follow,
        runtime,
    } = options;
    let (tx, rx) = mpsc::channel::<String>(BODY_CHANNEL_CAPACITY);
    let sink = SseSink { tx };
    let stop = runtime.stop().clone();

    let task = tokio::spawn(async move {
        event_feed(
            bus,
            FeedOptions {
                period,
                cursor,
                only,
                types,
                connected,
                follow,
                match_ephemeral_session: false,
                stop,
            },
            &sink,
        )
        .await;
    });
    if let Err(task) = runtime.adopt(task)
        && let Err(error) = task.await
    {
        tracing::debug!(%error, "event stream task ended after shutdown sealed ownership");
    }

    sse_stream(res, rx);
}

/// SSE framing of the shared feed. End notifications are RPC-only, so the
/// HTTP wire stays byte-for-byte unchanged on shutdown.
struct SseSink {
    tx: mpsc::Sender<String>,
}

impl FeedSink for SseSink {
    async fn send(&self, item: FeedItem) -> bool {
        let frame = match item {
            // Upstream sends `server.connected` immediately with no `created`.
            FeedItem::Connected => format!(
                "data: {}\n\n",
                json!({ "id": ox_schema::id::id("evt"), "type": "server.connected", "data": {} })
            ),
            FeedItem::Event(env) => match serde_json::to_string(&env) {
                Ok(line) => format!("data: {line}\n\n"),
                Err(error) => {
                    tracing::warn!(error = %error, event_type = %env.kind, "failed to encode event frame");
                    return true;
                }
            },
            FeedItem::Heartbeat => ": heartbeat\n\n".to_owned(),
            FeedItem::Ended(_) => return true,
        };
        mpsc::Sender::send(&self.tx, frame).await.is_ok()
    }
}

/// 200 with the SSE header set, streaming `rx` as the body.
pub(super) fn sse_stream(res: &mut Response, rx: mpsc::Receiver<String>) {
    res.status_code(StatusCode::OK);
    let headers = res.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-transform"),
    );
    headers.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    res.stream(EventBody { rx });
}

/// 400 `InvalidCursorError` (cursor parameters only; mirrors the upstream
/// error tag used for malformed log cursors).
fn invalid_cursor(res: &mut Response, message: &str) {
    res.status_code(StatusCode::BAD_REQUEST);
    res.render(Json(json!({
        "_tag": "InvalidCursorError",
        "message": message,
    })));
}

/// Bridges the producer task to the salvo response body. When the response
/// is dropped (client disconnect), `rx` goes away and the producer's next
/// send fails, ending the task.
struct EventBody {
    rx: mpsc::Receiver<String>,
}

impl Stream for EventBody {
    type Item = Result<String, std::convert::Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.rx)
            .poll_recv(cx)
            .map(|item| item.map(Ok))
    }
}
