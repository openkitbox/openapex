//! Reverse translation from ACP `SessionUpdate` notifications into ox
//! [`SessionEventData`] events.
//!
//! Strictly upholds `ox-core::projector::message_updater` invariants:
//! - Every assistant message starts with `StepStarted` before any content event.
//! - Text and reasoning runs open with `Started(ordinal)`, stream via
//!   ephemeral `Delta(ordinal)`, and close with `Ended(ordinal, full_text)`
//!   whenever the block kind changes or the turn ends.
//! - Every tool call transitions through `ToolInputStarted` ->
//!   `ToolInputEnded` -> `ToolCalled(executed: true)` -> `ToolProgress`* ->
//!   `ToolSuccess` | `ToolFailed` (even when the ACP agent delivers a tool
//!   call already in a terminal state).

use std::collections::BTreeMap;

use ox_acp_client::schema::{
    ContentBlock, SessionConfigOption, SessionUpdate, ToolCall, ToolCallContent, ToolCallLocation,
    ToolCallStatus, ToolCallUpdate, ToolKind, UsageUpdate,
};
use ox_schema::event::SessionEventData;
use ox_schema::support::{Content, Finite, MoneyUsd, Record, SessionError, TokenCache, TokenUsage};
use serde_json::{Value, json};

/// Lifecycle state of one ACP tool call inside the current turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolPhase {
    Running,
    Settled,
}

#[derive(Debug, Clone)]
struct TrackedTool {
    name: String,
    title: String,
    phase: ToolPhase,
    last_content: Vec<Content>,
    last_metadata: Record,
}

/// Outcome produced by processing one [`SessionUpdate`].
#[derive(Debug, Default)]
pub(crate) struct TranslatedUpdate {
    /// Events to publish on the ox `EventBus` in exact order.
    pub events: Vec<SessionEventData>,
    /// Updated ACP `configOptions`, if the agent announced a change.
    pub config_options: Option<Vec<SessionConfigOption>>,
}

/// Stateful per-turn reverse translator.
pub(crate) struct AcpTranslator {
    session_id: String,
    assistant_message_id: String,
    text_open: Option<(i64, String)>,
    reasoning_open: Option<(i64, String)>,
    next_text_ordinal: i64,
    next_reasoning_ordinal: i64,
    tools: BTreeMap<String, TrackedTool>,
    usage: Option<TokenUsage>,
    cost_usd: f64,
}

impl AcpTranslator {
    #[must_use]
    pub(crate) fn new(session_id: String, assistant_message_id: String) -> Self {
        Self {
            session_id,
            assistant_message_id,
            text_open: None,
            reasoning_open: None,
            next_text_ordinal: 0,
            next_reasoning_ordinal: 0,
            tools: BTreeMap::new(),
            usage: None,
            cost_usd: 0.0,
        }
    }

