//! Transport: the local JSON-RPC client used by the TUI. Nothing here knows
//! how anything is rendered.
//!
//! Wire contract (evidence: `crates/ox-server/src/rpc/`): one JSON object per
//! line over a Unix socket, at most 16 MiB per line, no batches. The first
//! request must be `hello`, which binds the requested directory to the
//! connection; later requests carry only `method` and `params`. Responses are
//! correlated by numeric `id`; notifications arrive on the same connection
//! and are fanned out to one event receiver.
//!
//! The socket is never bound or unlinked by the client: `RpcServer::bind`
//! owns that lifecycle. `default_socket_path()` mirrors the server's path,
//! while `connect` accepts an explicit path so callers and tests can isolate
//! the socket under their own home.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::task::JoinHandle;

/// Server-side protocol constants, pinned here so a wire change is explicit.
const PROTOCOL: &str = "ox-local-rpc";
const VERSION: i64 = 1;
const CLIENT_NAME: &str = "ox-tui";
/// Largest allowed frame, excluding the trailing newline.
pub const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;
const READ_CHUNK: usize = 64 * 1024;
const EMIT: &str = "event.emit";
const HEARTBEAT: &str = "event.heartbeat";
const ENDED: &str = "event.subscription.ended";

/// One decoded event frame (flattened envelope). Shape is stable: `app.rs`
/// consumes these directly.
#[derive(Debug)]
pub struct Frame {
    /// Durable sequence number; `None` when the event is not durable.
    pub seq: Option<i64>,
    /// Durable aggregate (session) identity, when present.
    pub aggregate_id: Option<String>,
    /// Event type string, e.g. `session.text.delta`.
    pub kind: String,
    /// Event payload (`data` member of the envelope).
    pub data: Value,
}

/// A client-visible RPC error (`error` member of a JSON-RPC response).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcError {
    fn closed() -> Self {
        Self {
            code: -32000,
            message: "RPC connection closed".to_owned(),
        }
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "RPC {}: {}", self.code, self.message)
    }
}

impl std::error::Error for RpcError {}

/// A framing fault. `TooLong` is fatal; the other variants are protocol-level
/// responses with their numeric JSON-RPC code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    TooLong,
    InvalidJson,
    Batch,
    InvalidRequest,
}

impl FrameError {
    #[must_use]
    pub fn code(self) -> i64 {
        match self {
            Self::TooLong | Self::InvalidJson => -32700,
            Self::Batch | Self::InvalidRequest => -32600,
        }
    }

    #[must_use]
    pub fn message(self) -> &'static str {
        match self {
            Self::TooLong => "frame exceeds 16 MiB limit",
            Self::InvalidJson => "invalid JSON frame",
            Self::Batch => "batch frames are not supported",
            Self::InvalidRequest => "expected a JSON object frame",
        }
    }

    fn must_close(self) -> bool {
        matches!(self, Self::TooLong)
    }
}

impl From<FrameError> for RpcError {
    fn from(fault: FrameError) -> Self {
        Self {
            code: fault.code(),
            message: fault.message().to_owned(),
        }
    }
}

/// Buffers socket bytes until newline-delimited frames are complete.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    pending: Vec<u8>,
}

impl FrameDecoder {
    /// Empty decoder; callers feed chunks with [`FrameDecoder::push`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Return every complete line in `chunk`, without its newline. A partial
    /// trailing line stays buffered until a later `push`.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<Vec<u8>>, FrameError> {
        let mut lines = Vec::new();
        let mut rest = chunk;
        while let Some(index) = rest.iter().position(|byte| *byte == b'\n') {
            self.pending.extend_from_slice(&rest[..index]);
            if self.pending.len() > MAX_LINE_BYTES {
                self.pending.clear();
                return Err(FrameError::TooLong);
            }
            lines.push(std::mem::take(&mut self.pending));
            rest = &rest[index + 1..];
        }
        self.pending.extend_from_slice(rest);
        if self.pending.len() > MAX_LINE_BYTES {
            self.pending.clear();
            return Err(FrameError::TooLong);
        }
        Ok(lines)
    }
}

/// Parse one complete line as a single JSON-RPC object.
pub fn parse_frame(line: &[u8]) -> Result<Value, FrameError> {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let value: Value = serde_json::from_slice(line).map_err(|_| FrameError::InvalidJson)?;
    if value.is_array() {
        return Err(FrameError::Batch);
    }
    if !value.is_object() {
        return Err(FrameError::InvalidRequest);
    }
    Ok(value)
}

/// Golden `hello` params. The server rejects any extra field, so keep this as
/// the single place that builds them.
#[must_use]
pub fn hello_params(directory: &str) -> Value {
    json!({
        "protocol": PROTOCOL,
        "version": VERSION,
        "client": { "name": CLIENT_NAME, "version": env!("CARGO_PKG_VERSION") },
        "location": { "directory": directory },
    })
}

/// Default RPC socket path (`<ox home>/run/ox-rpc.sock`). `ox_schema` resolves
/// the home once, so an isolated test process can set it before connecting.
#[must_use]
pub fn default_socket_path() -> PathBuf {
    ox_schema::paths::run_dir().join("ox-rpc.sock")
}

