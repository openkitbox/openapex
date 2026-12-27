//! Responses SSE decoding: typed Responses events become the engine's
//! [`StreamEvent`] vocabulary.
//!
//! Function and custom tool calls are announced by `response.output_item.added`
//! with an item id, while input deltas refer to that item id rather than a call
//! ordinal. The decoder keeps only a small item-id → (ordinal, call id, name)
//! map for the life of one stream. Raw output items are kept once per item
//! (`added` / `done`, or the terminal response's `output` array) and moved into
//! a single [`StreamEvent::ProviderState`] at the terminal event; no transcript
//! is rebuilt from deltas.
//!
//! Text, refusal and reasoning deltas use the existing stream vocabulary.
//! Content-part lifecycle events, citations/annotations and server-side tool
//! events carry no engine-side event; a new upstream event type is ignored so
//! it cannot break a turn. Refusal is surfaced as text, as in Chat Completions.
//!
//! Terminal contract: `response.completed` emits usage (when reported),
//! `Finish { reason: "stop" }` and `Done`; `response.incomplete` emits the same
//! shape with `Finish { reason: "length" }`. These reasons are the engine's
//! `map_finish` vocabulary — the upstream event names are not recognized
//! there. `response.failed`, `response.cancelled` and `error` fail the stream
//! without emitting text, tool, usage or terminal events.

use std::collections::{BTreeMap, HashMap};

use serde_json::Value;

use crate::chat_completions::stream::StreamEvent;
use crate::chat_completions::wire::Usage;
use crate::error::ChatError;
use crate::responses::replay::{ResponsesOrigin, ResponsesReplayInput, ResponsesReplayState};
use crate::sse::SseDecoder;

/// Wire marker recorded with replayed items; Chat Completions and Messages use
/// different markers and must never consume a Responses state.
const PROTOCOL_MARKER: &str = "responses/v1";

/// Endpoint identity needed to build a replayable state.
#[derive(Debug)]
struct ReplayIdentity {
    provider: String,
    endpoint: String,
    model: String,
}

/// Decodes one Responses stream.
#[derive(Debug, Default)]
pub struct ResponsesDecoder {
    /// Announced tool items: item id → the engine's view of the call.
    tools: HashMap<String, ToolIdentity>,
    /// How many tool calls this stream has seen.
    next_tool: u32,
    /// Raw output items in wire order, keyed by `output_index`.
    output_items: BTreeMap<u64, Value>,
    /// Item id → `output_index`, for `done` events without an explicit index.
    item_slots: HashMap<String, u64>,
    /// Endpoint identity for the terminal replay record, when requested.
    replay: Option<ReplayIdentity>,
    /// Fingerprint of the request input that produced this stream.
    fingerprint: Option<(String, usize)>,
    /// Highest `sequence_number` seen, used for background resume.
    sequence_number: Option<u64>,
    /// Response id seen on any event, used for chained state modes.
    response_id: Option<String>,
    /// Raw input fragments seen for custom calls, keyed by dense call index.
    custom_input: BTreeMap<u32, String>,
    /// Whether the terminal replay record has already been emitted.
    state_emitted: bool,
}

/// What the engine needs to know about one tool-call item.
#[derive(Debug)]
struct ToolIdentity {
    /// Dense ordinal in this response.
    index: u32,
    /// Call id echoed by the matching result.
    call_id: Option<String>,
    /// Tool name.
    name: Option<String>,
}

impl ResponsesDecoder {
    /// A fresh decoder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Bind the endpoint that produced this stream so the terminal event can
    /// carry its raw items in a replayable [`StreamEvent::ProviderState`].
    #[must_use]
    pub fn with_replay(
        mut self,
        provider: impl Into<String>,
        endpoint: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        self.replay = Some(ReplayIdentity {
            provider: provider.into(),
            endpoint: endpoint.into(),
            model: model.into(),
        });
        self
    }

    /// Bind the input fingerprint so the next chained turn can verify that the
    /// history before this response's raw items is byte-identical to what the
    /// response saw.
    #[must_use]
    pub fn with_fingerprint(mut self, hash: &str, len: usize) -> Self {
        self.fingerprint = Some((hash.to_owned(), len));
        self
    }