    /// Translate one ACP [`SessionUpdate`] into ordered ox events.
    pub(crate) fn on_update(&mut self, update: SessionUpdate) -> TranslatedUpdate {
        let mut out = TranslatedUpdate::default();
        match update {
            SessionUpdate::AgentMessageChunk(chunk) => {
                if let Some(delta) = content_block_text(&chunk.content)
                    && !delta.is_empty()
                {
                    self.flush_reasoning(&mut out.events);
                    self.push_text_delta(delta, &mut out.events);
                }
            }
            SessionUpdate::AgentThoughtChunk(chunk) => {
                if let Some(delta) = content_block_text(&chunk.content)
                    && !delta.is_empty()
                {
                    self.flush_text(&mut out.events);
                    self.push_reasoning_delta(delta, &mut out.events);
                }
            }
            SessionUpdate::ToolCall(call) => {
                self.flush_text(&mut out.events);
                self.flush_reasoning(&mut out.events);
                self.handle_tool_call(call, &mut out.events);
            }
            SessionUpdate::ToolCallUpdate(update) => {
                self.flush_text(&mut out.events);
                self.flush_reasoning(&mut out.events);
                self.handle_tool_update(update, &mut out.events);
            }
            SessionUpdate::UsageUpdate(usage) => {
                self.record_usage_update(&usage);
            }
            SessionUpdate::SessionInfoUpdate(info) => {
                if let Some(title) = info.title.value().and_then(|value| {
                    let trimmed = value.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_owned())
                }) {
                    out.events.push(SessionEventData::SessionRenamed {
                        session_id: self.session_id.clone(),
                        title,
                    });
                }
            }
            SessionUpdate::ConfigOptionUpdate(cfg) => {
                out.config_options = Some(cfg.config_options);
            }
            _ => {}
        }
        out
    }

    /// Flush open text/reasoning blocks and close any still-running tools when
    /// the turn completes normally.
    pub(crate) fn finish_ok(&mut self) -> Vec<SessionEventData> {
        let mut events = Vec::new();
        self.flush_text(&mut events);
        self.flush_reasoning(&mut events);
        let running_ids: Vec<String> = self
            .tools
            .iter()
            .filter(|(_, tool)| tool.phase == ToolPhase::Running)
            .map(|(id, _)| id.clone())
            .collect();
        for id in running_ids {
            if let Some(tool) = self.tools.get_mut(&id) {
                tool.phase = ToolPhase::Settled;
                let content = if tool.last_content.is_empty() {
                    vec![Content::Text {
                        text: format!("{} completed", tool.title),
                    }]
                } else {
                    tool.last_content.clone()
                };
                events.push(SessionEventData::ToolSuccess {
                    session_id: self.session_id.clone(),
                    assistant_message_id: self.assistant_message_id.clone(),
                    id,
                    content,
                    metadata: (!tool.last_metadata.is_empty()).then(|| tool.last_metadata.clone()),
                    executed: true,
                    result_state: None,
                });
            }
        }
        events
    }

    /// Flush open text/reasoning blocks and fail every unsettled tool with
    /// `error` (used on cancellation or error settlement).
    pub(crate) fn finish_failed(&mut self, error: &SessionError) -> Vec<SessionEventData> {
        let mut events = Vec::new();
        self.flush_text(&mut events);
        self.flush_reasoning(&mut events);
        let running_ids: Vec<String> = self
            .tools
            .iter()
            .filter(|(_, tool)| tool.phase == ToolPhase::Running)
            .map(|(id, _)| id.clone())
            .collect();
        for id in running_ids {
            if let Some(tool) = self.tools.get_mut(&id) {
                tool.phase = ToolPhase::Settled;
                events.push(SessionEventData::ToolFailed {
                    session_id: self.session_id.clone(),
                    assistant_message_id: self.assistant_message_id.clone(),
                    id,
                    error: error.clone(),
                    content: (!tool.last_content.is_empty()).then(|| tool.last_content.clone()),
                    metadata: (!tool.last_metadata.is_empty()).then(|| tool.last_metadata.clone()),
                    executed: true,
                    result_state: None,
                });
            }
        }
        events
    }

    /// Merge optional top-level `session/prompt` `usage` and Antigravity
    /// `_meta.antigravity.turnUsage` into the turn's final [`TokenUsage`] and cost.
    pub(crate) fn final_usage_and_cost(
        &self,
        meta: Option<&serde_json::Map<String, Value>>,
        raw_usage: Option<&Value>,
    ) -> (TokenUsage, MoneyUsd) {
        let mut usage = self.usage.unwrap_or(TokenUsage {
            input: 0,
            output: 0,
            reasoning: 0,
            cache: TokenCache { read: 0, write: 0 },
            estimated: None,
            reasoning_reported: Some(false),
        });
        if let Some(raw) = raw_usage {
            merge_usage_fields(&mut usage, raw);
        }
        if let Some(turn_usage) = meta
            .and_then(|map| map.get("antigravity"))
            .and_then(|ag| ag.get("turnUsage"))
        {
            merge_usage_fields(&mut usage, turn_usage);
        }
        (usage, finite_cost(self.cost_usd))
    }

    fn push_text_delta(&mut self, delta: String, events: &mut Vec<SessionEventData>) {
        let ordinal = match &mut self.text_open {
            Some((ordinal, buf)) => {
                buf.push_str(&delta);
                *ordinal
            }
            None => {
                let ordinal = self.next_text_ordinal;
                self.next_text_ordinal += 1;
                events.push(SessionEventData::TextStarted {
                    session_id: self.session_id.clone(),
                    assistant_message_id: self.assistant_message_id.clone(),
                    ordinal,
                });
                self.text_open = Some((ordinal, delta.clone()));
                ordinal
            }
        };
        events.push(SessionEventData::TextDelta {
            session_id: self.session_id.clone(),
            assistant_message_id: self.assistant_message_id.clone(),
            ordinal,
            delta,
        });
    }

    fn push_reasoning_delta(&mut self, delta: String, events: &mut Vec<SessionEventData>) {
        let ordinal = match &mut self.reasoning_open {
            Some((ordinal, buf)) => {
                buf.push_str(&delta);
                *ordinal
            }
            None => {
                let ordinal = self.next_reasoning_ordinal;
                self.next_reasoning_ordinal += 1;
                events.push(SessionEventData::ReasoningStarted {
                    session_id: self.session_id.clone(),
                    assistant_message_id: self.assistant_message_id.clone(),
                    ordinal,
                    state: None,
                });
                self.reasoning_open = Some((ordinal, delta.clone()));
                ordinal
            }
        };
        events.push(SessionEventData::ReasoningDelta {
            session_id: self.session_id.clone(),
            assistant_message_id: self.assistant_message_id.clone(),
            ordinal,
            delta,
        });
    }

    fn flush_text(&mut self, events: &mut Vec<SessionEventData>) {
        if let Some((ordinal, text)) = self.text_open.take() {
            events.push(SessionEventData::TextEnded {
                session_id: self.session_id.clone(),
                assistant_message_id: self.assistant_message_id.clone(),
                ordinal,
                text,
                state: None,
            });
        }
    }

    fn flush_reasoning(&mut self, events: &mut Vec<SessionEventData>) {
        if let Some((ordinal, text)) = self.reasoning_open.take() {
            events.push(SessionEventData::ReasoningEnded {
                session_id: self.session_id.clone(),
                assistant_message_id: self.assistant_message_id.clone(),
                ordinal,
                text,
                state: None,
            });
        }
    }

    fn handle_tool_call(&mut self, call: ToolCall, events: &mut Vec<SessionEventData>) {
        let id = call.tool_call_id.0.to_string();
        let name = derive_tool_name(call.name.as_deref(), Some(call.kind));
        let input = build_tool_input(call.raw_input.as_ref(), &call.title, &call.locations);
        let content = render_tool_contents(&call.content, call.raw_output.as_ref());
        let metadata = build_tool_metadata(&call.title, Some(call.kind), &call.locations);

        if !self.tools.contains_key(&id) {
            self.emit_tool_open(&id, &name, &input, events);
            self.tools.insert(
                id.clone(),
                TrackedTool {
                    name,
                    title: call.title.clone(),
                    phase: ToolPhase::Running,
                    last_content: content.clone(),
                    last_metadata: metadata.clone(),
                },
            );
        } else if let Some(existing) = self.tools.get_mut(&id) {
            if !content.is_empty() {
                existing.last_content = content.clone();
            }
            if !metadata.is_empty() {
                existing.last_metadata = metadata.clone();
            }
        }

        self.apply_tool_status(&id, call.status, content, metadata, events);
    }

    fn handle_tool_update(&mut self, update: ToolCallUpdate, events: &mut Vec<SessionEventData>) {
        let id = update.tool_call_id.0.to_string();
        let fields = update.fields;
        let title = fields
            .title
            .clone()
            .or_else(|| self.tools.get(&id).map(|tool| tool.title.clone()))
            .unwrap_or_else(|| "tool".to_owned());
        let locations = fields.locations.unwrap_or_default();
        let content = render_tool_contents(
            fields.content.as_deref().unwrap_or(&[]),
            fields.raw_output.as_ref(),
        );
        let metadata = build_tool_metadata(&title, fields.kind, &locations);

        if !self.tools.contains_key(&id) {
            let name = derive_tool_name(fields.name.as_deref(), fields.kind);
            let input = build_tool_input(fields.raw_input.as_ref(), &title, &locations);
            self.emit_tool_open(&id, &name, &input, events);
            self.tools.insert(
                id.clone(),
                TrackedTool {
                    name,
                    title: title.clone(),
                    phase: ToolPhase::Running,
                    last_content: content.clone(),
                    last_metadata: metadata.clone(),
                },
            );
        } else if let Some(existing) = self.tools.get_mut(&id) {
            existing.title = title;
            if !content.is_empty() {
                existing.last_content = content.clone();
            }
            if !metadata.is_empty() {
                existing.last_metadata.extend(metadata.clone());
            }
        }

        let status = fields.status.unwrap_or(ToolCallStatus::InProgress);
        self.apply_tool_status(&id, status, content, metadata, events);
    }

    fn emit_tool_open(
        &self,
        id: &str,
        name: &str,
        input: &Record,
        events: &mut Vec<SessionEventData>,
    ) {
        let input_text = serde_json::to_string(input).unwrap_or_else(|_| "{}".to_owned());
        events.push(SessionEventData::ToolInputStarted {
            session_id: self.session_id.clone(),
            assistant_message_id: self.assistant_message_id.clone(),
            id: id.to_owned(),
            name: name.to_owned(),
        });
        events.push(SessionEventData::ToolInputEnded {
            session_id: self.session_id.clone(),
            assistant_message_id: self.assistant_message_id.clone(),
            id: id.to_owned(),
            text: input_text,
        });
        events.push(SessionEventData::ToolCalled {
            session_id: self.session_id.clone(),
            assistant_message_id: self.assistant_message_id.clone(),
            id: id.to_owned(),
            input: input.clone(),
            executed: true,
            state: None,
        });
    }

    fn apply_tool_status(
        &mut self,
        id: &str,
        status: ToolCallStatus,
        content: Vec<Content>,
        metadata: Record,
        events: &mut Vec<SessionEventData>,
    ) {
        let Some(tool) = self.tools.get_mut(id) else {
            return;
        };
        if tool.phase == ToolPhase::Settled {
            return;
        }
        match status {
            ToolCallStatus::Pending | ToolCallStatus::InProgress => {
                if !metadata.is_empty() {
                    events.push(SessionEventData::ToolProgress {
                        session_id: self.session_id.clone(),
                        assistant_message_id: self.assistant_message_id.clone(),
                        id: id.to_owned(),
                        metadata,
                    });
                }
            }
            ToolCallStatus::Completed => {
                tool.phase = ToolPhase::Settled;
                let settled_content = if !content.is_empty() {
                    content
                } else if !tool.last_content.is_empty() {
                    tool.last_content.clone()
                } else {
                    vec![Content::Text {
                        text: format!("{} completed", tool.title),
                    }]
                };
                events.push(SessionEventData::ToolSuccess {
                    session_id: self.session_id.clone(),
                    assistant_message_id: self.assistant_message_id.clone(),
                    id: id.to_owned(),
                    content: settled_content,
                    metadata: (!tool.last_metadata.is_empty()).then(|| tool.last_metadata.clone()),
                    executed: true,
                    result_state: None,
                });
            }
            ToolCallStatus::Failed => {
                tool.phase = ToolPhase::Settled;
                let settled_content = if !content.is_empty() {
                    Some(content)
                } else if !tool.last_content.is_empty() {
                    Some(tool.last_content.clone())
                } else {
                    None
                };
                let message = settled_content
                    .as_ref()
                    .and_then(|parts| {
                        parts.iter().find_map(|part| match part {
                            Content::Text { text } if !text.trim().is_empty() => Some(text.clone()),
                            _ => None,
                        })
                    })
                    .unwrap_or_else(|| format!("{} failed", tool.name));
                events.push(SessionEventData::ToolFailed {
                    session_id: self.session_id.clone(),
                    assistant_message_id: self.assistant_message_id.clone(),
                    id: id.to_owned(),
                    error: SessionError {
                        kind: "tool".to_owned(),
                        message,
                        status: None,
                        response: None,
                    },
                    content: settled_content,
                    metadata: (!tool.last_metadata.is_empty()).then(|| tool.last_metadata.clone()),
                    executed: true,
                    result_state: None,
                });
            }
            _ => {}
        }
    }

    fn record_usage_update(&mut self, update: &UsageUpdate) {
        if let Some(cost) = &update.cost {
            self.cost_usd = cost.amount;
        }
        self.usage = Some(TokenUsage {
            input: i64::try_from(update.used).unwrap_or(i64::MAX),
            output: 0,
            reasoning: 0,
            cache: TokenCache { read: 0, write: 0 },
            estimated: None,
            reasoning_reported: Some(false),
        });
    }
}

