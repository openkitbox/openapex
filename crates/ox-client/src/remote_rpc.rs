//! Minimal WebSocket JSON-RPC client for the remote ox control endpoint.
//!
//! This module owns only the wire transport. It does not model sessions or
//! events: responses are returned to the request that owns their id, while
//! server notifications are published to the notification receiver.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use anyhow::Context;
use anyhow::Result;
use base64::Engine as _;
use futures_util::SinkExt;
use futures_util::StreamExt;
use serde_json::Value;
use serde_json::json;
use tokio::sync::broadcast;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;
use tokio_tungstenite::tungstenite::http::header::HeaderValue;

type Writer = futures_util::stream::SplitSink<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    Message,
>;

type Pending = HashMap<u64, oneshot::Sender<Result<Value>>>;

const NOTIFICATION_CAPACITY: usize = 256;
const WRITER_CAPACITY: usize = 256;

struct TransportCommand {
    text: String,
    result: oneshot::Sender<Result<()>>,
}

struct PendingStore {
    entries: Mutex<Pending>,
}

impl PendingStore {
    fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn insert(
        &self,
        request_id: u64,
        sender: oneshot::Sender<Result<Value>>,
    ) -> Result<(), oneshot::Sender<Result<Value>>> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if entries.contains_key(&request_id) {
            return Err(sender);
        }
        entries.insert(request_id, sender);
        Ok(())
    }

    fn remove(&self, request_id: u64) -> Option<oneshot::Sender<Result<Value>>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&request_id)
    }

    fn drain(&self) -> Pending {
        std::mem::take(
            &mut *self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

struct PendingGuard {
    pending: Arc<PendingStore>,
    request_id: u64,
}

impl PendingGuard {
    fn new(pending: Arc<PendingStore>, request_id: u64) -> Self {
        Self {
            pending,
            request_id,
        }
    }
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        let _ = self.pending.remove(self.request_id);
    }
}

struct Inner {
    writer: mpsc::Sender<TransportCommand>,
    pending: Arc<PendingStore>,
    notifications: broadcast::Sender<Value>,
    next_id: AtomicU64,
    shutdown: watch::Sender<bool>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
    }
}

/// A cloneable client for the remote WebSocket JSON-RPC endpoint.
///
/// Each request gets a monotonically increasing numeric JSON-RPC id. Responses
/// may arrive in any order and are delivered to the matching request; inbound
/// messages without an id are sent to [`Self::subscribe_notifications`].
#[derive(Clone)]
pub struct RemoteRpcClient {
    inner: Arc<Inner>,
}

impl RemoteRpcClient {
    /// Connect to `url`, optionally sending the managed-service password as
    /// `Authorization: Basic opencode:<password>` during the WebSocket upgrade.
    pub async fn connect(url: &str, password: Option<&str>) -> Result<Self> {
        let mut builder = url
            .into_client_request()
            .context("failed to build WebSocket request")?;
        if let Some(password) = password {
            let credentials = format!("opencode:{password}");
            let encoded = base64::engine::general_purpose::STANDARD.encode(credentials);
            let value = HeaderValue::from_str(&format!("Basic {encoded}"))
                .context("invalid WebSocket authorization header")?;
            builder.headers_mut().insert(AUTHORIZATION, value);
        }
        let (socket, _) = connect_async(builder)
            .await
            .with_context(|| format!("failed to connect to remote RPC endpoint {url}"))?;
        let (writer, reader) = socket.split();
        let (writer_tx, writer_rx) = mpsc::channel(WRITER_CAPACITY);
        let (notifications, _) = broadcast::channel(NOTIFICATION_CAPACITY);
        let (shutdown, _) = watch::channel(false);
        let pending = Arc::new(PendingStore::new());
        let client = Self {
            inner: Arc::new(Inner {
                writer: writer_tx,
                pending,
                notifications,
                next_id: AtomicU64::new(1),
                shutdown,
            }),
        };
        client.spawn_writer(writer, writer_rx);
        client.spawn_reader(reader);
        Ok(client)
    }

