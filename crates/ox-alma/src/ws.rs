//! WebSocket endpoints for Alma desktop/web/mobile clients:
//! - `/ws/threads` — bidirectional turn commands (`generate_response`,
//!   `steer_generation`, `stop_generation`) + live event/delta stream
//! - `/ws/handoff/tool-approvals` — live permission ask/resolved frames
//! - `/ws/settings` — settings change broadcasts
//! - Keepalive sockets for peripheral Alma channels so clients never thrash in
//!   reconnect loops.

use futures_util::{SinkExt, StreamExt};
use salvo::prelude::*;
use salvo::websocket::{Message, WebSocket, WebSocketUpgrade};
use serde::Deserialize;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use tokio::sync::broadcast;

use ox_schema::id;
use ox_schema::inbox::{Delivery, UserPayload};
use ox_schema::support::Prompt;
use ox_server::api::session::{AdmitError, admit_user_prompt};
use ox_tools::session_ops::switch_model;

use crate::AlmaState;
use crate::routes::state;
use crate::store;
use crate::types::{iso_from_millis, parse_model_key};

/// `WS /ws/threads`
#[handler]
pub async fn threads_ws(
    req: &mut Request,
    depot: &mut Depot,
    res: &mut Response,
) -> Result<(), StatusError> {
    let Some(alma) = state(depot, res).cloned() else {
        return Err(StatusError::internal_server_error());
    };
    WebSocketUpgrade::new()
        .upgrade(req, res, move |ws| serve_threads_socket(ws, alma))
        .await
}

