//! Transport adapters for the shared JSON-RPC connection core.
//!
//! A transport owns only byte/message I/O. It never parses JSON-RPC or dispatches
//! methods; those responsibilities stay in [`super::server`]. This keeps local
//! Unix sockets and WebSocket adapters on one connection lifecycle.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::time::Duration;

use salvo::websocket::{Message, WebSocket};

use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::split;
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const TRANSPORT_IO_TIMEOUT: Duration = Duration::from_secs(2);

/// Bytes or a non-text message delivered by a transport to the RPC core.
#[derive(Debug)]
pub(crate) enum Incoming {
    /// A byte chunk. Stream transports may provide partial or multiple frames.
    Bytes(Vec<u8>),
    /// A binary WebSocket message, which the RPC core rejects fail-closed.
    Binary,
    /// The underlying transport reached EOF or failed.
    Closed,
}

/// Future returned by a transport's I/O loop.
pub(crate) type TransportFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// Adapts one bidirectional transport to the shared RPC connection loop.
///
/// Implementations only translate transport messages into [`Incoming`] and
/// write the already-serialized JSON frames received from `outgoing`.
/// JSON-RPC parsing and dispatch remain single-producer code in `server.rs`.
pub(crate) trait RpcTransport: Send + 'static {
    fn run(
        self,
        incoming: mpsc::Sender<Incoming>,
        outgoing: mpsc::Receiver<String>,
        stop: CancellationToken,
        writer_stop: CancellationToken,
    ) -> TransportFuture;
}

/// A WebSocket transport carrying one JSON-RPC frame per text message.
pub(crate) struct WebSocketTransport {
    socket: WebSocket,
}

impl WebSocketTransport {
    pub(crate) fn new(socket: WebSocket) -> Self {
        Self { socket }
    }
}

impl RpcTransport for WebSocketTransport {
    fn run(
        mut self,
        incoming: mpsc::Sender<Incoming>,
        mut outgoing: mpsc::Receiver<String>,
        stop: CancellationToken,
        writer_stop: CancellationToken,
    ) -> TransportFuture {
        Box::pin(async move {
            loop {
                tokio::select! {
                    () = stop.cancelled() => break,
                    () = writer_stop.cancelled() => break,
                    message = self.socket.recv() => match message {
                        Some(Ok(message)) if message.is_text() => {
                            let Ok(text) = message.as_str() else { break };
                            // A WebSocket text message is already one transport
                            // frame. CR/LF would let the NDJSON decoder split it
                            // into multiple JSON-RPC frames, so reject it as a
                            // non-text/malformed message and close the socket.
                            if text.bytes().any(|byte| matches!(byte, b'\r' | b'\n')) {
                                let _ = incoming.send(Incoming::Binary).await;
                                break;
                            }
                            let mut bytes = Vec::with_capacity(text.len() + 1);
                            bytes.extend_from_slice(text.as_bytes());
                            bytes.push(b'\n');
                            if incoming.send(Incoming::Bytes(bytes)).await.is_err() {
                                break;
                            }
                        }
                        Some(Ok(message)) if message.is_binary() => {
                            if incoming.send(Incoming::Binary).await.is_err() { break; }
                        }
                        Some(Ok(message)) if message.is_close() => break,
                        Some(Ok(_)) => continue,
                        Some(Err(_)) | None => break,
                    },
                    frame = outgoing.recv() => match frame {
                        Some(frame) => {
                            let sent = send_websocket_frame(
                                &mut self.socket,
                                frame,
                                &stop,
                                &writer_stop,
                            )
                            .await;
                            if !sent {
                                break;
                            }
                        }
                        None => break,
                    }
                }
            }
            writer_stop.cancel();
            let _ = self.socket.close().await;
            let _ = incoming.send(Incoming::Closed).await;
        })
    }
}

/// Local NDJSON transport for the existing Unix RPC socket.
pub(crate) struct UnixTransport {
    stream: UnixStream,
}

impl UnixTransport {
    pub(crate) fn new(stream: UnixStream) -> Self {
        Self { stream }
    }
}

impl RpcTransport for UnixTransport {
    fn run(
        self,
        incoming: mpsc::Sender<Incoming>,
        mut outgoing: mpsc::Receiver<String>,
        stop: CancellationToken,
        writer_stop: CancellationToken,
    ) -> TransportFuture {
        Box::pin(async move {
            let (mut reader, mut writer) = split(self.stream);
            let mut buffer = [0u8; 8192];

            loop {
                tokio::select! {
                    () = stop.cancelled() => break,
                    () = writer_stop.cancelled() => break,
                    read = reader.read(&mut buffer) => match read {
                        Ok(0) | Err(_) => break,
                        Ok(count) => {
                            if incoming.send(Incoming::Bytes(buffer[..count].to_vec())).await.is_err() {
                                break;
                            }
                        }
                    },
                    frame = outgoing.recv() => match frame {
                        Some(frame) => {
                            let written = tokio::select! {
                                () = stop.cancelled() => false,
                                () = writer_stop.cancelled() => false,
                                result = write_frame(&mut writer, &frame) => result.is_ok(),
                            };
                            if !written {
                                break;
                            }
                        }
                        None => break,
                    }
                }
            }
            writer_stop.cancel();
            let _ = incoming.send(Incoming::Closed).await;
        })
    }
}

async fn send_websocket_frame(
    socket: &mut WebSocket,
    frame: String,
    stop: &CancellationToken,
    writer_stop: &CancellationToken,
) -> bool {
    tokio::time::timeout(TRANSPORT_IO_TIMEOUT, async {
        tokio::select! {
            () = stop.cancelled() => false,
            () = writer_stop.cancelled() => false,
            result = socket.send(Message::text(frame)) => result.is_ok(),
        }
    })
    .await
    .unwrap_or(false)
}

async fn write_frame(writer: &mut tokio::io::WriteHalf<UnixStream>, frame: &str) -> io::Result<()> {
    writer.write_all(frame.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await
}
