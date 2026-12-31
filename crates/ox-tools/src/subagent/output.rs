//! Child transcript outcome extraction, bounded report spilling, and XML envelopes.

use std::borrow::Cow;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::review::ReviewReport;
use ox_core::text;
use ox_schema::inbox::{Delivery, Item, SyntheticPayload};
use ox_schema::message::{AssistantContent, IdleOutcome, Message};
use ox_schema::support::Record;
use serde_json::{Value, json};

/// The content budget of one child result as its parent sees it: `cap` bytes
/// kept in total, `head` of them from the front and the rest from the back.
#[derive(Clone, Copy, Debug)]
pub(super) struct ResultBudget {
    pub(super) cap: usize,
    pub(super) head: usize,
}

/// Budget for a background child's final message injected into the parent's inbox.
pub(super) const INJECT_BUDGET: ResultBudget = ResultBudget {
    cap: 10 * 1024,
    head: 8 * 1024,
};

/// Directory under the ox home where oversized child output is spilled.
const SUBAGENT_OUTPUT_DIR: &str = "subagent-output";
/// Longest child description repeated in the in-flight line, in characters.
const OUTSTANDING_DESCRIPTION_CHARS: usize = 40;

pub(super) fn outstanding_label(child_id: &str, description: &str) -> String {
    let mut label = format!("{child_id}:");
    let prefix = description.chars().take(OUTSTANDING_DESCRIPTION_CHARS);
    for c in prefix {
        label.push(if c.is_whitespace() { ' ' } else { c });
    }
    label
}

pub(super) fn format_outstanding(mut labels: Vec<String>) -> Option<String> {
    if labels.is_empty() {
        return None;
    }
    labels.sort();
    Some(format!(
        "outstanding: {} ({})",
        labels.len(),
        labels.join(", ")
    ))
}

/// Outcome state reported in completion envelopes and persisted metadata.
pub(super) const STATUS_COMPLETED: &str = "completed";
/// A child whose turn failed.
pub(super) const STATUS_ERROR: &str = "error";
/// A child cancelled by the user or with the parent's turn.
pub(super) const STATUS_CANCELLED: &str = "cancelled";

/// The child's settle state, decided from persisted traces only.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ChildOutcome {
    Completed,
    Failed(String),
    Interrupted,
}

/// Read the settle state off the transcript's trailing `idle` row.
pub(super) fn child_outcome(messages: &[Message]) -> ChildOutcome {
    match messages.iter().rev().find_map(|message| match message {
        Message::Idle { outcome, error, .. } => Some((*outcome, error)),
        _ => None,
    }) {
        Some((IdleOutcome::Succeeded, _)) | None => ChildOutcome::Completed,
        Some((IdleOutcome::Interrupted, _)) => ChildOutcome::Interrupted,
        Some((IdleOutcome::Failed, error)) => ChildOutcome::Failed(
            error
                .as_ref()
                .map(|error| error.message.clone())
                .unwrap_or_else(|| "unknown error".to_owned()),
        ),
    }
}

/// Whether `message` can carry a child's final reply: an assistant row
/// without an error and with at least one non-blank text part.
#[must_use]
pub fn is_final_reply(message: &Message) -> bool {
    reply_text(message).is_some()
}

