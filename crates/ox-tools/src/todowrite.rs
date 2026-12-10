//! ox's `todowrite` tool: a port of upstream opencode's
//! `packages/core/src/tool/plugin/todo.ts` (reference @ 4d5965762).
//!
//! The tool is STATELESS: the model owns the list and sends the full
//! replacement on every call; the tool echoes it back. The TUI renders the
//! list from the transcript — the newest completed `todowrite` call's
//! `state.input.todos` (`packages/tui/src/util/todo.ts` `sessionTodos`) — so
//! there is no server-side list, no HTTP endpoint and no event. Reminder
//! eligibility is derived from completed calls and durable reminder admissions;
//! executing this tool never changes a separate budget.
//!
//! Stateless does not mean unchecked: before echoing, the tool validates the
//! transition against the newest completed list in the transcript (the same
//! derivations the reminder uses). Items cannot be deleted or have their
//! `content` rewritten, `cancelled` is terminal, and a `completed` item only
//! reopens with an explicit `reopened: true` — so the model cannot make
//! unfinished work vanish from the structural reads by editing the list.
//!
//! Deliberate deviation: upstream gates the tool behind `experimental.todo`;
//! ox has no such config surface and always advertises it.

use std::collections::HashMap;
use std::pin::Pin;

use serde_json::{Value, json};

use crate::contract::{Tool, ToolContext, ToolOutput};
use crate::{fail, object_param, ok_text, param};
use ox_db::Db;
use ox_schema::message::{AssistantContent, Message, ToolState};
use ox_schema::wire::ToolDef;

/// Upstream `TodoTool.Info` status literals, in display order.
const STATUSES: [&str; 4] = ["pending", "in_progress", "completed", "cancelled"];

/// Item kinds: `objective` items must cite the shell command that proves them
/// (`verified_by`), `judgment` items are the model's call. Absent means
/// `judgment`, so lists written before this field existed keep validating.
const KINDS: [&str; 2] = ["objective", "judgment"];

/// Page size for the tail scan that looks for the newest completed list.
/// The scan walks backwards until it finds one, so this is a read-chunk
/// size, not a search bound: a long conversation's newest list may sit far
/// behind the tail, and stopping early would silently waive the check.
const LATEST_LIST_SCAN_PAGE: i64 = 64;

pub struct TodoWriteTool {
    db: Db,
}

impl TodoWriteTool {
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self { db }
    }
}

impl Tool for TodoWriteTool {
    fn name(&self) -> &str {
        "todowrite"
    }

    fn guidance(&self) -> Option<&'static str> {
        Some(
            "Track multi-step work with todowrite: send the full list on every call; it replaces the previous one.",
        )
    }

    fn definition(&self) -> ToolDef {
        ToolDef::function(
            "todowrite",
            // Upstream `packages/core/src/tool/todowrite.txt` verbatim.
            "Create and update a todo list for the current session. The user sees it as your \
             working plan.\n\n\
             Use it proactively when a task has 3 or more distinct steps, or when the user gives \
             several tasks or asks for a todo list. Skip it for a single simple task or a purely \
             conversational request. When in doubt, use it.\n\n\
             - Send the full list on every call; it replaces the previous one.\n\
             - Mark items `in_progress` when you start them and `completed` as soon as they're \
             actually done.\n\
             - Only call it when the list changes.",
            object_param(
                vec![(
                    "todos",
                    json!({
                        "type": "array",
                        "description": "The updated todo list",
                        "items": {
                            "type": "object",
                            "properties": {
                                "content": param("string", "Brief description of the task"),
                                "status": {
                                    "type": "string",
                                    "enum": STATUSES,
                                    "description": "Current status of the task: pending, \
                                                    in_progress, completed, cancelled",
                                },
                                "kind": {
                                    "type": "string",
                                    "enum": KINDS,
                                    "description": "objective: this item is provable by a shell \
                                                    command (see verified_by); judgment: \
                                                    completion is a judgement call",
                                },
                                "verified_by": param(
                                    "string",
                                    "The shell command that proves this objective item is done. \
                                     Required when kind is objective and status is completed",
                                ),
                                "reopened": {
                                    "type": "boolean",
                                    "description": "Set true only to move a completed item back \
                                                    to pending or in_progress",
                                },
                            },
                            "required": ["content", "status"],
                            "additionalProperties": false,
                        },
                    }),
                )],
                &["todos"],
            ),
        )
    }

    fn execute(
        &self,
        ctx: ToolContext,
        input: Value,
    ) -> Pin<Box<dyn Future<Output = ToolOutput> + Send + '_>> {
        let db = self.db.clone();
        let session_id = ctx.session_id.clone();
        Box::pin(async move {
            let todos = match decode(&input) {
                Ok(todos) => todos,
                Err(message) => return fail(format!("Invalid todowrite arguments: {message}")),
            };
            let previous = match newest_completed_list(&db, &session_id).await {
                Ok(previous) => previous,
                Err(error) => {
                    return fail(format!("Could not verify the current todo list: {error}"));
                }
            };
            if let Err(message) = validate_transition(previous.as_deref(), todos) {
                return fail(format!("Invalid todowrite list: {message}"));
            }
            ok_text(summarize(todos)).with_metadata(json!({ "todos": todos }))
        })
    }
}