    /// Highest `sequence_number` seen so far, for background resume.
    #[must_use]
    pub fn last_sequence_number(&self) -> Option<u64> {
        self.sequence_number
    }

    /// Response id seen so far, for chained state modes.
    #[must_use]
    pub fn response_id(&self) -> Option<&str> {
        self.response_id.as_deref()
    }

    /// The identity for `item_id`, allocating a dense ordinal if the item was
    /// never announced (a forward-compatible fallback for new event orders).
    fn identity(&mut self, item_id: &str) -> &mut ToolIdentity {
        if !self.tools.contains_key(item_id) {
            let index = self.next_tool;
            self.next_tool += 1;
            self.tools.insert(
                item_id.to_owned(),
                ToolIdentity {
                    index,
                    call_id: None,
                    name: None,
                },
            );
        }
        self.tools
            .get_mut(item_id)
            .expect("identity was inserted above")
    }

    /// Slot for one raw item: the wire's `output_index`, a previously announced
    /// item's slot, or the next position when an endpoint supplies neither.
    fn slot(&self, value: &Value, item_id: Option<&str>) -> u64 {
        if let Some(index) = value.get("output_index").and_then(Value::as_u64) {
            return index;
        }
        if let Some(slot) = item_id.and_then(|id| self.item_slots.get(id)) {
            return *slot;
        }
        self.output_items
            .keys()
            .next_back()
            .map_or(0, |last| last + 1)
    }