fn reply_text(message: &Message) -> Option<String> {
    let Message::Assistant(assistant) = message else {
        return None;
    };
    if assistant.error.is_some() {
        return None;
    }
    let parts: Vec<&str> = assistant
        .content
        .iter()
        .filter_map(|content| match content {
            AssistantContent::Text { text, .. } if !text.trim().is_empty() => Some(text.as_str()),
            _ => None,
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

/// The newest completed assistant text, whole (no preview).
pub(super) fn final_text(messages: &[Message]) -> Option<String> {
    messages.iter().rev().find_map(reply_text)
}

/// The notification's `(state, text)` for a settled child's tail.
pub(super) fn completion_state_text(tail: &[Message]) -> (&'static str, String) {
    match child_outcome(tail) {
        ChildOutcome::Completed => (
            STATUS_COMPLETED,
            final_text(tail)
                .unwrap_or_else(|| "Subagent completed without a text response.".to_owned()),
        ),
        ChildOutcome::Failed(error) => (STATUS_ERROR, format!("Subagent failed: {error}")),
        ChildOutcome::Interrupted => (STATUS_CANCELLED, "Subagent cancelled".to_owned()),
    }
}

/// Where this process spills oversized child output.
pub(super) fn output_dir() -> PathBuf {
    ox_core::config::ox_home().join(SUBAGENT_OUTPUT_DIR)
}

/// The parent-facing view of a child's report: byte-identical when it fits
/// `budget`, otherwise head and tail around a marker naming the spilled report.
#[must_use]
pub(super) fn child_view<'text>(
    full: &'text str,
    child_id: &str,
    output_dir: &Path,
    budget: ResultBudget,
) -> Cow<'text, str> {
    text::bound_head_tail(full, budget.cap, budget.head, |kept| {
        truncated_marker(full, kept, child_id, output_dir)
    })
}

/// The directory holding every spilled report delivered for `child_id`.
#[must_use]
pub fn spill_dir(child_id: &str) -> PathBuf {
    output_dir().join(child_id)
}

/// Remove all spilled reports for a deleted child session.
pub fn purge_spill(child_id: &str) -> io::Result<()> {
    match fs::remove_dir_all(spill_dir(child_id)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn truncated_marker(
    full: &str,
    kept: text::HeadTail<'_>,
    child_id: &str,
    output_dir: &Path,
) -> String {
    let kept_bytes = if kept.tail.is_empty() {
        format!("showing the first {} bytes", kept.head.len())
    } else {
        format!(
            "showing the first {} and last {} bytes",
            kept.head.len(),
            kept.tail.len()
        )
    };
    let full_text = match publish_spill(full, child_id, output_dir) {
        Ok(path) => format!("Full text: {} (open it with the read tool)", path.display()),
        Err(error) => format!("Writing the full text failed: {error}"),
    };
    format!(
        "[subagent result truncated: {} bytes total; {kept_bytes}. {full_text}. \
         Child session {child_id}: continue that conversation with \
         subagent {{sessionID: \"{child_id}\"}}]",
        full.len()
    )
}

/// Publish one immutable report via a sibling temporary file and atomic rename.
pub(super) fn publish_spill(full: &str, child_id: &str, output_dir: &Path) -> io::Result<PathBuf> {
    create_private_dir(output_dir)?;
    let child_dir = output_dir.join(child_id);
    create_private_dir(&child_dir)?;
    let delivery_id = ox_schema::id::id("notice");
    let path = child_dir.join(format!("{delivery_id}.md"));
    let temporary = child_dir.join(format!(".{delivery_id}.tmp"));
    let result = write_private_file(&temporary, full)
        .and_then(|()| fs::rename(&temporary, &path))
        .map(|()| path);
    if result.is_err()
        && let Err(remove_error) = fs::remove_file(&temporary)
        && remove_error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(path = %temporary.display(), error = %remove_error, "unable to clean temporary subagent spill file");
    }
    result
}

fn create_private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn write_private_file(path: &Path, full: &str) -> io::Result<()> {
    use std::io::Write;

    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(full.as_bytes())
}

/// Whether a notification is delivered live or replayed after a restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NoticeDelivery {
    Live(u64),
    Backfilled,
}

pub(super) struct NoticeSpec<'a> {
    pub(super) child_id: &'a str,
    pub(super) agent: Option<&'a str>,
    pub(super) description: &'a str,
    pub(super) state: &'a str,
    pub(super) text: &'a str,
    pub(super) outstanding: Option<String>,
    pub(super) backfilled: bool,
}

/// Build the synthetic `<subagent>` inbox item delivered to the parent session.
pub(super) fn completion_item(spec: NoticeSpec<'_>) -> Item {
    let body = child_view(spec.text, spec.child_id, &output_dir(), INJECT_BUDGET);
    let mut wrapper = envelope(spec.child_id, spec.state, Some(spec.description), &body);
    if let Some(outstanding) = spec.outstanding {
        wrapper.push('\n');
        wrapper.push_str(&outstanding);
    }
    let mut metadata: Vec<(&'static str, Value)> = vec![
        ("source", json!("subagent")),
        ("childID", json!(spec.child_id)),
        ("state", json!(spec.state)),
    ];
    if let Some(agent) = spec.agent {
        metadata.push(("agent", json!(agent)));
    }
    if spec.backfilled {
        metadata.push(("backfilled", json!(true)));
    }
    if spec.state == STATUS_COMPLETED
        && spec.agent.is_some_and(crate::agent::is_review_agent)
        && let Some(report) = ReviewReport::parse(spec.text)
    {
        report.write_metadata(&mut metadata);
    }
    let record_map: Record = metadata
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect();
    Item::Synthetic {
        payload: SyntheticPayload {
            text: wrapper,
            description: Some(spec.description.to_owned()),
            metadata: Some(record_map),
        },
        delivery: Delivery::Steer,
    }
}

/// Wrap child output in the `<subagent>` envelope the parent model reads.
pub(super) fn envelope(
    child_id: &str,
    state: &str,
    description: Option<&str>,
    body: &str,
) -> String {
    let body = escape_text(body);
    match description {
        Some(description) => {
            let description = escape_attr(description);
            format!(
                "<subagent sessionID=\"{child_id}\" state=\"{state}\" description=\"{description}\">\n{body}\n</subagent>"
            )
        }
        None => {
            format!("<subagent sessionID=\"{child_id}\" state=\"{state}\">\n{body}\n</subagent>")
        }
    }
}

fn escape_text(raw: &str) -> Cow<'_, str> {
    escape(raw, |c| matches!(c, '&' | '<' | '>'))
}

fn escape_attr(raw: &str) -> Cow<'_, str> {
    escape(raw, |c| matches!(c, '&' | '<' | '>' | '"'))
}

fn escape(raw: &str, needs_escape: fn(char) -> bool) -> Cow<'_, str> {
    let Some(first) = raw.find(needs_escape) else {
        return Cow::Borrowed(raw);
    };
    let mut out = String::with_capacity(raw.len() + 16);
    out.push_str(&raw[..first]);
    let rest = raw[first..].chars();
    for c in rest {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if needs_escape('"') => out.push_str("&quot;"),
            other => out.push(other),
        }
    }
    Cow::Owned(out)
}
