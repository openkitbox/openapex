//! Local socket binding, peer identity, NDJSON framing, and connection loop.
//!
//! Handlers for dispatched methods live in `bridge`, subscriptions in `stream`,
//! and the route table in `methods`. This module owns the socket and the wire:
//! it parses frames, enforces the request/notification split, and routes each
//! call to the right owner. The shutdown hook only cancels a token; each
//! connection emits its own terminal subscription notification before exit.

use std::collections::HashSet;
use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::future::Future;
use std::io::{self, ErrorKind};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use ox_schema::id::now_millis;
use salvo::Service;
use serde_json::Map;
use serde_json::Value;
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::WriteHalf;
use tokio::io::split;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::api::AppState;

use super::bridge;
use super::frame::{FrameDecoder, FrameError, parse_frame};
use super::methods;
use super::protocol::{
    CANCEL_METHOD, CancelEffect, ErrorCode, METHODS, PROTOCOL, RequestId, RequestState, RpcError,
    VERSION, cancel_effect, cancel_id, classify, error_response, ok_response,
    reject_unknown_fields, reject_unknown_params, validate_hello_params,
};
use super::stream::{EndReason, FeedOptions, Subscription, event_feed_with_report};

/// Socket file name under `<ox home>/run`, separate from the HTTP/SSE socket.
pub const RPC_SOCKET_NAME: &str = "ox-rpc.sock";
const LOCK_NAME: &str = ".ox-rpc.lock";
const PROBE_TIMEOUT: Duration = Duration::from_secs(1);

/// Work spawned for one accepted connection or for the shutdown hook.
pub type HookFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;
/// Per-connection entry point supplied by the composition layer.
pub type ConnectionHandler = Arc<dyn Fn(UnixStream) -> HookFuture + Send + Sync>;
/// Called once after accepting stops and before accepted work is drained.
pub type ShutdownHook = Arc<dyn Fn() -> HookFuture + Send + Sync>;

/// Default path of the RPC socket. Callers that need isolation pass their own
/// path to [`RpcServer::bind`].
#[must_use]
pub fn rpc_socket_path() -> PathBuf {
    ox_schema::paths::run_dir().join(RPC_SOCKET_NAME)
}

/// Owns an exclusive RPC socket until [`RpcServer::serve`] ends (or until the
/// bound server is dropped without serving).
pub struct RpcServer {
    listener: UnixListener,
    socket: SocketGuard,
    stop: CancellationToken,
}

impl RpcServer {
    /// Bind `path` after proving that any existing socket is dead and still
    /// the same inode that was probed. A live socket or a changed inode is
    /// refused rather than unlinked.
    pub async fn bind(path: &Path) -> io::Result<Self> {
        check_peer_cred_support()?;
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .ok_or_else(|| {
                io::Error::new(
                    ErrorKind::InvalidInput,
                    "rpc socket path has no parent directory",
                )
            })?;
        if !parent.exists() {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(parent)?;
        }
        let parent_meta = fs::metadata(parent)?;
        if !parent_meta.is_dir() || parent_meta.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "rpc socket directory must be private (0700)",
            ));
        }

        let lock = acquire_lock(&parent.join(LOCK_NAME))?;
        match fs::symlink_metadata(path) {
            Ok(previous) => {
                if !previous.file_type().is_socket() {
                    return Err(io::Error::new(
                        ErrorKind::AlreadyExists,
                        "rpc socket path is not a socket",
                    ));
                }
                match tokio::time::timeout(PROBE_TIMEOUT, UnixStream::connect(path)).await {
                    Ok(Err(error)) if error.kind() == ErrorKind::ConnectionRefused => {}
                    Ok(Err(error)) => return Err(error),
                    Ok(Ok(_)) => {
                        return Err(io::Error::new(
                            ErrorKind::AddrInUse,
                            "rpc socket is still accepting connections",
                        ));
                    }
                    Err(_) => {
                        return Err(io::Error::new(
                            ErrorKind::TimedOut,
                            "rpc socket liveness probe timed out",
                        ));
                    }
                }
                let current = fs::symlink_metadata(path)?;
                if !current.file_type().is_socket()
                    || current.dev() != previous.dev()
                    || current.ino() != previous.ino()
                {
                    return Err(io::Error::new(
                        ErrorKind::AlreadyExists,
                        "rpc socket changed during the liveness probe",
                    ));
                }
                fs::remove_file(path)?;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }

        let listener = UnixListener::bind(path)?;
        let bound = fs::symlink_metadata(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        let socket = SocketGuard {
            path: path.to_owned(),
            dev: bound.dev(),
            inode: bound.ino(),
            lock,
        };
        Ok(Self {
            listener,
            socket,
            stop: CancellationToken::new(),
        })
    }

    /// Token that ends the accept loop; cloning it does not transfer socket
    /// ownership. Cancelling while accepted work is running still lets that
    /// work drain before the socket is unlinked.
    #[must_use]
    pub fn stop_token(&self) -> CancellationToken {
        self.stop.clone()
    }

    /// Accept connections until [`Self::stop_token`] is cancelled, then run
    /// `shutdown`, drain accepted work, and unlink the socket in that order.
    pub async fn serve(self, handler: ConnectionHandler, shutdown: ShutdownHook) -> io::Result<()> {
        let Self {
            listener,
            socket,
            stop,
        } = self;
        let local_uid = effective_uid();
        let mut accepted = JoinSet::new();

        loop {
            tokio::select! {
                () = stop.cancelled() => break,
                incoming = listener.accept() => {
                    match incoming {
                        Ok((stream, _)) => match peer_uid(&stream) {
                            Ok(uid) if uid == local_uid => {
                                accepted.spawn(handler(stream));
                            }
                            Ok(uid) => {
                                tracing::warn!(peer_uid = uid, %local_uid, "rejecting rpc peer with another uid");
                            }
                            Err(error) => {
                                tracing::warn!(%error, "rejecting rpc peer with unknown credentials");
                            }
                        },
                        Err(error) => {
                            tracing::warn!(%error, "rpc accept failed; shutting down");
                            break;
                        }
                    }
                }
            }
        }

        // The listening fd stops before subscribers are told, while the socket
        // file stays available for clients that are already being drained.
        drop(listener);
        shutdown().await;
        while let Some(result) = accepted.join_next().await {
            if let Err(error) = result {
                tracing::warn!(%error, "rpc connection failed while draining");
            }
        }
        drop(socket);
        Ok(())
    }
}

