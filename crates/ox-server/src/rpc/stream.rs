//! Shared event feed, RPC subscription state, and reconnect contract.
//!
//! [`event_feed`] is the one replay/live implementation behind both the SSE
//! `/api/event` endpoint and NDJSON RPC subscriptions. It subscribes to the
//! bus before reading the durable log, then emits the same ordered
//! [`FeedItem`] stream to each consumer; adapters own only framing.
//!
//! Cursor invariants: `after` is exclusive per aggregate, replay is ordered by
//! seq, [`next_cursor`] never moves backwards, and [`dropped_by_replay`]
//! discards live copies of events the replay already delivered. Heartbeats
//! carry no event and never advance a cursor. Replay advances `after` over
//! every envelope, including ones the type filter drops; only delivered
//! envelopes reach the report. The SSE adapter ignores feed end markers, so
//! `/api/event` keeps its original wire bytes.
//!
//! Backpressure: a subscription buffers at most 1024 frames / 32 MiB. On
//! overflow the queue is dropped in favour of a single
//! `event.subscription.ended` with `reason: "backpressure"` and the last
//! sequence actually handed to the writer; if even that cannot be queued the
//! connection is marked closed. Shutdown sends the same notification with
//! `reason: "shutdown"` on a best-effort basis. Subscription state lives only
//! for the connection; nothing is persisted.
//!
//! Reconnect contract: after `event.subscription.ended` the client resumes
//! with the reported `lastSeq` as `after`. Durable truth is rebuilt from
//! `session.execution.*` (busy-period terminal), `session.step.ended`
//! (message-level finish, tokens and cost), `session.message.get/list`
//! (complete messages) and `session.inbox.list` (pending input). Ephemeral
//! deltas (`session.text.delta`, `session.tool.input.delta`, and friends) are
//! render-only: clients do not require the server to replay them after a
//! disconnect. [`is_rebuild_event`] and [`is_ephemeral_delta`] encode that
//! classification as pure functions.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use ox_core::event_bus::EventBus;
use ox_schema::event::EventEnvelope;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use tokio::sync::Notify;
use tokio::sync::broadcast;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;

use super::protocol::stop_reason;

/// Aggregate position a replay covered: `(aggregate_id, last_replayed_seq)`.
pub(crate) type ReplayCursor = (String, i64);

/// How many durable envelopes one replay query materializes at most. Frames
/// are emitted page by page, so a reconnect into a long session never holds
/// the whole log in memory.
pub(crate) const REPLAY_PAGE: i64 = 500;

/// Subscription queue bounds. Both apply independently.
pub const SUBSCRIPTION_MAX_FRAMES: usize = 1024;
pub const SUBSCRIPTION_MAX_BYTES: usize = 32 * 1024 * 1024;

/// Why a subscription stopped delivering frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    Backpressure,
    Shutdown,
}

impl EndReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::Backpressure => "backpressure",
            Self::Shutdown => "shutdown",
        }
    }
}

/// One item of the shared feed. Adapters frame it as SSE or JSON-RPC.
pub(crate) enum FeedItem {
    /// `server.connected` metadata; SSE-only (upstream sends it immediately).
    Connected,
    /// A committed bus envelope, moved from the bus without cloning. Boxed so
    /// the small control variants stay cheap to carry.
    Event(Box<EventEnvelope<Value>>),
    /// Idle tick; never advances a cursor.
    Heartbeat,
    /// Best-effort terminal notification (currently only server shutdown).
    Ended(EndReason),
}

/// Inputs of the shared feed. `stop` is the composition's cancellation token;
/// the SSE caller also adopts the spawned feed task into its runtime.
pub(crate) struct FeedOptions {
    pub(crate) period: Duration,
    pub(crate) cursor: Option<ReplayCursor>,
    pub(crate) only: Option<String>,
    pub(crate) types: Option<Vec<String>>,
    pub(crate) connected: bool,
    pub(crate) follow: bool,
    /// Let live ephemeral gates match `only` through `data.sessionID`. SSE
    /// keeps its durable-only filter; RPC subscriptions need the gates.
    pub(crate) match_ephemeral_session: bool,
    pub(crate) stop: CancellationToken,
}

