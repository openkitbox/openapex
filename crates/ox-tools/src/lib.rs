//! The server-side built-in toolset (task 7): eight tools ported from
//! upstream `packages/core/src/tool/plugin/` — `read`, `write`, `edit`,
//! `patch`, `shell`, `glob`, `grep`, `webfetch`.
//!
//! Each module ports the upstream tool's exact name, model-facing
//! description, parameter JSON schema, execution semantics (error strings,
//! truncation limits, output format) so the model behaves the same as with
//! the Bun implementation.
//!
//! Scope notes (MVP, aligned with the plan):
//! - Tools themselves carry no permission logic. The engine gates every
//!   call before `execute` from the `[permissions]` config section
//!   (`allow` / `ask` / `deny` per tool, `ask_if` argument patterns); an
//!   `ask` is a question form on the user's root session. The default
//!   policy is allow-all.
//! - File diffs are computed upstream for permission prompts and UI
//!   metadata (`FileDiff`); ox has no such channel yet, so they are not
//!   produced. The model-facing content strings are identical.
//! - Media files (images/PDF) that upstream ingests as model attachments
//!   are rejected with the binary-file error; multimodal reads land with
//!   the runner's attachment support.
//! - `webfetch`'s HTML→markdown converter is a compact port; upstream's
//!   is ~650 lines of htmlparser2 handling. Text extraction and all
//!   guards (content-type, size, timeout) are exact.

pub mod agent;
pub mod automation;
pub mod capability_search;
pub mod contract;
pub mod diff;
pub mod edit;
pub mod execute;
pub mod file_state;
pub mod form;
pub mod glob;
pub mod grep;
pub mod jobs;
pub mod live_tool_metadata;
pub mod patch;
pub mod question;
pub mod read;
pub mod rtk;
pub mod shell;
pub mod skill;
pub mod skills;
pub mod subagent;
pub mod todowrite;
pub mod webfetch;
pub mod write;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};

pub use crate::contract::Attachment;
use crate::contract::{Tool, ToolOutput, ToolRegistry};
use ox_db::Db;

/// The eight built-in tools, registered under their upstream names.
impl ToolRegistry {
    /// A registry containing every built-in tool.
    #[must_use]
    pub fn with_builtins() -> Self {
        let mut registry = Self::new();
        registry.register_all([
            Arc::new(edit::EditTool) as Arc<dyn Tool>,
            Arc::new(execute::ExecuteTool),
            Arc::new(glob::GlobTool),
            Arc::new(grep::GrepTool),
            Arc::new(patch::PatchTool),
            Arc::new(question::QuestionTool),
            Arc::new(skill::SkillTool),
            Arc::new(capability_search::CapabilitySearchTool),
            Arc::new(read::ReadTool),
            Arc::new(shell::ShellTool::with_sessions(Arc::clone(
                &registry.shells,
            ))),
            Arc::new(webfetch::WebFetchTool::new()),
            Arc::new(write::WriteTool),
        ]);
        registry
    }
}

/// The automation tools, registered at app-wiring time: their host port owns a
/// database handle that `with_builtins` does not have.
impl ToolRegistry {
    pub fn register_automations(&mut self, service: Arc<dyn automation::AutomationService>) {
        automation::register(self, service);
    }
}

/// The `todowrite` tool, registered ON TOP of `with_builtins` at app-wiring time.
impl ToolRegistry {
    /// Register the session todowrite tool. Separate from
    /// [`ToolRegistry::with_builtins`] because it holds a [`Db`] handle (the
    /// reminder budget reset and the reminder's transcript scan), which only
    /// exists once the database is open. Always advertised: upstream gates it
    /// behind `experimental.todo`, a config surface ox does not have.
    pub fn register_todowrite(&mut self, db: Db) {
        self.register_all(vec![
            Arc::new(crate::todowrite::TodoWriteTool::new(db)) as Arc<dyn Tool>
        ]);
    }
}

/// The `subagent` tool, registered at app-wiring time (it drives child
/// sessions through the runner, which does not exist at `with_builtins`).
impl ToolRegistry {
    /// Register `subagent` over a fresh handle whose slot pool admits
    /// `max_active` concurrent children server-wide. The runner attaches itself to
    /// the handle in `Runner::new`, completing the cycle tool → runner → tool
    /// without either side owning the other's construction.
    pub fn register_subagent(
        &mut self,
        db: ox_db::Db,
        bus: ox_core::event_bus::EventBus,
        depth_limit: usize,
        max_active: usize,
    ) {
        let handle = std::sync::Arc::new(subagent::SubagentHandle::new(
            db,
            bus,
            max_active,
            std::sync::Arc::clone(&self.jobs),
        ));
        // The runner looks the handle up here when it is built and attaches
        // itself; until then the tool reports the missing-runner condition.
        self.subagent_handle = Some(handle.clone());
        self.register_all(vec![
            Arc::new(subagent::SubagentTool::new(handle, depth_limit)) as Arc<dyn Tool>,
        ]);
    }
}

