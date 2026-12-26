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
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

use crate::api::AppState;

use super::bridge;
use super::frame::{FrameDecoder, FrameError, parse_frame};
use super::methods;
use super::protocol::{
    CANCEL_METHOD, CancelEffect, ErrorCode, PROTOCOL, RequestId, RequestState, RpcError, VERSION,
    cancel_effect, cancel_id, classify, error_response, ok_response, reject_unknown_fields,
    reject_unknown_params, validate_hello_params,
};
use super::stream::{EndReason, FeedOptions, Subscription, event_feed_with_report};
use super::transport::{Incoming, RpcTransport, UnixTransport, WebSocketTransport};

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
        Self::bind_with_stop(path, CancellationToken::new()).await
    }

    /// Bind `path` using an externally controlled cancellation token (for
    /// example, a child of [`crate::runtime::Runtime::stop`]) so closing
    /// admissions immediately stops accepting and drains connections.
    pub async fn bind_with_stop(path: &Path, stop: CancellationToken) -> io::Result<Self> {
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
            stop,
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
    text: Option<Arc<ox_llm::plain_text_service::DevelopmentTextService>>,
}

fn closing_rpc_error() -> RpcError {
    RpcError {
        code: ErrorCode::InternalError,
        data: Some(json!({ "message": "server is shutting down" })),
    }
}

