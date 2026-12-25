//! Thread-scoped artifacts: subagent timelines, live subagent snapshots,
//! file-write history, and line diff statistics derived directly from `ox`
//! sessions and tool messages.

use std::collections::{BTreeMap, HashSet};

use salvo::http::StatusCode;
use salvo::prelude::*;
use serde_json::{Map, Value, json};

use ox_schema::message::{AssistantContent, Message as OxMessage, ToolState};
use ox_server::api::family::{FamilyMember, load_family};

use super::{render_error, state};
use crate::AlmaState;
use crate::store;
use crate::types::{alma_message_from_ox, iso_from_millis};

fn descendants_of<'a>(family: &'a [FamilyMember], root_id: &str) -> Vec<&'a FamilyMember> {
    let mut subtree: HashSet<&str> = HashSet::from([root_id]);
    loop {
        let before = subtree.len();
        for member in family {
            if member
                .parent_id
                .as_deref()
                .is_some_and(|p| subtree.contains(p))
            {
                subtree.insert(member.id.as_str());
            }
        }
        if subtree.len() == before {
            break;
        }
    }
    family
        .iter()
        .filter(|member| member.id != root_id && subtree.contains(member.id.as_str()))
        .collect()
}

async fn load_thread_messages_if_exists(
    alma: &AlmaState,
    thread_id: &str,
    res: &mut Response,
) -> Option<Option<Vec<OxMessage>>> {
    match store::load_session(&alma.app.db, thread_id).await {
        Ok(Some(_)) => {}
        Ok(None) => return Some(None),
        Err(error) => {
            render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
            return None;
        }
    }
    match store::load_messages(
        &alma.app.db,
        &alma.app.services().tools.live_tool_metadata,
        thread_id,
    )
    .await
    {
        Ok(msgs) => Some(Some(msgs)),
        Err(error) => {
            render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
            None
        }
    }
}

async fn load_family_or_empty(
    alma: &AlmaState,
    thread_id: &str,
    res: &mut Response,
) -> Option<Vec<FamilyMember>> {
    match load_family(&alma.app.db, thread_id).await {
        Ok(Some(members)) => Some(members),
        Ok(None) => {
            res.render(Json(json!([])));
            None
        }
        Err(error) => {
            render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
            None
        }
    }
}

/// `GET /api/threads/{id}/subagent-messages`
#[handler]
pub async fn get_subagent_messages(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let Some(thread_id) = req.param::<String>("id") else {
        render_error(res, StatusCode::BAD_REQUEST, "missing thread id");
        return;
    };
    let Some(family) = load_family_or_empty(alma, &thread_id, res).await else {
        return;
    };

    let live_metadata = &alma.app.services().tools.live_tool_metadata;
    let mut entries: Vec<(String, String, Value)> = Vec::new();
    for child in descendants_of(&family, &thread_id) {
        let raw = match store::load_messages(&alma.app.db, live_metadata, &child.id).await {
            Ok(msgs) => msgs,
            Err(error) => {
                render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
                return;
            }
        };
        let mut depth = 0usize;
        for msg in &raw {
            let oid = alma.hub.optimistic_id_for(msg.id());
            let Some(mut converted) = alma_message_from_ox(&child.id, msg, depth, oid.as_deref())
            else {
                continue;
            };
            depth += 1;
            converted
                .metadata
                .insert("subagentSessionId".to_owned(), json!(child.id));
            if let Some(agent) = &child.agent {
                converted
                    .metadata
                    .insert("subagentAgent".to_owned(), json!(agent));
            }
            converted
                .metadata
                .insert("parentToolCallId".to_owned(), json!(child.id));

            let sort_ts = converted.timestamp.clone();
            let sort_id = converted.id.clone();
            let mut value = serde_json::to_value(&converted).unwrap_or_else(|_| json!({}));
            if let Value::Object(map) = &mut value {
                map.insert("parentToolCallId".to_owned(), json!(child.id));
            }
            entries.push((sort_ts, sort_id, value));
        }
    }

    entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let payload: Vec<Value> = entries.into_iter().map(|(_, _, value)| value).collect();
    res.render(Json(payload));
}

