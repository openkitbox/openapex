//! Single authoritative bridge from `ox`'s `EventBus` to Alma WebSocket frames
//! (`/ws/threads`, `/ws/handoff/tool-approvals`, `/ws/settings`).
//!
//! Owns the per-message `(streamEpoch, seq)` sequence space and `optimisticId`
//! correlation/deduplication so Alma's `DeltaAccumulator` and optimistic send
//! reconciliation behave identically to native `alma-server`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use dashmap::{DashMap, DashSet};
use serde_json::{Map, Value, json};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use ox_core::event_bus::EventBus;
use ox_schema::event::{EventEnvelope, SessionEventData};
use ox_schema::inbox::Item;
use ox_schema::permission::{Asked, Replied, Reply};
use ox_schema::support::ModelRef;
use ox_server::api::AppState;
use ox_tools::form::FormInfo;

use crate::store;
use crate::types::{
    AlmaDelta, AlmaMessage, AlmaThread, AlmaUiMessage, ApprovalDecision, FormInfoWire,
    StreamOutput, UserQuestionDialogResolution, alma_message_from_ox, approval_from_asked,
    format_model_key, iso_from_millis, record_to_value, resolve_context_window,
    thread_from_session, tool_output_to_value, user_parts_from_prompt, user_question_from_form,
};

const BROADCAST_CAPACITY: usize = 512;

/// Maximum number of `(optimisticId, messageId)` correlations retained in
/// memory before evicting the oldest entries in FIFO order.
pub const MAX_OPTIMISTIC_ENTRIES: usize = 2048;

#[derive(Default)]
struct OptimisticCache {
    seen_optimistic: HashSet<String>,
    by_message: HashMap<String, String>,
    order: VecDeque<(String, String)>,
}

impl OptimisticCache {
    fn register(&mut self, optimistic_id: &str, message_id: &str, max_entries: usize) -> bool {
        if self.seen_optimistic.contains(optimistic_id) {
            return false;
        }
        while self.order.len() >= max_entries {
            if let Some((old_opt, old_msg)) = self.order.pop_front() {
                self.seen_optimistic.remove(&old_opt);
                if self.by_message.get(&old_msg).map(String::as_str) == Some(old_opt.as_str()) {
                    self.by_message.remove(&old_msg);
                }
            }
        }
        let opt = optimistic_id.to_owned();
        let msg = message_id.to_owned();
        self.seen_optimistic.insert(opt.clone());
        self.by_message.insert(msg.clone(), opt.clone());
        self.order.push_back((opt, msg));
        true
    }

    fn optimistic_id_for(&self, message_id: &str) -> Option<String> {
        self.by_message.get(message_id).cloned()
    }

    fn forget(&mut self, optimistic_id: &str, message_id: &str) {
        self.seen_optimistic.remove(optimistic_id);
        if self.by_message.get(message_id).map(String::as_str) == Some(optimistic_id) {
            self.by_message.remove(message_id);
        }
        self.order
            .retain(|(opt, msg)| !(opt == optimistic_id && msg == message_id));
    }
}

/// Tracks active streaming state for one assistant message so every emitted
/// [`AlmaDelta`] carries a strictly increasing `seq` under a stable `streamEpoch`.
struct ActiveStream {
    thread_id: String,
    stream_epoch: String,
    last_seq: u64,
    next_part_index: i64,
    text_parts: HashMap<i64, i64>,
    reasoning_parts: HashMap<i64, i64>,
    tool_parts: HashMap<String, i64>,
}

impl ActiveStream {
    fn new(thread_id: String, message_id: &str) -> Self {
        Self {
            thread_id,
            stream_epoch: format!("ep_{message_id}"),
            last_seq: 0,
            next_part_index: 0,
            text_parts: HashMap::new(),
            reasoning_parts: HashMap::new(),
            tool_parts: HashMap::new(),
        }
    }

    fn next_seq(&mut self) -> u64 {
        self.last_seq += 1;
        self.last_seq
    }

    fn alloc_part(&mut self) -> i64 {
        let idx = self.next_part_index;
        self.next_part_index += 1;
        idx
    }
}