const HEARTBEAT: Duration = Duration::from_secs(15);
/// Smaller than a subscription's 1024-frame budget: a slow socket must fill
/// this channel first so backpressure reaches the subscription queue.
const WRITER_QUEUE: usize = 64;
/// Best-effort grace period for draining the terminal frames on shutdown.
const WRITER_DRAIN: Duration = Duration::from_secs(2);
/// Replay must not hold a `event.subscribe` call open forever if its feed
/// task cannot report; the connection fails closed instead.
const REPLAY_REPORT_TIMEOUT: Duration = Duration::from_secs(2);
static SUBSCRIPTION_SEQ: AtomicU64 = AtomicU64::new(1);

type DirectoryCache = Arc<Mutex<Option<String>>>;
type Writer = mpsc::Sender<String>;
type PendingCalls = Arc<Mutex<std::collections::HashMap<RequestId, CancellationToken>>>;

const COMPLETED_LIMIT: usize = 1024;

/// Bounded FIFO of recently completed request ids. The set answers `cancel`
/// without letting a long-lived connection accumulate ids forever.
#[derive(Default)]
struct CompletedCalls {
    order: VecDeque<RequestId>,
    ids: HashSet<RequestId>,
}

impl CompletedCalls {
    fn insert(&mut self, id: RequestId) {
        if self.ids.insert(id.clone()) {
            self.order.push_back(id);
        }
        while self.order.len() > COMPLETED_LIMIT
            && let Some(oldest) = self.order.pop_front()
        {
            self.ids.remove(&oldest);
        }
    }

    fn contains(&self, id: &RequestId) -> bool {
        self.ids.contains(id)
    }
}

type SharedCompletedCalls = Arc<Mutex<CompletedCalls>>;

/// Immutable inputs shared by spawned HTTP dispatch tasks.
#[derive(Clone)]
struct RequestContext {
    service: Arc<Service>,
    state: AppState,
    directory: DirectoryCache,
}

impl RequestContext {
    async fn call(
        &self,
        name: &str,
        params: Option<&Map<String, Value>>,
    ) -> Result<Value, RpcError> {
        let empty = Map::new();
        let params = params.unwrap_or(&empty);
        let prepared = bridge::prepare(name, params)?;
        let directory = self
            .directory
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
            .ok_or_else(|| RpcError::new(ErrorCode::InvalidParams))?;
        let encoded = bridge::percent_encode_header(&directory);
        let call = prepared.call(&encoded);
        let mut response = bridge::dispatch(&self.service, call)
            .await
            .map_err(|_| RpcError::new(ErrorCode::InvalidParams))?;
        bridge::response_result(&mut response, name).await
    }
}

struct SubscriptionHandle {
    subscription: Subscription,
    stop: CancellationToken,
}