/// Consumer of the shared feed. `false` means the consumer is gone and the
/// feed must stop; serialization failures are handled inside the adapter and
/// report `true` so they never tear down the stream.
pub(crate) trait FeedSink {
    async fn send(&self, item: FeedItem) -> bool;
}

/// Shared replay + live loop. Subscribe first, replay the requested durable
/// range, then forward live events until the consumer goes away or the
/// composition stops. On stop, try one last `Ended` notification.
pub(crate) async fn event_feed(bus: EventBus, options: FeedOptions, sink: &impl FeedSink) {
    event_feed_with_report(bus, options, None, sink).await;
}

/// `(events delivered by replay, last replayed seq)` for `event.subscribe`.
pub(crate) type ReplayReport = (usize, i64);

/// Same feed, with a one-shot report of the replay window. SSE passes no
/// report through [`event_feed`], so its wire bytes are unchanged.
pub(crate) async fn event_feed_with_report(
    bus: EventBus,
    options: FeedOptions,
    report: Option<oneshot::Sender<ReplayReport>>,
    sink: &impl FeedSink,
) {
    let FeedOptions {
        period,
        cursor,
        only,
        types,
        connected,
        follow,
        match_ephemeral_session,
        stop,
    } = options;

    // Subscribe before the replay query: durability committed during replay
    // is buffered here and deduplicated against the replayed range.
    let mut live = bus.subscribe();

    struct Reporter {
        tx: Option<oneshot::Sender<ReplayReport>>,
        count: usize,
        last_seq: i64,
    }

    impl Reporter {
        fn delivered(&mut self, seq: Option<i64>) {
            self.count += 1;
            if let Some(seq) = seq {
                self.last_seq = next_cursor(self.last_seq, seq);
            }
        }

        fn send(&mut self) {
            if let Some(tx) = self.tx.take() {
                let _ = tx.send((self.count, self.last_seq));
            }
        }
    }

    impl Drop for Reporter {
        fn drop(&mut self) {
            self.send();
        }
    }

    let stopped = async {
        let mut reporter = Reporter {
            tx: report,
            count: 0,
            last_seq: -1,
        };
        if connected && !sink.send(FeedItem::Connected).await {
            return false;
        }

        let mut replayed: Option<ReplayCursor> = None;
        if let Some((session_id, after)) = cursor {
            let mut after = after;
            let mut last_seq: Option<i64> = None;
            loop {
                match tokio::select! {
                    result = bus.event_log(&session_id, after, REPLAY_PAGE) => result,
                    () = stop.cancelled() => return true,
                } {
                    Ok(events) => {
                        let page_len = events.len() as i64;
                        let page_last_seq = seq_of_page(&events);
                        for env in events {
                            let seq = env.durable.as_ref().map(|durable| durable.seq);
                            // Page progress is independent of delivery: a
                            // fully filtered page must not be reread forever.
                            if let Some(seq) = seq {
                                after = next_cursor(after, seq);
                            }
                            if !matches_event_type(&env, types.as_deref()) {
                                continue;
                            }
                            if !sink.send(FeedItem::Event(Box::new(env))).await {
                                return false;
                            }
                            reporter.delivered(seq);
                            if let Some(seq) = seq {
                                last_seq = Some(next_cursor(last_seq.unwrap_or(seq), seq));
                            }
                        }
                        let complete = page_len < REPLAY_PAGE;
                        if page_last_seq.is_none() || complete {
                            break;
                        }
                    }
                    Err(error) => {
                        tracing::error!(error = %error, "event replay failed; closing stream");
                        return false;
                    }
                }
            }
            replayed = last_seq.map(|seq| (session_id, seq));
        }
        reporter.send();
        if !follow {
            return false;
        }

        // interval_at so the first heartbeat waits a full period.
        let mut heartbeat = tokio::time::interval_at(Instant::now() + period, period);
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                () = stop.cancelled() => return true,
                _ = heartbeat.tick() => {
                    if !sink.send(FeedItem::Heartbeat).await {
                        return false;
                    }
                }
                event = live.recv() => match event {
                    Ok(env) => {
                        if !matches_session(&env, only.as_deref(), match_ephemeral_session) {
                            continue;
                        }
                        if dropped_by_replay(&env, replayed.as_ref()) {
                            continue;
                        }
                        if !matches_event_type(&env, types.as_deref()) {
                            continue;
                        }
                        if !sink.send(FeedItem::Event(Box::new(env))).await {
                            return false;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => return false,
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(
                            skipped,
                            "event subscriber lagged; closing stream for resync"
                        );
                        return false;
                    }
                },
            }
        }
    }
    .await;

    if stopped {
        let _ = sink.send(FeedItem::Ended(EndReason::Shutdown)).await;
    }
}

