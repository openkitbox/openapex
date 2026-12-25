//! Stable attachment references, placeholders, row stripping and recovery.
//!
//! A compaction summary cannot carry image bytes, and a search projection must
//! not copy them, but the original `session_message` row stays in the store.
//! This module owns the single grammar for pointing back at one attachment in
//! that row:
//!
//! - user file slot: `<message_id>#files[<index>]`
//! - assistant tool result file slot: `<message_id>#tool:<part_id>/<index>`
//!
//! The placeholder renders as `[attachment ref=<ref> <label> (<mime>)]`, where
//! the label is the stored name/path or `attachment`. Parsing is strict and
//! fail-closed: empty ids, malformed slots, non-numeric or non-canonical
//! indexes, and extra characters are rejected. Recovery resolves a slot against
//! one stored row `data` value and fails closed when the slot is missing or is
//! not a file item.

use std::fmt;
use std::str::FromStr;

use serde_json::Value;

/// A stable pointer to one attachment slot in one stored message row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentRef {
    /// The `session_message.id` column of the row holding the attachment.
    pub message_id: String,
    /// Which slot inside that row holds the attachment.
    pub slot: AttachmentSlot,
}

/// The attachment slot addressed by an [`AttachmentRef`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentSlot {
    /// `files[index]` on a user row.
    UserFile(usize),
    /// `state.content[index]` on a completed assistant tool part.
    ToolFile { part_id: String, index: usize },
}

/// The error returned when an attachment reference does not match the grammar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidAttachmentRef;

impl fmt::Display for InvalidAttachmentRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid attachment reference")
    }
}

impl std::error::Error for InvalidAttachmentRef {}

impl fmt::Display for AttachmentRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.slot {
            AttachmentSlot::UserFile(index) => write!(f, "{}#files[{index}]", self.message_id),
            AttachmentSlot::ToolFile { part_id, index } => {
                write!(f, "{}#tool:{part_id}/{index}", self.message_id)
            }
        }
    }
}

impl FromStr for AttachmentRef {
    type Err = InvalidAttachmentRef;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let (message_id, slot) = raw.split_once('#').ok_or(InvalidAttachmentRef)?;
        if !valid_message_id(message_id) {
            return Err(InvalidAttachmentRef);
        }
        let slot = parse_slot(slot).ok_or(InvalidAttachmentRef)?;
        Ok(Self {
            message_id: message_id.to_owned(),
            slot,
        })
    }
}

fn valid_message_id(message_id: &str) -> bool {
    !message_id.is_empty() && !message_id.chars().any(|ch| ch == '#' || ch.is_whitespace())
}

fn parse_slot(slot: &str) -> Option<AttachmentSlot> {
    if let Some(raw) = slot.strip_prefix("files[") {
        let index = raw.strip_suffix(']')?;
        return Some(AttachmentSlot::UserFile(parse_index(index)?));
    }
    if let Some(raw) = slot.strip_prefix("tool:") {
        let (part_id, raw_index) = raw.split_once('/')?;
        if part_id.is_empty()
            || part_id
                .chars()
                .any(|ch| ch == '#' || ch == '/' || ch.is_whitespace())
        {
            return None;
        }
        let index = parse_index(raw_index)?;
        return Some(AttachmentSlot::ToolFile {
            part_id: part_id.to_owned(),
            index,
        });
    }
    None
}

fn parse_index(raw: &str) -> Option<usize> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let index: usize = raw.parse().ok()?;
    // Reject leading zeros so Display/parse round-trips byte-for-byte.
    (index.to_string() == raw).then_some(index)
}

/// Render the model-visible placeholder for one attachment.
///
/// `label` is the stored name/path; an absent or empty label falls back to
/// `attachment`. An empty MIME string renders as `unknown`.
#[must_use]
pub fn placeholder(ref_: &AttachmentRef, label: Option<&str>, mime: &str) -> String {
    let label = label
        .filter(|value| !value.is_empty())
        .unwrap_or("attachment");
    let mime = if mime.is_empty() { "unknown" } else { mime };
    format!("[attachment ref={ref_} {label} ({mime})]")
}

/// Remove attachment payloads from one stored row JSON in place.
///
/// User rows append one placeholder per `files[index]` to `text` and drop the
/// `files` field. Assistant rows replace every `{"type":"file",...}` item in
/// completed tool `state.content` arrays with a text placeholder. Other rows
/// and non-completed tool states are left untouched. The row is expected to
/// carry the merged `id`/`type` columns (the shape the engine decodes); a row
/// without them is left untouched. No file payload is copied.
pub fn strip_row_attachments(row: &mut Value) {
    if row.get("type").and_then(Value::as_str) == Some("user") {
        strip_user_row(row);
        return;
    }
    if row.get("type").and_then(Value::as_str) == Some("assistant") {
        strip_assistant_row(row);
    }
}