struct Connection {
    context: RequestContext,
    writer: Option<Writer>,
    writer_stop: CancellationToken,
    subscriptions: std::collections::HashMap<String, SubscriptionHandle>,
    pending: PendingCalls,
    completed: SharedCompletedCalls,
    shutdown: CancellationToken,
}

impl Connection {
    async fn send(&self, frame: Value) -> bool {
        let Some(writer) = &self.writer else {
            return false;
        };
        let frame = frame.to_string();
        tokio::select! {
            result = writer.send(frame) => result.is_ok(),
            () = self.writer_stop.cancelled() => false,
        }
    }

    async fn hello(&mut self, params: Option<&Map<String, Value>>) -> Result<Value, RpcError> {
        let params = params.ok_or_else(|| RpcError::new(ErrorCode::InvalidParams))?;
        validate_hello_params(params)?;
        let directory = params
            .get("location")
            .and_then(Value::as_object)
            .and_then(|location| location.get("directory"))
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::new(ErrorCode::InvalidParams))?;
        let location = methods::hello_location(directory, &self.context.state)
            .await
            .map_err(|error| RpcError {
                code: ErrorCode::InvalidParams,
                data: Some(json!({ "field": error.data.field })),
            })?;
        let value =
            serde_json::to_value(location).map_err(|_| RpcError::new(ErrorCode::InternalError))?;
        *self
            .context
            .directory
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(directory.to_owned());
        let methods: Vec<&str> = METHODS
            .iter()
            .copied()
            .filter(|method| *method != CANCEL_METHOD)
            .collect();
        Ok(json!({
            "protocol": PROTOCOL,
            "version": VERSION,
            "server": { "version": env!("CARGO_PKG_VERSION") },
            "capabilities": {
                "methods": methods,
                "event.resume": true,
                "request.cancel": "notification",
            },
            "location": value,
        }))
    }

    async fn subscribe(&mut self, params: Option<&Map<String, Value>>) -> Result<Value, RpcError> {
        let params = params.ok_or_else(|| RpcError::new(ErrorCode::InvalidParams))?;
        reject_unknown_params(params, &["after", "filter", "session"])?;
        let filter = match params.get("filter") {
            None | Some(Value::Null) => None,
            Some(Value::Object(filter)) => {
                reject_unknown_fields(filter, &["session", "types"])?;
                Some(filter)
            }
            Some(_) => {
                return Err(RpcError::new(ErrorCode::InvalidParams).with_field("params.filter"));
            }
        };
        let session = params.get("session").and_then(Value::as_str).or_else(|| {
            filter
                .and_then(|filter| filter.get("session"))
                .and_then(Value::as_str)
        });
        if params.contains_key("session")
            && filter.is_some_and(|filter| filter.contains_key("session"))
        {
            return Err(RpcError::new(ErrorCode::InvalidParams).with_field("params.session"));
        }
        // -1 means no replay cursor; a non-negative `after` needs a session.
        let after = match params.get("after") {
            None | Some(Value::Null) => -1,
            Some(Value::Number(number)) => number.as_i64().ok_or_else(|| {
                RpcError::new(ErrorCode::InvalidParams).with_field("params.after")
            })?,
            Some(_) => {
                return Err(RpcError::new(ErrorCode::InvalidParams).with_field("params.after"));
            }
        };
        if after >= 0 && session.is_none() {
            return Err(RpcError::new(ErrorCode::InvalidParams).with_field("params.session"));
        }
        if after < -1 {
            return Err(RpcError::new(ErrorCode::InvalidParams).with_field("params.after"));
        }
        let types = filter
            .and_then(|filter| filter.get("types"))
            .map(|types| {
                types
                    .as_array()
                    .and_then(|types| {
                        types
                            .iter()
                            .map(|kind| kind.as_str().map(str::to_owned))
                            .collect::<Option<Vec<_>>>()
                    })
                    .ok_or_else(|| {
                        RpcError::new(ErrorCode::InvalidParams).with_field("params.filter.types")
                    })
            })
            .transpose()?;

        let request_id = SUBSCRIPTION_SEQ.fetch_add(1, Ordering::Relaxed);
        let id = format!("sub_{}_{}", now_millis(), request_id);
        // No `after` means live-only: keep the session filter but never replay
        // the durable log, so the replay report stays at (0, 0).
        let cursor = if after >= 0 {
            session.map(|session| (session.to_owned(), after))
        } else {
            None
        };
        let subscription = Subscription::new(id.clone(), cursor.clone());
        let stop = CancellationToken::new();
        let subscription_for_feed = subscription.clone();
        let bus = self.context.state.bus.clone();
        let stop_for_feed = stop.clone();
        let subscription_for_writer = subscription.clone();
        let writer = self.writer.clone().expect("writer is live while reading");
        let writer_stop = self.writer_stop.clone();
        let only = session.map(str::to_owned);
        let (report_tx, report_rx) = oneshot::channel();
        tokio::spawn(async move {
            event_feed_with_report(
                bus,
                FeedOptions {
                    period: HEARTBEAT,
                    cursor,
                    only,
                    types,
                    connected: false,
                    follow: true,
                    match_ephemeral_session: true,
                    stop: stop_for_feed,
                },
                Some(report_tx),
                &subscription_for_feed,
            )
            .await;
        });
        tokio::spawn(async move {
            loop {
                let frame = tokio::select! {
                    () = writer_stop.cancelled() => break,
                    frame = subscription_for_writer.recv_frame() => frame,
                };
                let Some(frame) = frame else {
                    break;
                };
                let sent = tokio::select! {
                    () = writer_stop.cancelled() => false,
                    result = writer.send(frame) => result.is_ok(),
                };
                if !sent {
                    break;
                }
            }
        });
        let report = match tokio::time::timeout(REPLAY_REPORT_TIMEOUT, report_rx).await {
            Ok(Ok((count, seq))) => Ok((count, seq.max(0))),
            Ok(Err(error)) => Err(format!("replay report failed: {error}")),
            Err(error) => Err(format!("replay report timed out: {error}")),
        };
        let (replayed, latest_seq) = match report {
            Ok(report) => report,
            Err(reason) => {
                stop.cancel();
                subscription.close();
                tracing::warn!(%reason, "replay report unavailable; subscription is closed");
                return Err(RpcError::new(ErrorCode::InternalError));
            }
        };
        self.subscriptions
            .insert(id.clone(), SubscriptionHandle { subscription, stop });
        Ok(json!({ "subscriptionID": id, "latestSeq": latest_seq, "replayed": replayed }))
    }

    fn unsubscribe(&self, params: Option<&Map<String, Value>>) -> Result<Value, RpcError> {
        let params = params.ok_or_else(|| RpcError::new(ErrorCode::InvalidParams))?;
        reject_unknown_params(params, &["subscriptionID"])?;
        let id = params
            .get("subscriptionID")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::new(ErrorCode::InvalidParams))?;
        if self.subscriptions.contains_key(id) {
            // Ownership stays with the connection loop, which cancels and
            // closes the subscription after this borrow ends.
            Ok(json!({ "subscriptionID": id }))
        } else {
            Err(RpcError::new(ErrorCode::InvalidParams))
        }
    }

    fn cancel(&self, params: Option<&Map<String, Value>>) {
        let Some(params) = params else {
            return;
        };
        let Ok(id) = cancel_id(params) else {
            return;
        };
        let key = RequestId::from(id);
        tracing::debug!(request = key.as_str(), "request.cancel");
        let state = if self
            .pending
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .contains_key(&key)
        {
            RequestState::Pending
        } else if self
            .completed
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .contains(&key)
        {
            RequestState::Completed
        } else {
            RequestState::Unknown
        };
        if cancel_effect(state) != CancelEffect::Cancel {
            return;
        }
        if let Some(token) = self
            .pending
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&key)
        {
            token.cancel();
        }
    }

    fn spawn_call(&mut self, id: Value, name: &str, params: Option<Map<String, Value>>) -> bool {
        let key = RequestId::from(&id);
        let token = CancellationToken::new();
        {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if pending.contains_key(&key) {
                return false;
            }
            // Register before spawn so a cancel arriving immediately after the
            // request frame is read cannot miss the in-flight call.
            pending.insert(key.clone(), token.clone());
        }
        let context = self.context.clone();
        let writer = self.writer.clone().expect("writer is live while reading");
        let writer_stop = self.writer_stop.clone();
        let pending = Arc::clone(&self.pending);
        let completed = Arc::clone(&self.completed);
        let name = name.to_owned();
        let task_key = key.clone();
        let task = tokio::spawn(async move {
            let outcome = tokio::select! {
                () = token.cancelled() => None,
                () = writer_stop.cancelled() => None,
                result = context.call(&name, params.as_ref()) => Some(result),
            };
            let frame = match outcome {
                Some(Ok(result)) => Some(ok_response(&id, result)),
                Some(Err(error)) => Some(error_response(Some(&id), error)),
                None => None,
            };
            let replied = if let Some(frame) = frame {
                let frame = frame.to_string();
                tokio::select! {
                    () = writer_stop.cancelled() => false,
                    result = writer.send(frame) => result.is_ok(),
                }
            } else {
                false
            };
            pending
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .remove(&task_key);
            if replied {
                completed
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .insert(task_key);
            }
        });
        drop(task);
        true
    }

    fn end_subscriptions(&self) {
        for handle in self.subscriptions.values() {
            handle.subscription.end(EndReason::Shutdown);
            handle.stop.cancel();
        }
    }

    fn cleanup(&mut self) {
        for (_, handle) in self.subscriptions.drain() {
            handle.stop.cancel();
            handle.subscription.close();
        }
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        for token in pending.values() {
            token.cancel();
        }
        pending.clear();
        drop(pending);
        self.writer = None;
    }
}

