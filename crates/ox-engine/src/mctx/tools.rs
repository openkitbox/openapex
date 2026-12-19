//! Registration of the `ctx_*` tools into the existing tool registry.
//!
//! The two tools here are the model-facing shells over
//! [`crate::mctx::tagger`]; the tag/drop semantics live there. They are
//! registered via [`ox_tools::ToolRegistry::register_mctx`], which the
//! app wiring calls only when `magic_context.enabled` — a default-off
//! config must keep the advertised toolset byte-identical.
//!
//! Session scoping needs no dispatch change: [`ToolContext`] already
//! carries `session_id`; the tools hold their [`Db`] handle from
//! construction (they are built where the DB exists, see `register_mctx`).
//!
//! The argument shapes mirror the reference `magic-context` tools:
//! `ctx_reduce` takes a single `drop` range string, `ctx_expand` a single
//! `tag` (number, copied handle, or attachment reference from an
//! `[attachment ref=...]` placeholder). See [`parse_range_string`] for the
//! exact range grammar and normalization rules.

use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Value, json};

use crate::runner::{Attachment, Tool, ToolContext, ToolOutput};
use ox_db::{Db, optional};
use ox_schema::wire::ToolDef;
use ox_tools::{object_param, ok_text};

use super::attachment_ref::{self, AttachmentRef};
use super::tagger::{DropState, QueueOutcome, Recovered, queue_drop_outcome, recover};

/// The maximum number of tag numbers one range — or the whole drop list —
/// may expand to. The reference uses 1000; ox allows larger batches because
/// a single cleanup pass legitimately covers more than 1000 transcript tags.
const MAX_RANGE_ELEMENTS: u64 = 5000;

/// The reason recorded on every drop row. `ctx_reduce` no longer takes a
/// model-supplied reason (the reference drops it from the interface too);
/// the queue's `reason` column keeps a fixed marker for diagnostics.
const DROP_REASON: &str = "ctx_reduce";

/// `ctx_reduce`'s missing/empty-`drop` message, verbatim from the
/// reference.
const DROP_REQUIRED: &str = "Error: 'drop' must be provided.";

// ---------------------------------------------------------------------------
// Range-string parsing (port of the reference `parseRangeString`)
// ---------------------------------------------------------------------------

/// The `§N§` handle-normalization patterns, compiled once. All three are
/// constant and valid (asserted by a unit test); matching the reference,
/// `[0-9]` is used instead of `\d` so only ASCII digits normalize.
/// Returned as a clone so each call's lazy-DFA caches drop with it
/// (see `historian_validate.rs`'s regex section).
fn handle_patterns() -> Vec<Regex> {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS
        .get_or_init(|| {
            // provider_error.rs convention: an invalid pattern degrades to a
            // no-op instead of panicking. Order is load-bearing (dropped
            // handles first, prose handles, then bare §N§ sections).
            [
                r"\[dropped\s+§([0-9]+)§\]",
                r"tag\s+([0-9]+)",
                r"§([0-9]+)§?",
            ]
            .iter()
            .filter_map(|pattern| Regex::new(pattern).ok())
            .collect()
        })
        .clone()
}

/// Normalize the tag handles a model copies verbatim out of the transcript
/// (`§302§-§380§`, `tag 12`, `[dropped §302§]`) down to their bare numbers,
/// in the same order and with the same patterns as the reference.
fn normalize_tag_handles(input: &str) -> String {
    let mut text = input.to_owned();
    for pattern in handle_patterns() {
        text = pattern.replace_all(&text, "$1").into_owned();
    }
    text
}

/// One range endpoint: ASCII digits only, nothing parsed from the empty
/// string. Values beyond `u64` are rejected (tags are `u64`); the reference
/// would only reject them once a range/total cap applied.
fn parse_range_integer(raw: &str) -> Result<u64, String> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("Invalid integer: \"{raw}\""));
    }
    raw.parse::<u64>()
        .map_err(|_| format!("Invalid integer: \"{raw}\""))
}