fn strip_user_row(row: &mut Value) {
    let Some(object) = row.as_object() else {
        return;
    };
    if !object.contains_key("files") {
        return;
    }
    let placeholders: Vec<String> = match object.get("files") {
        Some(Value::Array(files)) if !files.is_empty() => {
            let Some(message_id) = object.get("id").and_then(Value::as_str) else {
                return;
            };
            file_placeholders(files, message_id)
        }
        _ => Vec::new(),
    };
    let Some(object) = row.as_object_mut() else {
        return;
    };
    object.remove("files");
    if placeholders.is_empty() {
        return;
    }
    match object.get_mut("text") {
        Some(Value::String(text)) => append_placeholders(text, &placeholders),
        _ => {
            let mut text = String::new();
            append_placeholders(&mut text, &placeholders);
            object.insert("text".to_owned(), Value::String(text));
        }
    }
}

fn strip_assistant_row(row: &mut Value) {
    let Some(message_id) = row.get("id").and_then(Value::as_str).map(str::to_owned) else {
        return;
    };
    let Some(parts) = row.get_mut("content").and_then(Value::as_array_mut) else {
        return;
    };
    for part in parts {
        if part.get("type").and_then(Value::as_str) != Some("tool") {
            continue;
        }
        let Some(part_id) = part.get("id").and_then(Value::as_str).map(str::to_owned) else {
            continue;
        };
        let Some(state) = part.get_mut("state").and_then(Value::as_object_mut) else {
            continue;
        };
        if state.get("status").and_then(Value::as_str) != Some("completed") {
            continue;
        }
        let Some(content) = state.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for (index, item) in content.iter_mut().enumerate() {
            if item.get("type").and_then(Value::as_str) != Some("file") {
                continue;
            }
            let text = tool_file_placeholder(&message_id, &part_id, index, item);
            *item = serde_json::json!({"type": "text", "text": text});
        }
    }
}

/// The user prompt text with one attachment placeholder appended per file, or
/// `None` when the row has a field a lossless summary cannot represent.
///
/// Mirrors `plain_user_text`'s rejection of non-empty `skills`/`agents`, but
/// accepts `files` by rendering them as placeholders. Non-array `skills`,
/// `agents` or `files` values are rejected fail-closed, as is a non-`user`
/// `type` when the type is present.
#[must_use]
pub fn user_row_text_with_placeholders(row: &Value) -> Option<String> {
    let text = row.get("text")?.as_str()?;
    if row
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind != "user")
    {
        return None;
    }
    for field in ["skills", "agents"] {
        match row.get(field) {
            None | Some(Value::Null) => {}
            Some(Value::Array(items)) if items.is_empty() => {}
            Some(_) => return None,
        }
    }
    let files = match row.get("files") {
        None | Some(Value::Null) => &[][..],
        Some(Value::Array(items)) => items.as_slice(),
        Some(_) => return None,
    };
    let mut out = text.to_owned();
    if !files.is_empty() {
        let message_id = row.get("id").and_then(Value::as_str)?;
        let placeholders = file_placeholders(files, message_id);
        append_placeholders(&mut out, &placeholders);
    }
    Some(out)
}

/// Project one tool `state` object to lightweight searchable text.
///
/// Carries the status, input, error message, text content and one placeholder
/// per file content item (addressed by `message_id` and `part_id`). File
/// `uri` values are never serialized, so base64 data URIs never enter the
/// transcript search index.
#[must_use]
pub fn redact_tool_state_for_search(state: &Value, message_id: &str, part_id: &str) -> String {
    let Some(state) = state.as_object() else {
        return String::new();
    };
    let mut out = String::new();
    if let Some(status) = state.get("status").and_then(Value::as_str) {
        push_field(&mut out, "status", status);
    }
    if let Some(input) = state.get("input") {
        start_line(&mut out);
        out.push_str("input: ");
        match input {
            Value::String(text) => out.push_str(text),
            other => {
                use std::fmt::Write as _;
                let _ = write!(out, "{other}");
            }
        }
    }
    if let Some(message) = state
        .get("error")
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
    {
        push_field(&mut out, "error", message);
    }
    if let Some(items) = state.get("content").and_then(Value::as_array) {
        for (index, item) in items.iter().enumerate() {
            match item.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(text) = item.get("text").and_then(Value::as_str) {
                        push_field(&mut out, "text", text);
                    }
                }
                Some("file") => {
                    let rendered = tool_file_placeholder(message_id, part_id, index, item);
                    start_line(&mut out);
                    out.push_str(&rendered);
                }
                _ => {}
            }
        }
    }
    out
}