fn content_block_text(block: &ContentBlock) -> Option<String> {
    match block {
        ContentBlock::Text(text) => Some(text.text.clone()),
        _ => None,
    }
}

fn derive_tool_name(name: Option<&str>, kind: Option<ToolKind>) -> String {
    if let Some(name) = name.map(str::trim).filter(|name| !name.is_empty()) {
        return name.to_owned();
    }
    let suffix = match kind {
        Some(ToolKind::Read) => "read",
        Some(ToolKind::Edit) => "edit",
        Some(ToolKind::Delete) => "delete",
        Some(ToolKind::Move) => "move",
        Some(ToolKind::Search) => "search",
        Some(ToolKind::Execute) => "execute",
        Some(ToolKind::Think) => "think",
        Some(ToolKind::Fetch) => "fetch",
        Some(ToolKind::SwitchMode) => "switch_mode",
        _ => "tool",
    };
    format!("acp:{suffix}")
}

fn build_tool_input(
    raw_input: Option<&Value>,
    title: &str,
    locations: &[ToolCallLocation],
) -> Record {
    if let Some(Value::Object(map)) = raw_input {
        return map
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
    }
    let mut record = Record::new();
    if let Some(raw) = raw_input
        && !raw.is_null()
    {
        record.insert("input".to_owned(), raw.clone());
    }
    if !title.trim().is_empty() {
        record.insert("title".to_owned(), json!(title));
    }
    if !locations.is_empty() {
        let paths: Vec<String> = locations
            .iter()
            .map(|loc| loc.path.to_string_lossy().into_owned())
            .collect();
        record.insert("locations".to_owned(), json!(paths));
    }
    record
}