impl RequestContext {
    async fn call(
        &self,
        name: &str,
        params: Option<&Map<String, Value>>,
    ) -> Result<Value, RpcError> {
        if self.state.is_closing() {
            return Err(closing_rpc_error());
        }
        let empty = Map::new();
        let params = params.unwrap_or(&empty);
        if name == "catalog.list" {
            return bridge::catalog_list(&self.state, Some(params)).await;
        }
        if name == "development.text" {
            use ox_llm::plain_text_service::{TextRequest, TextServiceError};
            let service = self
                .text
                .as_ref()
                .ok_or_else(|| RpcError::new(ErrorCode::MethodNotFound))?;
            let request: TextRequest = serde_json::from_value(Value::Object(params.clone()))
                .map_err(|_| RpcError::new(ErrorCode::InvalidParams))?;
            let response = service.generate(request).await.map_err(|error| RpcError {
                code: match error {
                    TextServiceError::InvalidInput => ErrorCode::InvalidParams,
                    TextServiceError::Busy => ErrorCode::Conflict,
                    _ => ErrorCode::InternalError,
                },
                data: Some(json!({"reason": error.to_string()})),
            })?;
            return serde_json::to_value(response)
                .map_err(|_| RpcError::new(ErrorCode::InternalError));
        }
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
    feed_task: JoinHandle<()>,
    forward_task: JoinHandle<()>,
}

async fn stop_and_join_subscription(
    mut handle: SubscriptionHandle,
    cancel_writer_on_timeout: Option<&CancellationToken>,
) {
    handle.stop.cancel();
    handle.subscription.close();
    if tokio::time::timeout(WRITER_DRAIN, &mut handle.feed_task)
        .await
        .is_err()
    {
        handle.feed_task.abort();
        let _ = handle.feed_task.await;
    }
    if tokio::time::timeout(WRITER_DRAIN, &mut handle.forward_task)
        .await
        .is_err()
    {
        if let Some(writer_stop) = cancel_writer_on_timeout {
            writer_stop.cancel();
        }
        handle.forward_task.abort();
        let _ = handle.forward_task.await;
    }
}

struct Connection {
    context: RequestContext,
    writer: Option<Writer>,
    writer_stop: CancellationToken,
    subscriptions: std::collections::HashMap<String, SubscriptionHandle>,
    call_tasks: JoinSet<()>,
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
        if self.context.state.is_closing() {
            return Err(closing_rpc_error());
        }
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
        let methods: Vec<&str> = methods::exposed_method_names()
            .filter(|method| {
                *method != CANCEL_METHOD
                    && (*method != "development.text" || self.context.text.is_some())
            })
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
        if self.context.state.is_closing() {
            return Err(closing_rpc_error());
        }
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
        let Some(writer) = self.writer.clone() else {
            return Err(closing_rpc_error());
        };
        let writer_stop = self.writer_stop.clone();
        let only = session.map(str::to_owned);
        let (report_tx, report_rx) = oneshot::channel();
        let feed_task = tokio::spawn(async move {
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
        let forward_task = tokio::spawn(async move {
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
                stop_and_join_subscription(
                    SubscriptionHandle {
                        subscription,
                        stop,
                        feed_task,
                        forward_task,
                    },
                    None,
                )
                .await;
                tracing::warn!(%reason, "replay report unavailable; subscription is closed");
                return Err(RpcError::new(ErrorCode::InternalError));
            }
        };
        self.subscriptions.insert(
            id.clone(),
            SubscriptionHandle {
                subscription,
                stop,
                feed_task,
                forward_task,
            },
        );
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
        while self.call_tasks.try_join_next().is_some() {}
        let Some(writer) = self.writer.clone() else {
            return false;
        };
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
        let writer_stop = self.writer_stop.clone();
        let pending = Arc::clone(&self.pending);
        let completed = Arc::clone(&self.completed);
        let name = name.to_owned();
        let task_key = key.clone();
        self.call_tasks.spawn(async move {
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
        true
    }

    fn end_subscriptions(&self) {
        for handle in self.subscriptions.values() {
            handle.subscription.end(EndReason::Shutdown);
            handle.stop.cancel();
        }
    }

    async fn cleanup(&mut self) {
        {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            for token in pending.values() {
                token.cancel();
            }
            pending.clear();
        }
        let handles: Vec<SubscriptionHandle> = self
            .subscriptions
            .drain()
            .map(|(_, handle)| handle)
            .collect();
        for handle in handles {
            stop_and_join_subscription(handle, Some(&self.writer_stop)).await;
        }
        if tokio::time::timeout(WRITER_DRAIN, async {
            while let Some(result) = self.call_tasks.join_next().await {
                if let Err(error) = result {
                    tracing::warn!(%error, "rpc call task failed during connection cleanup");
                }
            }
        })
        .await
        .is_err()
        {
            self.writer_stop.cancel();
            self.call_tasks.abort_all();
            while self.call_tasks.join_next().await.is_some() {}
        }
        self.writer = None;
    }
}

/// Serve one accepted WebSocket through the shared RPC connection core.
pub(crate) async fn serve_websocket(socket: salvo::websocket::WebSocket, state: AppState) {
    let service = Arc::new(Service::new(crate::api::build_router(state.clone())));
    let shutdown = state.runtime.stop().child_token();
    serve_transport(
        WebSocketTransport::new(socket),
        service,
        state,
        shutdown,
        None,
    )
    .await;
}

/// Serve one accepted Unix connection through the shared transport-independent
/// RPC connection core. Frames are parsed once; dispatched calls run
/// concurrently so a `request.cancel` can reach an in-flight request.
pub(crate) async fn serve_connection(
    stream: UnixStream,
    service: Arc<Service>,
    state: AppState,
    shutdown: CancellationToken,
    text: Option<Arc<ox_llm::plain_text_service::DevelopmentTextService>>,
) {
    serve_transport(UnixTransport::new(stream), service, state, shutdown, text).await;
}

async fn serve_transport<T: RpcTransport>(
    transport: T,
    service: Arc<Service>,
    state: AppState,
    shutdown: CancellationToken,
    text: Option<Arc<ox_llm::plain_text_service::DevelopmentTextService>>,
) {
    let directory: DirectoryCache = Arc::new(Mutex::new(None));
    let context = RequestContext {
        service,
        state,
        directory,
        text,
    };
    let (incoming_tx, mut incoming_rx) = mpsc::channel(WRITER_QUEUE);
    let (writer_tx, writer_rx) = mpsc::channel::<String>(WRITER_QUEUE);
    let transport_stop = CancellationToken::new();
    let writer_stop = CancellationToken::new();
    let mut transport_task = tokio::spawn(transport.run(
        incoming_tx,
        writer_rx,
        transport_stop.clone(),
        writer_stop.clone(),
    ));
    let mut connection = Connection {
        context,
        writer: Some(writer_tx),
        writer_stop: writer_stop.clone(),
        subscriptions: std::collections::HashMap::new(),
        call_tasks: JoinSet::new(),
        pending: Arc::new(Mutex::new(std::collections::HashMap::new())),
        completed: Arc::new(Mutex::new(CompletedCalls::default())),
        shutdown,
    };
    let mut decoder = FrameDecoder::new();
    let mut transport_open = true;

    while transport_open {
        tokio::select! {
            () = connection.shutdown.cancelled() => break,
            incoming = incoming_rx.recv() => {
                let Some(incoming) = incoming else { break };
                match incoming {
                    Incoming::Closed => transport_open = false,
                    Incoming::Binary => {
                        let _ = connection
                            .send(error_response(None, RpcError::new(ErrorCode::InvalidRequest)))
                            .await;
                        break;
                    }
                    Incoming::Bytes(chunk) => {
                        let lines = match decoder.push(&chunk) {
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
                        let mut keep_open = true;
                        for line in lines {
                            let value = match parse_frame(&line) {
                                Ok(value) => value,
                                Err(error) => {
                                    if !connection.send(error_response(None, frame_error(error))).await
                                        || error.must_close()
                                    {
                                        keep_open = false;
                                        break;
                                    }
                                    continue;
                                }
                            };
                            if !handle_frame(&mut connection, &value).await {
                                keep_open = false;
                                break;
                            }
                        }
                        if !keep_open {
                            break;
                        }
                    }
                }
            }
        }
    }

    connection.end_subscriptions();
    connection.cleanup().await;
    drop(connection);
    transport_stop.cancel();
    if tokio::time::timeout(WRITER_DRAIN, &mut transport_task)
        .await
        .is_err()
    {
        writer_stop.cancel();
        transport_stop.cancel();
        transport_task.abort();
        let _ = transport_task.await;
    }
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
    if handshaked && name == "hello" {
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
                stop_and_join_subscription(handle, None).await;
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