    /// Keep the announced item once; its `done` event replaces it with the
    /// complete item.
    fn on_output_item_added(&mut self, value: &mut Value) {
        let Some(item) = value
            .get_mut("item")
            .map(std::mem::take)
            .filter(Value::is_object)
        else {
            return;
        };
        let id = item.get("id").and_then(Value::as_str);
        let slot = self.slot(value, id);
        if let Some(id) = id {
            self.item_slots.insert(id.to_owned(), slot);
            if matches!(
                item.get("type").and_then(Value::as_str),
                Some("function_call" | "custom_tool_call")
            ) {
                let identity = self.identity(id);
                identity.call_id = item
                    .get("call_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                identity.name = item.get("name").and_then(Value::as_str).map(str::to_owned);
            }
        }
        self.output_items.insert(slot, item);
    }

    fn on_output_item_done(&mut self, value: &mut Value, out: &mut Vec<StreamEvent>) {
        let Some(item) = value
            .get_mut("item")
            .map(std::mem::take)
            .filter(Value::is_object)
        else {
            return;
        };
        let id = item.get("id").and_then(Value::as_str);
        if matches!(
            item.get("type").and_then(Value::as_str),
            Some("custom_tool_call")
        ) && let Some(input) = item.get("input").and_then(Value::as_str)
            && id.is_some()
        {
            let identity = id.map(|id| self.identity(id)).expect("custom call id");
            identity.call_id = item
                .get("call_id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            identity.name = item.get("name").and_then(Value::as_str).map(str::to_owned);
            let index = identity.index;
            let call_id = identity.call_id.clone();
            let name = identity.name.clone();
            if let std::collections::btree_map::Entry::Vacant(entry) =
                self.custom_input.entry(index)
            {
                entry.insert(String::new());
                self.emit_custom_call(index, call_id, name, input, out);
            }
        }
        let slot = self.slot(value, id);
        if let Some(id) = id
            && !self.item_slots.contains_key(id)
        {
            self.item_slots.insert(id.to_owned(), slot);
        }
        self.output_items.insert(slot, item);
    }

    fn emit_custom_call(
        &self,
        index: u32,
        id: Option<String>,
        name: Option<String>,
        input: &str,
        out: &mut Vec<StreamEvent>,
    ) {
        out.push(StreamEvent::ToolCallDelta {
            index,
            id,
            name,
            arguments: format!("{{\"code\":\"{}\"}}", json_string_fragment(input)),
        });
    }

    /// stream. The terminal `output` array wins over the accumulated items;
    /// endpoints that omit it still replay the items seen in the stream.
    fn record_state(&mut self, value: &mut Value, out: &mut Vec<StreamEvent>) {
        let Some(identity) = &self.replay else {
            return;
        };
        let items =
            terminal_output(value).unwrap_or_else(|| self.output_items.values().cloned().collect());
        let state = ResponsesReplayState::new(
            ResponsesOrigin::new(&identity.provider, &identity.endpoint, PROTOCOL_MARKER),
            ResponsesReplayInput {
                model: identity.model.clone(),
                response_id: self.response_id.clone(),
                conversation_id: response_conversation_id(value),
                sequence_number: self.sequence_number,
                items,
                input_fingerprint: self
                    .fingerprint
                    .as_ref()
                    .map_or_else(String::new, |(hash, _)| hash.clone()),
                input_len: self.fingerprint.as_ref().map_or(0, |(_, len)| *len),
            },
        );
        match state.into_provider_state() {
            Ok(record) => out.push(StreamEvent::ProviderState(record)),
            Err(error) => tracing::warn!(%error, "could not serialize Responses replay state"),
        }
    }
}

impl SseDecoder for ResponsesDecoder {
    fn decode(&mut self, payload: &str, out: &mut Vec<StreamEvent>) -> Result<(), ChatError> {
        let payload = payload.trim();
        if payload.is_empty() {
            return Ok(());
        }
        if payload == "[DONE]" {
            out.push(StreamEvent::Done);
            return Ok(());
        }
        let mut value: Value = serde_json::from_str(payload)
            .map_err(|error| ChatError::Sse(format!("invalid JSON payload: {error}")))?;
        let Some(kind) = value.get("type").and_then(Value::as_str).map(str::to_owned) else {
            return Ok(());
        };
        if let Some(sequence) = value.get("sequence_number").and_then(Value::as_u64) {
            self.sequence_number = Some(sequence);
        }
        if let Some(id) = response_id_of(&value) {
            self.response_id = Some(id.to_owned());
        }
        match kind.as_str() {
            "response.output_text.delta" | "response.refusal.delta" => text_delta(&value, out),
            "response.reasoning_summary_text.delta" | "response.reasoning.delta" => {
                reasoning_delta(&value, out);
            }
            "response.output_item.added" => self.on_output_item_added(&mut value),
            "response.output_item.done" => self.on_output_item_done(&mut value, out),
            "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta" => {
                self.tool_delta(&value, out);
            }
            "response.completed" | "response.incomplete" => {
                if !self.custom_input.is_empty() {
                    for index in self.custom_input.keys().copied() {
                        if self.custom_input[&index].is_empty() {
                            continue;
                        }
                        out.push(StreamEvent::ToolCallDelta {
                            index,
                            id: None,
                            name: None,
                            arguments: "\"}".to_owned(),
                        });
                    }
                    self.custom_input.clear();
                }
                if !self.state_emitted {
                    self.record_state(&mut value, out);
                    self.state_emitted = true;
                }
                if let Some(usage) = usage_from(&value) {
                    out.push(StreamEvent::Usage(usage));
                }
                let reason = if kind == "response.completed" {
                    "stop"
                } else {
                    "length"
                };
                out.push(StreamEvent::Finish {
                    reason: reason.to_owned(),
                });
                out.push(StreamEvent::Done);
            }
            "response.failed" => return Err(upstream_error(&value, "response failed")),
            "response.cancelled" => return Err(upstream_error(&value, "response cancelled")),
            "error" => return Err(upstream_error(&value, "upstream error")),
            // Forward compatibility: lifecycle, annotation, server-side tool
            // and unknown events must not fail the turn or duplicate deltas.
            _ => {}
        }
        Ok(())
    }
}

impl ResponsesDecoder {
    /// One tool-input delta, keyed by the announced item id.
    fn tool_delta(&mut self, value: &Value, out: &mut Vec<StreamEvent>) {
        let (Some(item_id), Some(delta)) = (
            value.get("item_id").and_then(Value::as_str),
            value.get("delta").and_then(Value::as_str),
        ) else {
            return;
        };
        if delta.is_empty() {
            return;
        }
        let index = self.identity(item_id).index;
        let custom = value
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|kind| kind.contains("custom_tool_call"));
        let arguments = if custom {
            let input = self.custom_input.entry(index).or_default();
            input.push_str(delta);
            if input.len() == delta.len() {
                format!("{{\"code\":\"{}", json_string_fragment(delta))
            } else {
                json_string_fragment(delta)
            }
        } else {
            delta.to_owned()
        };
        let (id, name) = self
            .tools
            .get(item_id)
            .map(|identity| (identity.call_id.clone(), identity.name.clone()))
            .unwrap_or((None, None));
        out.push(StreamEvent::ToolCallDelta {
            index,
            id,
            name,
            arguments,
        });
    }
}

fn json_string_fragment(value: &str) -> String {
    let serialized = serde_json::to_string(value).expect("a string always serializes");
    serialized[1..serialized.len() - 1].to_owned()
}

fn text_delta(value: &Value, out: &mut Vec<StreamEvent>) {
    if let Some(delta) = value.get("delta").and_then(Value::as_str)
        && !delta.is_empty()
    {
        out.push(StreamEvent::TextDelta(delta.to_owned()));
    }
}

fn reasoning_delta(value: &Value, out: &mut Vec<StreamEvent>) {
    if let Some(delta) = value.get("delta").and_then(Value::as_str)
        && !delta.is_empty()
    {
        out.push(StreamEvent::ReasoningDelta(delta.to_owned()));
    }
}

/// Response id on any event (`response.id` or `response_id`).
fn response_id_of(value: &Value) -> Option<&str> {
    value
        .get("response")
        .and_then(|response| response.get("id"))
        .and_then(Value::as_str)
        .or_else(|| value.get("response_id").and_then(Value::as_str))
}

/// Conversation id carried by a terminal response, when present.
fn response_conversation_id(value: &Value) -> Option<String> {
    value
        .get("response")
        .and_then(|response| response.get("conversation"))
        .and_then(|conversation| conversation.get("id"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// Take the complete `output` array out of a terminal event without cloning it.
fn terminal_output(value: &mut Value) -> Option<Vec<Value>> {
    let output = value
        .get_mut("response")?
        .get_mut("output")?
        .as_array_mut()?;
    Some(std::mem::take(output))
}

/// The usage object of a terminal response event, when present.
fn usage_from(value: &Value) -> Option<Usage> {
    let usage = value
        .get("response")
        .and_then(|response| response.get("usage"))
        .or_else(|| value.get("usage"))?;
    let count = |parent: Option<&Value>, field: &str| {
        parent
            .and_then(|parent| parent.get(field))
            .and_then(Value::as_u64)
    };
    let input_details = usage.get("input_tokens_details");
    let output_details = usage.get("output_tokens_details");
    Some(Usage::new(
        count(Some(usage), "input_tokens").unwrap_or(0),
        count(Some(usage), "output_tokens").unwrap_or(0),
        count(input_details, "cached_tokens"),
        count(input_details, "cache_write_tokens"),
        count(output_details, "reasoning_tokens"),
    ))
}

/// An upstream failure message, with the provider's code when it sent one.
fn upstream_error(value: &Value, fallback: &str) -> ChatError {
    let error = value
        .get("error")
        .filter(|error| error.is_object())
        .or_else(|| {
            value
                .get("response")
                .and_then(|response| response.get("error"))
                .filter(|error| error.is_object())
        });
    let message = error
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .or_else(|| error.and_then(Value::as_str))
        .or_else(|| value.get("message").and_then(Value::as_str))
        .unwrap_or(fallback);
    let code = error
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str)
        .or_else(|| value.get("code").and_then(Value::as_str));
    let message = match code {
        Some(code) => format!("{code}: {message}"),
        None => message.to_owned(),
    };
    ChatError::Upstream(ox_context::redact::scrub_text(&message).into_owned())
}