/// Parse a range string into a sorted, deduplicated list of tag numbers.
///
/// Supported syntax: a single number (`"5"`), a range (`"3-5"`), a
/// comma-separated list (`"1,2,9"`), or a mix (`"1-5,8,12-15"`). Copied
/// transcript handles are normalized first — `§302§-§380§`, `tag 12` and
/// `[dropped §302§]` all parse as their bare numbers.
///
/// Errors on an empty string, non-numeric input, a reversed range, a range
/// over [`MAX_RANGE_ELEMENTS`], or a total list over that same cap.
fn parse_range_string(input: &str) -> Result<Vec<u64>, String> {
    let normalized = normalize_tag_handles(input);
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return Err("Range string must not be empty".to_owned());
    }

    let mut numbers = BTreeSet::new();
    for segment in trimmed.split(',') {
        let part = segment.trim();
        match part.split_once('-') {
            Some((start_str, end_str)) => {
                let start = parse_range_integer(start_str.trim())?;
                let end = parse_range_integer(end_str.trim())?;
                if start > end {
                    return Err(format!(
                        "Invalid range \"{part}\": start ({start}) must be <= end ({end})"
                    ));
                }
                let range_size = u128::from(end - start) + 1;
                if range_size > u128::from(MAX_RANGE_ELEMENTS) {
                    return Err(format!(
                        "Range \"{part}\" exceeds maximum size of {MAX_RANGE_ELEMENTS} elements \
                         (got {range_size})"
                    ));
                }
                numbers.extend(start..=end);
            }
            None => {
                numbers.insert(parse_range_integer(part)?);
            }
        }
    }

    if numbers.len() > MAX_RANGE_ELEMENTS as usize {
        return Err(format!(
            "Total range size exceeds maximum of {MAX_RANGE_ELEMENTS} elements (got {})",
            numbers.len()
        ));
    }

    Ok(numbers.into_iter().collect())
}

/// The `drop` argument as a tag list. The reference advertises a string
/// only; for tolerance we also accept the older array-of-integers shape a
/// model may still send, reducing it to the same deduplicated, sorted list.
fn parse_drop_argument(value: &Value) -> Result<Vec<u64>, String> {
    match value {
        Value::String(text) => parse_range_string(text),
        Value::Array(items) => {
            let mut numbers = BTreeSet::new();
            for item in items {
                match item.as_u64() {
                    Some(tag) => {
                        numbers.insert(tag);
                    }
                    None => {
                        return Err(format!("Expected a non-negative integer, got {item}"));
                    }
                }
            }
            Ok(numbers.into_iter().collect())
        }
        other => Err(format!("Expected a range string, got {other}")),
    }
}

/// Model-facing `§N§` form for a list of tags.
fn tag_list(tags: &[u64]) -> String {
    tags.iter()
        .map(|tag| format!("§{tag}§"))
        .collect::<Vec<_>>()
        .join(", ")
}

// ---------------------------------------------------------------------------
// ctx_reduce
// ---------------------------------------------------------------------------

/// Mark conversation items as no longer needed. Marks are QUEUED — content
/// leaves the live array only when a later pass rebuilds the cached prefix,
/// a `[dropped §N§]` placeholder remains, and `ctx_expand` still recovers
/// the original.
pub struct CtxReduceTool {
    db: Db,
}

impl CtxReduceTool {
    /// The tool over `db` (tag/drop tables).
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self { db }
    }
}

impl Tool for CtxReduceTool {
    fn name(&self) -> &str {
        "ctx_reduce"
    }

    fn guidance(&self) -> Option<&'static str> {
        Some(super::CTX_GUIDANCE)
    }

    fn definition(&self) -> ToolDef {
        ToolDef::function(
            "ctx_reduce",
            "Stamp conversation items (their §N§ tags are shown beside them) that you no \
             longer need on your desk. Marks are queued, not immediate: the content leaves \
             the context at the next prefix rebuild and a `[dropped §N§]` placeholder \
             remains. Nothing is lost — ctx_expand(tag) can always recover the original. \
             Pass the tags to drop as a range string: \"3-5\", \"1,2,9\", \"1-5,8,12-15\". \
             Stamp: file reads, search results and tool outputs the work ahead no longer \
             needs; build/test output after you acted on it; repeated or redundant dumps; \
             status output that only confirmed what you expected. Keep: user messages, \
             your own conversation text, unresolved errors, raw evidence you have not \
             extracted yet, outputs whose exact wording may still matter. Stamps on ctx_reduce results are refused — those are cleaned up automatically. Never \
             blanket-stamp a range like \"1-50\" — many small targeted stamps beat one \
             sweep.",
            object_param(
                vec![(
                    "drop",
                    json!({
                        "type": "string",
                        "description": "Tag IDs to drop: \"3-5\", \"1,2,9\", \"1-5,8,12-15\".",
                    }),
                )],
                &[],
            ),
        )
    }

    fn execute(
        &self,
        ctx: ToolContext,
        input: Value,
    ) -> Pin<Box<dyn Future<Output = ToolOutput> + Send + '_>> {
        Box::pin(async move { run_reduce(&self.db, &ctx, &input).await })
    }
}