/// Recover one attachment from a stored row `data` JSON value.
///
/// `data` is the raw `session_message.data` payload (without the `id`/`type`
/// columns): user files rebuild `data:<mime>;base64,<data>`, while tool files
/// keep their stored `uri`. If the value happens to carry merged `id`/`type`
/// fields, they must agree with the reference. Every malformed or non-file
/// slot returns `None` — the caller owns the session-scoped row lookup.
#[must_use]
pub fn recover_attachment(data: &Value, ref_: &AttachmentRef) -> Option<RecoveredAttachment> {
    let expected_kind = match ref_.slot {
        AttachmentSlot::UserFile(_) => "user",
        AttachmentSlot::ToolFile { .. } => "assistant",
    };
    if let Some(kind) = data.get("type").and_then(Value::as_str)
        && kind != expected_kind
    {
        return None;
    }
    if let Some(id) = data.get("id").and_then(Value::as_str)
        && id != ref_.message_id
    {
        return None;
    }
    match &ref_.slot {
        AttachmentSlot::UserFile(index) => recover_user_file(data, *index),
        AttachmentSlot::ToolFile { part_id, index } => recover_tool_file(data, part_id, *index),
    }
}

/// One attachment resolved back to the `uri`/`mime`/`name` shape the model
/// receives as a tool attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveredAttachment {
    pub uri: String,
    pub mime: String,
    pub name: Option<String>,
}

fn recover_user_file(data: &Value, index: usize) -> Option<RecoveredAttachment> {
    let file = data.get("files")?.as_array()?.get(index)?;
    let payload = file.get("data")?.as_str()?;
    let mime = file.get("mime")?.as_str()?;
    if payload.is_empty() || mime.is_empty() {
        return None;
    }
    let name = file.get("name").and_then(Value::as_str).map(str::to_owned);
    Some(RecoveredAttachment {
        uri: format!("data:{mime};base64,{payload}"),
        mime: mime.to_owned(),
        name,
    })
}

fn recover_tool_file(data: &Value, part_id: &str, index: usize) -> Option<RecoveredAttachment> {
    let parts = data.get("content")?.as_array()?;
    let mut matches = parts.iter().filter(|part| {
        part.get("type").and_then(Value::as_str) == Some("tool")
            && part.get("id").and_then(Value::as_str) == Some(part_id)
    });
    let part = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    let state = part.get("state")?;
    if state.get("status").and_then(Value::as_str) != Some("completed") {
        return None;
    }
    let item = state.get("content")?.as_array()?.get(index)?;
    if item.get("type").and_then(Value::as_str) != Some("file") {
        return None;
    }
    let uri = item.get("uri")?.as_str()?;
    let mime = item.get("mime")?.as_str()?;
    if uri.is_empty() || mime.is_empty() {
        return None;
    }
    let name = item.get("name").and_then(Value::as_str).map(str::to_owned);
    Some(RecoveredAttachment {
        uri: uri.to_owned(),
        mime: mime.to_owned(),
        name,
    })
}

fn file_placeholders(files: &[Value], message_id: &str) -> Vec<String> {
    files
        .iter()
        .enumerate()
        .map(|(index, file)| {
            let label = file.get("name").and_then(Value::as_str);
            let mime = file.get("mime").and_then(Value::as_str).unwrap_or("");
            let ref_ = AttachmentRef {
                message_id: message_id.to_owned(),
                slot: AttachmentSlot::UserFile(index),
            };
            placeholder(&ref_, label, mime)
        })
        .collect()
}

fn tool_file_placeholder(message_id: &str, part_id: &str, index: usize, item: &Value) -> String {
    let label = item.get("name").and_then(Value::as_str);
    let mime = item.get("mime").and_then(Value::as_str).unwrap_or("");
    let ref_ = AttachmentRef {
        message_id: message_id.to_owned(),
        slot: AttachmentSlot::ToolFile {
            part_id: part_id.to_owned(),
            index,
        },
    };
    placeholder(&ref_, label, mime)
}

fn append_placeholders(text: &mut String, placeholders: &[String]) {
    for placeholder in placeholders {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(placeholder);
    }
}

fn start_line(out: &mut String) {
    if !out.is_empty() {
        out.push('\n');
    }
}

fn push_field(out: &mut String, name: &str, value: &str) {
    start_line(out);
    out.push_str(name);
    out.push_str(": ");
    out.push_str(value);
}