/// Serve one accepted connection until the client closes or the composition
/// shuts down. Frames are parsed once; dispatched calls run concurrently so a
/// `request.cancel` can reach an in-flight request on the same socket.
pub(crate) async fn serve_connection(
    stream: UnixStream,
    service: Arc<Service>,
    state: AppState,
    shutdown: CancellationToken,
) {
    let directory: DirectoryCache = Arc::new(Mutex::new(None));
    let context = RequestContext {
        service,
        state,
        directory,
    };
    let (writer_tx, writer_rx) = mpsc::channel::<String>(WRITER_QUEUE);
    let writer_stop = CancellationToken::new();
    let (mut reader, write) = split(stream);
    let mut writer_task = tokio::spawn(writer_loop(writer_rx, write, writer_stop.clone()));
    let mut connection = Connection {
        context,
        writer: Some(writer_tx),
        writer_stop: writer_stop.clone(),
        subscriptions: std::collections::HashMap::new(),
        pending: Arc::new(Mutex::new(std::collections::HashMap::new())),
        completed: Arc::new(Mutex::new(CompletedCalls::default())),
        shutdown,
    };
    let mut decoder = FrameDecoder::new();
    let mut buffer = [0u8; 8192];

    loop {
        tokio::select! {
            () = connection.shutdown.cancelled() => {
                break;
            }
            read = reader.read(&mut buffer) => match read {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    let lines = match decoder.push(&buffer[..count]) {
                        Ok(lines) => lines,
                        Err(error) => {
                            if !connection.send(error_response(None, frame_error(error))).await
                                || error.must_close()
                            {
                                break;
                            }
                            continue;
                        }
                    };
                    for line in lines {
                        let value = match parse_frame(&line) {
                            Ok(value) => value,
                            Err(error) => {
                                if !connection.send(error_response(None, frame_error(error))).await
                                    || error.must_close()
                                {
                                    break;
                                }
                                continue;
                            }
                        };
                        if !handle_frame(&mut connection, &value).await {
                            break;
                        }
                    }
                }
            },
        }
    }

    connection.end_subscriptions();
    connection.cleanup();
    drop(connection);
    if tokio::time::timeout(WRITER_DRAIN, &mut writer_task)
        .await
        .is_err()
    {
        writer_stop.cancel();
    }
    let _ = writer_task.await;
}

