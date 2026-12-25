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
use serde_json::{Map, Value, json};
use sha1::{Digest, Sha1};
use tokio::sync::broadcast;

use ox_schema::id;
use ox_schema::inbox::{Delivery, UserPayload};
use ox_schema::message::Message as OxMessage;
use ox_schema::support::{FileInput, Prompt, Record};
use ox_server::api::attachment;
use ox_server::api::session::{AdmitError, admit_user_prompt};
use ox_tools::session_ops::switch_model;

use crate::AlmaState;
use crate::routes::state;
use crate::store;
use crate::types::{alma_message_from_ox, iso_from_millis, parse_model_key};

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
    let snapshot = build_generating_snapshot(&alma).await;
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
                    if let Ok(text) = msg.as_str()
                        && let Some(unicast) = handle_client_frame(&alma, text).await
                        && tx.send(Message::text(unicast)).await.is_err()
                    {
                        return;
                    }
                }
                Some(Err(_)) | None => return,
            }
        }
    }
}

async fn build_generating_snapshot(alma: &AlmaState) -> Value {
    let mut root_ids = Vec::new();
    let mut subagent_ids = Vec::new();
    for session_id in alma.app.runner.active_sessions() {
        let is_subagent = matches!(
            store::load_session(&alma.app.db, &session_id).await,
            Ok(Some(row)) if row.parent_id.is_some()
        );
        if is_subagent {
            subagent_ids.push(session_id);
        } else {
            root_ids.push(session_id);
        }
    }
    root_ids.sort();
    subagent_ids.sort();
    let compacting = alma.hub.compacting_sessions();

    let mut data = Map::new();
    data.insert("ids".to_owned(), json!(root_ids));
    data.insert("compacting".to_owned(), json!(compacting));
    if !subagent_ids.is_empty() {
        data.insert("subagents".to_owned(), json!(subagent_ids));
    }
    json!({
        "type": "generating_snapshot",
        "data": Value::Object(data),
    })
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

async fn handle_client_frame(alma: &AlmaState, raw: &str) -> Option<String> {
    let Ok(frame) = serde_json::from_str::<ClientFrame>(raw) else {
        return None;
    };
    match frame.kind.as_str() {
        "generate_response" | "steer_generation" => {
            let Ok(payload) = serde_json::from_value::<GeneratePayload>(frame.data) else {
                return None;
            };
            dispatch_user_turn(alma, payload).await
        }
        "stop_generation" => {
            if let Ok(payload) = serde_json::from_value::<StopPayload>(frame.data)
                && !payload.thread_id.is_empty()
                && !alma.app.runner.interrupt(&payload.thread_id)
            {
                alma.hub.broadcast_thread_event(
                    "thread_generating",
                    json!({
                        "id": payload.thread_id,
                        "isGenerating": false,
                        "reason": "reset",
                    }),
                );
            }
            None
        }
        _ => None,
    }
}

async fn dispatch_user_turn(alma: &AlmaState, payload: GeneratePayload) -> Option<String> {
    if payload.thread_id.is_empty() {
        return None;
    }
    if alma.app.is_closing() {
        alma.hub.broadcast_thread_event(
            "generation_error",
            json!({
                "threadId": payload.thread_id,
                "message": "server is shutting down",
            }),
        );
        return None;
    }
    let text = extract_user_text(payload.user_message.as_ref());
    let file_inputs = extract_user_files(payload.user_message.as_ref());
    if text.trim().is_empty() && file_inputs.is_empty() {
        return None;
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
            return None;
        }
        Err(error) => {
            alma.hub.broadcast_thread_event(
                "generation_error",
                json!({
                    "threadId": payload.thread_id,
                    "message": error.to_string(),
                }),
            );
            return None;
        }
    }

    let optimistic_id = payload
        .user_message_metadata
        .as_ref()
        .and_then(|m| m.get("optimisticId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|oid| !oid.is_empty() && oid.chars().count() <= 200);

    let (message_id, registered_opt) = match optimistic_id {
        Some(oid) => {
            let deterministic_id = deterministic_optimistic_message_id(&payload.thread_id, oid);
            if !alma.hub.register_optimistic(oid, &deterministic_id) {
                return load_duplicate_unicast_frame(
                    alma,
                    &payload.thread_id,
                    &deterministic_id,
                    oid,
                )
                .await;
            }
            match load_existing_user_message(alma, &payload.thread_id, &deterministic_id).await {
                Ok(Some(existing)) => {
                    return format_unicast_message_added(&payload.thread_id, &existing, oid);
                }
                Ok(None) => (deterministic_id, Some(oid)),
                Err(error) => {
                    alma.hub.forget_optimistic(oid, &deterministic_id);
                    alma.hub.broadcast_thread_event(
                        "generation_error",
                        json!({
                            "threadId": payload.thread_id,
                            "message": error.to_string(),
                        }),
                    );
                    return None;
                }
            }
        }
        None => (id::id("msg"), None),
    };

    let files = if file_inputs.is_empty() {
        None
    } else {
        match tokio::task::spawn_blocking(move || attachment::materialize(file_inputs)).await {
            Ok(Ok(materialized)) => Some(materialized),
            Ok(Err(error)) => {
                if let Some(oid) = registered_opt {
                    alma.hub.forget_optimistic(oid, &message_id);
                }
                alma.hub.broadcast_thread_event(
                    "generation_error",
                    json!({
                        "threadId": payload.thread_id,
                        "message": error.message,
                    }),
                );
                return None;
            }
            Err(error) => {
                if let Some(oid) = registered_opt {
                    alma.hub.forget_optimistic(oid, &message_id);
                }
                alma.hub.broadcast_thread_event(
                    "generation_error",
                    json!({
                        "threadId": payload.thread_id,
                        "message": format!("attachment processing failed: {error}"),
                    }),
                );
                return None;
            }
        }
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

    let metadata = registered_opt.map(|oid| {
        let mut map = Record::new();
        map.insert("optimisticId".to_owned(), json!(oid));
        map
    });
    let user_payload = UserPayload {
        prompt: Prompt {
            text,
            files,
            agents: None,
            skills: None,
        },
        metadata,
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
            if let Some(oid) = registered_opt {
                return load_duplicate_unicast_frame(alma, &payload.thread_id, &message_id, oid)
                    .await;
            }
            return None;
        }
        Err(AdmitError::Other(error)) => {
            if let Some(oid) = registered_opt {
                alma.hub.forget_optimistic(oid, &message_id);
            }
            alma.hub.broadcast_thread_event(
                "generation_error",
                json!({
                    "threadId": payload.thread_id,
                    "message": error.to_string(),
                }),
            );
            return None;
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
    None
}

async fn load_existing_user_message(
    alma: &AlmaState,
    thread_id: &str,
    message_id: &str,
) -> anyhow::Result<Option<OxMessage>> {
    if let Some(existing) = store::load_message(
        &alma.app.db,
        &alma.app.services().tools.live_tool_metadata,
        thread_id,
        message_id,
    )
    .await?
    {
        return Ok(Some(existing));
    }
    store::load_pending_user_inbox_message(&alma.app.db, thread_id, message_id).await
}

async fn load_duplicate_unicast_frame(
    alma: &AlmaState,
    thread_id: &str,
    message_id: &str,
    optimistic_id: &str,
) -> Option<String> {
    let existing = load_existing_user_message(alma, thread_id, message_id)
        .await
        .ok()??;
    format_unicast_message_added(thread_id, &existing, optimistic_id)
}

fn format_unicast_message_added(
    thread_id: &str,
    existing: &OxMessage,
    optimistic_id: &str,
) -> Option<String> {
    let msg = alma_message_from_ox(thread_id, existing, 0, Some(optimistic_id))?;
    let frame = json!({
        "type": "message_added",
        "data": msg,
        "timestamp": iso_from_millis(id::now_millis()),
    });
    serde_json::to_string(&frame).ok()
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

fn extract_user_files(msg: Option<&UserMessageInput>) -> Vec<FileInput> {
    let Some(msg) = msg else {
        return Vec::new();
    };
    let mut inputs = Vec::new();
    for part in &msg.parts {
        if part.get("type").and_then(Value::as_str) != Some("file") {
            continue;
        }
        let Some(raw_url) = part.get("url").and_then(Value::as_str) else {
            continue;
        };
        let trimmed_url = raw_url.trim();
        if trimmed_url.is_empty() {
            continue;
        }
        let media_type = part
            .get("mediaType")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let uri = match (trimmed_url.strip_prefix("data:;base64,"), media_type) {
            (Some(rest), Some(mime)) => format!("data:{mime};base64,{rest}"),
            _ => trimmed_url.to_owned(),
        };
        let name = part
            .get("filename")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        inputs.push(FileInput {
            uri,
            source: None,
            name,
            description: None,
            mention: None,
        });
    }
    inputs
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

/// `WS /ws/handoff/user-questions`
#[handler]
pub async fn user_questions_ws(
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
                alma.hub.subscribe_questions(),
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