/// Seq of the last envelope of a replay page, if it carries one.
fn seq_of_page(events: &[EventEnvelope<Value>]) -> Option<i64> {
    events
        .last()
        .and_then(|last| last.durable.as_ref().map(|durable| durable.seq))
}

/// Exclusive cursor advance: never move a cursor backwards, even when events
/// from different aggregates interleave on the global bus.
#[must_use]
pub(crate) fn next_cursor(current: i64, seq: i64) -> i64 {
    current.max(seq)
}

/// Live envelopes already delivered by a replay are suppressed. Ephemeral
/// events carry no seq and are always forwarded.
#[must_use]
pub(crate) fn dropped_by_replay(
    env: &EventEnvelope<Value>,
    replayed: Option<&ReplayCursor>,
) -> bool {
    let Some((aggregate_id, seq)) = replayed else {
        return false;
    };
    env.durable
        .as_ref()
        .is_some_and(|durable| durable.aggregate_id == *aggregate_id && durable.seq <= *seq)
}

fn matches_event_type(env: &EventEnvelope<Value>, types: Option<&[String]>) -> bool {
    types.is_none_or(|types| {
        types.is_empty()
            || env.kind == "server.connected"
            || types.iter().any(|kind| kind == &env.kind)
    })
}

/// Durable events carry their session in `durable.aggregate_id`. Ephemeral
/// gates carry it in `data.sessionID` or nested under `data.form`, but only
/// RPC subscriptions opt into that match: SSE keeps the original durable-only
/// session filter.
fn matches_session(env: &EventEnvelope<Value>, only: Option<&str>, match_ephemeral: bool) -> bool {
    let Some(only) = only else {
        return true;
    };
    if let Some(durable) = &env.durable {
        return durable.aggregate_id == only;
    }
    if !match_ephemeral {
        return false;
    }
    env.data.get("sessionID").and_then(Value::as_str) == Some(only)
        || env
            .data
            .get("form")
            .and_then(|form| form.get("sessionID"))
            .and_then(Value::as_str)
            == Some(only)
}

/// Durable sources used to rebuild a session after reconnecting. Full message
/// and inbox state comes from the RPC read methods, not from delta events.
pub const REBUILD_EVENT_KINDS: &[&str] = &[
    "session.execution.succeeded",
    "session.execution.failed",
    "session.execution.interrupted",
    "session.step.ended",
];
pub const REBUILD_READ_METHODS: &[&str] = &[
    "session.message.get",
    "session.message.list",
    "session.inbox.list",
];

/// True for an event that carries durable reconnect truth.
#[must_use]
pub fn is_rebuild_event(kind: &str) -> bool {
    REBUILD_EVENT_KINDS.contains(&kind)
}

/// Render-only deltas: safe to miss during a disconnect because the durable
/// sources above reconstruct the same state.
#[must_use]
pub fn is_ephemeral_delta(kind: &str) -> bool {
    matches!(
        kind,
        "session.text.delta"
            | "session.reasoning.delta"
            | "session.tool.input.delta"
            | "session.tool.progress"
            | "session.usage.updated"
            | "session.compaction.delta"
            | "session.step.streamed"
    )
}