/// `GET /api/threads/{id}/subagents/live`
#[handler]
pub async fn get_live_subagents(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let Some(thread_id) = req.param::<String>("id") else {
        render_error(res, StatusCode::BAD_REQUEST, "missing thread id");
        return;
    };
    let Some(family) = load_family_or_empty(alma, &thread_id, res).await else {
        return;
    };

    let live_metadata = &alma.app.services().tools.live_tool_metadata;
    let mut snapshots: Vec<Value> = Vec::new();
    for child in descendants_of(&family, &thread_id) {
        if !alma.app.runner.is_active(&child.id) {
            continue;
        }
        let raw = match store::load_messages(&alma.app.db, live_metadata, &child.id).await {
            Ok(msgs) => msgs,
            Err(error) => {
                render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
                return;
            }
        };

        let latest_assistant = raw.iter().enumerate().rev().find_map(|(idx, msg)| {
            matches!(msg, OxMessage::Assistant(_))
                .then(|| alma_message_from_ox(&child.id, msg, idx, None))
                .flatten()
        });
        let (subagent_msg_id, message_json, model) = match latest_assistant {
            Some(converted) => {
                let model = converted
                    .metadata
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let msg_json =
                    serde_json::to_value(&converted.message).unwrap_or_else(|_| json!({}));
                (converted.id, msg_json, model)
            }
            None => {
                let placeholder_id = format!("sub_{}", child.id);
                let placeholder = json!({ "id": placeholder_id, "role": "assistant", "parts": [] });
                (placeholder_id, placeholder, None)
            }
        };

        let last_seq = alma
            .hub
            .active_watermark(&subagent_msg_id)
            .map_or(0, |(_, seq)| seq);

        let mut context = Map::new();
        context.insert("taskId".to_owned(), json!(child.id));
        context.insert("threadId".to_owned(), json!(thread_id));
        context.insert(
            "parentMessageId".to_owned(),
            json!(child.parent_id.as_deref().unwrap_or(&thread_id)),
        );
        context.insert("parentToolCallId".to_owned(), json!(child.id));
        context.insert("subagentMessageId".to_owned(), json!(subagent_msg_id));
        if let Some(model_key) = model {
            context.insert("model".to_owned(), json!(model_key));
        }

        snapshots.push(json!({
            "context": Value::Object(context),
            "lastSeq": last_seq,
            "message": message_json,
        }));
    }

    res.render(Json(snapshots));
}

/// `GET /api/threads/{id}/file-writes`
#[handler]
pub async fn get_file_writes(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let Some(thread_id) = req.param::<String>("id") else {
        render_error(res, StatusCode::BAD_REQUEST, "missing thread id");
        return;
    };
    let Some(maybe_raw) = load_thread_messages_if_exists(alma, &thread_id, res).await else {
        return;
    };
    let file_writes = maybe_raw
        .as_deref()
        .map_or_else(Vec::new, extract_file_writes);
    res.render(Json(json!({ "fileWrites": file_writes })));
}

/// `GET /api/threads/{id}/diff-stats`
#[handler]
pub async fn get_diff_stats(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let Some(thread_id) = req.param::<String>("id") else {
        render_error(res, StatusCode::BAD_REQUEST, "missing thread id");
        return;
    };
    let Some(maybe_raw) = load_thread_messages_if_exists(alma, &thread_id, res).await else {
        return;
    };
    let (additions, deletions, files_changed) =
        maybe_raw.as_deref().map_or((0, 0, 0), compute_diff_stats);
    res.render(Json(json!({
        "additions": additions,
        "deletions": deletions,
        "filesChanged": files_changed,
    })));
}

fn input_str<'a>(input: &'a BTreeMap<String, Value>, a: &str, b: &str) -> Option<&'a str> {
    input
        .get(a)
        .or_else(|| input.get(b))
        .and_then(Value::as_str)
}