async fn run_reduce(db: &Db, ctx: &ToolContext, input: &Value) -> ToolOutput {
    // The reference returns the provided-error as the tool's content, not a
    // tool failure; `drop: ""` is falsy there too.
    let drop = match input.get("drop") {
        Some(value) if !value.is_null() && value.as_str() != Some("") => value,
        _ => return ok_text(DROP_REQUIRED),
    };
    let tags = match parse_drop_argument(drop) {
        Ok(tags) => tags,
        Err(message) => return ok_text(format!("Error: Invalid range syntax. {message}")),
    };
    let mut queued = Vec::new();
    let mut applied = Vec::new();
    let mut unknown = Vec::new();
    let mut refused = Vec::new();
    let mut failed = Vec::new();
    for tag in tags {
        let outcome = match queue_drop_outcome(db, &ctx.session_id, tag, DROP_REASON).await {
            Ok(outcome) => outcome,
            // Per-tag failure: report it, keep processing the other tags.
            Err(error) => {
                failed.push((tag, error.to_string()));
                continue;
            }
        };
        match outcome {
            QueueOutcome::Queued => queued.push(tag),
            QueueOutcome::AlreadyApplied => applied.push(tag),
            QueueOutcome::UnknownTag => unknown.push(tag),
            QueueOutcome::SelfStamp => refused.push(tag),
        }
    }
    let mut lines = Vec::new();
    if !queued.is_empty() {
        lines.push(format!(
            "Queued for drop: {} ({} — content leaves the context at the next prefix \
             rebuild; ctx_expand recovers it).",
            tag_list(&queued),
            plural(queued.len(), "item"),
        ));
    }
    if !applied.is_empty() {
        lines.push(format!("Already dropped (no-op): {}.", tag_list(&applied)));
    }
    if !unknown.is_empty() {
        lines.push(format!("Unknown tag: {}.", tag_list(&unknown)));
    }
    if !refused.is_empty() {
        lines.push(match refused.len() {
            1 => "1 was a ctx_reduce call; leave those alone, they are cleaned up automatically."
                .to_owned(),
            n => format!(
                "{n} were ctx_reduce calls; leave those alone, they are cleaned up automatically."
            ),
        });
    }
    for (tag, error) in failed {
        lines.push(format!("§{tag}§ failed: {error}"));
    }
    ok_text(lines.join("\n"))
}

/// `"{n} {noun}"` with a pluralized noun.
fn plural(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("{n} {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

// ---------------------------------------------------------------------------
// ctx_expand
// ---------------------------------------------------------------------------

/// Recover the original content behind §N§ tags from the raw history store.
pub struct CtxExpandTool {
    db: Db,
}

impl CtxExpandTool {
    /// The tool over `db` (tag/drop tables).
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self { db }
    }
}

impl Tool for CtxExpandTool {
    fn name(&self) -> &str {
        "ctx_expand"
    }

    fn guidance(&self) -> Option<&'static str> {
        Some(super::CTX_GUIDANCE)
    }

    fn definition(&self) -> ToolDef {
        ToolDef::function(
            "ctx_expand",
            "Recover the original content behind a §N§ tag or a `[dropped §N§]` placeholder \
             from history. Pass the tag number or a copied handle (e.g. \"§12§\", \"tag 12\", \
             \"[dropped §12§]\"). To restore an attachment referenced by an \
             `[attachment ref=...]` placeholder, pass that ref (e.g. \
             \"ref=msg_1#files[0]\" or the bare ref \"msg_1#tool:call_1/1\"). Returns that one \
             item whole — a text, a tool call with its full input and output, or the restored \
             attachment. Items already dropped via ctx_reduce are reported as [dropped] but \
             their content is still recovered.",
            object_param(
                vec![(
                    "tag",
                    json!({
                        "type": ["integer", "string"],
                        "description": "Tag number from a §N§ tag or a [dropped §N§] placeholder, not a message ordinal. Or an attachment ref from an [attachment ref=...] placeholder: \"ref=<ref>\" or the bare <ref>. Returns that one item in full, or the restored attachment. Use alone.",
                    }),
                )],
                &[],
            ),
        )
    }

    fn execute(
        &self,
        ctx: ToolContext,
        input: Value,
    ) -> Pin<Box<dyn Future<Output = ToolOutput> + Send + '_>> {
        Box::pin(async move { run_expand(&self.db, &ctx, &input).await })
    }
}