/// Per-connection subscription. Clones are handles to the same queue, not new
/// subscriptions; the connection writer and the shutdown path share one.
#[derive(Clone)]
pub struct Subscription {
    id: String,
    shared: Arc<Shared>,
}

struct Shared {
    state: Mutex<QueueState>,
    wake: Notify,
}

#[derive(Default)]
struct QueueState {
    frames: VecDeque<QueuedFrame>,
    bytes: usize,
    last_delivered_seq: i64,
    ended: bool,
    closed: bool,
}

struct QueuedFrame {
    frame: String,
    seq: Option<i64>,
}

impl Subscription {
    /// `cursor` supplies the resume position; `lastSeq` never reports less
    /// than the cursor the client started from.
    #[must_use]
    pub fn new(id: String, cursor: Option<ReplayCursor>) -> Self {
        let last_seq = cursor.as_ref().map_or(-1, |(_, seq)| *seq);
        Self {
            id,
            shared: Arc::new(Shared {
                state: Mutex::new(QueueState {
                    last_delivered_seq: last_seq,
                    ..QueueState::default()
                }),
                wake: Notify::new(),
            }),
        }
    }

    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Last sequence handed to the writer (`lastSeq` of end notifications).
    #[must_use]
    pub fn last_seq(&self) -> i64 {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .last_delivered_seq
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .closed
    }

    /// Next frame for the writer, or `None` once the connection is closed and
    /// the queue is drained.
    pub async fn recv_frame(&self) -> Option<String> {
        loop {
            let notified = self.shared.wake.notified();
            {
                let mut state = self
                    .shared
                    .state
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                if let Some(queued) = state.frames.pop_front() {
                    state.bytes -= queued.frame.len();
                    if let Some(seq) = queued.seq {
                        state.last_delivered_seq = next_cursor(state.last_delivered_seq, seq);
                    }
                    return Some(queued.frame);
                }
                if state.closed {
                    return None;
                }
            }
            notified.await;
        }
    }

    /// Best-effort end notification. If the queue is full, buffered frames are
    /// dropped so the notification still gets through.
    pub fn end(&self, reason: EndReason) {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if state.ended || state.closed {
            return;
        }
        clear_frames(&mut state);
        push_ended(self.id(), &mut state, reason);
        drop(state);
        self.shared.wake.notify_one();
    }

    /// Signal the writer to stop. Buffered frames are discarded unless a
    /// terminal end frame is already queued: shutdown must still deliver it.
    pub fn close(&self) {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if !state.ended {
            clear_frames(&mut state);
        }
        state.closed = true;
        drop(state);
        self.shared.wake.notify_one();
    }

    /// Enqueue one frame. On overflow, replace the whole queue with a single
    /// `event.subscription.ended` and stop the feed; if even that cannot be
    /// queued, mark the connection closed.
    fn push_frame(&self, frame: String, seq: Option<i64>) -> bool {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if state.ended {
            // Anything after an end notification means the repair did not
            // take; the connection must go away.
            state.closed = true;
            drop(state);
            self.shared.wake.notify_one();
            return false;
        }
        if state.closed {
            return false;
        }
        if state.frames.len() >= SUBSCRIPTION_MAX_FRAMES
            || state.bytes.saturating_add(frame.len()) > SUBSCRIPTION_MAX_BYTES
        {
            clear_frames(&mut state);
            push_ended(self.id(), &mut state, EndReason::Backpressure);
            drop(state);
            self.shared.wake.notify_one();
            return false;
        }
        state.bytes += frame.len();
        state.frames.push_back(QueuedFrame { frame, seq });
        drop(state);
        self.shared.wake.notify_one();
        true
    }
}

