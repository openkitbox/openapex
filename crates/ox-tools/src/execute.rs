//! `execute`: the model-visible Code Mode tool.
//!
//! A call submits one plain JavaScript program. The program runs in a fresh
//! `ox-codemode` QuickJS world, calls other registered tools through the static
//! `tools` object, and returns an upstream-shaped `{output, toolCalls, files}`
//! result. Nested calls go through the host installed on the registry, so they
//! inherit the session's permission gate and cancellation; this module only
//! converts their lifecycle events into wire rows and progress metadata.

use std::collections::BTreeSet;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::anyhow;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use ox_codemode::{
    CallEvent, CallStatus, CodeOutput, Completion, Limits, ToolInvoker, execute_scoped,
};
use ox_schema::wire::ToolDef;

use crate::contract::{ExecuteHost, NestedCallContext, Tool, ToolContext, ToolOutput};
use crate::{fail, invalid_arguments, object_param, param};

/// Upstream publishes at most one replacement row per 100 ms; the terminal
/// tool result carries the complete rows and is never throttled.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

/// Tools withheld from Code Mode scripts: `execute` (no recursion), host/agent
/// controls that own their own lifecycle (`shell`, `subagent`, automations),
/// `question` (a form a script cannot settle), and `todowrite` (the TUI reads
/// completed top-level calls). The prompt catalog and runtime authorization
/// both consult this one list.
const CODEMODE_DENIED_TOOLS: [&str; 5] = ["execute", "shell", "subagent", "question", "todowrite"];

const INTERRUPTED: &str = "Tool execution interrupted";

/// Whether `name` must not be callable from a Code Mode script.
#[must_use]
pub fn is_codemode_denied(name: &str) -> bool {
    CODEMODE_DENIED_TOOLS.contains(&name) || name.starts_with("automation_")
}

/// Mirrors upstream `packages/core/src/codemode/tool.ts` default-mode
/// description, with ox's documented sandbox deviations spelled out.
const DESCRIPTION: &str = concat!(
    "Run JavaScript in a confined Code Mode runtime to script tool calls and HTTP requests and compose their results.\n",
    "Write plain JavaScript and send it exactly as written: no code fence, and no JSON or other wrapper around it.\n",
    "Each call is a fresh program; nothing carries over from earlier calls.\n",
    "Top-level `await` and async functions are supported. Tool calls return a Promise: await each call whose completion matters and run independent calls concurrently with `Promise.allSettled`.\n",
    "Always return an explicit result, e.g. `return { state: ... }`; omitting `return` does not make the final expression the result.\n",
    "`fetch` is unavailable in ox; use the catalog's `webfetch` tool for HTTP requests. Imports, direct filesystem access, and timers are unavailable: there is no `setTimeout` or sleep. All other external access goes through `tools`.\n",
    "Inside `execute`, the only callable tools are those explicitly listed in the Code Mode catalog instructions. Ignore tools shown outside the Code Mode catalog. They are not available in the Code Mode runtime.\n",
    "Calling a tool outside the Code Mode catalog is rejected before execution; call it directly instead.\n",
    "Call tools through `tools` using only exact paths and signatures from the catalog: `tools.name(...)` or `tools[\"name\"](...)`. Keep those paths static; do not infer, normalize, or build tool names dynamically. Pending calls are interrupted when execution ends.",
);

pub struct ExecuteTool;

impl Tool for ExecuteTool {
    fn name(&self) -> &str {
        "execute"
    }

    fn definition(&self) -> ToolDef {
        ToolDef::function(
            "execute",
            DESCRIPTION,
            object_param(
                vec![(
                    "code",
                    param("string", "Plain JavaScript program to run in Code Mode."),
                )],
                &["code"],
            ),
        )
    }

