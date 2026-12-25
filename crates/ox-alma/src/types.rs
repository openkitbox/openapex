//! Wire types and conversions between `ox` domain models and Alma's
//! desktop/web/mobile HTTP + WebSocket JSON contracts.
//!
//! Every conversion in this module is pure and deterministic so unit tests can
//! pin the wire shapes without spinning up a server or database.

use std::collections::BTreeMap;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use ox_llm::model_catalog::{ModelCatalog, ModelEntry};
use ox_schema::message::{AssistantContent, Message as OxMessage, ToolState};
use ox_schema::permission::{Asked, Source as PermissionSource};
use ox_schema::support::{Content, ModelRef, Prompt};
use ox_server::api::catalog_view::{provider_display_name, provider_infos};
use ox_tools::form::{Answer, Field as FormField, FormInfo, FormValue, Option_ as FormOption};
use ox_tools::skills::Skill as OxSkill;

use crate::store::{ProjectRecord, SessionRecord};

// ---------------------------------------------------------------------------
// Timestamp & model-key helpers
// ---------------------------------------------------------------------------

/// Format epoch milliseconds as ISO-8601 UTC (`2026-12-25T04:30:00.123Z`).
#[must_use]
pub fn iso_from_millis(millis: i64) -> String {
    Timestamp::from_millisecond(millis)
        .map(|ts| ts.to_string())
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned())
}

/// Format an ox [`ModelRef`] into Alma's `"providerId:modelId"` string.
#[must_use]
pub fn format_model_key(provider_id: &str, model_id: &str) -> String {
    format!("{provider_id}:{model_id}")
}

/// Parse Alma's `"providerId:modelId"` key into an ox [`ModelRef`].
/// If `raw` contains no colon, falls back to matching against `catalog` entries.
#[must_use]
pub fn parse_model_key(
    raw: &str,
    catalog: &[ModelEntry],
    reasoning_effort: Option<&str>,
) -> Option<ModelRef> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let variant = reasoning_effort
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "off")
        .map(str::to_owned);
    if let Some((provider_id, model_id)) = trimmed.split_once(':')
        && !provider_id.is_empty()
        && !model_id.is_empty()
    {
        return Some(ModelRef {
            provider_id: provider_id.to_owned(),
            id: model_id.to_owned(),
            variant,
        });
    }
    catalog
        .iter()
        .find(|entry| entry.id == trimmed)
        .map(|entry| ModelRef {
            provider_id: entry.provider.clone(),
            id: entry.id.clone(),
            variant,
        })
}

// ---------------------------------------------------------------------------
// Health
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthInfo {
    pub status: &'static str,
    pub uid: u32,
    pub version: String,
    pub go_version: &'static str,
    pub device_id: String,
    pub name: String,
    pub data_dir: String,
    pub no_display: bool,
}