/// Background `shell` completion, wired at app-wiring time for the same reason
/// as `subagent`: the notice needs the database and the runner.
impl ToolRegistry {
    /// Replace the built-in `shell` tool with one that reports background
    /// completions into the session that started them. The runner attaches
    /// itself as the waker in `Runner::new`; until then a completion is dropped
    /// with a warning. A registry that never calls this keeps a `shell` tool
    /// whose background requests fail closed.
    pub fn register_shell_completion(&mut self, db: ox_db::Db, bus: ox_core::event_bus::EventBus) {
        self.jobs.attach_db(db.clone());
        let completion = Arc::new(shell::completion::ShellCompletion::new(
            db,
            bus,
            Arc::clone(&self.jobs),
        ));
        self.remove("shell");
        self.register_all(vec![Arc::new(
            shell::ShellTool::with_sessions(Arc::clone(&self.shells))
                .with_completion(completion.sink())
                .with_jobs(Arc::clone(&self.jobs)),
        ) as Arc<dyn Tool>]);
        self.shell_completion = Some(completion);
    }
}

// ---------------------------------------------------------------------------
// Shared model-facing error/output helpers
// ---------------------------------------------------------------------------

/// A successful output whose model content is a plain string.
pub fn ok_text(text: impl Into<String>) -> ToolOutput {
    ToolOutput {
        content: Value::String(text.into()),
        error: None,
        metadata: None,
        attachments: None,
    }
}

/// A failed output with the upstream `ToolFailure` message.
pub fn fail(message: impl Into<String>) -> ToolOutput {
    ToolOutput {
        content: Value::Null,
        error: Some(message.into()),
        metadata: None,
        attachments: None,
    }
}

/// Upstream `runtime.ts` `formatInputIssues`: the model-facing error for
/// arguments that fail input validation.
#[must_use]
pub fn invalid_arguments(tool: &str, issues: &[(&str, String)], input: &Value) -> ToolOutput {
    let shown: Vec<String> = issues
        .iter()
        .take(5)
        .map(|(path, message)| format!("- {path}: {message}"))
        .collect();
    let mut details = shown.join("\n");
    if issues.len() > 5 {
        let more = issues.len() - 5;
        details.push_str(&format!(
            "\n- ...and {more} more {}",
            if more == 1 { "issue" } else { "issues" }
        ));
    }
    fail(format!(
        "Invalid arguments for tool \"{tool}\":\n{details}\n\nArguments provided:\n{}\n\nUpdate the arguments and call the tool again.",
        ox_context::redact::scrub_text(
            &serde_json::to_string_pretty(input).unwrap_or_else(|_| "{}".to_owned())
        )
    ))
}

// ---------------------------------------------------------------------------
// Input field extraction (missing/wrong-typed fields become the upstream
// invalid-arguments failure)
// ---------------------------------------------------------------------------

/// A required string field.
pub fn required_str<'a>(tool: &str, input: &'a Value, key: &str) -> Result<&'a str, ToolOutput> {
    let object = input
        .as_object()
        .ok_or_else(|| invalid_arguments(tool, &[(key, "Expected an object".to_owned())], input))?;
    match object.get(key) {
        Some(Value::String(text)) => Ok(text),
        Some(other) => Err(invalid_arguments(
            tool,
            &[(key, format!("Expected string, got {other}"))],
            input,
        )),
        None => Err(invalid_arguments(
            tool,
            &[(key, "Missing required field".to_owned())],
            input,
        )),
    }
}

/// An optional string field.
pub fn optional_str<'a>(
    tool: &str,
    input: &'a Value,
    key: &str,
) -> Result<Option<&'a str>, ToolOutput> {
    let Some(object) = input.as_object() else {
        return Ok(None);
    };
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(other) => Err(invalid_arguments(
            tool,
            &[(key, format!("Expected string, got {other}"))],
            input,
        )),
    }
}

/// An optional boolean field.
pub fn optional_bool(tool: &str, input: &Value, key: &str) -> Result<Option<bool>, ToolOutput> {
    let Some(object) = input.as_object() else {
        return Ok(None);
    };
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(other) => Err(invalid_arguments(
            tool,
            &[(key, format!("Expected boolean, got {other}"))],
            input,
        )),
    }
}

/// An optional non-negative integer field (`NonNegativeInt`).
pub fn optional_nonneg_int(
    tool: &str,
    input: &Value,
    key: &str,
) -> Result<Option<u64>, ToolOutput> {
    let Some(object) = input.as_object() else {
        return Ok(None);
    };
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(value)) => match value.as_u64() {
            Some(value) => Ok(Some(value)),
            None => Err(invalid_arguments(
                tool,
                &[(key, "Expected a non-negative integer".to_owned())],
                input,
            )),
        },
        Some(other) => Err(invalid_arguments(
            tool,
            &[(key, format!("Expected integer, got {other}"))],
            input,
        )),
    }
}