type Pending = Arc<StdMutex<HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>>>;
type EventSink = Arc<Mutex<Option<mpsc::UnboundedSender<Frame>>>>;

/// A connected RPC client. `call` is safe from multiple tasks: each request
/// gets its own id and oneshot, and one writer task owns the socket's write
/// half so frames cannot interleave.
pub struct RpcClient {
    outbound: mpsc::UnboundedSender<Vec<u8>>,
    pending: Pending,
    events: EventSink,
    next_id: AtomicU64,
    directory: String,
    handshaked: bool,
    _writer: JoinHandle<()>,
    _reader: JoinHandle<()>,
}

impl RpcClient {
    /// Connect to `path` and perform the mandatory `hello` handshake. The
    /// directory echoed by the server becomes [`RpcClient::resolved_directory`].
    pub async fn connect(path: &Path, directory: &str) -> Result<Self> {
        let stream = UnixStream::connect(path)
            .await
            .with_context(|| format!("ox-tui: cannot connect RPC socket {}", path.display()))?;
        let (reader, writer) = stream.into_split();
        let pending: Pending = Arc::new(StdMutex::new(HashMap::new()));
        let events: EventSink = Arc::new(Mutex::new(None));
        let (outbound, inbound) = mpsc::unbounded_channel();
        let writer_task = tokio::spawn(write_loop(writer, inbound));
        let reader_task =
            tokio::spawn(read_loop(reader, Arc::clone(&pending), Arc::clone(&events)));
        let mut client = Self {
            outbound,
            pending,
            events,
            next_id: AtomicU64::new(0),
            directory: directory.to_owned(),
            handshaked: false,
            _writer: writer_task,
            _reader: reader_task,
        };
        let hello = client
            .request("hello", hello_params(directory))
            .await
            .context("ox-tui: RPC hello failed")??;
        let resolved = hello
            .get("location")
            .and_then(|location| location.get("directory"))
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("ox-tui: hello result has no location.directory"))?;
        client.directory = resolved.to_owned();
        client.handshaked = true;
        Ok(client)
    }

    /// Directory echoed by the server at handshake time.
    #[must_use]
    pub fn resolved_directory(&self) -> &str {
        &self.directory
    }

    /// Call one RPC method with object params. A response `error` surfaces as
    /// an [`RpcError`] carrying its numeric code and message.
    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        if !self.handshaked {
            return Err(anyhow!("hello must be the first RPC request"));
        }
        Ok(self.request(method, params).await??)
    }

    /// Subscribe to one session's events and take ownership of the matching
    /// notification stream. `after = -1` means live-only; a non-negative
    /// cursor replays durable events after that sequence.
    pub async fn subscribe(&self, session: &str, after: i64) -> Result<EventStream> {
        // Install the sink before sending the request. A server may deliver
        // notifications in the same read batch as the `event.subscribe`
        // response; installing afterwards would drop those frames. The
        // receiver stays local across the await so no shared field is needed.
        let (sender, receiver) = mpsc::unbounded_channel();
        {
            let mut events = self.events.lock().await;
            if events.is_some() {
                return Err(anyhow!("an event subscription is already active"));
            }
            *events = Some(sender);
        }
        let result = match self
            .call(
                "event.subscribe",
                json!({ "session": session, "after": after }),
            )
            .await
        {
            Ok(result) => result,
            Err(error) => {
                self.events.lock().await.take();
                return Err(error);
            }
        };
        let subscription_id = result
            .get("subscriptionID")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("event.subscribe result has no subscriptionID"))?
            .to_owned();
        let latest_seq = result
            .get("latestSeq")
            .and_then(Value::as_i64)
            .unwrap_or(-1);
        let replayed = result.get("replayed").and_then(Value::as_i64).unwrap_or(0);
        Ok(EventStream {
            receiver,
            subscription_id,
            latest_seq,
            replayed,
        })
    }

    /// Unsubscribe `subscription_id` and clear the local event sink so a new
    /// subscription can be installed immediately (session switch). The sink
    /// is cleared even when the server call fails: the stream is being
    /// abandoned either way.
    pub async fn unsubscribe(&self, subscription_id: &str) -> Result<()> {
        let result = self
            .call(
                "event.unsubscribe",
                serde_json::json!({ "subscriptionID": subscription_id }),
            )
            .await;
        self.events.lock().await.take();
        result.map(|_| ())
    }

    /// Send a request and wait for its matching response.
    async fn request(&self, method: &str, params: Value) -> Result<Result<Value, RpcError>> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (sender, receiver) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(id, sender);
        let mut wire = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .context("encoding RPC request failed")?;
        wire.push(b'\n');
        if self.outbound.send(wire).is_err() {
            self.pending
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .remove(&id);
            return Err(anyhow!("RPC writer stopped before request was sent"));
        }
        match receiver.await {
            Ok(result) => Ok(result),
            Err(_) => Err(anyhow!("RPC connection closed before response {id}")),
        }
    }
}

impl Drop for RpcClient {
    fn drop(&mut self) {
        self._writer.abort();
        self._reader.abort();
    }
}