// ---------------------------------------------------------------------------
// Providers & Models
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AlmaProvider {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub provider_type: &'static str,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AlmaModelCapabilities {
    pub reasoning: bool,
    pub vision: bool,
    pub function_calling: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reasoning_levels: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AlmaModel {
    pub provider_id: String,
    pub provider_name: String,
    pub provider_type: &'static str,
    pub provider_icon: String,
    pub id: String,
    pub name: String,
    pub capabilities: AlmaModelCapabilities,
}

#[must_use]
pub fn model_from_entry(entry: &ModelEntry, catalog: &ModelCatalog) -> AlmaModel {
    let provider_name = provider_display_name(&entry.provider);
    let vision = entry
        .input_modalities
        .iter()
        .any(|m| m.eq_ignore_ascii_case("image"));
    let reasoning_levels: Vec<String> = entry
        .supported_reasoning_levels
        .iter()
        .map(|lvl| lvl.effort.clone())
        .collect();
    let context_window = catalog
        .window_of_for(&entry.provider, &entry.id)
        .map(i64::from)
        .or(entry.context)
        .or(entry.input);
    AlmaModel {
        provider_id: entry.provider.clone(),
        provider_name,
        provider_type: "openai-compatible",
        provider_icon: String::new(),
        id: entry.id.clone(),
        name: entry.name.clone().unwrap_or_else(|| entry.id.clone()),
        capabilities: AlmaModelCapabilities {
            reasoning: entry.reasoning || !reasoning_levels.is_empty(),
            vision,
            function_calling: true,
            reasoning_levels,
            context_window,
        },
    }
}

#[must_use]
pub fn providers_from_entries(entries: &[ModelEntry]) -> Vec<AlmaProvider> {
    provider_infos(entries)
        .into_iter()
        .map(|provider| AlmaProvider {
            id: provider.id,
            name: provider.name,
            provider_type: "openai-compatible",
            enabled: true,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Threads & Messages
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AlmaThread {
    pub id: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub tools: Value,
    pub tools_compact_view: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_workspace_id: Option<String>,
    pub is_generating: bool,
    pub is_favorited: bool,
    pub is_incognito: bool,
    pub enable_artifacts: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_thread_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    pub skill_ids: Value,
    pub metadata: Value,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AlmaThreadWithMessages {
    #[serde(flatten)]
    pub thread: AlmaThread,
    pub messages: Vec<AlmaMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub messages_offset: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub messages_total: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AlmaMessage {
    pub id: String,
    pub thread_id: String,
    pub message: AlmaUiMessage,
    pub timestamp: String,
    pub metadata: Map<String, Value>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AlmaUiMessage {
    pub id: String,
    pub role: String,
    pub parts: Vec<Value>,
}

#[must_use]
pub fn thread_from_session(session: &SessionRecord, is_generating: bool) -> AlmaThread {
    let parsed_model = session
        .model
        .as_deref()
        .and_then(|raw| serde_json::from_str::<ModelRef>(raw).ok());
    let model = parsed_model
        .as_ref()
        .map(|m| format_model_key(&m.provider_id, &m.id));
    let reasoning_effort =
        parsed_model.and_then(|m| m.variant.filter(|v| !v.is_empty() && v != "default"));
    let workspace_id = (!session.project_id.is_empty()).then(|| session.project_id.clone());
    let title = session
        .title
        .clone()
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| "New Chat".to_owned());

    AlmaThread {
        id: session.id.clone(),
        title,
        model,
        tools: json!(["__auto__"]),
        tools_compact_view: false,
        workspace_id: workspace_id.clone(),
        artifact_workspace_id: workspace_id,
        is_generating,
        is_favorited: false,
        is_incognito: false,
        enable_artifacts: true,
        parent_thread_id: session.parent_id.clone(),
        reasoning_effort,
        skill_ids: json!("__auto_skill__"),
        metadata: json!({
            "directory": session.directory,
            "oxSession": true,
        }),
        created_at: iso_from_millis(session.time_created),
        updated_at: iso_from_millis(session.time_updated),
    }
}

/// Fallback context window when neither the catalog nor the model entry
/// advertises a limit.
pub const DEFAULT_CONTEXT_WINDOW: i64 = 200_000;

/// Resolve the effective context window for `model_ref` from `catalog` and
/// `entries`, falling back to [`DEFAULT_CONTEXT_WINDOW`].
#[must_use]
pub fn resolve_context_window(
    model_ref: Option<&ModelRef>,
    catalog: &ModelCatalog,
    entries: &[ModelEntry],
) -> i64 {
    model_ref
        .and_then(|m| {
            catalog
                .window_of_for(&m.provider_id, &m.id)
                .map(i64::from)
                .or_else(|| {
                    entries
                        .iter()
                        .find(|e| e.provider == m.provider_id && e.id == m.id)
                        .and_then(|e| e.context.or(e.input))
                })
        })
        .unwrap_or(DEFAULT_CONTEXT_WINDOW)
}

/// Convert an ox [`Prompt`] into Alma `UIMessage.parts` (`text` + `file`
/// parts) so REST reads and WS broadcasts share one rendering path.
#[must_use]
pub fn user_parts_from_prompt(prompt: &Prompt) -> Vec<Value> {
    let mut parts = Vec::new();
    if !prompt.text.is_empty() {
        parts.push(json!({
            "type": "text",
            "text": prompt.text,
        }));
    }
    if let Some(files) = &prompt.files {
        for file in files {
            let mut part = Map::new();
            part.insert("type".to_owned(), json!("file"));
            part.insert("mediaType".to_owned(), json!(file.mime));
            part.insert(
                "url".to_owned(),
                json!(format!("data:{};base64,{}", file.mime, file.data)),
            );
            if let Some(name) = file.name.as_deref().filter(|n| !n.is_empty()) {
                part.insert("filename".to_owned(), json!(name));
            }
            parts.push(Value::Object(part));
        }
    }
    if parts.is_empty() {
        parts.push(json!({ "type": "text", "text": "" }));
    }
    parts
}

/// Convert a single ox [`OxMessage`] into an Alma [`AlmaMessage`].
/// Internal bookkeeping rows (`system`, `idle`, `*-switched`, etc.) return `None`
/// so only human-visible conversation messages appear in Alma's chat timeline.
#[must_use]
pub fn alma_message_from_ox(
    thread_id: &str,
    msg: &OxMessage,
    depth: usize,
    optimistic_id: Option<&str>,
) -> Option<AlmaMessage> {
    match msg {
        OxMessage::User {
            id,
            metadata: ox_metadata,
            time,
            prompt,
        } => {
            let parts = user_parts_from_prompt(prompt);
            let ts = iso_from_millis(time.created);
            let mut metadata = Map::new();
            metadata.insert("depth".to_owned(), json!(depth));
            let resolved_oid = ox_metadata
                .as_ref()
                .and_then(|m| m.get("optimisticId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or(optimistic_id);
            if let Some(oid) = resolved_oid {
                metadata.insert("optimisticId".to_owned(), json!(oid));
            }
            Some(AlmaMessage {
                id: id.clone(),
                thread_id: thread_id.to_owned(),
                message: AlmaUiMessage {
                    id: id.clone(),
                    role: "user".to_owned(),
                    parts,
                },
                timestamp: ts.clone(),
                metadata,
                created_at: ts.clone(),
                updated_at: ts,
            })
        }
        OxMessage::Assistant(assistant) => {
            let parts: Vec<Value> = assistant
                .content
                .iter()
                .map(alma_part_from_assistant_content)
                .collect();
            let created = iso_from_millis(assistant.time.created);
            let updated = iso_from_millis(
                assistant
                    .time
                    .completed
                    .or(assistant.time.streamed)
                    .unwrap_or(assistant.time.created),
            );
            let mut metadata = Map::new();
            metadata.insert("depth".to_owned(), json!(depth));
            metadata.insert(
                "model".to_owned(),
                json!(format_model_key(
                    &assistant.model.provider_id,
                    &assistant.model.id
                )),
            );
            if let Some(tokens) = &assistant.tokens {
                metadata.insert(
                    "usage".to_owned(),
                    json!({
                        "promptTokens": tokens.input,
                        "completionTokens": tokens.output,
                        "totalTokens": tokens.input + tokens.output,
                        "reasoningTokens": tokens.reasoning,
                        "cachedInputTokens": tokens.cache.read,
                        "cacheWriteInputTokens": tokens.cache.write,
                    }),
                );
            }
            Some(AlmaMessage {
                id: assistant.id.clone(),
                thread_id: thread_id.to_owned(),
                message: AlmaUiMessage {
                    id: assistant.id.clone(),
                    role: "assistant".to_owned(),
                    parts,
                },
                timestamp: created.clone(),
                metadata,
                created_at: created,
                updated_at: updated,
            })
        }
        OxMessage::Compaction(comp) => {
            let summary = match &comp.compaction {
                ox_schema::message::Compaction::Completed(done) => &done.summary,
                ox_schema::message::Compaction::Running { summary, .. } => summary,
                ox_schema::message::Compaction::Failed { .. } => return None,
            };
            if summary.is_empty() {
                return None;
            }
            let ts = iso_from_millis(comp.time.created);
            let mut metadata = Map::new();
            metadata.insert("depth".to_owned(), json!(depth));
            metadata.insert("isCompactionSummary".to_owned(), json!(true));
            Some(AlmaMessage {
                id: comp.id.clone(),
                thread_id: thread_id.to_owned(),
                message: AlmaUiMessage {
                    id: comp.id.clone(),
                    role: "assistant".to_owned(),
                    parts: vec![json!({
                        "type": "text",
                        "text": summary,
                        "state": "done",
                    })],
                },
                timestamp: ts.clone(),
                metadata,
                created_at: ts.clone(),
                updated_at: ts,
            })
        }
        OxMessage::AgentSwitched { .. }
        | OxMessage::ModelSwitched { .. }
        | OxMessage::LocationSwitched { .. }
        | OxMessage::Synthetic { .. }
        | OxMessage::System { .. }
        | OxMessage::Skill { .. }
        | OxMessage::Shell { .. }
        | OxMessage::Idle { .. } => None,
    }
}

/// Convert one ox [`AssistantContent`] item into an Alma UIMessage part JSON object.
#[must_use]
pub fn alma_part_from_assistant_content(content: &AssistantContent) -> Value {
    match content {
        AssistantContent::Text { text, .. } => json!({
            "type": "text",
            "text": text,
            "state": "done",
        }),
        AssistantContent::Reasoning { text, .. } => json!({
            "type": "reasoning",
            "text": text,
            "state": "done",
        }),
        AssistantContent::Tool {
            id, name, state, ..
        } => {
            let part_type = format!("tool-{name}");
            match state.as_ref() {
                ToolState::Streaming { input } => json!({
                    "type": part_type,
                    "toolCallId": id,
                    "toolName": name,
                    "state": "input-streaming",
                    "input": parse_input_or_raw(input),
                }),
                ToolState::Running { input, .. } => json!({
                    "type": part_type,
                    "toolCallId": id,
                    "toolName": name,
                    "state": "input-available",
                    "input": record_to_value(input),
                }),
                ToolState::Completed { input, content, .. } => json!({
                    "type": part_type,
                    "toolCallId": id,
                    "toolName": name,
                    "state": "output-available",
                    "input": record_to_value(input),
                    "output": tool_output_to_value(content),
                }),
                ToolState::Error {
                    input,
                    error,
                    content,
                    ..
                } => {
                    let mut map = Map::new();
                    map.insert("type".to_owned(), json!(part_type));
                    map.insert("toolCallId".to_owned(), json!(id));
                    map.insert("toolName".to_owned(), json!(name));
                    map.insert("state".to_owned(), json!("output-error"));
                    map.insert("input".to_owned(), record_to_value(input));
                    map.insert("errorText".to_owned(), json!(error.message));
                    if let Some(items) = content {
                        map.insert("output".to_owned(), tool_output_to_value(items));
                    }
                    Value::Object(map)
                }
            }
        }
    }
}

#[must_use]
pub fn record_to_value(record: &BTreeMap<String, Value>) -> Value {
    let mut map = Map::with_capacity(record.len());
    for (k, v) in record {
        map.insert(k.clone(), v.clone());
    }
    Value::Object(map)
}

#[must_use]
pub fn tool_output_to_value(content: &[Content]) -> Value {
    let mut texts = Vec::new();
    for item in content {
        match item {
            Content::Text { text } => texts.push(text.as_str()),
            Content::File { uri, name, .. } => {
                texts.push(name.as_deref().unwrap_or(uri.as_str()));
            }
        }
    }
    Value::String(texts.join("\n"))
}

fn parse_input_or_raw(raw: &str) -> Value {
    serde_json::from_str::<Value>(raw).unwrap_or_else(|_| json!({ "raw": raw }))
}

// ---------------------------------------------------------------------------
// Workspaces, Skills, Context Usage, Approvals
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AlmaWorkspace {
    pub id: String,
    pub path: String,
    pub name: String,
    pub is_temporary: bool,
    pub show_in_list: bool,
    pub is_default: bool,
}

#[must_use]
pub fn workspace_from_project(project: &ProjectRecord, is_default: bool) -> AlmaWorkspace {
    let name = std::path::Path::new(&project.worktree)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(&project.worktree)
        .to_owned();
    AlmaWorkspace {
        id: project.id.clone(),
        path: project.worktree.clone(),
        name,
        is_temporary: false,
        show_in_list: true,
        is_default,
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AlmaSkill {
    pub id: String,
    pub name: String,
    pub description: String,
    pub path: String,
    pub source: &'static str,
    pub enabled: bool,
}

#[must_use]
pub fn skill_from_ox(skill: &OxSkill) -> AlmaSkill {
    AlmaSkill {
        id: skill.id.clone(),
        name: skill.name.clone(),
        description: skill.description.clone().unwrap_or_default(),
        path: skill.path.to_string_lossy().into_owned(),
        source: "personal",
        enabled: true,
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextUsage {
    pub usage_percent: f64,
    pub total_tokens: i64,
    pub context_window: i64,
    pub output_reserve: i64,
    pub compact_window: i64,
    pub pending_tokens: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRequest {
    pub request_id: String,
    pub source: &'static str,
    pub title: String,
    pub message: String,
    pub confirm_label: &'static str,
    pub cancel_label: &'static str,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub thread_id: String,
    pub metadata: Map<String, Value>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalResponse {
    pub action: String,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalDecision {
    pub request_id: String,
    pub approved: bool,
    pub reason: String,
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deny_reason: Option<String>,
}

#[must_use]
pub fn approval_from_asked(asked: &Asked) -> ApprovalRequest {
    let mut metadata = Map::new();
    if let Some(PermissionSource::Tool { message_id, id }) = &asked.source {
        metadata.insert("toolCallId".to_owned(), json!(id));
        metadata.insert("messageId".to_owned(), json!(message_id));
    }
    metadata.insert("action".to_owned(), json!(asked.action));
    metadata.insert("resources".to_owned(), json!(asked.resources));
    let resources = asked.resources.join(", ");
    let message = if resources.is_empty() {
        format!("Allow `{}`?", asked.action)
    } else {
        format!("{}: {}", asked.action, resources)
    };
    ApprovalRequest {
        request_id: asked.id.clone(),
        source: "ox",
        title: format!("Tool approval: {}", asked.action),
        message,
        confirm_label: "Allow",
        cancel_label: "Deny",
        kind: "warning",
        thread_id: asked.session_id.clone(),
        metadata,
    }
}

// ---------------------------------------------------------------------------
// User Questions (/api/handoff/user-questions & /ws/handoff/user-questions)
// ---------------------------------------------------------------------------

/// Wire-decodable projection of [`FormInfo`] used when reading ephemeral
/// `form.created` frames off `ox`'s `EventBus`.
#[derive(Debug, Clone, Deserialize)]
pub struct FormInfoWire {
    pub id: String,
    #[serde(rename = "sessionID")]
    pub session_id: String,
    pub title: String,
    #[serde(default)]
    pub metadata: Option<Value>,
    #[serde(default)]
    pub fields: Vec<FormField>,
}

impl From<FormInfoWire> for FormInfo {
    fn from(wire: FormInfoWire) -> Self {
        Self {
            id: wire.id,
            session_id: wire.session_id,
            title: wire.title,
            metadata: wire.metadata,
            fields: wire.fields,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserQuestionDialogRequest {
    pub request_id: String,
    pub source: &'static str,
    pub questions: Vec<AskUserQuestionItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AskUserQuestionItem {
    pub header: String,
    pub question: String,
    pub multi_select: bool,
    pub allow_custom_answer: bool,
    pub options: Vec<AskUserQuestionOption>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AskUserQuestionOption {
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserQuestionDialogResponse {
    pub action: String,
    #[serde(default)]
    pub answers: Option<Vec<AskUserQuestionAnswer>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskUserQuestionAnswer {
    pub selected: Vec<String>,
    #[serde(default)]
    pub custom: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserQuestionDialogResolution {
    pub request_id: String,
    pub action: String,
    pub reason: String,
}

fn question_header_and_prompt(
    key: &str,
    title: Option<&str>,
    description: Option<&str>,
) -> (String, String) {
    let clean_title = title.map(str::trim).filter(|s| !s.is_empty());
    let clean_desc = description.map(str::trim).filter(|s| !s.is_empty());
    let header = clean_title.unwrap_or(key).to_owned();
    let question = clean_desc.or(clean_title).unwrap_or(key).to_owned();
    (header, question)
}

fn map_question_option(opt: &FormOption) -> AskUserQuestionOption {
    AskUserQuestionOption {
        label: opt.label.clone(),
        description: opt.description.clone(),
    }
}

/// Convert an ox [`FormInfo`] into Alma's [`UserQuestionDialogRequest`].
#[must_use]
pub fn user_question_from_form(form: &FormInfo) -> UserQuestionDialogRequest {
    let questions: Vec<AskUserQuestionItem> = form
        .fields
        .iter()
        .map(|field| match field {
            FormField::String {
                key,
                title,
                description,
                options,
                custom,
                ..
            } => {
                let (header, question) =
                    question_header_and_prompt(key, title.as_deref(), description.as_deref());
                let mapped_options: Vec<AskUserQuestionOption> = options
                    .as_deref()
                    .unwrap_or(&[])
                    .iter()
                    .map(map_question_option)
                    .collect();
                AskUserQuestionItem {
                    header,
                    question,
                    multi_select: false,
                    allow_custom_answer: custom.unwrap_or(options.is_none()),
                    options: mapped_options,
                }
            }
            FormField::Multiselect {
                key,
                title,
                description,
                options,
                custom,
                ..
            } => {
                let (header, question) =
                    question_header_and_prompt(key, title.as_deref(), description.as_deref());
                let mapped_options: Vec<AskUserQuestionOption> =
                    options.iter().map(map_question_option).collect();
                AskUserQuestionItem {
                    header,
                    question,
                    multi_select: true,
                    allow_custom_answer: custom.unwrap_or(false),
                    options: mapped_options,
                }
            }
            FormField::Boolean {
                key,
                title,
                description,
                ..
            } => {
                let (header, question) =
                    question_header_and_prompt(key, title.as_deref(), description.as_deref());
                AskUserQuestionItem {
                    header,
                    question,
                    multi_select: false,
                    allow_custom_answer: false,
                    options: vec![
                        AskUserQuestionOption {
                            label: "Yes".to_owned(),
                            description: None,
                        },
                        AskUserQuestionOption {
                            label: "No".to_owned(),
                            description: None,
                        },
                    ],
                }
            }
        })
        .collect();

    UserQuestionDialogRequest {
        request_id: form.id.clone(),
        source: "claude",
        questions,
        thread_id: (!form.session_id.is_empty()).then(|| form.session_id.clone()),
        metadata: form.metadata.clone(),
    }
}

fn resolve_option_value(options: &[FormOption], chosen: &str) -> String {
    options
        .iter()
        .find(|opt| opt.label == chosen || opt.value == chosen)
        .map_or_else(|| chosen.to_owned(), |opt| opt.value.clone())
}

/// Convert Alma [`AskUserQuestionAnswer`] entries (ordered to match `fields`)
/// back into an ox [`Answer`].
#[must_use]
pub fn form_answer_from_alma(fields: &[FormField], answers: &[AskUserQuestionAnswer]) -> Answer {
    let mut out = Answer::new();
    for (field, answer) in fields.iter().zip(answers.iter()) {
        match field {
            FormField::Multiselect { key, options, .. } => {
                let mut values: Vec<String> = answer
                    .selected
                    .iter()
                    .filter(|s| !s.trim().is_empty())
                    .map(|chosen| resolve_option_value(options, chosen))
                    .collect();
                if let Some(custom) = answer
                    .custom
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    values.push(custom.to_owned());
                }
                out.insert(key.clone(), FormValue::Multiple(values));
            }
            FormField::Boolean { key, .. } => {
                let candidate = answer
                    .selected
                    .iter()
                    .map(String::as_str)
                    .chain(answer.custom.as_deref())
                    .map(str::trim)
                    .find(|s| !s.is_empty());
                if let Some(raw) = candidate {
                    if raw.eq_ignore_ascii_case("yes") || raw.eq_ignore_ascii_case("true") {
                        out.insert(key.clone(), FormValue::Boolean(true));
                    } else if raw.eq_ignore_ascii_case("no") || raw.eq_ignore_ascii_case("false") {
                        out.insert(key.clone(), FormValue::Boolean(false));
                    }
                }
            }
            FormField::String { key, options, .. } => {
                let custom = answer
                    .custom
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let resolved = if let Some(text) = custom {
                    Some(text.to_owned())
                } else {
                    answer.selected.iter().find(|s| !s.trim().is_empty()).map(
                        |chosen| match options.as_deref() {
                            Some(opts) => resolve_option_value(opts, chosen),
                            None => chosen.clone(),
                        },
                    )
                };
                if let Some(text) = resolved {
                    out.insert(key.clone(), FormValue::String(text));
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Streaming Deltas (/ws/threads message_delta)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AlmaDelta {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub message_id: String,
    pub thread_id: String,
    pub stream_epoch: String,
    pub seq: u64,
    pub part_index: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub part: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updates: Option<Map<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<StreamOutput>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StreamOutput {
    pub stdout: String,
    pub stderr: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use ox_schema::message::{AssistantMessage, AssistantTime, TimeCreated, ToolTime};
    use ox_schema::support::{Prompt, SessionError};

    #[test]
    fn model_key_roundtrip() {
        let entry = ModelEntry {
            provider: "cardinal".to_owned(),
            id: "claude-sonnet-4-5".to_owned(),
            name: Some("Claude Sonnet 4.5".to_owned()),
            model_type: None,
            context: Some(200_000),
            input: None,
            output: Some(8192),
            input_modalities: vec!["text".to_owned(), "image".to_owned()],
            output_modalities: vec!["text".to_owned()],
            temperature: Some(true),
            reasoning: true,
            supported_reasoning_levels: vec![],
        };
        let key = format_model_key(&entry.provider, &entry.id);
        assert_eq!(key, "cardinal:claude-sonnet-4-5");
        let parsed = parse_model_key(&key, std::slice::from_ref(&entry), Some("high"))
            .expect("colon key should parse");
        assert_eq!(parsed.provider_id, "cardinal");
        assert_eq!(parsed.id, "claude-sonnet-4-5");
        assert_eq!(parsed.variant.as_deref(), Some("high"));

        let bare = parse_model_key("claude-sonnet-4-5", &[entry], None)
            .expect("bare catalog model should parse");
        assert_eq!(bare.provider_id, "cardinal");
    }

    #[test]
    fn converts_assistant_parts_and_tool_states() {
        let mut input = BTreeMap::new();
        input.insert("command".to_owned(), json!("cargo test"));
        let msg = OxMessage::Assistant(Box::new(AssistantMessage {
            id: "msg_1".to_owned(),
            metadata: None,
            time: AssistantTime {
                created: 1_700_000_000_000,
                streamed: None,
                completed: Some(1_700_000_001_000),
            },
            agent: "apex".to_owned(),
            model: ModelRef {
                provider_id: "cardinal".to_owned(),
                id: "gpt-5".to_owned(),
                variant: None,
            },
            content: vec![
                AssistantContent::Reasoning {
                    text: "thinking".to_owned(),
                    state: None,
                    time: None,
                },
                AssistantContent::Tool {
                    id: "call_1".to_owned(),
                    name: "shell".to_owned(),
                    executed: Some(true),
                    provider_state: None,
                    provider_result_state: None,
                    state: Box::new(ToolState::Completed {
                        input: input.clone(),
                        content: vec![Content::Text {
                            text: "ok".to_owned(),
                        }],
                        metadata: None,
                    }),
                    time: ToolTime {
                        created: 1_700_000_000_100,
                        ran: None,
                        completed: None,
                    },
                },
                AssistantContent::Tool {
                    id: "call_2".to_owned(),
                    name: "read".to_owned(),
                    executed: Some(true),
                    provider_state: None,
                    provider_result_state: None,
                    state: Box::new(ToolState::Error {
                        input,
                        error: SessionError {
                            kind: "ToolError".to_owned(),
                            message: "not found".to_owned(),
                            status: None,
                            response: None,
                        },
                        content: None,
                        metadata: None,
                    }),
                    time: ToolTime {
                        created: 1_700_000_000_200,
                        ran: None,
                        completed: None,
                    },
                },
                AssistantContent::Text {
                    text: "done".to_owned(),
                    state: None,
                },
            ],
            snapshot: None,
            finish: None,
            raw_finish: None,
            provider_state: None,
            cost: None,
            tokens: None,
            error: None,
            retry: None,
        }));

        let alma = alma_message_from_ox("ses_1", &msg, 1, None).expect("assistant message maps");
        assert_eq!(alma.message.role, "assistant");
        assert_eq!(alma.message.parts.len(), 4);
        assert_eq!(alma.message.parts[0]["type"], "reasoning");
        assert_eq!(alma.message.parts[1]["type"], "tool-shell");
        assert_eq!(alma.message.parts[1]["state"], "output-available");
        assert_eq!(alma.message.parts[1]["output"], "ok");
        assert_eq!(alma.message.parts[2]["state"], "output-error");
        assert_eq!(alma.message.parts[2]["errorText"], "not found");
        assert_eq!(alma.message.parts[3]["type"], "text");
        assert_eq!(alma.message.parts[3]["text"], "done");
    }

    #[test]
    fn user_message_echoes_optimistic_id() {
        let msg = OxMessage::User {
            id: "msg_u1".to_owned(),
            metadata: None,
            time: TimeCreated {
                created: 1_700_000_000_000,
            },
            prompt: Prompt {
                text: "hello".to_owned(),
                files: None,
                agents: None,
                skills: None,
            },
        };
        let alma = alma_message_from_ox("ses_1", &msg, 0, Some("opt_123")).expect("user maps");
        assert_eq!(alma.metadata["optimisticId"], "opt_123");
        assert_eq!(alma.message.parts[0]["text"], "hello");
    }
}