    fn execute(
        &self,
        ctx: ToolContext,
        input: Value,
    ) -> Pin<Box<dyn Future<Output = ToolOutput> + Send + '_>> {
        Box::pin(async move {
            let code = match parse_code(&input) {
                Ok(code) => code.to_owned(),
                Err(output) => return output,
            };
            if ctx.cancellation.is_cancelled() {
                return fail("Tool execution interrupted");
            }
            let Some(host) = ctx.registry.execute_host() else {
                return fail(
                    "execute is unavailable: no nested tool host is installed for this session",
                );
            };
            // The session's live toolset is the authority; derive paths once at
            // this call boundary and never keep a second cached tool list.
            let allowed: BTreeSet<String> = ctx
                .registry
                .definitions()
                .into_iter()
                .map(|definition| definition.function.name)
                .filter(|name| !is_codemode_denied(name))
                .collect();
            let handle = tokio::runtime::Handle::current();
            let ids = CallIds {
                session_id: ctx.session_id.clone(),
                assistant_message_id: ctx.assistant_message_id.clone(),
                parent_call_id: ctx.call_id.clone(),
            };
            let directory = ctx.directory.clone();
            let cancellation = ctx.cancellation.clone();

            let task = tokio::task::spawn_blocking(move || {
                let progress = Arc::new(Progress::new(PROGRESS_INTERVAL));
                let invoker = Arc::new(HostInvoker {
                    host: Arc::clone(&host),
                    handle,
                    ids,
                    directory,
                    cancellation,
                    progress: Arc::clone(&progress),
                    last_error: Arc::new(Mutex::new(None)),
                });
                let limits = Limits::default();
                let bridge: Arc<dyn ToolInvoker> = invoker.clone();
                let outcome = execute_scoped(&code, &allowed, "{}", bridge, &limits);
                // Terminal metadata comes from the runtime's own final records
                // on success; a failed run has no `CodeOutput`, so use the
                // invoker's last observed rows (including its error status).
                let rows = match &outcome {
                    Ok(output) => output
                        .calls
                        .iter()
                        .map(|call| wire_row(&call.path, call.status, call.input.as_deref()))
                        .collect(),
                    Err(_) => progress.rows(),
                };
                let (output_text, failed) = match outcome {
                    Ok(output) => (format_output(&output), false),
                    Err(error) => {
                        // QuickJS reports a thrown bridge error generically;
                        // keep the host's own reason for the model.
                        let text = match invoker.last_error() {
                            Some(reason) if !error.to_string().contains(&reason) => {
                                format!("{error}: {reason}")
                            }
                            _ => error.to_string(),
                        };
                        (text, true)
                    }
                };
                let output_text = bounded(output_text, limits.output_bytes);
                let mut content = Map::new();
                content.insert("output".to_owned(), Value::String(output_text));
                content.insert("toolCalls".to_owned(), json!(rows));
                content.insert("files".to_owned(), json!([]));
                let mut metadata = Map::new();
                metadata.insert("toolCalls".to_owned(), json!(rows));
                metadata.insert("files".to_owned(), json!([]));
                if failed {
                    content.insert("error".to_owned(), json!(true));
                    metadata.insert("error".to_owned(), json!(true));
                }
                ToolOutput {
                    content: Value::Object(content),
                    // Upstream settles the tool call successfully and flags a
                    // failed script inside content/metadata; the client renders
                    // the cross from that flag.
                    error: None,
                    metadata: Some(Value::Object(metadata)),
                    attachments: None,
                }
            });
            match task.await {
                Ok(output) => output,
                Err(error) => fail(format!("execute task failed: {error}")),
            }
        })
    }
}

/// The `code` field is required, but a bare JSON string is also accepted:
/// upstream's `freeform` input sends the program as one text field, and models
/// ported from it sometimes send that text as the whole argument.
fn parse_code(input: &Value) -> Result<&str, ToolOutput> {
    match input {
        Value::String(code) => Ok(code),
        Value::Object(object) => match object.get("code") {
            Some(Value::String(code)) => Ok(code),
            Some(other) => Err(invalid_arguments(
                "execute",
                &[("code", format!("Expected string, got {other}"))],
                input,
            )),
            None => Err(invalid_arguments(
                "execute",
                &[("code", "Missing required field".to_owned())],
                input,
            )),
        },
        _ => Err(invalid_arguments(
            "execute",
            &[("code", "Expected an object or a code string".to_owned())],
            input,
        )),
    }
}

/// Session identity for progress and nested calls. The nested tool gets its
/// own call ID from the host; progress always addresses the parent `execute`
/// call so the client can attach rows to the running tool part.
#[derive(Clone)]
struct CallIds {
    session_id: String,
    assistant_message_id: String,
    parent_call_id: String,
}

/// Bridge from the QuickJS blocking task to the async host.
struct HostInvoker {
    host: Arc<dyn ExecuteHost>,
    handle: tokio::runtime::Handle,
    ids: CallIds,
    directory: PathBuf,
    cancellation: CancellationToken,
    progress: Arc<Progress>,
    last_error: Arc<Mutex<Option<String>>>,
}

impl ToolInvoker for HostInvoker {
    fn invoke(&self, _path: &str, _args: &str) -> anyhow::Result<String> {
        Err(anyhow!(
            "execute nested calls must be started asynchronously"
        ))
    }

    fn start(&self, path: &str, args: &str, done: Completion) -> anyhow::Result<()> {
        // Own everything the task needs: the VM thread must not lend a borrow
        // to a task that outlives the call that submitted it.
        let path = path.to_owned();
        let args = args.to_owned();
        let host = Arc::clone(&self.host);
        let ids = self.ids.clone();
        let directory = self.directory.clone();
        let cancellation = self.cancellation.clone();
        let mut guard = CompletionGuard {
            done: Some(done),
            last_error: Arc::clone(&self.last_error),
        };
        self.handle.spawn(async move {
            if cancellation.is_cancelled() {
                guard.settle(Err(INTERRUPTED.to_owned()));
                return;
            }
            let nested = NestedCallContext {
                session_id: &ids.session_id,
                directory: &directory,
                assistant_message_id: &ids.assistant_message_id,
                parent_call_id: &ids.parent_call_id,
                cancellation: cancellation.clone(),
            };
            let result = tokio::select! {
                result = host.run_nested(nested, &path, &args) => result,
                () = cancellation.cancelled() => Err(INTERRUPTED.to_owned()),
            };
            guard.settle(result);
        });
        Ok(())
    }