/// Shared broadcast hub and stream state tracker for all connected Alma clients.
pub struct StreamHub {
    threads_tx: broadcast::Sender<String>,
    approvals_tx: broadcast::Sender<String>,
    questions_tx: broadcast::Sender<String>,
    settings_tx: broadcast::Sender<String>,
    active_streams: DashMap<String, ActiveStream>,
    compacting_threads: DashSet<String>,
    /// Bounded FIFO cache correlating `optimisticId` <-> `ox` message/inbox ID.
    optimistic: Mutex<OptimisticCache>,
}

impl StreamHub {
    #[must_use]
    pub fn new() -> Arc<Self> {
        let (threads_tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        let (approvals_tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        let (questions_tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        let (settings_tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        Arc::new(Self {
            threads_tx,
            approvals_tx,
            questions_tx,
            settings_tx,
            active_streams: DashMap::new(),
            compacting_threads: DashSet::new(),
            optimistic: Mutex::new(OptimisticCache::default()),
        })
    }

    #[must_use]
    pub fn subscribe_threads(&self) -> broadcast::Receiver<String> {
        self.threads_tx.subscribe()
    }

    #[must_use]
    pub fn subscribe_approvals(&self) -> broadcast::Receiver<String> {
        self.approvals_tx.subscribe()
    }

    #[must_use]
    pub fn subscribe_questions(&self) -> broadcast::Receiver<String> {
        self.questions_tx.subscribe()
    }

    #[must_use]
    pub fn subscribe_settings(&self) -> broadcast::Receiver<String> {
        self.settings_tx.subscribe()
    }

    /// Return sorted IDs of threads currently undergoing context compaction.
    #[must_use]
    pub fn compacting_sessions(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .compacting_threads
            .iter()
            .map(|entry| entry.key().clone())
            .collect();
        ids.sort();
        ids
    }

    /// Record a client `optimisticId` before publishing `InboxEnqueued`.
    /// Returns `false` if this `optimisticId` was already accepted (duplicate resend).
    #[must_use]
    pub fn register_optimistic(&self, optimistic_id: &str, message_id: &str) -> bool {
        let mut cache = self
            .optimistic
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        cache.register(optimistic_id, message_id, MAX_OPTIMISTIC_ENTRIES)
    }

    /// Roll back an in-flight `optimisticId` registration when admission fails
    /// before writing a durable row, allowing a subsequent retry to succeed.
    pub fn forget_optimistic(&self, optimistic_id: &str, message_id: &str) {
        let mut cache = self
            .optimistic
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        cache.forget(optimistic_id, message_id);
    }

    /// Look up the client `optimisticId` associated with an `ox` message ID.
    #[must_use]
    pub fn optimistic_id_for(&self, message_id: &str) -> Option<String> {
        let cache = self
            .optimistic
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        cache.optimistic_id_for(message_id)
    }

    /// Return `(streamEpoch, lastSeq)` if `message_id` is currently streaming.
    #[must_use]
    pub fn active_watermark(&self, message_id: &str) -> Option<(String, u64)> {
        self.active_streams
            .get(message_id)
            .map(|entry| (entry.stream_epoch.clone(), entry.last_seq))
    }

    pub fn broadcast_thread_event(&self, event_type: &str, data: Value) {
        let frame = json!({
            "type": event_type,
            "data": data,
            "timestamp": iso_from_millis(ox_schema::id::now_millis()),
        });
        if let Ok(encoded) = serde_json::to_string(&frame) {
            let _ = self.threads_tx.send(encoded);
        }
    }

    pub fn broadcast_thread_updated(&self, thread: &AlmaThread) {
        if let Ok(data) = serde_json::to_value(thread) {
            self.broadcast_thread_event("thread_updated", data);
        }
    }

    pub fn broadcast_settings_changed(&self, snapshot: &Value) {
        let frame = json!({
            "type": "settings_updated",
            "data": snapshot,
            "timestamp": iso_from_millis(ox_schema::id::now_millis()),
        });
        if let Ok(encoded) = serde_json::to_string(&frame) {
            let _ = self.settings_tx.send(encoded);
        }
    }

    fn broadcast_approval_frame(&self, frame: Value) {
        if let Ok(encoded) = serde_json::to_string(&frame) {
            let _ = self.approvals_tx.send(encoded);
        }
    }

    fn broadcast_question_frame(&self, frame: Value) {
        if let Ok(encoded) = serde_json::to_string(&frame) {
            let _ = self.questions_tx.send(encoded);
        }
    }

    fn emit_delta(&self, delta: AlmaDelta) {
        let thread_id = delta.thread_id.clone();
        let message_id = delta.message_id.clone();
        self.broadcast_thread_event(
            "message_delta",
            json!({
                "threadId": thread_id,
                "messageId": message_id,
                "deltas": [delta],
            }),
        );
    }

    /// Spawn the single background loop translating `ox` [`EventBus`] envelopes
    /// into Alma WebSocket events until `stop` is cancelled.
    #[must_use]
    pub fn spawn_bridge(
        self: &Arc<Self>,
        app: AppState,
        bus: EventBus,
        stop: CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        let hub = Arc::clone(self);
        tokio::spawn(async move {
            let mut rx = bus.subscribe();
            loop {
                tokio::select! {
                    () = stop.cancelled() => return,
                    received = rx.recv() => match received {
                        Ok(envelope) => hub.handle_envelope(&app, envelope).await,
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            tracing::warn!(skipped, "ox-alma event bridge lagged behind bus");
                        }
                        Err(broadcast::error::RecvError::Closed) => return,
                    }
                }
            }
        })
    }

    async fn handle_envelope(&self, app: &AppState, envelope: EventEnvelope<Value>) {
        // Handle non-session ephemeral events (permissions) first.
        match envelope.kind.as_str() {
            "permission.asked" => {
                if let Ok(asked) = serde_json::from_value::<Asked>(envelope.data) {
                    let req = approval_from_asked(&asked);
                    self.broadcast_approval_frame(json!({ "type": "show", "request": req }));
                }
                return;
            }
            "permission.replied" => {
                if let Ok(replied) = serde_json::from_value::<Replied>(envelope.data) {
                    let (approved, action) = match replied.reply {
                        Reply::Once => (true, "allow_once"),
                        Reply::Always => (true, "allow_always"),
                        Reply::Reject => (false, "deny"),
                    };
                    let decision = ApprovalDecision {
                        request_id: replied.request_id,
                        approved,
                        reason: action.to_owned(),
                        action: action.to_owned(),
                        deny_reason: None,
                    };
                    self.broadcast_approval_frame(
                        json!({ "type": "resolved", "decision": decision }),
                    );
                }
                return;
            }
            "form.created" => {
                if let Some(raw_form) = envelope.data.get("form")
                    && let Ok(wire) = serde_json::from_value::<FormInfoWire>(raw_form.clone())
                {
                    let info = FormInfo::from(wire);
                    let req = user_question_from_form(&info);
                    self.broadcast_question_frame(json!({ "type": "show", "request": req }));
                }
                return;
            }
            "form.replied" => {
                if let Some(id) = envelope.data.get("id").and_then(Value::as_str) {
                    let decision = UserQuestionDialogResolution {
                        request_id: id.to_owned(),
                        action: "accept".to_owned(),
                        reason: "answered".to_owned(),
                    };
                    self.broadcast_question_frame(
                        json!({ "type": "resolved", "decision": decision }),
                    );
                }
                return;
            }
            "form.cancelled" => {
                if let Some(id) = envelope.data.get("id").and_then(Value::as_str) {
                    let decision = UserQuestionDialogResolution {
                        request_id: id.to_owned(),
                        action: "cancel".to_owned(),
                        reason: "cancelled".to_owned(),
                    };
                    self.broadcast_question_frame(
                        json!({ "type": "resolved", "decision": decision }),
                    );
                }
                return;
            }
            _ => {}
        }

        let created = envelope.created;
        let typed = envelope.parse_typed();
        self.handle_session_event(app, created, typed.data).await;
    }

    async fn handle_session_event(&self, app: &AppState, created: i64, event: SessionEventData) {
        match event {
            SessionEventData::SessionCreated { session_id, .. } => {
                if let Ok(Some(row)) = store::load_session(&app.db, &session_id).await {
                    let thread = thread_from_session(&row, app.runner.is_active(&session_id));
                    if let Ok(data) = serde_json::to_value(thread) {
                        self.broadcast_thread_event("thread_created", data);
                    }
                }
            }
            SessionEventData::SessionRenamed { session_id, title } => {
                self.broadcast_thread_event(
                    "title_generated",
                    json!({ "threadId": session_id, "title": title }),
                );
                if let Ok(Some(row)) = store::load_session(&app.db, &session_id).await {
                    let thread = thread_from_session(&row, app.runner.is_active(&session_id));
                    self.broadcast_thread_updated(&thread);
                }
            }
            SessionEventData::SessionDeleted { session_id } => {
                self.compacting_threads.remove(&session_id);
                self.broadcast_thread_event("thread_deleted", json!({ "id": session_id }));
            }
            SessionEventData::ExecutionStarted { session_id } => {
                self.broadcast_thread_event(
                    "thread_generating",
                    json!({ "id": session_id, "isGenerating": true }),
                );
            }
            SessionEventData::ExecutionSucceeded { session_id } => {
                self.broadcast_thread_event(
                    "generation_completed",
                    json!({ "threadId": session_id }),
                );
                self.broadcast_thread_event(
                    "thread_generating",
                    json!({ "id": session_id, "isGenerating": false }),
                );
            }
            SessionEventData::ExecutionInterrupted { session_id, .. } => {
                self.broadcast_thread_event(
                    "generation_stopped",
                    json!({ "threadId": session_id }),
                );
                self.broadcast_thread_event(
                    "thread_generating",
                    json!({ "id": session_id, "isGenerating": false }),
                );
            }
            SessionEventData::ExecutionFailed { session_id, error } => {
                self.broadcast_thread_event(
                    "generation_error",
                    json!({
                        "threadId": session_id,
                        "error": { "message": error.message, "type": error.kind },
                        "message": error.message,
                    }),
                );
                self.broadcast_thread_event(
                    "thread_generating",
                    json!({ "id": session_id, "isGenerating": false }),
                );
            }
            SessionEventData::InboxEnqueued {
                session_id,
                inbox_id,
                item: Item::User { payload, .. },
            } => {
                let ts = iso_from_millis(created);
                let mut metadata = Map::new();
                let optimistic_id = payload
                    .metadata
                    .as_ref()
                    .and_then(|m| m.get("optimisticId"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .or_else(|| self.optimistic_id_for(&inbox_id));
                if let Some(oid) = optimistic_id {
                    metadata.insert("optimisticId".to_owned(), json!(oid));
                }
                let msg = AlmaMessage {
                    id: inbox_id.clone(),
                    thread_id: session_id,
                    message: AlmaUiMessage {
                        id: inbox_id,
                        role: "user".to_owned(),
                        parts: user_parts_from_prompt(&payload.prompt),
                    },
                    timestamp: ts.clone(),
                    metadata,
                    created_at: ts.clone(),
                    updated_at: ts,
                };
                if let Ok(data) = serde_json::to_value(msg) {
                    self.broadcast_thread_event("message_added", data);
                }
            }
            SessionEventData::StepStarted {
                session_id,
                assistant_message_id,
                model,
                started,
                ..
            } => {
                let stream = ActiveStream::new(session_id.clone(), &assistant_message_id);
                let epoch = stream.stream_epoch.clone();
                self.active_streams
                    .insert(assistant_message_id.clone(), stream);

                let ts = iso_from_millis(started);
                let mut metadata = Map::new();
                metadata.insert("streamEpoch".to_owned(), json!(epoch));
                metadata.insert("streamSeq".to_owned(), json!(0));
                metadata.insert(
                    "model".to_owned(),
                    json!(format_model_key(&model.provider_id, &model.id)),
                );
                let msg = AlmaMessage {
                    id: assistant_message_id.clone(),
                    thread_id: session_id,
                    message: AlmaUiMessage {
                        id: assistant_message_id,
                        role: "assistant".to_owned(),
                        parts: Vec::new(),
                    },
                    timestamp: ts.clone(),
                    metadata,
                    created_at: ts.clone(),
                    updated_at: ts,
                };
                if let Ok(data) = serde_json::to_value(msg) {
                    self.broadcast_thread_event("message_added", data);
                }
            }
            SessionEventData::TextStarted {
                session_id,
                assistant_message_id,
                ordinal,
            } => {
                self.on_text_or_reasoning_started(
                    &session_id,
                    &assistant_message_id,
                    ordinal,
                    false,
                );
            }
            SessionEventData::TextDelta {
                session_id,
                assistant_message_id,
                ordinal,
                delta,
            } => {
                self.on_text_or_reasoning_delta(
                    &session_id,
                    &assistant_message_id,
                    ordinal,
                    delta,
                    false,
                );
            }
            SessionEventData::TextEnded {
                session_id,
                assistant_message_id,
                ordinal,
                ..
            } => {
                self.on_text_or_reasoning_ended(&session_id, &assistant_message_id, ordinal, false);
            }
            SessionEventData::ReasoningStarted {
                session_id,
                assistant_message_id,
                ordinal,
                ..
            } => {
                self.on_text_or_reasoning_started(
                    &session_id,
                    &assistant_message_id,
                    ordinal,
                    true,
                );
            }
            SessionEventData::ReasoningDelta {
                session_id,
                assistant_message_id,
                ordinal,
                delta,
            } => {
                self.on_text_or_reasoning_delta(
                    &session_id,
                    &assistant_message_id,
                    ordinal,
                    delta,
                    true,
                );
            }
            SessionEventData::ReasoningEnded {
                session_id,
                assistant_message_id,
                ordinal,
                ..
            } => {
                self.on_text_or_reasoning_ended(&session_id, &assistant_message_id, ordinal, true);
            }
            SessionEventData::ToolInputStarted {
                session_id,
                assistant_message_id,
                id,
                name,
            } => {
                let delta = {
                    let mut entry = self
                        .active_streams
                        .entry(assistant_message_id.clone())
                        .or_insert_with(|| {
                            ActiveStream::new(session_id.clone(), &assistant_message_id)
                        });
                    let part_index = entry.alloc_part();
                    entry.tool_parts.insert(id.clone(), part_index);
                    let seq = entry.next_seq();
                    AlmaDelta {
                        kind: "part_add",
                        message_id: assistant_message_id.clone(),
                        thread_id: entry.thread_id.clone(),
                        stream_epoch: entry.stream_epoch.clone(),
                        seq,
                        part_index,
                        text: None,
                        part: Some(json!({
                            "type": format!("tool-{name}"),
                            "toolCallId": id,
                            "toolName": name,
                            "state": "input-streaming",
                            "input": {},
                        })),
                        tool_call_id: Some(id),
                        updates: None,
                        output: None,
                        state: None,
                        error_text: None,
                        input: None,
                        stream: None,
                    }
                };
                self.emit_delta(delta);
            }
            SessionEventData::ToolCalled {
                session_id,
                assistant_message_id,
                id,
                input,
                ..
            } => {
                let delta = {
                    let mut entry = self
                        .active_streams
                        .entry(assistant_message_id.clone())
                        .or_insert_with(|| {
                            ActiveStream::new(session_id.clone(), &assistant_message_id)
                        });
                    let part_index = entry.tool_parts.get(&id).copied().unwrap_or(-1);
                    let seq = entry.next_seq();
                    let mut updates = Map::new();
                    updates.insert("state".to_owned(), json!("input-available"));
                    updates.insert("input".to_owned(), record_to_value(&input));
                    AlmaDelta {
                        kind: "part_update",
                        message_id: assistant_message_id.clone(),
                        thread_id: entry.thread_id.clone(),
                        stream_epoch: entry.stream_epoch.clone(),
                        seq,
                        part_index,
                        text: None,
                        part: None,
                        tool_call_id: Some(id),
                        updates: Some(updates),
                        output: None,
                        state: None,
                        error_text: None,
                        input: None,
                        stream: None,
                    }
                };
                self.emit_delta(delta);
            }
            SessionEventData::ToolProgress {
                session_id,
                assistant_message_id,
                id,
                metadata,
            } => {
                let stdout = metadata
                    .get("stdout")
                    .or_else(|| metadata.get("output"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let stderr = metadata
                    .get("stderr")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if stdout.is_empty() && stderr.is_empty() {
                    return;
                }
                let delta = {
                    let entry = self
                        .active_streams
                        .entry(assistant_message_id.clone())
                        .or_insert_with(|| {
                            ActiveStream::new(session_id.clone(), &assistant_message_id)
                        });
                    let part_index = entry.tool_parts.get(&id).copied().unwrap_or(-1);
                    AlmaDelta {
                        kind: "tool_output_streaming",
                        message_id: assistant_message_id.clone(),
                        thread_id: entry.thread_id.clone(),
                        stream_epoch: entry.stream_epoch.clone(),
                        seq: 0,
                        part_index,
                        text: None,
                        part: None,
                        tool_call_id: Some(id),
                        updates: None,
                        output: None,
                        state: None,
                        error_text: None,
                        input: None,
                        stream: Some(StreamOutput {
                            stdout: stdout.to_owned(),
                            stderr: stderr.to_owned(),
                        }),
                    }
                };
                self.emit_delta(delta);
            }
            SessionEventData::ToolSuccess {
                session_id,
                assistant_message_id,
                id,
                content,
                ..
            } => {
                let delta = {
                    let mut entry = self
                        .active_streams
                        .entry(assistant_message_id.clone())
                        .or_insert_with(|| {
                            ActiveStream::new(session_id.clone(), &assistant_message_id)
                        });
                    let part_index = entry.tool_parts.get(&id).copied().unwrap_or(-1);
                    let seq = entry.next_seq();
                    AlmaDelta {
                        kind: "tool_output_set",
                        message_id: assistant_message_id.clone(),
                        thread_id: entry.thread_id.clone(),
                        stream_epoch: entry.stream_epoch.clone(),
                        seq,
                        part_index,
                        text: None,
                        part: None,
                        tool_call_id: Some(id),
                        updates: None,
                        output: Some(tool_output_to_value(&content)),
                        state: Some("output-available"),
                        error_text: None,
                        input: None,
                        stream: None,
                    }
                };
                self.emit_delta(delta);
            }
            SessionEventData::ToolFailed {
                session_id,
                assistant_message_id,
                id,
                error,
                content,
                ..
            } => {
                let delta = {
                    let mut entry = self
                        .active_streams
                        .entry(assistant_message_id.clone())
                        .or_insert_with(|| {
                            ActiveStream::new(session_id.clone(), &assistant_message_id)
                        });
                    let part_index = entry.tool_parts.get(&id).copied().unwrap_or(-1);
                    let seq = entry.next_seq();
                    AlmaDelta {
                        kind: "tool_output_set",
                        message_id: assistant_message_id.clone(),
                        thread_id: entry.thread_id.clone(),
                        stream_epoch: entry.stream_epoch.clone(),
                        seq,
                        part_index,
                        text: None,
                        part: None,
                        tool_call_id: Some(id),
                        updates: None,
                        output: content.as_deref().map(tool_output_to_value),
                        state: Some("output-error"),
                        error_text: Some(error.message),
                        input: None,
                        stream: None,
                    }
                };
                self.emit_delta(delta);
            }
            SessionEventData::StepEnded {
                session_id,
                assistant_message_id,
                ..
            } => {
                self.finish_step_stream(app, &session_id, &assistant_message_id)
                    .await;
                self.broadcast_context_usage(app, &session_id).await;
            }
            SessionEventData::StepFailed {
                session_id,
                assistant_message_id,
                ..
            } => {
                self.finish_step_stream(app, &session_id, &assistant_message_id)
                    .await;
            }
            SessionEventData::CompactionStarted { session_id, .. } => {
                self.compacting_threads.insert(session_id.clone());
                self.broadcast_thread_event(
                    "context_compaction_started",
                    json!({
                        "threadId": session_id,
                        "messageCount": 0,
                    }),
                );
            }
            SessionEventData::CompactionEnded { session_id, .. } => {
                self.compacting_threads.remove(&session_id);
                self.broadcast_thread_event(
                    "context_compacted",
                    json!({
                        "threadId": session_id,
                        "originalTokens": 0,
                        "compactedTokens": 0,
                        "compactedMessageCount": 0,
                        "success": true,
                    }),
                );
            }
            SessionEventData::CompactionFailed { session_id, .. } => {
                self.compacting_threads.remove(&session_id);
                self.broadcast_thread_event(
                    "context_compacted",
                    json!({
                        "threadId": session_id,
                        "originalTokens": 0,
                        "compactedTokens": 0,
                        "compactedMessageCount": 0,
                        "success": false,
                    }),
                );
            }
            _ => {}
        }
    }

    async fn finish_step_stream(
        &self,
        app: &AppState,
        session_id: &str,
        assistant_message_id: &str,
    ) {
        let finished = self.active_streams.remove(assistant_message_id);
        if let Ok(Some(ox_msg)) = store::load_message(
            &app.db,
            &app.services().tools.live_tool_metadata,
            session_id,
            assistant_message_id,
        )
        .await
            && let Some(mut alma_msg) = alma_message_from_ox(session_id, &ox_msg, 0, None)
        {
            if let Some((_, stream)) = finished {
                alma_msg
                    .metadata
                    .insert("streamEpoch".to_owned(), json!(stream.stream_epoch));
                alma_msg
                    .metadata
                    .insert("streamSeq".to_owned(), json!(stream.last_seq));
            }
            if let Ok(data) = serde_json::to_value(alma_msg) {
                self.broadcast_thread_event("message_updated", data);
            }
        }
    }

    async fn broadcast_context_usage(&self, app: &AppState, session_id: &str) {
        let Ok(Some(session)) = store::load_session(&app.db, session_id).await else {
            return;
        };
        let svc = app.services();
        let entries = svc.model_catalog.entries().await;
        let model_ref = session
            .model
            .as_deref()
            .and_then(|raw| serde_json::from_str::<ModelRef>(raw).ok());
        let context_window =
            resolve_context_window(model_ref.as_ref(), &svc.model_catalog, &entries);
        let total_tokens = session.tokens_input + session.tokens_cache_read;
        let raw_pct = if context_window > 0 {
            ((total_tokens as f64 / context_window as f64) * 100.0).min(100.0)
        } else {
            0.0
        };
        let usage_percent = (raw_pct * 10.0).round() / 10.0;
        self.broadcast_thread_event(
            "context_usage_update",
            json!({
                "threadId": session_id,
                "usagePercent": usage_percent,
                "totalTokens": total_tokens,
                "contextWindow": context_window,
            }),
        );
    }

    fn on_text_or_reasoning_started(
        &self,
        session_id: &str,
        assistant_message_id: &str,
        ordinal: i64,
        is_reasoning: bool,
    ) {
        let delta = {
            let mut entry = self
                .active_streams
                .entry(assistant_message_id.to_owned())
                .or_insert_with(|| ActiveStream::new(session_id.to_owned(), assistant_message_id));
            let map = if is_reasoning {
                &mut entry.reasoning_parts
            } else {
                &mut entry.text_parts
            };
            if map.contains_key(&ordinal) {
                return;
            }
            let part_index = entry.alloc_part();
            let map = if is_reasoning {
                &mut entry.reasoning_parts
            } else {
                &mut entry.text_parts
            };
            map.insert(ordinal, part_index);
            let seq = entry.next_seq();
            let part_type = if is_reasoning { "reasoning" } else { "text" };
            AlmaDelta {
                kind: "part_add",
                message_id: assistant_message_id.to_owned(),
                thread_id: entry.thread_id.clone(),
                stream_epoch: entry.stream_epoch.clone(),
                seq,
                part_index,
                text: None,
                part: Some(json!({
                    "type": part_type,
                    "text": "",
                    "state": "streaming",
                })),
                tool_call_id: None,
                updates: None,
                output: None,
                state: None,
                error_text: None,
                input: None,
                stream: None,
            }
        };
        self.emit_delta(delta);
    }

    fn on_text_or_reasoning_delta(
        &self,
        session_id: &str,
        assistant_message_id: &str,
        ordinal: i64,
        text: String,
        is_reasoning: bool,
    ) {
        // Lazily open the part if a delta arrives without an explicit started event.
        let needs_start = self
            .active_streams
            .get(assistant_message_id)
            .map(|entry| {
                if is_reasoning {
                    !entry.reasoning_parts.contains_key(&ordinal)
                } else {
                    !entry.text_parts.contains_key(&ordinal)
                }
            })
            .unwrap_or(true);
        if needs_start {
            self.on_text_or_reasoning_started(
                session_id,
                assistant_message_id,
                ordinal,
                is_reasoning,
            );
        }
        let delta = {
            let mut entry = self
                .active_streams
                .entry(assistant_message_id.to_owned())
                .or_insert_with(|| ActiveStream::new(session_id.to_owned(), assistant_message_id));
            let part_index = if is_reasoning {
                entry.reasoning_parts.get(&ordinal).copied().unwrap_or(0)
            } else {
                entry.text_parts.get(&ordinal).copied().unwrap_or(0)
            };
            let seq = entry.next_seq();
            AlmaDelta {
                kind: "text_append",
                message_id: assistant_message_id.to_owned(),
                thread_id: entry.thread_id.clone(),
                stream_epoch: entry.stream_epoch.clone(),
                seq,
                part_index,
                text: Some(text),
                part: None,
                tool_call_id: None,
                updates: None,
                output: None,
                state: None,
                error_text: None,
                input: None,
                stream: None,
            }
        };
        self.emit_delta(delta);
    }

    fn on_text_or_reasoning_ended(
        &self,
        session_id: &str,
        assistant_message_id: &str,
        ordinal: i64,
        is_reasoning: bool,
    ) {
        let delta = {
            let Some(mut entry) = self.active_streams.get_mut(assistant_message_id) else {
                return;
            };
            let part_index = if is_reasoning {
                entry.reasoning_parts.get(&ordinal).copied()
            } else {
                entry.text_parts.get(&ordinal).copied()
            };
            let Some(part_index) = part_index else {
                return;
            };
            let seq = entry.next_seq();
            AlmaDelta {
                kind: "text_done",
                message_id: assistant_message_id.to_owned(),
                thread_id: session_id.to_owned(),
                stream_epoch: entry.stream_epoch.clone(),
                seq,
                part_index,
                text: None,
                part: None,
                tool_call_id: None,
                updates: None,
                output: None,
                state: None,
                error_text: None,
                input: None,
                stream: None,
            }
        };
        self.emit_delta(delta);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optimistic_id_deduplicates_resends() {
        let hub = StreamHub::new();
        assert!(hub.register_optimistic("opt_1", "msg_1"));
        assert!(!hub.register_optimistic("opt_1", "msg_2"));
        assert_eq!(hub.optimistic_id_for("msg_1").as_deref(), Some("opt_1"));
        assert_eq!(hub.optimistic_id_for("msg_2"), None);
    }

    #[test]
    fn delta_sequences_increase_monotonically() {
        let hub = StreamHub::new();
        let mut rx = hub.subscribe_threads();
        hub.on_text_or_reasoning_started("ses_1", "msg_a1", 0, false);
        hub.on_text_or_reasoning_delta("ses_1", "msg_a1", 0, "hel".to_owned(), false);
        hub.on_text_or_reasoning_delta("ses_1", "msg_a1", 0, "lo".to_owned(), false);
        hub.on_text_or_reasoning_ended("ses_1", "msg_a1", 0, false);

        let frames: Vec<Value> = (0..4)
            .map(|_| {
                let raw = rx.try_recv().expect("frame should be broadcast");
                serde_json::from_str(&raw).expect("valid json frame")
            })
            .collect();

        let seqs: Vec<u64> = frames
            .iter()
            .map(|f| f["data"]["deltas"][0]["seq"].as_u64().expect("seq"))
            .collect();
        assert_eq!(seqs, vec![1, 2, 3, 4]);
        assert_eq!(frames[0]["data"]["deltas"][0]["type"], "part_add");
        assert_eq!(frames[1]["data"]["deltas"][0]["type"], "text_append");
        assert_eq!(frames[1]["data"]["deltas"][0]["text"], "hel");
        assert_eq!(frames[3]["data"]["deltas"][0]["type"], "text_done");
    }
}