impl FeedSink for Subscription {
    async fn send(&self, item: FeedItem) -> bool {
        match item {
            // `server.connected` belongs to the SSE wire only; RPC handshakes
            // with `hello` instead.
            FeedItem::Connected => true,
            FeedItem::Event(env) => {
                let durable = env.durable.as_ref().map(|durable| durable.seq);
                let seq = durable.unwrap_or_else(|| self.last_seq());
                // Serialize the envelope by borrow: a `to_value` round trip
                // would deep-copy every event payload on the hot path.
                let frame = match serde_json::to_string(&EventEmit {
                    jsonrpc: "2.0",
                    method: "event.emit",
                    params: EventEmitParams {
                        subscription_id: &self.id,
                        seq,
                        event: env.as_ref(),
                        stop_reason: stop_reason(&env.kind),
                    },
                }) {
                    Ok(frame) => frame,
                    Err(error) => {
                        tracing::warn!(%error, event_type = %env.kind, "failed to encode event notification");
                        return true;
                    }
                };
                self.push_frame(frame, durable)
            }
            FeedItem::Heartbeat => {
                let frame = json!({
                    "jsonrpc": "2.0",
                    "method": "event.heartbeat",
                    "params": {
                        "subscriptionID": self.id,
                        "lastSeq": self.last_seq(),
                    },
                })
                .to_string();
                self.push_frame(frame, None)
            }
            FeedItem::Ended(reason) => {
                self.end(reason);
                true
            }
        }
    }
}

#[derive(Serialize)]
struct EventEmit<'a> {
    jsonrpc: &'static str,
    method: &'static str,
    params: EventEmitParams<'a>,
}

#[derive(Serialize)]
struct EventEmitParams<'a> {
    #[serde(rename = "subscriptionID")]
    subscription_id: &'a str,
    seq: i64,
    event: &'a EventEnvelope<Value>,
    #[serde(rename = "stopReason", skip_serializing_if = "Option::is_none")]
    stop_reason: Option<&'static str>,
}

fn clear_frames(state: &mut QueueState) {
    state.frames.clear();
    state.bytes = 0;
}

/// Queue a final end frame; a frame larger than the byte budget closes the
/// connection because not even the repair notification can be delivered.
fn push_ended(id: &str, state: &mut QueueState, reason: EndReason) {
    if state.closed || state.ended {
        return;
    }
    let frame = subscription_ended_frame(id, reason, state.last_delivered_seq);
    if frame.len() > SUBSCRIPTION_MAX_BYTES {
        state.closed = true;
        return;
    }
    let bytes = frame.len();
    state.frames.push_back(QueuedFrame { frame, seq: None });
    state.bytes = bytes;
    state.ended = true;
}