/// What the `tag` argument resolves to: a transcript tag or an attachment
/// reference inside the raw `session_message` store.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ExpandTarget {
    /// A `§N§` tag number.
    Tag(u64),
    /// One attachment slot in one stored message row.
    Attachment(AttachmentRef),
}

/// Resolve the `tag` argument: an integer is itself; a string is either an
/// attachment reference (`ref=<ref>` or a bare `<ref>` containing `#`) or a
/// copied tag handle that must resolve to exactly one tag. Every failure is
/// the model-facing `Error: …` text (content, not a tool failure, mirroring
/// the reference returning a string).
fn parse_expand_tag(input: &Value) -> Result<ExpandTarget, String> {
    let Some(value) = input.get("tag") else {
        return Err("Error: 'tag' must be provided.".to_owned());
    };
    match value {
        Value::Null => Err("Error: 'tag' must be provided.".to_owned()),
        Value::Number(number) => number
            .as_u64()
            .map(ExpandTarget::Tag)
            .ok_or_else(|| "Error: 'tag' must be a non-negative integer.".to_owned()),
        Value::String(text) => {
            if text.trim().is_empty() {
                return Err("Error: 'tag' must be provided.".to_owned());
            }
            let trimmed = text.trim();
            if let Some(raw) = trimmed.strip_prefix("ref=") {
                return parse_attachment_ref(raw.trim());
            }
            if trimmed.contains('#') {
                return parse_attachment_ref(trimmed);
            }
            let tags = parse_range_string(text)
                .map_err(|message| format!("Error: Invalid tag. {message}"))?;
            match tags.as_slice() {
                [tag] => Ok(ExpandTarget::Tag(*tag)),
                other => Err(format!(
                    "Error: 'tag' must resolve to exactly one tag (got {}).",
                    other.len()
                )),
            }
        }
        other => Err(format!(
            "Error: 'tag' must be a tag number or a copied handle, got {other}."
        )),
    }
}

fn parse_attachment_ref(raw: &str) -> Result<ExpandTarget, String> {
    raw.parse::<AttachmentRef>()
        .map(ExpandTarget::Attachment)
        .map_err(|error| format!("Error: Invalid attachment reference \"{raw}\": {error}."))
}

async fn run_expand(db: &Db, ctx: &ToolContext, input: &Value) -> ToolOutput {
    let target = match parse_expand_tag(input) {
        Ok(target) => target,
        Err(message) => return ok_text(message),
    };
    match target {
        ExpandTarget::Tag(tag) => ok_text(expand_tag(db, &ctx.session_id, tag).await),
        ExpandTarget::Attachment(ref_) => expand_attachment(db, &ctx.session_id, &ref_).await,
    }
}

async fn expand_tag(db: &Db, session_id: &str, tag: u64) -> String {
    match recover(db, session_id, tag).await {
        Ok(None) => format!("§{tag}§ unknown tag for this session."),
        Ok(Some(Recovered::Missing)) => {
            format!("§{tag}§ raw content no longer recoverable (message removed or reshaped).")
        }
        Ok(Some(Recovered::Found { content, dropped })) => {
            let state = match dropped {
                Some(DropState::Applied) => "dropped",
                Some(DropState::Queued) => "drop queued",
                Some(DropState::Unknown) => "unknown drop state",
                None => "live",
            };
            // Tag-mode recovery is WHOLE: no truncation (the reference's
            // 15000-token budget governs its ordinal-range mode, which ox
            // does not implement). The char count is informational only.
            let total = content.chars().count();
            format!("§{tag}§ [{state}] ({total} chars)\n{content}")
        }
        Err(error) => format!("§{tag}§ error: {error}"),
    }
}

