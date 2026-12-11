//! RPC session host: owns the JSON-RPC client and bridges server frames into
//! nsh host events. Nothing here knows how the terminal is drawn.

use std::sync::Arc;

use nsh_engine::HostChannel;
use serde_json::{Value, json};

use crate::transport::RpcClient;

/// One live ox session, bridged to the nsh app through a `HostChannel`.
#[derive(Clone)]
pub struct Host {
    pub channel: HostChannel,
    session_id: String,
}

impl Host {
    #[must_use]
    pub fn new(channel: HostChannel, session_id: String) -> Self {
        Self {
            channel,
            session_id,
        }
    }

    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Publish one server frame to the app. Event names are stable and the
    /// payload borrows no session state: the channel owns the JSON value.
    pub fn publish(&self, kind: &str, data: Value) -> Result<(), String> {
        self.channel.send(kind, data)
    }

    /// Hand a frame from `RpcClient::subscribe` to `publish` using its kind.
    pub fn publish_frame(&self, frame: &crate::transport::Frame) -> Result<(), String> {
        self.publish(&frame.kind, frame.data.clone())
    }

    /// Queue a prompt submit on the connected client. The channel handler
    /// (installed by `bin/ox-tui`) owns the actual `RpcClient`.
    pub async fn submit(client: &RpcClient, session_id: &str, text: &str) -> anyhow::Result<()> {
        client
            .call(
                "session.submit",
                json!({ "sessionID": session_id, "text": text }),
            )
            .await
            .map(|_| ())
    }
}

/// The host events an app listens for. Kept in one place so the producer and
/// consumer cannot drift on names.
pub const EVENT_DELTA: &str = "ox.text.delta";
pub const EVENT_SETTLED: &str = "ox.turn.settled";
pub const EVENT_STATUS: &str = "ox.status";

/// Capabilities the Rust root grants so components may call host handlers.
#[must_use]
pub fn capabilities_json() -> &'static str {
    r#"{ "host": ["ox.submit", "ox.quit"] }"#
}

/// Hold the client in an Arc so channel handlers and the main loop share it
/// without cloning the socket itself.
pub type SharedClient = Arc<RpcClient>;