    fn on_call(&self, event: CallEvent<'_>) {
        self.progress.observe(self.host.as_ref(), &self.ids, event);
    }
}

impl HostInvoker {
    fn last_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

/// Guarantees one reply even if the spawned task is dropped before it settles
/// (runtime shutdown or abort). The runtime's own completion gate drops a
/// duplicate, so a late reply cannot add a second lifecycle row.
struct CompletionGuard {
    done: Option<Completion>,
    last_error: Arc<Mutex<Option<String>>>,
}

impl CompletionGuard {
    fn settle(&mut self, result: Result<String, String>) {
        let Some(done) = self.done.take() else {
            return;
        };
        // The JS wrapper JSON-parses the bridge result. The host returns
        // model-facing text, so quote it instead of letting a plain word fail
        // the script at the wrapper boundary.
        let result = match result {
            Ok(text) => serde_json::to_string(&text).map_err(|error| error.to_string()),
            Err(reason) => Err(reason),
        };
        if let Err(reason) = &result {
            *self.last_error.lock().unwrap_or_else(|p| p.into_inner()) = Some(reason.clone());
        }
        done(result);
    }
}

impl Drop for CompletionGuard {
    fn drop(&mut self) {
        self.settle(Err("nested call did not settle".to_owned()));
    }
}

#[derive(Default)]
struct ProgressState {
    rows: Vec<Value>,
    published_at: Option<Instant>,
}

/// Call rows and the publish clock live together so a row can never be
/// observed without the throttle seeing the same state.
struct Progress {
    interval: Duration,
    state: Mutex<ProgressState>,
}

impl Progress {
    fn new(interval: Duration) -> Self {
        Self {
            interval,
            state: Mutex::new(ProgressState::default()),
        }
    }

    fn observe(&self, host: &dyn ExecuteHost, ids: &CallIds, event: CallEvent<'_>) {
        let status = event.status;
        let row = wire_row(event.path, status, event.input);
        let rows = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            match status {
                CallStatus::Running => state.rows.push(row),
                CallStatus::Completed | CallStatus::Error => {
                    let tool = row["tool"].as_str().unwrap_or_default();
                    let running = state.rows.iter().rposition(|existing| {
                        existing["status"] == "running" && existing["tool"] == tool
                    });
                    match running {
                        Some(index) => state.rows[index] = row,
                        None => state.rows.push(row),
                    }
                }
            }
            let now = Instant::now();
            let due = state
                .published_at
                .is_none_or(|at| now.duration_since(at) >= self.interval);
            if due {
                state.published_at = Some(now);
                Some(state.rows.clone())
            } else {
                None
            }
        };
        if let Some(rows) = rows {
            let metadata = json!({ "toolCalls": rows });
            host.publish_progress(
                &ids.session_id,
                &ids.assistant_message_id,
                &ids.parent_call_id,
                metadata,
            );
        }
    }

    fn rows(&self) -> Vec<Value> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .rows
            .clone()
    }
}

fn wire_row(path: &str, status: CallStatus, input: Option<&str>) -> Value {
    let status = match status {
        CallStatus::Running => "running",
        CallStatus::Completed => "completed",
        CallStatus::Error => "error",
    };
    let mut row = Map::new();
    row.insert("tool".to_owned(), Value::String(path.to_owned()));
    row.insert("status".to_owned(), Value::String(status.to_owned()));
    // An unparsable argument string is not worth failing a nested call over:
    // the client simply gets a row without `input`.
    if let Some(value) = input.and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        && let Some(shown) = display_input(value)
    {
        row.insert("input".to_owned(), shown);
    }
    Value::Object(row)
}

/// Upstream `displayInput`: objects are shown as-is (an empty object says
/// nothing), primitives are wrapped under `input`, null is omitted.
fn display_input(input: Value) -> Option<Value> {
    match input {
        Value::Null => None,
        Value::Object(ref object) if object.is_empty() => None,
        Value::Object(_) => Some(input),
        other => Some(json!({ "input": other })),
    }
}

/// Upstream `formatResult`: the script result first, then captured console
/// logs. Both stay inside the runtime's output budget.
fn format_output(output: &CodeOutput) -> String {
    let result = output.result.as_ref().map(|value| match value {
        Value::String(text) => text.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    });
    let logs = (!output.logs.is_empty()).then(|| format!("Logs:\n{}", output.logs));
    [result, logs]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n\n")
}

const TRUNCATION_MARKER: &str = "[truncated]";

fn bounded(text: String, limit: usize) -> String {
    if text.len() <= limit {
        return text;
    }
    if limit <= TRUNCATION_MARKER.len() {
        return TRUNCATION_MARKER.chars().take(limit).collect();
    }
    let mut cut = limit - TRUNCATION_MARKER.len();
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}{TRUNCATION_MARKER}", &text[..cut])
}