fn build_tool_metadata(
    title: &str,
    kind: Option<ToolKind>,
    locations: &[ToolCallLocation],
) -> Record {
    let mut record = Record::new();
    if !title.trim().is_empty() {
        record.insert("title".to_owned(), json!(title));
    }
    if let Some(kind) = kind {
        record.insert("kind".to_owned(), json!(kind));
    }
    if !locations.is_empty() {
        let paths: Vec<String> = locations
            .iter()
            .map(|loc| loc.path.to_string_lossy().into_owned())
            .collect();
        record.insert("locations".to_owned(), json!(paths));
    }
    record
}

fn render_tool_contents(items: &[ToolCallContent], raw_output: Option<&Value>) -> Vec<Content> {
    let mut out = Vec::new();
    for item in items {
        match item {
            ToolCallContent::Content(content) => {
                if let Some(text) = content_block_text(&content.content)
                    && !text.is_empty()
                {
                    out.push(Content::Text { text });
                }
            }
            ToolCallContent::Diff(diff) => {
                let path = diff.path.to_string_lossy();
                let mut rendered = format!("diff {path}\n");
                if let Some(old) = &diff.old_text {
                    rendered.push_str(&format!("--- old ({} bytes)\n", old.len()));
                }
                rendered.push_str(&format!(
                    "+++ new ({} bytes)\n{}",
                    diff.new_text.len(),
                    diff.new_text
                ));
                out.push(Content::Text { text: rendered });
            }
            ToolCallContent::Terminal(terminal) => {
                out.push(Content::Text {
                    text: format!("[terminal: {}]", terminal.terminal_id.0),
                });
            }
            _ => {}
        }
    }
    if out.is_empty()
        && let Some(raw) = raw_output
        && !raw.is_null()
    {
        let text = match raw {
            Value::String(s) => s.clone(),
            other => serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string()),
        };
        if !text.trim().is_empty() {
            out.push(Content::Text { text });
        }
    }
    out
}