/// Returns `false` when the connection must close.
async fn handle_frame(connection: &mut Connection, value: &Value) -> bool {
    let incoming = match classify(value) {
        Ok(incoming) => incoming,
        Err(error) => {
            let id = value
                .get("id")
                .filter(|id| id.is_string() || id.is_number());
            return connection.send(error_response(id, error)).await;
        }
    };
    let name = incoming.method().to_owned();
    let id = incoming.id().cloned();
    let params = incoming.params().cloned();
    let expects_response = incoming.expects_response();
    let handshaked = connection
        .context
        .directory
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .is_some();

    if !expects_response {
        if handshaked && name == CANCEL_METHOD {
            connection.cancel(params.as_ref());
        }
        return true;
    }

    let Some(id) = id else {
        return true;
    };
    if !handshaked && name != "hello" {
        return connection
            .send(error_response(
                Some(&id),
                RpcError::new(ErrorCode::InvalidRequest),
            ))
            .await;
    }
    let result = match name.as_str() {
        "hello" => connection.hello(params.as_ref()).await,
        "event.subscribe" => connection.subscribe(params.as_ref()).await,
        "event.unsubscribe" => {
            let result = connection.unsubscribe(params.as_ref());
            if result.is_ok()
                && let Some(params) = params.as_ref()
                && let Some(id) = params.get("subscriptionID").and_then(Value::as_str)
                && let Some(handle) = connection.subscriptions.remove(id)
            {
                handle.stop.cancel();
                handle.subscription.close();
            }
            result
        }
        _ => {
            if !connection.spawn_call(id.clone(), &name, params) {
                return connection
                    .send(error_response(
                        Some(&id),
                        RpcError::new(ErrorCode::InvalidParams),
                    ))
                    .await;
            }
            return true;
        }
    };
    connection
        .send(match result {
            Ok(result) => ok_response(&id, result),
            Err(error) => error_response(Some(&id), error),
        })
        .await
}