    /// Open the protocol handshake and establish the remote directory context.
    pub async fn hello(&self, directory: &str) -> Result<Value> {
        self.request(
            "hello",
            Some(json!({
                "protocol": "ox-local-rpc",
                "version": 1,
                "client": {"name": "ox-client", "version": env!("CARGO_PKG_VERSION")},
                "location": {"directory": directory},
            })),
        )
        .await
    }

    /// Subscribe to the server event stream using the existing RPC parameters.
    pub async fn subscribe(&self, params: Value) -> Result<Value> {
        self.request("event.subscribe", Some(params)).await
    }

    /// Send the protocol cancellation notification for a pending request.
    pub async fn cancel(&self, request_id: u64) -> Result<()> {
        self.notify(
            "request.cancel",
            Some(json!({"id": request_id, "reason": "client"})),
        )
        .await?;
        cancel_pending(&self.inner, request_id);
        Ok(())
    }

    /// Send one request and wait for its matching response.
    pub async fn request(&self, method: &str, params: Option<Value>) -> Result<Value> {
        let request_id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        self.request_with_id(request_id, method, params).await
    }

    /// Send one request with an explicit id and wait for its matching response.
    ///
    /// The explicit form is useful when a caller needs to issue a cancellation
    /// notification from another task while this future is pending. Callers must
    /// not reuse an id until this request has completed.
    pub async fn request_with_id(
        &self,
        request_id: u64,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value> {
        let frame = request_frame(request_id, method, params)?;
        let (sender, receiver) = oneshot::channel();
        self.inner
            .pending
            .insert(request_id, sender)
            .map_err(|_| anyhow::anyhow!("duplicate remote RPC request id {request_id}"))?;
        let _pending_guard = PendingGuard::new(Arc::clone(&self.inner.pending), request_id);
        self.send_frame(frame).await?;
        receiver
            .await
            .context("remote RPC connection closed before the response")?
    }

    /// Send a JSON-RPC notification, which does not produce a response.
    pub async fn notify(&self, method: &str, params: Option<Value>) -> Result<()> {
        self.send_frame(notification_frame(method, params)?).await
    }

    /// Subscribe to server notifications. Each receiver gets a copy of every
    /// notification published after it is created.
    #[must_use]
    pub fn subscribe_notifications(&self) -> broadcast::Receiver<Value> {
        self.inner.notifications.subscribe()
    }

    async fn send_frame(&self, frame: Value) -> Result<()> {
        let text = serde_json::to_string(&frame).context("failed to encode JSON-RPC frame")?;
        let (result, receiver) = oneshot::channel();
        let mut shutdown = self.inner.shutdown.subscribe();
        if *shutdown.borrow() {
            return Err(anyhow::anyhow!("remote RPC connection is closed"));
        }
        tokio::select! {
            changed = shutdown.changed() => {
                let _ = changed;
                Err(anyhow::anyhow!("remote RPC connection is closed"))
            }
            sent = self.inner.writer.send(TransportCommand { text, result }) => {
                sent.context("remote RPC writer task stopped")?;
                tokio::select! {
                    result = receiver => result.context("remote RPC writer task stopped")?,
                    changed = shutdown.changed() => {
                        let _ = changed;
                        Err(anyhow::anyhow!("remote RPC connection is closed"))
                    }
                }
            }
        }
    }

    fn spawn_writer(&self, mut writer: Writer, mut frames: mpsc::Receiver<TransportCommand>) {
        let inner = Arc::downgrade(&self.inner);
        let mut shutdown = self.inner.shutdown.subscribe();
        tokio::spawn(async move {
            loop {
                let command = tokio::select! {
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            let _ = writer.close().await;
                            return;
                        }
                        continue;
                    }
                    command = frames.recv() => command,
                };
                let Some(command) = command else {
                    let _ = writer.close().await;
                    return;
                };
                let result = writer
                    .send(Message::Text(command.text.into()))
                    .await
                    .context("failed to write remote RPC WebSocket frame");
                let failed = result.is_err();
                let _ = command.result.send(result);
                if failed {
                    if let Some(inner) = inner.upgrade() {
                        let _ = inner.shutdown.send(true);
                        fail_pending(
                            &inner,
                            anyhow::anyhow!("failed to write remote RPC WebSocket frame"),
                        )
                        .await;
                    }
                    return;
                }
            }
        });
    }

    fn spawn_reader(
        &self,
        mut reader: futures_util::stream::SplitStream<
            tokio_tungstenite::WebSocketStream<
                tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
            >,
        >,
    ) {
        let inner = Arc::downgrade(&self.inner);
        let mut shutdown = self.inner.shutdown.subscribe();
        tokio::spawn(async move {
            let reason = loop {
                tokio::select! {
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            return;
                        }
                    }
                    message = reader.next() => match message {
                        Some(Ok(Message::Text(text))) => {
                            let Some(inner) = inner.upgrade() else {
                                return;
                            };
                            if let Err(error) = dispatch_incoming(&inner, text.as_bytes()).await {
                                break error;
                            }
                        }
                        Some(Ok(Message::Close(_))) | None => {
                            break anyhow::anyhow!("remote RPC WebSocket closed");
                        }
                        Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => {}
                        Some(Ok(Message::Binary(_))) => {
                            break anyhow::anyhow!("remote RPC server sent a binary frame");
                        }
                        Some(Ok(Message::Frame(_))) => {}
                        Some(Err(error)) => break anyhow::anyhow!(error),
                    },
                }
            };
            if let Some(inner) = inner.upgrade() {
                let _ = inner.shutdown.send(true);
                fail_pending(&inner, reason).await;
            }
        });
    }
}