fn finite_cost(amount: f64) -> MoneyUsd {
    if amount.is_finite() && amount != 0.0 {
        Finite::Float(amount)
    } else {
        Finite::Int(0)
    }
}

fn merge_usage_fields(usage: &mut TokenUsage, value: &Value) {
    if let Some(input) = read_i64(value, &["inputTokens", "input_tokens", "input"]) {
        usage.input = input;
    }
    if let Some(output) = read_i64(value, &["outputTokens", "output_tokens", "output"]) {
        usage.output = output;
    }
    if let Some(reasoning) = read_i64(
        value,
        &[
            "reasoningTokens",
            "thoughtTokens",
            "reasoning_tokens",
            "thought_tokens",
            "reasoning",
        ],
    ) {
        usage.reasoning = reasoning;
        usage.reasoning_reported = Some(true);
    }
    if let Some(cache_read) = read_i64(
        value,
        &[
            "cachedReadTokens",
            "cachedTokens",
            "cacheReadTokens",
            "cached_read_tokens",
            "cache_read_tokens",
        ],
    ) {
        usage.cache.read = cache_read;
    }
    if let Some(cache_write) = read_i64(
        value,
        &[
            "cachedWriteTokens",
            "cacheWriteTokens",
            "cached_write_tokens",
            "cache_write_tokens",
        ],
    ) {
        usage.cache.write = cache_write;
    }
}

fn read_i64(value: &Value, keys: &[&str]) -> Option<i64> {
    for key in keys {
        if let Some(n) = value.get(*key).and_then(Value::as_i64) {
            return Some(n);
        }
    }
    None
}