fn frame_error(error: FrameError) -> RpcError {
    let code = match error.rpc_code() {
        -32700 => ErrorCode::ParseError,
        -32600 => ErrorCode::InvalidRequest,
        _ => ErrorCode::InternalError,
    };
    RpcError::new(code)
}

async fn writer_loop(
    mut receiver: mpsc::Receiver<String>,
    mut write: WriteHalf<UnixStream>,
    stop: CancellationToken,
) {
    loop {
        let frame = tokio::select! {
            () = stop.cancelled() => break,
            frame = receiver.recv() => match frame {
                Some(frame) => frame,
                None => break,
            },
        };
        let written = tokio::select! {
            () = stop.cancelled() => false,
            result = write_frame(&mut write, &frame) => result.is_ok(),
        };
        if !written {
            break;
        }
    }
}

async fn write_frame(write: &mut WriteHalf<UnixStream>, frame: &str) -> io::Result<()> {
    write.write_all(frame.as_bytes()).await?;
    write.write_all(b"\n").await?;
    write.flush().await
}

/// Unlinks only the socket this process actually bound. The lock file is
/// deliberately never removed: unlinking it would let a second process lock a
/// fresh inode while the first still owns the socket.
struct SocketGuard {
    path: PathBuf,
    dev: u64,
    inode: u64,
    lock: File,
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let ours = fs::symlink_metadata(&self.path).is_ok_and(|meta| {
            meta.file_type().is_socket() && meta.dev() == self.dev && meta.ino() == self.inode
        });
        if ours {
            let _ = fs::remove_file(&self.path);
        }
        let _ = self.lock.unlock();
    }
}