async fn load_message_data(
    db: &Db,
    session_id: &str,
    message_id: &str,
) -> anyhow::Result<Option<String>> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare(
            "SELECT data FROM session_message
             WHERE id = ?1 AND session_id = ?2",
        )
        .await?;
    let Some(row) = optional(&mut stmt, (message_id, session_id)).await? else {
        return Ok(None);
    };
    Ok(Some(row.get(0)?))
}

async fn expand_attachment(db: &Db, session_id: &str, ref_: &AttachmentRef) -> ToolOutput {
    let data = match load_message_data(db, session_id, &ref_.message_id).await {
        Ok(Some(data)) => data,
        Ok(None) => {
            return ok_text(format!(
                "Error: attachment {ref_} unknown for this session."
            ));
        }
        Err(error) => {
            return ok_text(format!(
                "Error: attachment {ref_} could not be recovered: {error}"
            ));
        }
    };
    let value: Value = match serde_json::from_str(&data) {
        Ok(value) => value,
        Err(error) => {
            return ok_text(format!(
                "Error: attachment {ref_} has unreadable row data: {error}"
            ));
        }
    };
    let Some(recovered) = attachment_ref::recover_attachment(&value, ref_) else {
        return ok_text(format!(
            "Error: attachment {ref_} unknown or not a recoverable file for this session."
        ));
    };
    let label = recovered.name.as_deref().unwrap_or("attachment");
    let section = format!("Restored attachment {ref_} {label} ({}).", recovered.mime);
    ok_text(section).with_attachments(vec![Attachment {
        uri: recovered.uri,
        mime: recovered.mime,
        name: recovered.name,
    }])
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::runner::ToolRegistry;

    fn test_context(session_id: &str) -> ToolContext {
        ToolContext {
            session_id: session_id.to_owned(),
            directory: PathBuf::from("/test"),
            assistant_message_id: "assistant".to_owned(),
            call_id: "call".to_owned(),
            cancellation: CancellationToken::new(),
            registry: Arc::new(ToolRegistry::new()),
        }
    }

    fn content_text(output: &ToolOutput) -> &str {
        output
            .content
            .as_str()
            .expect("tool output content must be text")
    }

    fn user_ref() -> AttachmentRef {
        "msg_user#files[0]".parse().expect("fixture ref must parse")
    }

    #[test]
    fn expand_target_distinguishes_attachment_refs_from_tags() {
        assert_eq!(
            parse_expand_tag(&json!({"tag": 12})),
            Ok(ExpandTarget::Tag(12)),
            "numeric input must stay a tag"
        );
        assert_eq!(
            parse_expand_tag(&json!({"tag": "§12§"})),
            Ok(ExpandTarget::Tag(12)),
            "copied tag handles must stay tags"
        );
        assert_eq!(
            parse_expand_tag(&json!({"tag": "tag 12"})),
            Ok(ExpandTarget::Tag(12)),
            "prose tag handles must stay tags"
        );
        assert_eq!(
            parse_expand_tag(&json!({"tag": "ref=msg_user#files[0]"})),
            Ok(ExpandTarget::Attachment(user_ref())),
            "ref= must parse as an attachment reference"
        );
        assert_eq!(
            parse_expand_tag(&json!({"tag": "msg_tool#tool:call_1/1"})),
            Ok(ExpandTarget::Attachment(
                "msg_tool#tool:call_1/1"
                    .parse()
                    .expect("fixture ref must parse")
            )),
            "bare ref with a slot must parse as an attachment reference"
        );
        for malformed in ["ref=", "ref=msg#files[x]", "msg#files[x]"] {
            let error = parse_expand_tag(&json!({"tag": malformed}))
                .expect_err("malformed reference must be rejected");
            assert!(
                error.starts_with("Error:"),
                "malformed reference {malformed:?} must use the Error: style, got {error}"
            );
        }
    }

    async fn insert_message(db: &Db, session_id: &str, id: &str, kind: &str, seq: i64, data: &str) {
        let conn = db.acquire().await.expect("acquire connection");
        conn.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data)
             VALUES (?1, ?2, ?3, ?4, 1, 1, ?5)",
            (id, session_id, kind, seq, data),
        )
        .await
        .expect("insert message");
    }

    async fn fixture_db() -> Db {
        let db = Db::open_in_memory().await.expect("in-memory database");
        let conn = db.acquire().await.expect("acquire connection");
        for session in ["s", "other"] {
            conn.execute(
                "INSERT INTO session_v2 (id, project_id, slug, directory, version, time_created, time_updated)
                 VALUES (?1, 'p', ?1, '/test', '1', 1, 1)",
                [session],
            )
            .await
            .expect("insert session");
        }
        drop(conn);

        insert_message(
            &db,
            "s",
            "msg_user",
            "user",
            1,
            &json!({
                "text": "see photo",
                "time": {"created": 1},
                "files": [{
                    "data": "QUJDREVGRw==",
                    "mime": "image/png",
                    "source": {"type": "inline"},
                    "name": "shot.png"
                }]
            })
            .to_string(),
        )
        .await;
        insert_message(
            &db,
            "s",
            "msg_tool",
            "assistant",
            2,
            &json!({
                "time": {"created": 2},
                "content": [{
                    "type": "tool",
                    "id": "call_1",
                    "name": "read",
                    "time": {"created": 2},
                    "state": {
                        "status": "completed",
                        "input": {"path": "a/b.jpg"},
                        "content": [
                            {"type": "text", "text": "read image"},
                            {
                                "type": "file",
                                "uri": "data:image/jpeg;base64,WFla",
                                "mime": "image/jpeg",
                                "name": "a/b.jpg"
                            }
                        ]
                    }
                }]
            })
            .to_string(),
        )
        .await;
        insert_message(
            &db,
            "other",
            "msg_other",
            "user",
            1,
            &json!({
                "text": "other session",
                "time": {"created": 1},
                "files": [{
                    "data": "WldY",
                    "mime": "image/png",
                    "source": {"type": "inline"},
                    "name": "other.png"
                }]
            })
            .to_string(),
        )
        .await;
        insert_message(&db, "s", "msg_badjson", "user", 3, "{not json").await;
        db
    }

    #[tokio::test]
    async fn expand_restores_user_and_tool_attachments_from_reference() {
        let db = fixture_db().await;
        let ctx = test_context("s");

        let user = run_expand(&db, &ctx, &json!({"tag": "ref=msg_user#files[0]"})).await;
        assert!(
            user.error.is_none(),
            "restoring a user attachment must not fail"
        );
        assert!(
            content_text(&user).starts_with("Restored attachment msg_user#files[0]"),
            "success text must name the restored ref, got {}",
            content_text(&user)
        );
        assert_eq!(
            user.attachments,
            Some(vec![Attachment {
                uri: "data:image/png;base64,QUJDREVGRw==".to_owned(),
                mime: "image/png".to_owned(),
                name: Some("shot.png".to_owned()),
            }]),
            "user attachment must carry the rebuilt data URI, mime and name"
        );

        let tool = run_expand(&db, &ctx, &json!({"tag": "msg_tool#tool:call_1/1"})).await;
        assert!(
            tool.error.is_none(),
            "restoring a tool attachment must not fail"
        );
        assert_eq!(
            tool.attachments,
            Some(vec![Attachment {
                uri: "data:image/jpeg;base64,WFla".to_owned(),
                mime: "image/jpeg".to_owned(),
                name: Some("a/b.jpg".to_owned()),
            }]),
            "tool attachment must keep its stored uri, mime and name"
        );
    }

    #[tokio::test]
    async fn expand_rejects_unknown_malformed_cross_session_and_non_file_refs() {
        let db = fixture_db().await;
        let ctx = test_context("s");

        for (raw, why) in [
            ("msg_missing#files[0]", "unknown message row"),
            ("msg_badjson#files[0]", "malformed row JSON"),
            ("msg_other#files[0]", "row belongs to another session"),
            ("msg_tool#tool:call_1/0", "slot is text, not a file"),
            ("ref=msg_user#files[x]", "malformed reference syntax"),
        ] {
            let output = run_expand(&db, &ctx, &json!({"tag": raw})).await;
            assert!(
                output.attachments.is_none(),
                "{why}: failed recovery must not return attachments"
            );
            assert!(
                content_text(&output).starts_with("Error:"),
                "{why}: failure must use the Error: text style, got {}",
                content_text(&output)
            );
        }

        let unknown_tag = run_expand(&db, &ctx, &json!({"tag": 99})).await;
        assert_eq!(
            content_text(&unknown_tag),
            "§99§ unknown tag for this session.",
            "original tag recovery text must stay unchanged"
        );
        assert!(
            unknown_tag.attachments.is_none(),
            "tag recovery must not return attachments"
        );
    }
}