/// Whitespace-folded `content`, the identity of a todo item across list
/// versions (the same normalisation `completed_lists` applies).
fn normalize_content(content: &str) -> String {
    content.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Newest completed todowrite list in the session, or `None` when no
/// completed `todowrite` call exists anywhere (the first list: nothing to
/// transition from). The tail scan pages backwards until it finds one, so a
/// long conversation cannot hide the list outside a fixed window.
/// Malformed newer rows are skipped, not fatal — the newest *parseable*
/// list is the one transitions are judged against.
async fn newest_completed_list(
    db: &Db,
    session_id: &str,
) -> anyhow::Result<Option<Vec<(String, String)>>> {
    let conn = db.acquire().await?;
    let mut before: Option<i64> = None;
    loop {
        let mut stmt = conn
            .prepare(
                "SELECT seq, data FROM session_message
                 WHERE session_id = ?1 AND type = 'assistant' AND (?2 IS NULL OR seq < ?2)
                 ORDER BY seq DESC LIMIT ?3",
            )
            .await?;
        let mut rows = stmt
            .query((session_id, before, LATEST_LIST_SCAN_PAGE))
            .await?;
        let mut page_last_seq: Option<i64> = None;
        let mut page_rows = 0_i64;
        while let Some(row) = rows.next().await? {
            let seq: i64 = row.get(0)?;
            let raw: String = row.get(1)?;
            page_last_seq = Some(seq);
            page_rows += 1;
            if let Ok(lists) = completed_lists(&raw) {
                if let Some(list) = lists.into_iter().last() {
                    return Ok(Some(list));
                }
            }
        }
        if page_rows < LATEST_LIST_SCAN_PAGE {
            return Ok(None);
        }
        before = page_last_seq;
    }
}

/// Check `new` against the previous list. `previous` entries must already be
/// whitespace-normalised (that is what `completed_lists` returns). Absent
/// previous list means the first write: no transition constraint, but the
/// duplicate check still applies — a first list with two rows under one
/// identity would poison every later transition judgement.
fn validate_transition(previous: Option<&[(String, String)]>, new: &[Value]) -> Result<(), String> {
    let normalized: Vec<String> = new
        .iter()
        .map(|item| normalize_content(item["content"].as_str().expect("validated content")))
        .collect();
    let mut seen: HashMap<&str, ()> = HashMap::new();
    for key in &normalized {
        if seen.insert(key.as_str(), ()).is_some() {
            return Err(format!("duplicate todo content \"{key}\""));
        }
    }
    let Some(previous) = previous else {
        return Ok(());
    };
    let by_content: HashMap<&str, &Value> = normalized
        .iter()
        .map(|k| k.as_str())
        .zip(new.iter())
        .collect();
    for (content, old_status) in previous {
        let item = by_content.get(content.as_str()).copied();
        let Some(item) = item else {
            return Err(format!(
                "todo \"{content}\" was removed from the list; mark it \
                 \"cancelled\" instead of deleting it"
            ));
        };
        let new_status: &str = item["status"].as_str().expect("validated status");
        if old_status == "cancelled" && new_status != "cancelled" {
            return Err(format!(
                "todo \"{content}\" is cancelled and cannot change status; \
                 add a new item if the work is needed again"
            ));
        }
        if old_status == "completed"
            && matches!(new_status, "pending" | "in_progress" | "cancelled")
            && item.get("reopened") != Some(&Value::Bool(true))
        {
            return Err(format!(
                "todo \"{content}\" is completed; moving it back to \
                 \"{new_status}\" requires \"reopened\": true"
            ));
        }
    }
    Ok(())
}

/// Completed lists in generation order. Parsing failures deny a reminder rather
/// than guessing that a missing or malformed list represents progress.
pub fn completed_lists(raw: &str) -> anyhow::Result<Vec<Vec<(String, String)>>> {
    let value: Value = serde_json::from_str(raw)?;
    let Message::Assistant(assistant) = Message::from_row_data("", "assistant", value)? else {
        anyhow::bail!("expected assistant message");
    };
    let mut lists = Vec::new();
    for part in assistant.content {
        let AssistantContent::Tool { name, state, .. } = part else {
            continue;
        };
        if name != "todowrite" {
            continue;
        }
        let ToolState::Completed { input, .. } = *state else {
            continue;
        };
        let input = Value::Object(input.into_iter().collect());
        let todos = decode(&input).map_err(anyhow::Error::msg)?;
        let mut list = Vec::with_capacity(todos.len());
        for todo in todos {
            let content = todo["content"].as_str().expect("validated content");
            let status = todo["status"].as_str().expect("validated status");
            list.push((
                content.split_whitespace().collect::<Vec<_>>().join(" "),
                status.to_owned(),
            ));
        }
        lists.push(list);
    }
    Ok(lists)
}

// ---------------------------------------------------------------------------
// Decoding and rendering
// ---------------------------------------------------------------------------

/// Type-check the payload. ox has no schema-enforcement layer between the
/// model and `execute` (step.rs hands over the parsed arguments verbatim), so
/// the tool validates its own input; a failure is recoverable — the model
/// retries with a valid list.
fn decode(input: &Value) -> Result<&[Value], String> {
    let Some(object) = input.as_object() else {
        return Err("Expected an object".to_owned());
    };
    let Some(todos) = object.get("todos") else {
        return Err("Missing `todos`".to_owned());
    };
    let Some(todos) = todos.as_array() else {
        return Err("`todos` must be an array".to_owned());
    };
    for (index, item) in todos.iter().enumerate() {
        let Some(row) = item.as_object() else {
            return Err(format!("`todos[{index}]` must be an object"));
        };
        if !matches!(row.get("content"), Some(Value::String(_))) {
            return Err(format!("`todos[{index}].content` must be a string"));
        }
        match row.get("status").and_then(Value::as_str) {
            Some(status) if STATUSES.contains(&status) => {}
            _ => {
                return Err(format!(
                    "`todos[{index}].status` must be one of {}",
                    STATUSES.join(", ")
                ));
            }
        }
        if let Some(kind) = row.get("kind") {
            match kind.as_str() {
                Some(k) if KINDS.contains(&k) => {}
                _ => {
                    return Err(format!(
                        "`todos[{index}].kind` must be one of {}",
                        KINDS.join(", ")
                    ));
                }
            }
        }
        if let Some(verified_by) = row.get("verified_by")
            && !verified_by.is_string()
        {
            return Err(format!("`todos[{index}].verified_by` must be a string"));
        }
        if let Some(reopened) = row.get("reopened")
            && !reopened.is_boolean()
        {
            return Err(format!("`todos[{index}].reopened` must be a boolean"));
        }
        if row.get("kind").and_then(Value::as_str) == Some("objective")
            && row.get("status").and_then(Value::as_str) == Some("completed")
        {
            let verified_by = row.get("verified_by").and_then(Value::as_str);
            if !verified_by.is_some_and(|v| !v.trim().is_empty()) {
                return Err(format!(
                    "`todos[{index}].verified_by` is required for an objective \
                     item marked completed"
                ));
            }
        }
    }
    Ok(todos)
}

/// Upstream `summarize()` verbatim: `Todos updated: 2/5 completed, 1 in
/// progress, 2 pending. In progress: "a", "b"`; an empty list is
/// `Todos cleared`. In-progress contents are JSON-quoted (upstream
/// `JSON.stringify`).
fn summarize(todos: &[Value]) -> String {
    if todos.is_empty() {
        return "Todos cleared".to_owned();
    }
    let count = |status: &str| {
        todos
            .iter()
            .filter(|todo| todo.get("status").and_then(Value::as_str) == Some(status))
            .count()
    };
    let mut parts = vec![format!("{}/{} completed", count("completed"), todos.len())];
    for status in ["in_progress", "pending", "cancelled"] {
        let n = count(status);
        if n > 0 {
            parts.push(format!("{n} {}", status.replace('_', " ")));
        }
    }
    let active: Vec<String> = todos
        .iter()
        .filter(|todo| todo.get("status").and_then(Value::as_str) == Some("in_progress"))
        .map(|todo| {
            serde_json::to_string(todo.get("content").expect("validated string"))
                .expect("string serialization")
        })
        .collect();
    let mut out = format!("Todos updated: {}", parts.join(", "));
    if !active.is_empty() {
        out.push_str(&format!(". In progress: {}", active.join(", ")));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn old(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(c, s)| (normalize_content(c), (*s).to_owned()))
            .collect()
    }

    /// Decode `items` as one call payload and hand back the owned rows.
    fn decoded(items: &[Value]) -> Vec<Value> {
        let input = json!({ "todos": items });
        decode(&input).expect("test payload decodes").to_vec()
    }

    fn item(content: &str, status: &str) -> Value {
        json!({ "content": content, "status": status })
    }

    #[test]
    fn first_list_has_no_transition_constraint() {
        let new = decoded(&[item("a", "completed")]);
        assert_eq!(
            validate_transition(None, &new),
            Ok(()),
            "with no previous list there is nothing to transition from"
        );
        let duplicated = decoded(&[item("a", "pending"), item("a", "pending")]);
        assert!(
            validate_transition(None, &duplicated).is_err(),
            "the duplicate check applies even to the first list"
        );
    }

    #[test]
    fn adding_items_and_advancing_status_is_accepted() {
        let previous = old(&[("a", "pending"), ("b", "pending")]);
        let new = decoded(&[
            item("a", "in_progress"),
            item("b", "completed"),
            item("c", "pending"),
        ]);
        assert_eq!(
            validate_transition(Some(&previous), &new),
            Ok(()),
            "forward progress plus additions is the ordinary update"
        );
    }

    #[test]
    fn deleting_an_item_is_rejected_including_clearing_all() {
        let previous = old(&[("a", "pending"), ("b", "pending")]);
        let shrunk = decoded(&[item("a", "pending")]);
        assert!(
            validate_transition(Some(&previous), &shrunk).is_err(),
            "dropping \"b\" must be refused"
        );
        let cleared = decoded(&[]);
        assert!(
            validate_transition(Some(&previous), &cleared).is_err(),
            "an empty list must not delete open items"
        );
    }

    #[test]
    fn rewriting_content_is_a_deletion_and_rejected() {
        let previous = old(&[("run the tests", "pending")]);
        let new = decoded(&[item("run tests please", "pending")]);
        assert!(
            validate_transition(Some(&previous), &new).is_err(),
            "the original content is gone, so the write deletes it"
        );
    }

    #[test]
    fn completed_reopens_only_with_explicit_flag() {
        let previous = old(&[("a", "completed")]);
        let silent = decoded(&[item("a", "pending")]);
        assert!(
            validate_transition(Some(&previous), &silent).is_err(),
            "completed must not silently fall back to pending"
        );
        let flagged = decoded(&[json!({
            "content": "a", "status": "in_progress", "reopened": true
        })]);
        assert_eq!(
            validate_transition(Some(&previous), &flagged),
            Ok(()),
            "an explicit reopen is the honest way back"
        );
        let silently_cancelled = decoded(&[item("a", "cancelled")]);
        assert!(
            validate_transition(Some(&previous), &silently_cancelled).is_err(),
            "completed must not silently fall back to cancelled either"
        );
        let flagged_cancelled = decoded(&[json!({
            "content": "a", "status": "cancelled", "reopened": true
        })]);
        assert_eq!(
            validate_transition(Some(&previous), &flagged_cancelled),
            Ok(()),
            "the same explicit flag covers the cancelled exit"
        );
    }

    #[test]
    fn cancelled_is_terminal() {
        let previous = old(&[("a", "cancelled")]);
        let revived = decoded(&[item("a", "pending")]);
        assert!(
            validate_transition(Some(&previous), &revived).is_err(),
            "cancelled items stay cancelled; new work gets a new item"
        );
        let kept = decoded(&[item("a", "cancelled")]);
        assert_eq!(
            validate_transition(Some(&previous), &kept),
            Ok(()),
            "echoing the cancelled item unchanged is fine"
        );
    }

    #[test]
    fn duplicate_content_in_one_list_is_rejected() {
        let previous = old(&[("a", "pending")]);
        let new = decoded(&[item("a", "pending"), item("a", "in_progress")]);
        assert!(
            validate_transition(Some(&previous), &new).is_err(),
            "two rows with one identity would make transitions ambiguous"
        );
    }

    #[test]
    fn objective_completed_requires_verified_by() {
        let missing = json!({ "todos": [{
            "content": "a", "status": "completed", "kind": "objective"
        }]});
        assert!(
            decode(&missing).is_err(),
            "an objective completion without its proving command is a claim"
        );
        let blank = json!({ "todos": [{
            "content": "a", "status": "completed", "kind": "objective",
            "verified_by": "  "
        }]});
        assert!(decode(&blank).is_err(), "whitespace proves nothing");
        let cited = json!({ "todos": [{
            "content": "a", "status": "completed", "kind": "objective",
            "verified_by": "cargo test -p ox-tools"
        }]});
        assert!(
            decode(&cited).is_ok(),
            "the proving command satisfies the rule"
        );
    }

    #[test]
    fn invalid_kind_and_field_types_are_rejected() {
        let bad_kind = json!({ "todos": [{
            "content": "a", "status": "pending", "kind": "sometimes"
        }]});
        assert!(decode(&bad_kind).is_err(), "kind is a two-value enum");
        let bad_reopened = json!({ "todos": [{
            "content": "a", "status": "pending", "reopened": "yes"
        }]});
        assert!(decode(&bad_reopened).is_err(), "reopened must be a bool");
        let open_objective = json!({ "todos": [{
            "content": "a", "status": "pending", "kind": "objective"
        }]});
        assert!(
            decode(&open_objective).is_ok(),
            "an open objective item owes no evidence yet"
        );
    }
}