/// Notification stream returned by [`RpcClient::subscribe`]. `next` keeps the
/// old `EventStream::next().await` shape used by the app loop.
pub struct EventStream {
    receiver: mpsc::UnboundedReceiver<Frame>,
    pub subscription_id: String,
    pub latest_seq: i64,
    pub replayed: i64,
}

impl EventStream {
    /// Next event frame, or `None` once a subscription end has been delivered
    /// and drained (the app loop then reconnects from `lastSeq`).
    pub async fn next(&mut self) -> Result<Option<Frame>> {
        Ok(self.receiver.recv().await)
    }

    #[must_use]
    pub fn subscription_id(&self) -> &str {
        &self.subscription_id
    }

    #[must_use]
    pub fn latest_seq(&self) -> i64 {
        self.latest_seq
    }

    #[must_use]
    pub fn replayed(&self) -> i64 {
        self.replayed
    }
}

async fn write_loop(mut writer: OwnedWriteHalf, mut inbound: mpsc::UnboundedReceiver<Vec<u8>>) {
    while let Some(wire) = inbound.recv().await {
        if writer.write_all(&wire).await.is_err() {
            break;
        }
    }
}

async fn read_loop(mut reader: OwnedReadHalf, pending: Pending, events: EventSink) {
    let mut decoder = FrameDecoder::new();
    let mut buffer = vec![0u8; READ_CHUNK];
    loop {
        let count = match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(count) => count,
        };
        let lines = match decoder.push(&buffer[..count]) {
            Ok(lines) => lines,
            Err(fault) => {
                fail_all(&pending, fault.into());
                if fault.must_close() {
                    break;
                }
                continue;
            }
        };
        for line in lines {
            let value = match parse_frame(&line) {
                Ok(value) => value,
                Err(fault) => {
                    fail_all(&pending, fault.into());
                    if fault.must_close() {
                        return;
                    }
                    continue;
                }
            };
            dispatch(value, &pending, &events).await;
        }
    }
    fail_all(&pending, RpcError::closed());
    events.lock().await.take();
}

fn fail_all(pending: &Pending, error: RpcError) {
    let senders = std::mem::take(&mut *pending.lock().unwrap_or_else(|poison| poison.into_inner()));
    for sender in senders.into_values() {
        let _ = sender.send(Err(error.clone()));
    }
}

/// Route one frame to a pending caller or to the event stream. Responses are
/// moved out of the parsed value so payloads are not copied.
async fn dispatch(mut value: Value, pending: &Pending, events: &EventSink) {
    let id = value
        .as_object()
        .and_then(|object| object.get("id"))
        .and_then(Value::as_u64);
    if let Some(id) = id {
        let Some(object) = value.as_object_mut() else {
            return;
        };
        let outcome = if let Some(error) = object.remove("error") {
            Err(RpcError {
                code: error.get("code").and_then(Value::as_i64).unwrap_or(-32603),
                message: error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("RPC error")
                    .to_owned(),
            })
        } else if let Some(result) = object.remove("result") {
            Ok(result)
        } else {
            return;
        };
        let sender = pending
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&id);
        if let Some(sender) = sender {
            let _ = sender.send(outcome);
        }
        return;
    }
    let Some(frame) = frame_from_notification(&value).ok().flatten() else {
        return;
    };
    let ended = frame.kind == ENDED;
    if let Some(sender) = events.lock().await.clone() {
        let _ = sender.send(frame);
    }
    if ended {
        // Dropping the only sender closes the receiver after the end frame,
        // so `EventStream::next` can report the end without a timeout.
        events.lock().await.take();
    }
}

/// Decode one server notification into a `Frame`. Heartbeats and unknown
/// methods produce no frame; `event.subscription.ended` carries `lastSeq` in
/// both its `seq` and its data so the app can resume from it.
pub fn frame_from_notification(value: &Value) -> Result<Option<Frame>> {
    let Some(method) = value.get("method").and_then(Value::as_str) else {
        return Ok(None);
    };
    match method {
        HEARTBEAT => Ok(None),
        EMIT => {
            let params = value
                .get("params")
                .ok_or_else(|| anyhow!("{EMIT} notification has no params"))?;
            let event = params
                .get("event")
                .ok_or_else(|| anyhow!("{EMIT} notification has no event"))?;
            let kind = event
                .get("type")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("{EMIT} event has no string type"))?
                .to_owned();
            let durable = event.get("durable");
            let seq = durable
                .and_then(|durable| durable.get("seq"))
                .and_then(Value::as_i64);
            let aggregate_id = durable
                .and_then(|durable| durable.get("aggregateID"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let data = event.get("data").cloned().unwrap_or(Value::Null);
            Ok(Some(Frame {
                seq,
                aggregate_id,
                kind,
                data,
            }))
        }
        ENDED => {
            let params = value
                .get("params")
                .ok_or_else(|| anyhow!("{ENDED} notification has no params"))?;
            Ok(Some(Frame {
                seq: params.get("lastSeq").and_then(Value::as_i64),
                aggregate_id: None,
                kind: method.to_owned(),
                data: params.clone(),
            }))
        }
        _ => Ok(None),
    }
}