/// JSON-RPC notification pinned by the reconnect contract.
#[must_use]
pub fn subscription_ended_frame(id: &str, reason: EndReason, last_seq: i64) -> String {
    json!({
        "jsonrpc": "2.0",
        "method": "event.subscription.ended",
        "params": {
            "subscriptionID": id,
            "reason": reason.as_str(),
            "lastSeq": last_seq,
        },
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    use ox_core::event_bus::EventBus;
    use ox_db::Db;
    use ox_schema::event::DurableEnvelope;
    use ox_schema::event::SessionEventData;
    use std::sync::Mutex as StdMutex;
    use tokio::sync::mpsc;
    use tokio::time::timeout;

    fn envelope(seq: Option<i64>) -> EventEnvelope<Value> {
        EventEnvelope {
            id: "evt_test".to_owned(),
            created: 0,
            kind: "session.step.ended".to_owned(),
            data: json!({}),
            durable: seq.map(|seq| DurableEnvelope {
                aggregate_id: "s1".to_owned(),
                seq,
                version: 1,
            }),
            location: None,
            metadata: None,
        }
    }

    struct RecordingSink {
        events: StdMutex<Vec<EventEnvelope<Value>>>,
        observed: mpsc::UnboundedSender<()>,
        stop: CancellationToken,
    }

    impl FeedSink for RecordingSink {
        async fn send(&self, item: FeedItem) -> bool {
            if let FeedItem::Event(env) = item {
                let mut events = self
                    .events
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                events.push(*env);
                let count = events.len();
                drop(events);
                let _ = self.observed.send(());
                if count == 4 {
                    self.stop.cancel();
                }
            }
            true
        }
    }

    async fn publish_rename(bus: &EventBus, title: &str) {
        bus.publish(SessionEventData::SessionRenamed {
            session_id: "s1".to_owned(),
            title: title.to_owned(),
        })
        .await
        .expect("publish durable event");
    }

    #[tokio::test]
    async fn feed_replays_after_exclusive_then_forwards_live_without_dups() {
        let db = Db::open_in_memory().await.expect("in-memory database");
        let bus = EventBus::new(db);
        publish_rename(&bus, "one").await;
        publish_rename(&bus, "two").await;
        publish_rename(&bus, "three").await;
        publish_rename(&bus, "four").await;

        let stop = CancellationToken::new();
        let (observed, mut ticks) = mpsc::unbounded_channel::<()>();
        let sink = RecordingSink {
            events: StdMutex::new(Vec::new()),
            observed,
            stop: stop.clone(),
        };
        let task = tokio::spawn({
            let bus = bus.clone();
            async move {
                event_feed(
                    bus,
                    FeedOptions {
                        period: Duration::from_secs(60),
                        cursor: Some(("s1".to_owned(), 0)),
                        only: Some("s1".to_owned()),
                        types: None,
                        connected: false,
                        follow: true,
                        match_ephemeral_session: true,
                        stop,
                    },
                    &sink,
                )
                .await;
                sink.events.into_inner().unwrap_or_default()
            }
        });

        for _ in 0..3 {
            timeout(Duration::from_secs(5), ticks.recv())
                .await
                .expect("replay frame arrives")
                .expect("recording sink is alive");
        }
        publish_rename(&bus, "five").await;
        timeout(Duration::from_secs(5), ticks.recv())
            .await
            .expect("live frame arrives")
            .expect("recording sink is alive");
        let events = timeout(Duration::from_secs(5), task)
            .await
            .expect("feed stops on cancellation")
            .expect("feed task joins");
        let seqs: Vec<i64> = events
            .iter()
            .map(|env| env.durable.as_ref().expect("durable").seq)
            .collect();
        assert_eq!(
            seqs,
            vec![1, 2, 3, 4],
            "exclusive replay then live, no duplicates"
        );
    }

    #[tokio::test]
    async fn replay_report_counts_delivered_events() {
        let db = Db::open_in_memory().await.expect("in-memory database");
        let bus = EventBus::new(db);
        publish_rename(&bus, "one").await;
        publish_rename(&bus, "two").await;

        let (observed, _ticks) = mpsc::unbounded_channel::<()>();
        let sink = RecordingSink {
            events: StdMutex::new(Vec::new()),
            observed,
            stop: CancellationToken::new(),
        };
        let (report_tx, report_rx) = oneshot::channel();
        event_feed_with_report(
            bus.clone(),
            FeedOptions {
                period: Duration::from_secs(60),
                cursor: Some(("s1".to_owned(), 0)),
                only: Some("s1".to_owned()),
                types: None,
                connected: false,
                follow: false,
                match_ephemeral_session: true,
                stop: CancellationToken::new(),
            },
            Some(report_tx),
            &sink,
        )
        .await;
        let report = report_rx.await.expect("replay report is sent");
        let log = bus
            .event_log("s1", 0, REPLAY_PAGE)
            .await
            .expect("event log is readable");
        let expected = (
            log.len(),
            log.last()
                .and_then(|env| env.durable.as_ref().map(|durable| durable.seq))
                .unwrap_or(-1),
        );
        assert_eq!(report, expected, "replay count is measured, not fabricated");
    }

    #[tokio::test]
    async fn replay_after_skips_earlier_seq() {
        let db = Db::open_in_memory().await.expect("in-memory database");
        let bus = EventBus::new(db);
        publish_rename(&bus, "one").await;
        publish_rename(&bus, "two").await;
        publish_rename(&bus, "three").await;

        let (observed, _ticks) = mpsc::unbounded_channel::<()>();
        let sink = RecordingSink {
            events: StdMutex::new(Vec::new()),
            observed,
            stop: CancellationToken::new(),
        };
        event_feed(
            bus,
            FeedOptions {
                period: Duration::from_secs(60),
                cursor: Some(("s1".to_owned(), 1)),
                only: Some("s1".to_owned()),
                types: None,
                connected: false,
                follow: false,
                match_ephemeral_session: true,
                stop: CancellationToken::new(),
            },
            &sink,
        )
        .await;
        let events = sink.events.into_inner().unwrap_or_default();
        assert_eq!(events.len(), 1, "only seq greater than after is replayed");
        assert_eq!(events[0].durable.as_ref().expect("durable").seq, 2);
    }

    #[tokio::test]
    async fn replay_advances_past_pages_filtered_out_by_type() {
        let db = Db::open_in_memory().await.expect("in-memory database");
        let bus = EventBus::new(db);
        for _ in 0..(REPLAY_PAGE + 2) {
            publish_rename(&bus, "filtered").await;
        }

        let (observed, _ticks) = mpsc::unbounded_channel::<()>();
        let sink = RecordingSink {
            events: StdMutex::new(Vec::new()),
            observed,
            stop: CancellationToken::new(),
        };
        let (report_tx, report_rx) = oneshot::channel();
        timeout(
            Duration::from_secs(10),
            event_feed_with_report(
                bus,
                FeedOptions {
                    period: Duration::from_secs(60),
                    cursor: Some(("s1".to_owned(), 0)),
                    only: Some("s1".to_owned()),
                    types: Some(vec!["unmatched.kind".to_owned()]),
                    connected: false,
                    follow: false,
                    match_ephemeral_session: true,
                    stop: CancellationToken::new(),
                },
                Some(report_tx),
                &sink,
            ),
        )
        .await
        .expect("a fully filtered replay terminates instead of rereading one page");
        let report = report_rx.await.expect("replay report is sent");
        assert_eq!(report, (0, -1), "no envelope was delivered");
    }

    #[test]
    fn ephemeral_session_matching_is_adapter_scoped() {
        let mut direct = envelope(None);
        direct.kind = "permission.asked".to_owned();
        direct.data = json!({ "sessionID": "s1" });
        assert!(matches_session(&direct, Some("s1"), true));
        assert!(
            !matches_session(&direct, Some("s1"), false),
            "SSE keeps its durable-only session filter"
        );
        assert!(!matches_session(&direct, Some("other"), true));

        let mut nested = envelope(None);
        nested.kind = "form.created".to_owned();
        nested.data = json!({ "form": { "sessionID": "s1" } });
        assert!(matches_session(&nested, Some("s1"), true));
        assert!(
            !matches_session(&nested, Some("s1"), false),
            "SSE drops ephemeral envelopes regardless of nested session id"
        );
    }

    #[test]
    fn cursor_and_replay_window_are_monotonic() {
        assert_eq!(next_cursor(4, 2), 4);
        assert_eq!(next_cursor(4, 9), 9);
        let replayed: ReplayCursor = ("s1".to_owned(), 7);
        assert!(dropped_by_replay(&envelope(Some(7)), Some(&replayed)));
        assert!(dropped_by_replay(&envelope(Some(3)), Some(&replayed)));
        assert!(!dropped_by_replay(&envelope(Some(8)), Some(&replayed)));
        assert!(!dropped_by_replay(&envelope(None), Some(&replayed)));
        assert!(!dropped_by_replay(&envelope(Some(7)), None));
    }

    #[test]
    fn reconnect_sources_exclude_ephemeral_deltas() {
        for kind in REBUILD_EVENT_KINDS {
            assert!(is_rebuild_event(kind), "{kind} is durable reconnect truth");
            assert!(!is_ephemeral_delta(kind), "{kind} is not a delta");
        }
        for method in REBUILD_READ_METHODS {
            assert!(
                method.starts_with("session."),
                "{method} is an RPC read method"
            );
        }
        for kind in [
            "session.text.delta",
            "session.tool.input.delta",
            "session.step.streamed",
        ] {
            assert!(is_ephemeral_delta(kind), "{kind} is render-only");
            assert!(
                !is_rebuild_event(kind),
                "{kind} needs no replay after reconnect"
            );
        }
    }

    #[tokio::test]
    async fn subscription_overflow_ends_then_closes() {
        let sub = Subscription::new("sub_1".to_owned(), Some(("s1".to_owned(), 3)));
        for seq in 4..=(4 + SUBSCRIPTION_MAX_FRAMES as i64 - 1) {
            assert!(
                FeedSink::send(&sub, FeedItem::Event(Box::new(envelope(Some(seq))))).await,
                "frame {seq} fits the bounded queue"
            );
        }
        assert!(
            !FeedSink::send(&sub, FeedItem::Event(Box::new(envelope(Some(9999))))).await,
            "overflow stops the feed"
        );
        let frame = timeout(Duration::from_secs(5), sub.recv_frame())
            .await
            .expect("end notification is queued")
            .expect("subscription is still readable");
        let end: Value = serde_json::from_str(&frame).expect("end frame is JSON");
        assert_eq!(end["method"], "event.subscription.ended");
        assert_eq!(end["params"]["subscriptionID"], "sub_1");
        assert_eq!(end["params"]["reason"], "backpressure");
        assert_eq!(end["params"]["lastSeq"], 3, "no frame was delivered yet");
        assert!(
            !FeedSink::send(&sub, FeedItem::Event(Box::new(envelope(Some(10_000))))).await,
            "a second overflow cannot enqueue"
        );
        assert!(sub.is_closed(), "undeliverable end closes the connection");
    }

    #[tokio::test]
    async fn close_after_end_preserves_shutdown_notification() {
        let sub = Subscription::new("sub_shutdown".to_owned(), None);
        assert!(
            FeedSink::send(&sub, FeedItem::Ended(EndReason::Shutdown)).await,
            "end frame is queued"
        );
        sub.close();
        let frame = timeout(Duration::from_secs(5), sub.recv_frame())
            .await
            .expect("end frame survives close")
            .expect("subscription is readable after close");
        let end: Value = serde_json::from_str(&frame).expect("end frame is JSON");
        assert_eq!(end["method"], "event.subscription.ended");
        assert_eq!(end["params"]["reason"], "shutdown");
        assert!(
            timeout(Duration::from_secs(5), sub.recv_frame())
                .await
                .expect("closed subscription resolves")
                .is_none(),
            "no frames remain after the end notification"
        );
    }

    #[tokio::test]
    async fn ended_reports_last_delivered_seq_and_shutdown_reason() {
        let sub = Subscription::new("sub_2".to_owned(), Some(("s1".to_owned(), 0)));
        assert!(FeedSink::send(&sub, FeedItem::Event(Box::new(envelope(Some(5))))).await);
        let emitted: Value = serde_json::from_str(&sub.recv_frame().await.expect("event frame"))
            .expect("emit is JSON");
        assert_eq!(
            emitted,
            json!({
                "jsonrpc": "2.0",
                "method": "event.emit",
                "params": {
                    "subscriptionID": "sub_2",
                    "seq": 5,
                    "event": envelope(Some(5)),
                },
            })
        );
        assert_eq!(sub.last_seq(), 5);

        assert!(FeedSink::send(&sub, FeedItem::Ended(EndReason::Shutdown)).await);
        let frame = sub.recv_frame().await.expect("shutdown frame");
        let end: Value = serde_json::from_str(&frame).expect("end frame is JSON");
        assert_eq!(end["params"]["reason"], "shutdown");
        assert_eq!(end["params"]["lastSeq"], 5);
        assert_eq!(
            subscription_ended_frame("sub_2", EndReason::Backpressure, 5),
            json!({
                "jsonrpc": "2.0",
                "method": "event.subscription.ended",
                "params": {
                    "subscriptionID": "sub_2",
                    "reason": "backpressure",
                    "lastSeq": 5,
                },
            })
            .to_string()
        );
    }
}