fn request_frame(request_id: u64, method: &str, params: Option<Value>) -> Result<Value> {
    let mut frame = json!({"jsonrpc": "2.0", "id": request_id, "method": method});
    if let Some(params) = params {
        frame["params"] = params;
    }
    Ok(frame)
}

fn notification_frame(method: &str, params: Option<Value>) -> Result<Value> {
    let mut frame = json!({"jsonrpc": "2.0", "method": method});
    if let Some(params) = params {
        frame["params"] = params;
    }
    Ok(frame)
}

async fn dispatch_incoming(inner: &Inner, bytes: &[u8]) -> Result<()> {
    let value: Value =
        serde_json::from_slice(bytes).context("remote RPC server sent invalid JSON")?;
    let object = value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("remote RPC server sent a non-object frame"))?;
    if let Some(id) = object.get("id") {
        let request_id = id
            .as_u64()
            .ok_or_else(|| anyhow::anyhow!("remote RPC server sent an invalid response id"))?;
        let sender = inner.pending.remove(request_id);
        if let Some(sender) = sender {
            let result = response_result(object);
            let _ = sender.send(result);
        }
        return Ok(());
    }
    if object.get("method").and_then(Value::as_str).is_some() {
        let _ = inner.notifications.send(value);
    }
    Ok(())
}

fn response_result(object: &serde_json::Map<String, Value>) -> Result<Value> {
    if let Some(error) = object.get("error") {
        let code = error.get("code").and_then(Value::as_i64).unwrap_or(-32603);
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("remote RPC error");
        return Err(anyhow::anyhow!("remote RPC error {code}: {message}"));
    }
    object
        .get("result")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("remote RPC response has neither result nor error"))
}

fn cancel_pending(inner: &Inner, request_id: u64) {
    if let Some(sender) = inner.pending.remove(request_id) {
        let _ = sender.send(Err(anyhow::anyhow!(
            "remote RPC request canceled by client"
        )));
    }
}

async fn fail_pending(inner: &Inner, reason: anyhow::Error) {
    for (_, sender) in inner.pending.drain() {
        let _ = sender.send(Err(anyhow::anyhow!("{reason:#}")));
    }
}