async fn serve_threads_socket(ws: WebSocket, alma: AlmaState) {
    let (mut tx, mut rx) = ws.split();
    let mut sub = alma.hub.subscribe_threads();
    let stop = alma.app.runtime.stop().clone();

    // Send initial `generating_snapshot` immediately on connect as Alma expects.
    let active_ids = alma.app.runner.active_sessions();
    let snapshot = json!({
        "type": "generating_snapshot",
        "data": {
            "ids": active_ids,
            "subagents": [],
        },
        "timestamp": iso_from_millis(id::now_millis()),
    });
    if let Ok(encoded) = serde_json::to_string(&snapshot)
        && tx.send(Message::text(encoded)).await.is_err()
    {
        return;
    }

    loop {
        tokio::select! {
            () = stop.cancelled() => {
                let _ = tx.close().await;
                return;
            }
            outbound = sub.recv() => match outbound {
                Ok(text) => {
                    if tx.send(Message::text(text)).await.is_err() {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return,
            },
            inbound = rx.next() => match inbound {
                Some(Ok(msg)) => {
                    if msg.is_close() {
                        return;
                    }
                    if let Ok(text) = msg.as_str() {
                        handle_client_frame(&alma, text).await;
                    }
                }
                Some(Err(_)) | None => return,
            }
        }
    }
}

#[derive(Deserialize)]
struct ClientFrame {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    data: Value,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeneratePayload {
    #[serde(default)]
    thread_id: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    user_message: Option<UserMessageInput>,
    #[serde(default)]
    user_message_metadata: Option<Value>,
}

#[derive(Default, Deserialize)]
struct UserMessageInput {
    #[serde(default)]
    parts: Vec<Value>,
    #[serde(default)]
    content: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StopPayload {
    #[serde(default)]
    thread_id: String,
}

async fn handle_client_frame(alma: &AlmaState, raw: &str) {
    let Ok(frame) = serde_json::from_str::<ClientFrame>(raw) else {
        return;
    };
    match frame.kind.as_str() {
        "generate_response" | "steer_generation" => {
            let Ok(payload) = serde_json::from_value::<GeneratePayload>(frame.data) else {
                return;
            };
            dispatch_user_turn(alma, payload).await;
        }
        "stop_generation" => {
            if let Ok(payload) = serde_json::from_value::<StopPayload>(frame.data)
                && !payload.thread_id.is_empty()
            {
                let _ = alma.app.runner.interrupt(&payload.thread_id);
            }
        }
        _ => {}
    }
}

async fn dispatch_user_turn(alma: &AlmaState, payload: GeneratePayload) {
    if payload.thread_id.is_empty() {
        return;
    }
    if alma.app.is_closing() {
        alma.hub.broadcast_thread_event(
            "generation_error",
            json!({
                "threadId": payload.thread_id,
                "message": "server is shutting down",
            }),
        );
        return;
    }
    let text = extract_user_text(payload.user_message.as_ref());
    if text.trim().is_empty() {
        return;
    }
    match store::load_session(&alma.app.db, &payload.thread_id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            alma.hub.broadcast_thread_event(
                "generation_error",
                json!({
                    "threadId": payload.thread_id,
                    "message": "thread not found",
                }),
            );
            return;
        }
        Err(error) => {
            alma.hub.broadcast_thread_event(
                "generation_error",
                json!({
                    "threadId": payload.thread_id,
                    "message": error.to_string(),
                }),
            );
            return;
        }
    }

    let optimistic_id = payload
        .user_message_metadata
        .as_ref()
        .and_then(|m| m.get("optimisticId"))
        .and_then(Value::as_str)
        .filter(|oid| !oid.is_empty());

    let message_id = match optimistic_id {
        Some(oid) => {
            let deterministic_id = deterministic_optimistic_message_id(&payload.thread_id, oid);
            if !alma.hub.register_optimistic(oid, &deterministic_id) {
                // Duplicate resend of an already-accepted optimistic turn.
                return;
            }
            deterministic_id
        }
        None => id::id("msg"),
    };

    // Switch session model when the composer specifies one that differs.
    if let Some(raw_model) = payload.model.as_deref() {
        let catalog = alma.app.services().model_catalog.entries().await;
        if let Some(next_model) =
            parse_model_key(raw_model, &catalog, payload.reasoning_effort.as_deref())
            && let Err(error) =
                switch_model(&alma.app.db, &alma.app.bus, &payload.thread_id, next_model).await
        {
            tracing::warn!(
                thread_id = %payload.thread_id,
                %error,
                "failed to switch model before user turn"
            );
        }
    }

    let user_payload = UserPayload {
        prompt: Prompt {
            text,
            files: None,
            agents: None,
            skills: None,
        },
        metadata: None,
    };
    match admit_user_prompt(
        &alma.app,
        &payload.thread_id,
        &message_id,
        Delivery::Steer,
        user_payload,
    )
    .await
    {
        Ok(_) => {}
        Err(AdmitError::Conflict) => {
            // Already delivered or conflicting duplicate admission; short-circuit cleanly.
            return;
        }
        Err(AdmitError::Other(error)) => {
            alma.hub.broadcast_thread_event(
                "generation_error",
                json!({
                    "threadId": payload.thread_id,
                    "message": error.to_string(),
                }),
            );
            return;
        }
    }

    if let Err(error) = alma
        .app
        .runner
        .dispatch(&payload.thread_id, &message_id)
        .await
    {
        alma.hub.broadcast_thread_event(
            "generation_error",
            json!({
                "threadId": payload.thread_id,
                "message": error.to_string(),
            }),
        );
    }
}

fn deterministic_optimistic_message_id(thread_id: &str, optimistic_id: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(b"ox-alma:opt:");
    hasher.update(thread_id.as_bytes());
    hasher.update(b":");
    hasher.update(optimistic_id.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(28);
    out.push_str("msg_opt_");
    for byte in &digest[..10] {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn extract_user_text(msg: Option<&UserMessageInput>) -> String {
    let Some(msg) = msg else {
        return String::new();
    };
    let mut chunks: Vec<&str> = Vec::new();
    for part in &msg.parts {
        if part.get("type").and_then(Value::as_str) == Some("text")
            && let Some(text) = part.get("text").and_then(Value::as_str)
            && !text.is_empty()
        {
            chunks.push(text);
        }
    }
    if !chunks.is_empty() {
        return chunks.join("\n");
    }
    msg.content.clone().unwrap_or_default()
}

/// `WS /ws/handoff/tool-approvals`
#[handler]
pub async fn approvals_ws(
    req: &mut Request,
    depot: &mut Depot,
    res: &mut Response,
) -> Result<(), StatusError> {
    let Some(alma) = state(depot, res).cloned() else {
        return Err(StatusError::internal_server_error());
    };
    WebSocketUpgrade::new()
        .upgrade(req, res, move |ws| {
            serve_broadcast_socket(
                ws,
                alma.hub.subscribe_approvals(),
                alma.app.runtime.stop().clone(),
            )
        })
        .await
}

/// `WS /ws/settings`
#[handler]
pub async fn settings_ws(
    req: &mut Request,
    depot: &mut Depot,
    res: &mut Response,
) -> Result<(), StatusError> {
    let Some(alma) = state(depot, res).cloned() else {
        return Err(StatusError::internal_server_error());
    };
    WebSocketUpgrade::new()
        .upgrade(req, res, move |ws| {
            serve_broadcast_socket(
                ws,
                alma.hub.subscribe_settings(),
                alma.app.runtime.stop().clone(),
            )
        })
        .await
}

/// Keepalive WebSocket for peripheral channels (`/ws/providers`,
/// `/ws/handoff/user-questions`, `/ws/plugins`, `/ws/iab-host`, etc.).
#[handler]
pub async fn keepalive_ws(
    req: &mut Request,
    depot: &mut Depot,
    res: &mut Response,
) -> Result<(), StatusError> {
    let Some(alma) = state(depot, res).cloned() else {
        return Err(StatusError::internal_server_error());
    };
    let stop = alma.app.runtime.stop().clone();
    WebSocketUpgrade::new()
        .upgrade(req, res, move |ws| async move {
            let (mut tx, mut rx) = ws.split();
            loop {
                tokio::select! {
                    () = stop.cancelled() => {
                        let _ = tx.close().await;
                        return;
                    }
                    inbound = rx.next() => match inbound {
                        Some(Ok(msg)) if !msg.is_close() => {}
                        _ => return,
                    }
                }
            }
        })
        .await
}

async fn serve_broadcast_socket(
    ws: WebSocket,
    mut sub: broadcast::Receiver<String>,
    stop: tokio_util::sync::CancellationToken,
) {
    let (mut tx, mut rx) = ws.split();
    loop {
        tokio::select! {
            () = stop.cancelled() => {
                let _ = tx.close().await;
                return;
            }
            outbound = sub.recv() => match outbound {
                Ok(text) => {
                    if tx.send(Message::text(text)).await.is_err() {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return,
            },
            inbound = rx.next() => match inbound {
                Some(Ok(msg)) if !msg.is_close() => {}
                _ => return,
            }
        }
    }
}