#[must_use]
fn extract_file_writes(messages: &[OxMessage]) -> Vec<Value> {
    let mut entries: Vec<(i64, String, Value)> = Vec::new();
    for msg in messages {
        let OxMessage::Assistant(assistant) = msg else {
            continue;
        };
        for item in &assistant.content {
            let AssistantContent::Tool {
                id,
                name,
                state,
                time,
                ..
            } = item
            else {
                continue;
            };
            let ToolState::Completed {
                input, metadata, ..
            } = state.as_ref()
            else {
                continue;
            };
            let ts_ms = time.completed.or(time.ran).unwrap_or(time.created);
            let timestamp = iso_from_millis(ts_ms);
            match name.as_str() {
                "write" => {
                    if let (Some(path), Some(content)) = (
                        input_str(input, "path", "filePath"),
                        input.get("content").and_then(Value::as_str),
                    ) {
                        entries.push((
                            ts_ms,
                            id.clone(),
                            json!({
                                "type": "write", "filePath": path, "content": content,
                                "bytesWritten": content.len(), "toolCallId": id,
                                "messageId": assistant.id, "timestamp": timestamp,
                            }),
                        ));
                    }
                }
                "edit" => {
                    if let (Some(path), Some(old_str), Some(new_str)) = (
                        input_str(input, "path", "filePath"),
                        input_str(input, "oldString", "old_string"),
                        input_str(input, "newString", "new_string"),
                    ) {
                        let replace_all = input
                            .get("replaceAll")
                            .or_else(|| input.get("replace_all"))
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        entries.push((
                            ts_ms,
                            id.clone(),
                            json!({
                                "type": "edit", "filePath": path, "oldString": old_str,
                                "newString": new_str, "replaceAll": replace_all,
                                "toolCallId": id, "messageId": assistant.id, "timestamp": timestamp,
                            }),
                        ));
                    }
                }
                "patch" => {
                    if let Some(files) = metadata
                        .as_ref()
                        .and_then(|meta| meta.get("files"))
                        .and_then(Value::as_array)
                    {
                        for file in files {
                            let Some(path) = file.get("file").and_then(Value::as_str) else {
                                continue;
                            };
                            let patch = file.get("patch").and_then(Value::as_str).unwrap_or("");
                            let status = file
                                .get("status")
                                .and_then(Value::as_str)
                                .unwrap_or("modified");
                            let entry = if status == "added" {
                                json!({
                                    "type": "write", "filePath": path, "content": patch,
                                    "bytesWritten": patch.len(), "toolCallId": id,
                                    "messageId": assistant.id, "timestamp": timestamp,
                                })
                            } else {
                                json!({
                                    "type": "edit", "filePath": path, "oldString": "",
                                    "newString": patch, "replaceAll": false, "toolCallId": id,
                                    "messageId": assistant.id, "timestamp": timestamp,
                                })
                            };
                            entries.push((ts_ms, id.clone(), entry));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    entries.into_iter().map(|(_, _, entry)| entry).collect()
}

#[must_use]
fn compute_diff_stats(messages: &[OxMessage]) -> (u64, u64, usize) {
    let mut additions: u64 = 0;
    let mut deletions: u64 = 0;
    let mut files: HashSet<String> = HashSet::new();

    for msg in messages {
        let OxMessage::Assistant(assistant) = msg else {
            continue;
        };
        for item in &assistant.content {
            let AssistantContent::Tool { name, state, .. } = item else {
                continue;
            };
            if !matches!(name.as_str(), "write" | "edit" | "patch") {
                continue;
            }
            let ToolState::Completed {
                input, metadata, ..
            } = state.as_ref()
            else {
                continue;
            };
            if let Some(meta_files) = metadata
                .as_ref()
                .and_then(|meta| meta.get("files"))
                .and_then(Value::as_array)
                .filter(|arr| !arr.is_empty())
            {
                for entry in meta_files {
                    if let Some(path) = entry.get("file").and_then(Value::as_str)
                        && !path.is_empty()
                    {
                        files.insert(path.to_owned());
                    }
                    additions += entry.get("additions").and_then(Value::as_u64).unwrap_or(0);
                    deletions += entry.get("deletions").and_then(Value::as_u64).unwrap_or(0);
                }
                continue;
            }

            match name.as_str() {
                "write" => {
                    if let Some(path) = input_str(input, "path", "filePath")
                        && !path.is_empty()
                    {
                        files.insert(path.to_owned());
                    }
                    if let Some(content) = input.get("content").and_then(Value::as_str) {
                        additions += split_diff_lines(content).len() as u64;
                    }
                }
                "edit" => {
                    if let Some(path) = input_str(input, "path", "filePath")
                        && !path.is_empty()
                    {
                        files.insert(path.to_owned());
                    }
                    if let (Some(old_str), Some(new_str)) = (
                        input_str(input, "oldString", "old_string"),
                        input_str(input, "newString", "new_string"),
                    ) {
                        let (added, deleted) = edit_line_diff(old_str, new_str);
                        additions += added;
                        deletions += deleted;
                    }
                }
                "patch" => {
                    if let Some(patch_text) = input.get("patchText").and_then(Value::as_str) {
                        let (added, deleted) = count_patch_text(patch_text, &mut files);
                        additions += added;
                        deletions += deleted;
                    }
                }
                _ => {}
            }
        }
    }
    (additions, deletions, files.len())
}

#[must_use]
fn split_diff_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = text.split('\n').collect();
    if text.ends_with('\n') {
        lines.pop();
    }
    lines
}

#[must_use]
fn edit_line_diff(old: &str, new: &str) -> (u64, u64) {
    let old_lines = split_diff_lines(old);
    let new_lines = split_diff_lines(new);
    let prefix = old_lines
        .iter()
        .zip(new_lines.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let old_rem = &old_lines[prefix..];
    let new_rem = &new_lines[prefix..];
    let suffix = old_rem
        .iter()
        .rev()
        .zip(new_rem.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    (
        (new_rem.len() - suffix) as u64,
        (old_rem.len() - suffix) as u64,
    )
}

fn count_patch_text(patch_text: &str, files: &mut HashSet<String>) -> (u64, u64) {
    let mut additions = 0u64;
    let mut deletions = 0u64;
    for line in patch_text.lines() {
        if let Some(path) = line
            .strip_prefix("*** Add File: ")
            .or_else(|| line.strip_prefix("*** Update File: "))
            .or_else(|| line.strip_prefix("*** Delete File: "))
        {
            let trimmed = path.trim();
            if !trimmed.is_empty() {
                files.insert(trimmed.to_owned());
            }
        } else if line.starts_with('+') && !line.starts_with("+++") {
            additions += 1;
        } else if line.starts_with('-') && !line.starts_with("---") {
            deletions += 1;
        }
    }
    (additions, deletions)
}