fn acquire_lock(path: &Path) -> io::Result<File> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(io::Error::new(
                ErrorKind::AlreadyExists,
                "rpc socket lock path is not a regular file",
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    let held = lock.metadata()?;
    let current = fs::symlink_metadata(path)?;
    if !current.file_type().is_file() || current.dev() != held.dev() || current.ino() != held.ino()
    {
        return Err(io::Error::new(
            ErrorKind::AlreadyExists,
            "rpc socket lock changed while opening",
        ));
    }
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(TryLockError::WouldBlock) => Err(io::Error::new(
            ErrorKind::AddrInUse,
            "another server owns the rpc socket",
        )),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

fn effective_uid() -> libc::uid_t {
    // SAFETY: geteuid takes no arguments, has no preconditions and only reads
    // the process's effective uid.
    unsafe { libc::geteuid() }
}

#[cfg(target_os = "macos")]
fn peer_uid(stream: &UnixStream) -> io::Result<libc::uid_t> {
    use std::os::fd::AsRawFd;

    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    // SAFETY: `stream` holds a connected socket fd for the whole call and the
    // two out-parameters are valid for the duration; getpeereid writes only
    // those two scalars and returns -1 with errno on failure.
    let result = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}

#[cfg(target_os = "linux")]
fn peer_uid(stream: &UnixStream) -> io::Result<libc::uid_t> {
    use std::mem::size_of;
    use std::os::fd::AsRawFd;

    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` is initialized and `len` is its exact size, so getsockopt
    // writes no more bytes than the buffer holds. `cred` is read only after a
    // successful call that returned the full structure size.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &raw mut len,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    let Ok(len) = usize::try_from(len) else {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "SO_PEERCRED returned an invalid credential length",
        ));
    };
    if len != size_of::<libc::ucred>() {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "SO_PEERCRED returned a short credential",
        ));
    }
    Ok(cred.uid)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn peer_uid(_stream: &UnixStream) -> io::Result<libc::uid_t> {
    Err(io::Error::new(
        ErrorKind::Unsupported,
        "peer uid verification is not implemented on this platform",
    ))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn check_peer_cred_support() -> io::Result<()> {
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn check_peer_cred_support() -> io::Result<()> {
    Err(io::Error::new(
        ErrorKind::Unsupported,
        "rpc socket requires peer uid verification on this platform",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::stream::FeedItem;
    use crate::rpc::stream::FeedSink;
    use crate::rpc::stream::SUBSCRIPTION_MAX_FRAMES;
    use ox_schema::event::DurableEnvelope;
    use ox_schema::event::EventEnvelope;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::{mpsc, watch};

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(tag: &str) -> Self {
            let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
            let path = home
                .join(".ox")
                .join("tmp")
                .join(format!("rpc-server-{tag}-{}", rand::random::<u64>()));
            fs::create_dir_all(&path).expect("create isolated test dir");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
                .expect("make isolated test dir private");
            Self(path)
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    async fn next_log(rx: &mut mpsc::UnboundedReceiver<&'static str>) -> &'static str {
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("log arrives within deadline")
            .expect("log channel stays open")
    }

    fn durable_event(seq: i64) -> EventEnvelope<Value> {
        EventEnvelope {
            id: format!("evt_{seq}"),
            created: 0,
            kind: "session.step.ended".to_owned(),
            data: json!({}),
            durable: Some(DurableEnvelope {
                aggregate_id: "s1".to_owned(),
                seq,
                version: 1,
            }),
            location: None,
            metadata: None,
        }
    }

    #[tokio::test]
    async fn bounded_writer_preserves_subscription_backpressure() {
        let subscription = Subscription::new("sub_bp".to_owned(), Some(("s1".to_owned(), 0)));
        let (writer_tx, mut writer_rx) = mpsc::channel::<String>(1);
        writer_tx
            .send("blocker".to_owned())
            .await
            .expect("the single writer slot is occupied");
        let stop = CancellationToken::new();
        let (taken_tx, mut taken_rx) = mpsc::unbounded_channel::<()>();
        let pump = {
            let subscription = subscription.clone();
            let stop = stop.clone();
            tokio::spawn(async move {
                let mut announced = false;
                loop {
                    let frame = tokio::select! {
                        () = stop.cancelled() => break,
                        frame = subscription.recv_frame() => frame,
                    };
                    let Some(frame) = frame else {
                        break;
                    };
                    if !announced {
                        let _ = taken_tx.send(());
                        announced = true;
                    }
                    let sent = tokio::select! {
                        () = stop.cancelled() => false,
                        result = writer_tx.send(frame) => result.is_ok(),
                    };
                    if !sent {
                        break;
                    }
                }
            })
        };

        assert!(
            FeedSink::send(&subscription, FeedItem::Event(Box::new(durable_event(0)))).await,
            "the first frame is queued"
        );
        tokio::time::timeout(Duration::from_secs(5), taken_rx.recv())
            .await
            .expect("pump took the first frame")
            .expect("pump stays alive");
        tokio::task::yield_now().await;

        let mut overflowed = false;
        let mut seq = 1;
        while seq <= (SUBSCRIPTION_MAX_FRAMES + 10) as i64 {
            if !FeedSink::send(&subscription, FeedItem::Event(Box::new(durable_event(seq)))).await {
                overflowed = true;
                break;
            }
            seq += 1;
        }
        assert!(
            overflowed,
            "a full bounded writer must backpressure into the subscription queue"
        );
        assert!(
            !FeedSink::send(
                &subscription,
                FeedItem::Event(Box::new(durable_event(seq + 1)))
            )
            .await,
            "a terminal frame closes the feed instead of draining into the writer"
        );

        stop.cancel();
        pump.await.expect("pump task joins on cancellation");
        assert_eq!(
            writer_rx.try_recv().ok().as_deref(),
            Some("blocker"),
            "the original frame is still the only frame in the writer"
        );
        assert!(
            writer_rx.try_recv().is_err(),
            "no extra frame entered the writer"
        );

        let frame = tokio::time::timeout(Duration::from_secs(5), subscription.recv_frame())
            .await
            .expect("terminal frame is preserved")
            .expect("terminal frame is readable after close");
        let end: Value = serde_json::from_str(&frame).expect("end frame is JSON");
        assert_eq!(end["method"], "event.subscription.ended");
        assert_eq!(end["params"]["reason"], "backpressure");
        assert!(subscription.is_closed());
    }

    #[test]
    fn completed_ids_are_bounded() {
        let mut completed = CompletedCalls::default();
        for n in 0..COMPLETED_LIMIT + 10 {
            completed.insert(RequestId::from(&json!(format!("r{n}"))));
        }
        assert_eq!(completed.order.len(), COMPLETED_LIMIT);
        assert_eq!(completed.ids.len(), COMPLETED_LIMIT);
        assert!(
            !completed.contains(&RequestId::from(&json!("r0"))),
            "oldest id was evicted"
        );
        let newest = RequestId::from(&json!(format!("r{}", COMPLETED_LIMIT + 9)));
        assert!(completed.contains(&newest), "newest id is retained");
    }

    #[tokio::test]
    async fn bind_is_private_and_only_reclaims_a_dead_unchanged_socket() {
        let dir = TestDir::new("bind");
        let path = dir.join(RPC_SOCKET_NAME);

        let server = RpcServer::bind(&path).await.expect("bind rpc socket");
        let bound = fs::symlink_metadata(&path).expect("socket exists");
        assert!(
            bound.file_type().is_socket(),
            "rpc endpoint must be a socket"
        );
        assert_eq!(
            bound.permissions().mode() & 0o777,
            0o600,
            "socket must be 0600"
        );
        let parent = fs::metadata(&dir.0).expect("parent exists");
        assert_eq!(
            parent.permissions().mode() & 0o777,
            0o700,
            "parent must be 0700"
        );
        drop(server);
        assert!(
            fs::symlink_metadata(&path).is_err(),
            "dropping the server unlinks its socket"
        );

        let stale = UnixListener::bind(&path).expect("create stale socket");
        let stale_meta = fs::symlink_metadata(&path).expect("stale metadata");
        drop(stale);
        let server = RpcServer::bind(&path).await.expect("reclaim stale socket");
        let fresh = fs::symlink_metadata(&path).expect("fresh metadata");
        assert_ne!(fresh.ino(), stale_meta.ino(), "stale socket is replaced");
        drop(server);

        let live = UnixListener::bind(&path).expect("create live socket");
        let live_meta = fs::symlink_metadata(&path).expect("live metadata");
        let error = RpcServer::bind(&path)
            .await
            .err()
            .expect("a live socket must not be removed");
        assert_eq!(
            error.kind(),
            ErrorKind::AddrInUse,
            "live probe fails closed"
        );
        let after = fs::symlink_metadata(&path).expect("live socket survives");
        assert_eq!(
            (after.dev(), after.ino()),
            (live_meta.dev(), live_meta.ino()),
            "live socket inode is untouched"
        );
        drop(live);

        fs::set_permissions(&dir.0, fs::Permissions::from_mode(0o755))
            .expect("loosen parent permissions");
        let error = RpcServer::bind(&dir.join("other.sock"))
            .await
            .err()
            .expect("a non-private parent must be refused");
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        fs::set_permissions(&dir.0, fs::Permissions::from_mode(0o700))
            .expect("restore parent permissions");
    }

    #[tokio::test]
    async fn shutdown_stops_accept_then_notifies_then_drains_then_unlinks() {
        let dir = TestDir::new("shutdown");
        let path = dir.join(RPC_SOCKET_NAME);
        let server = RpcServer::bind(&path).await.expect("bind rpc socket");
        let stop = server.stop_token();

        let (log_tx, mut log_rx) = mpsc::unbounded_channel::<&'static str>();
        let (release_tx, release_rx) = watch::channel(false);
        let handler_log = log_tx.clone();
        let handler: ConnectionHandler = Arc::new(move |mut stream| {
            let log = handler_log.clone();
            let mut release = release_rx.clone();
            Box::pin(async move {
                let mut byte = [0u8; 1];
                let _ = stream.read(&mut byte).await;
                log.send("request-start").expect("log channel open");
                while !*release.borrow() {
                    release.changed().await.expect("release channel open");
                }
                log.send("request-end").expect("log channel open");
            })
        });
        let hook_log = log_tx.clone();
        let hook: ShutdownHook = Arc::new(move || {
            let log = hook_log.clone();
            Box::pin(async move {
                log.send("shutdown-hook").expect("log channel open");
            })
        });

        let task = tokio::spawn(async move { server.serve(handler, hook).await });
        let mut client = UnixStream::connect(&path)
            .await
            .expect("connect to rpc socket");
        client.write_all(b"x").await.expect("send request byte");
        assert_eq!(next_log(&mut log_rx).await, "request-start");

        stop.cancel();
        assert_eq!(next_log(&mut log_rx).await, "shutdown-hook");
        assert!(log_rx.try_recv().is_err(), "hook runs before the drain");
        assert!(
            fs::symlink_metadata(&path).is_ok(),
            "socket stays until accepted work drains"
        );
        assert_eq!(
            UnixStream::connect(&path)
                .await
                .err()
                .map(|error| error.kind()),
            Some(ErrorKind::ConnectionRefused),
            "accept loop stopped before the hook ran"
        );

        release_tx.send(true).expect("handler holds a receiver");
        let result = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("server finishes within deadline");
        result
            .expect("server task completes")
            .expect("serve succeeds");
        assert_eq!(next_log(&mut log_rx).await, "request-end");
        assert!(
            fs::symlink_metadata(&path).is_err(),
            "socket is unlinked after the drain"
        );
    }
}