/// An optional positive integer field (`PositiveInt`); `0` fails.
pub fn optional_positive_int(
    tool: &str,
    input: &Value,
    key: &str,
) -> Result<Option<u64>, ToolOutput> {
    let value = optional_nonneg_int(tool, input, key)?;
    match value {
        Some(0) => Err(invalid_arguments(
            tool,
            &[(key, "Expected an integer greater than 0".to_owned())],
            input,
        )),
        other => Ok(other),
    }
}

/// An optional JSON number (absent or `null` → `None`); anything else is an
/// invalid-arguments error.
pub fn optional_number(tool: &str, input: &Value, key: &str) -> Result<Option<f64>, ToolOutput> {
    match input.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(value)) => Ok(value.as_f64()),
        Some(other) => Err(invalid_arguments(
            tool,
            &[(key, format!("Expected a number, got {other}"))],
            input,
        )),
    }
}

// ---------------------------------------------------------------------------
// Path helpers
// ---------------------------------------------------------------------------

/// Resolve a tool path argument: a leading `~` expands to the user's home
/// (batch G redacts injected paths that way, so the model can act on them),
/// absolute paths pass through, relative ones join the session directory
/// (upstream `FileAccess.resolvePath`). `~user` is not expanded. `.` and
/// empty components are normalized away so result paths render cleanly.
#[must_use]
pub fn resolve_path(directory: &Path, path: &str) -> PathBuf {
    let candidate = match ox_core::home_paths::expand_tilde(path, &ox_core::config::user_home()) {
        Some(expanded) => expanded,
        None => Path::new(path).to_path_buf(),
    };
    let joined = if candidate.is_absolute() {
        candidate
    } else {
        directory.join(candidate)
    };
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            std::path::Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    if normalized.as_os_str().is_empty() {
        normalized.push(".");
    }
    normalized
}

/// Upstream `FileAccess` `resource`: the slash-form path relative to the
/// session directory when inside it, the absolute slash path otherwise.
#[must_use]
pub fn resource_of(directory: &Path, absolute: &Path) -> String {
    match absolute.strip_prefix(directory) {
        Ok(relative) => {
            let slashed = to_slash(relative);
            if slashed.is_empty() {
                ".".to_owned()
            } else {
                slashed
            }
        }
        Err(_) => to_slash(absolute),
    }
}

/// Forward-slash form of a path (upstream `slash`).
#[must_use]
pub fn to_slash(path: &Path) -> String {
    let parts: Vec<String> = path
        .components()
        .filter_map(|component| match component {
            std::path::Component::RootDir | std::path::Component::CurDir => None,
            std::path::Component::Prefix(prefix) => {
                Some(prefix.as_os_str().to_string_lossy().to_string())
            }
            other => Some(other.as_os_str().to_string_lossy().to_string()),
        })
        .collect();
    let prefix = if path.is_absolute() { "/" } else { "" };
    format!("{prefix}{}", parts.join("/"))
}

/// Upstream `normalizeForMatch` (edit.ts / patch.ts): 1:1 character
/// replacements so match positions are preserved. Compares typographic
/// quotes, dashes, and whitespace variants as their ASCII counterparts.
#[must_use]
pub fn normalize_typographic(value: &[char]) -> Vec<char> {
    value
        .iter()
        .map(|&c| match c {
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
            '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
            | '\u{2212}' => '-',
            '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
            other => other,
        })
        .collect()
}

/// A JSON-Schema fragment helper: `{"type": ..., "description": ...}`.
#[must_use]
pub fn param(kind: &str, description: &str) -> Value {
    json!({ "type": kind, "description": description })
}

/// A JSON-Schema integer fragment with a minimum.
#[must_use]
pub fn int_param(minimum: u64, description: &str) -> Value {
    json!({ "type": "integer", "minimum": minimum, "description": description })
}

/// An object parameter schema: `{"type":"object","properties":{…},
/// "required":[…],"additionalProperties":false}` — the shape upstream's
/// Effect Struct schemas produce (excess properties are an error there).
#[must_use]
pub fn object_param(properties: Vec<(&str, Value)>, required: &[&str]) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("type".to_owned(), json!("object"));
    object.insert(
        "properties".to_owned(),
        Value::Object(
            properties
                .into_iter()
                .map(|(name, schema)| (name.to_owned(), schema))
                .collect(),
        ),
    );
    if !required.is_empty() {
        object.insert("required".to_owned(), json!(required));
    }
    object.insert("additionalProperties".to_owned(), json!(false));
    Value::Object(object)
}
