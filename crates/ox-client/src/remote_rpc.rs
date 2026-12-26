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

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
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

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Mutex;
    use std::time::Duration;

    use futures_util::StreamExt;
    use tokio::net::TcpListener;
    use tokio::time::timeout;
    use tokio_tungstenite::accept_hdr_async;
    use tokio_tungstenite::tungstenite::handshake::server::{
        Request as HandshakeRequest, Response as HandshakeResponse,
    };

    struct MockServer {
        url: String,
        authorization: Arc<Mutex<Option<String>>>,
        socket: oneshot::Receiver<tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>>,
    }

    impl MockServer {
        async fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind mock WebSocket server");
            let address = listener.local_addr().expect("mock server address");
            let authorization = Arc::new(Mutex::new(None));
            let captured_authorization = Arc::clone(&authorization);
            let (sender, socket) = oneshot::channel();
            tokio::spawn(async move {
                let (stream, _) = listener
                    .accept()
                    .await
                    .expect("accept mock WebSocket client");
                let websocket = accept_hdr_async(
                    stream,
                    move |request: &HandshakeRequest, response: HandshakeResponse| {
                        let value = request
                            .headers()
                            .get(AUTHORIZATION)
                            .and_then(|value| value.to_str().ok())
                            .map(str::to_owned);
                        *captured_authorization
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = value;
                        Ok(response)
                    },
                )
                .await
                .expect("accept mock WebSocket handshake");
                let _ = sender.send(websocket);
            });
            Self {
                url: format!("ws://{address}"),
                authorization,
                socket,
            }
        }

        async fn accept(
            self,
        ) -> (
            Arc<Mutex<Option<String>>>,
            tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
        ) {
            let socket = timeout(Duration::from_secs(2), self.socket)
                .await
                .expect("mock WebSocket client connects")
                .expect("mock server accepted WebSocket client");
            (self.authorization, socket)
        }

        async fn send_json(
            socket: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
            value: Value,
        ) {
            socket
                .send(Message::Text(
                    serde_json::to_string(&value)
                        .expect("mock server response is JSON")
                        .into(),
                ))
                .await
                .expect("mock server sends a text frame");
        }
    }

    async fn next_text(
        socket: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    ) -> Value {
        match timeout(Duration::from_secs(2), socket.next())
            .await
            .expect("mock server receives a frame")
            .expect("mock server frame")
            .expect("mock server frame is valid")
        {
            Message::Text(text) => serde_json::from_str(&text).expect("client frame is JSON"),
            frame => panic!("expected client text frame, got {frame:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn real_transport_connects_with_basic_auth_and_matches_out_of_order_responses() {
        let server = MockServer::start().await;
        let client = RemoteRpcClient::connect(&server.url, Some("secret"))
            .await
            .expect("client connects to mock WebSocket server");
        let (authorization, mut socket) = server.accept().await;
        assert_eq!(
            authorization
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_deref(),
            Some("Basic b3BlbmNvZGU6c2VjcmV0")
        );

        let first_client = client.clone();
        let first = tokio::spawn(async move {
            first_client
                .request_with_id(11, "first", Some(json!({"value": 1})))
                .await
        });
        let second_client = client.clone();
        let second = tokio::spawn(async move {
            second_client
                .request_with_id(12, "second", Some(json!({"value": 2})))
                .await
        });
        let first_frame = next_text(&mut socket).await;
        let second_frame = next_text(&mut socket).await;
        assert_eq!(first_frame["jsonrpc"], "2.0");
        assert_eq!(second_frame["jsonrpc"], "2.0");
        MockServer::send_json(
            &mut socket,
            json!({"jsonrpc": "2.0", "id": 12, "result": "second-result"}),
        )
        .await;
        MockServer::send_json(
            &mut socket,
            json!({"jsonrpc": "2.0", "id": 11, "result": "first-result"}),
        )
        .await;
        assert_eq!(
            first.await.expect("first task").expect("first response"),
            json!("first-result")
        );
        assert_eq!(
            second.await.expect("second task").expect("second response"),
            json!("second-result")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn real_transport_broadcasts_notifications() {
        let server = MockServer::start().await;
        let client = RemoteRpcClient::connect(&server.url, None)
            .await
            .expect("client connects to mock WebSocket server");
        let (_authorization, mut socket) = server.accept().await;
        let mut notifications = client.subscribe_notifications();
        MockServer::send_json(
            &mut socket,
            json!({
                "jsonrpc": "2.0",
                "method": "event.updated",
                "params": {"id": 3}
            }),
        )
        .await;
        let notification = timeout(Duration::from_secs(2), notifications.recv())
            .await
            .expect("notification arrives")
            .expect("notification is delivered");
        assert_eq!(notification["method"], "event.updated");
        assert_eq!(notification["params"]["id"], 3);
        drop(client);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn real_transport_rejects_malformed_server_frame_and_closes_requests() {
        let server = MockServer::start().await;
        let client = RemoteRpcClient::connect(&server.url, None)
            .await
            .expect("client connects to mock WebSocket server");
        let (_authorization, mut socket) = server.accept().await;
        let request_client = client.clone();
        let pending = tokio::spawn(async move {
            request_client
                .request_with_id(88, "blocked", Some(json!({})))
                .await
        });
        let request = next_text(&mut socket).await;
        assert_eq!(request["id"], 88);
        socket
            .send(Message::Text("not-json".into()))
            .await
            .expect("mock server sends malformed frame");
        let error = timeout(Duration::from_secs(2), pending)
            .await
            .expect("malformed frame fails request")
            .expect("pending request task")
            .expect_err("malformed frame must fail request");
        assert!(error.to_string().contains("invalid JSON"));
        let follow_up = client.request("after-close", None).await;
        assert!(
            follow_up.is_err(),
            "closed transport must reject follow-up request"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn real_transport_cancel_fails_the_pending_future() {
        let server = MockServer::start().await;
        let client = RemoteRpcClient::connect(&server.url, None)
            .await
            .expect("client connects to mock WebSocket server");
        let (_authorization, mut socket) = server.accept().await;
        let request_client = client.clone();
        let pending = tokio::spawn(async move {
            request_client
                .request_with_id(77, "blocked", Some(json!({})))
                .await
        });
        let request = next_text(&mut socket).await;
        assert_eq!(request["id"], 77);
        client.cancel(77).await.expect("send cancellation");
        let cancellation = next_text(&mut socket).await;
        assert_eq!(cancellation["method"], "request.cancel");
        assert_eq!(cancellation["params"]["id"], 77);
        let error = pending
            .await
            .expect("pending request task")
            .expect_err("cancel must fail pending request");
        assert!(error.to_string().contains("canceled by client"));
        drop(client);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_last_client_closes_the_real_transport() {
        let server = MockServer::start().await;
        let client = RemoteRpcClient::connect(&server.url, None)
            .await
            .expect("client connects to mock WebSocket server");
        let (_authorization, mut socket) = server.accept().await;
        drop(client);
        let frame = timeout(Duration::from_secs(2), socket.next())
            .await
            .expect("writer closes mock WebSocket within deadline")
            .expect("mock server receives client close")
            .expect("mock server receives valid close frame");
        assert!(
            matches!(frame, Message::Close(_)),
            "expected close frame, got {frame:?}"
        );
    }

    fn test_inner() -> Inner {
        let (writer, _receiver) = mpsc::channel(WRITER_CAPACITY);
        let (notifications, _) = broadcast::channel(NOTIFICATION_CAPACITY);
        let (shutdown, _) = watch::channel(false);
        Inner {
            writer,
            pending: Arc::new(PendingStore::new()),
            notifications,
            next_id: AtomicU64::new(1),
            shutdown,
        }
    }

    #[test]
    fn insert_rejects_duplicate_ids() {
        let pending = PendingStore::new();
        let (first_sender, _first_receiver) = oneshot::channel();
        let (second_sender, _second_receiver) = oneshot::channel();
        pending.insert(7, first_sender).expect("first id is free");
        assert!(pending.insert(7, second_sender).is_err());
        assert_eq!(
            pending.len(),
            1,
            "duplicate id must preserve the first request"
        );
    }

    #[test]
    fn matching_response_completes_only_matching_request() {
        let runtime = tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let inner = test_inner();
            let (sender, receiver) = oneshot::channel();
            inner.pending.insert(42, sender).expect("test id is free");
            dispatch_incoming(&inner, br#"{"jsonrpc":"2.0","id":42,"result":{"ok":true}}"#)
                .await
                .expect("response dispatch");
            let response = receiver.await.expect("response sender").expect("response");
            assert_eq!(response, json!({"ok": true}));
            assert!(inner.pending.is_empty(), "matched request must be removed");
        });
    }

    #[test]
    fn notification_frame_preserves_method_and_params() {
        let frame = notification_frame("request.cancel", Some(json!({"id": 7})))
            .expect("notification frame");
        assert_eq!(
            frame,
            json!({
                "jsonrpc": "2.0",
                "method": "request.cancel",
                "params": {"id": 7},
            })
        );
    }

    #[test]
    fn inbound_notification_reaches_subscriber_without_pending_entry() {
        let runtime = tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let inner = test_inner();
            let mut receiver = inner.notifications.subscribe();
            dispatch_incoming(
                &inner,
                br#"{"jsonrpc":"2.0","method":"event.updated","params":{"id":3}}"#,
            )
            .await
            .expect("notification dispatch");
            assert_eq!(
                receiver.recv().await.expect("notification"),
                json!({
                    "jsonrpc": "2.0",
                    "method": "event.updated",
                    "params": {"id": 3},
                })
            );
            assert!(
                inner.pending.is_empty(),
                "notification must not create pending entry"
            );
        });
    }

    #[test]
    fn close_failure_completes_pending_request() {
        let runtime = tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let inner = test_inner();
            let (sender, receiver) = oneshot::channel();
            inner.pending.insert(5, sender).expect("test id is free");
            fail_pending(&inner, anyhow::anyhow!("remote RPC WebSocket closed")).await;
            let error = receiver
                .await
                .expect("close sender")
                .expect_err("close must fail request");
            assert!(error.to_string().contains("remote RPC WebSocket closed"));
            assert!(
                inner.pending.is_empty(),
                "close must drain pending requests"
            );
        });
    }

    #[test]
    fn cancel_is_encoded_as_a_notification() {
        let frame = notification_frame(
            "request.cancel",
            Some(json!({
                "id": 9,
                "reason": "client",
            })),
        )
        .expect("cancel frame");
        assert_eq!(frame["id"], Value::Null, "id belongs inside params");
        assert_eq!(frame["params"]["id"], 9);
        assert_eq!(frame["params"]["reason"], "client");
    }

    #[test]
    fn cancel_removes_and_fails_pending_request() {
        let runtime = tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let inner = test_inner();
            let (sender, receiver) = oneshot::channel();
            inner.pending.insert(9, sender).expect("test id is free");

            cancel_pending(&inner, 9);

            let error = receiver
                .await
                .expect("cancel sender")
                .expect_err("cancel must fail the pending request");
            assert!(
                error.to_string().contains("canceled by client"),
                "cancel error should identify the local cancellation: {error}"
            );
            assert!(
                inner.pending.is_empty(),
                "cancel must remove the pending request"
            );
        });
    }

    #[test]
    fn dropping_last_client_signals_transport_shutdown() {
        let runtime = tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let inner = Arc::new(test_inner());
            let mut shutdown = inner.shutdown.subscribe();
            drop(inner);
            shutdown.changed().await.expect("shutdown signal");
            assert!(*shutdown.borrow(), "last client drop must signal shutdown");
        });
    }

    #[test]
    fn dropping_pending_request_guard_removes_entry() {
        let pending = Arc::new(PendingStore::new());
        let (sender, _receiver) = oneshot::channel();
        pending.insert(7, sender).expect("test id is free");
        let guard = PendingGuard::new(Arc::clone(&pending), 7);

        assert_eq!(
            pending.len(),
            1,
            "request should be registered before cancellation"
        );
        drop(guard);
        assert!(pending.is_empty(), "canceled request must be removed");
    }
}
