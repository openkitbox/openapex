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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn user_row() -> Value {
        json!({
            "id": "msg_user",
            "type": "user",
            "text": "see photo",
            "time": {"created": 1},
            "files": [{
                "data": "QUJDREVGRw==",
                "mime": "image/png",
                "source": {"type": "inline"},
                "name": "shot.png"
            }]
        })
    }

    fn tool_row() -> Value {
        json!({
            "id": "msg_tool",
            "type": "assistant",
            "time": {"created": 2},
            "content": [{
                "type": "tool",
                "id": "call_1",
                "name": "read",
                "time": {"created": 2},
                "state": {
                    "status": "completed",
                    "input": {"path": "a/b.png"},
                    "content": [
                        {"type": "text", "text": "read image"},
                        {
                            "type": "file",
                            "uri": "data:image/png;base64,QUJDREVGRw==",
                            "mime": "image/png",
                            "name": "a/b.png"
                        }
                    ]
                }
            }]
        })
    }

    #[test]
    fn attachment_refs_round_trip() {
        let user: AttachmentRef = "msg_1#files[2]".parse().unwrap();
        assert_eq!(
            user.to_string(),
            "msg_1#files[2]",
            "user ref must round-trip"
        );
        assert_eq!(user.message_id, "msg_1", "message id must parse intact");
        assert_eq!(
            user.slot,
            AttachmentSlot::UserFile(2),
            "slot must be files[2]"
        );

        let tool: AttachmentRef = "msg_2#tool:call_9/0".parse().unwrap();
        assert_eq!(
            tool.to_string(),
            "msg_2#tool:call_9/0",
            "tool ref must round-trip"
        );
        assert_eq!(
            tool.slot,
            AttachmentSlot::ToolFile {
                part_id: "call_9".to_owned(),
                index: 0
            },
            "slot must be tool:call_9/0"
        );
    }

    #[test]
    fn malformed_attachment_refs_fail_closed() {
        for raw in [
            "",
            "#files[0]",
            "msg#",
            "msg#files",
            "msg#files[]",
            "msg#files[x]",
            "msg#files[-1]",
            "msg#files[01]",
            "msg#files[0]extra",
            "msg#files[0] ",
            "msg#files[0]#x",
            "msg#tool:/0",
            "msg#tool:part/",
            "msg#tool:part/x",
            "msg#tool:part/01",
            "msg#tool:part/0/1",
            "msg#tool:part#x/0",
            "msg #files[0]",
            "msg#nope[0]",
        ] {
            assert!(
                raw.parse::<AttachmentRef>().is_err(),
                "expected {raw:?} to be rejected"
            );
        }
    }

    #[test]
    fn placeholder_names_the_ref_label_and_mime() {
        let ref_: AttachmentRef = "msg_1#files[0]".parse().unwrap();
        assert_eq!(
            placeholder(&ref_, Some("shot.png"), "image/png"),
            "[attachment ref=msg_1#files[0] shot.png (image/png)]",
            "label and mime must render"
        );
        assert_eq!(
            placeholder(&ref_, None, "image/png"),
            "[attachment ref=msg_1#files[0] attachment (image/png)]",
            "missing name must fall back to attachment"
        );
        assert_eq!(
            placeholder(&ref_, Some(""), "image/png"),
            "[attachment ref=msg_1#files[0] attachment (image/png)]",
            "empty name must fall back to attachment"
        );
    }

    #[test]
    fn strip_user_row_moves_files_to_text_placeholders() {
        let mut row = user_row();
        strip_row_attachments(&mut row);
        assert_eq!(
            row["text"], "see photo\n[attachment ref=msg_user#files[0] shot.png (image/png)]",
            "placeholders must be appended to user text"
        );
        assert!(row.get("files").is_none(), "files must be removed");
        let encoded = row.to_string();
        assert!(
            !encoded.contains("data:image") && !encoded.contains("QUJDREVGRw=="),
            "payload must not remain in stripped row: {encoded}"
        );
    }

    #[test]
    fn strip_tool_row_replaces_completed_file_items() {
        let mut row = tool_row();
        strip_row_attachments(&mut row);
        let content = row["content"][0]["state"]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "text", "text item must stay");
        assert_eq!(
            content[1]["type"], "text",
            "file item must become a text placeholder"
        );
        assert_eq!(
            content[1]["text"], "[attachment ref=msg_tool#tool:call_1/1 a/b.png (image/png)]",
            "placeholder must carry the exact tool file slot"
        );
        let encoded = row.to_string();
        assert!(
            !encoded.contains("data:image") && !encoded.contains("QUJDREVGRw=="),
            "payload must not remain in stripped row: {encoded}"
        );
    }

    #[test]
    fn user_text_accepts_files_but_rejects_skills_and_agents() {
        let row = user_row();
        assert_eq!(
            user_row_text_with_placeholders(&row).as_deref(),
            Some("see photo\n[attachment ref=msg_user#files[0] shot.png (image/png)]"),
            "files must become placeholders"
        );

        let mut skills = user_row();
        skills["skills"] = json!([{"id": "s", "name": "skill"}]);
        assert!(
            user_row_text_with_placeholders(&skills).is_none(),
            "non-empty skills must reject the row"
        );

        let mut agents = user_row();
        agents["agents"] = json!([{"name": "agent"}]);
        assert!(
            user_row_text_with_placeholders(&agents).is_none(),
            "non-empty agents must reject the row"
        );

        let mut empty = user_row();
        empty["skills"] = json!([]);
        empty["agents"] = json!([]);
        assert!(
            user_row_text_with_placeholders(&empty).is_some(),
            "empty skills/agents must not reject the row"
        );

        let mut malformed = user_row();
        malformed["files"] = json!("not-an-array");
        assert!(
            user_row_text_with_placeholders(&malformed).is_none(),
            "non-array files must reject the row"
        );

        let missing_text = json!({"id": "msg_user", "type": "user", "files": []});
        assert!(
            user_row_text_with_placeholders(&missing_text).is_none(),
            "missing text must reject the row"
        );
    }

    #[test]
    fn redact_tool_state_keeps_fields_and_placeholders_without_payload() {
        let row = tool_row();
        let text = redact_tool_state_for_search(&row["content"][0]["state"], "msg_tool", "call_1");
        assert!(
            text.contains("status: completed"),
            "status must be searchable: {text}"
        );
        assert!(
            text.contains("input: {\"path\":\"a/b.png\"}"),
            "input must be searchable: {text}"
        );
        assert!(
            text.contains("text: read image"),
            "text content must be searchable: {text}"
        );
        assert!(
            text.contains("[attachment ref=msg_tool#tool:call_1/1 a/b.png (image/png)]"),
            "file content must render a placeholder with ref: {text}"
        );
        assert!(
            !text.contains("data:image") && !text.contains("QUJDREVGRw=="),
            "file payload must not enter search text: {text}"
        );

        let error_state = json!({
            "status": "error",
            "input": {"path": "x"},
            "error": {"type": "e", "message": "boom"}
        });
        let text = redact_tool_state_for_search(&error_state, "msg_tool", "call_2");
        assert!(
            text.contains("error: boom"),
            "error message must be searchable: {text}"
        );
    }

    #[test]
    fn recover_user_and_tool_files() {
        let user = user_row();
        let ref_: AttachmentRef = "msg_user#files[0]".parse().unwrap();
        let recovered = recover_attachment(&user, &ref_).unwrap();
        assert_eq!(
            recovered.uri, "data:image/png;base64,QUJDREVGRw==",
            "user file uri must be rebuilt from mime and data"
        );
        assert_eq!(recovered.mime, "image/png", "mime must carry over");
        assert_eq!(
            recovered.name.as_deref(),
            Some("shot.png"),
            "name must carry over"
        );
        assert!(
            recover_attachment(&user, &"msg_user#files[1]".parse().unwrap()).is_none(),
            "out-of-range user slot must fail"
        );

        let tool = tool_row();
        let ref_: AttachmentRef = "msg_tool#tool:call_1/1".parse().unwrap();
        let recovered = recover_attachment(&tool, &ref_).unwrap();
        assert_eq!(
            recovered.uri, "data:image/png;base64,QUJDREVGRw==",
            "tool file must keep its original uri"
        );
        assert_eq!(recovered.mime, "image/png", "mime must carry over");
        assert_eq!(
            recovered.name.as_deref(),
            Some("a/b.png"),
            "name must carry over"
        );
        assert!(
            recover_attachment(&tool, &"msg_tool#tool:call_1/0".parse().unwrap()).is_none(),
            "a text slot must not recover as a file"
        );
        assert!(
            recover_attachment(&tool, &"msg_tool#tool:call_2/1".parse().unwrap()).is_none(),
            "an unknown part id must fail"
        );
    }

    #[test]
    fn recover_accepts_raw_row_data_without_envelope() {
        let mut raw = user_row();
        let object = raw.as_object_mut().unwrap();
        object.remove("id");
        object.remove("type");
        let ref_: AttachmentRef = "msg_user#files[0]".parse().unwrap();
        assert!(
            recover_attachment(&raw, &ref_).is_some(),
            "raw session_message.data has no id/type envelope"
        );

        let wrong_kind = tool_row();
        assert!(
            recover_attachment(&wrong_kind, &ref_).is_none(),
            "merged type must agree with the reference slot"
        );
    }
}
