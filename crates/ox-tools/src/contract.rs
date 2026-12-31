//! The tool contract: [`Tool`], its execution context and output, and the
//! name-keyed [`ToolRegistry`]. They live in `ox-tools` (not the engine) so a
//! tool and the engine that calls it compile against one definition without
//! depending on each other.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use anyhow::{Result, bail};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use ox_schema::wire::ToolDef;

/// Completion owner shared by a domain's task registration sites. The unique
/// supervisor holds handles; tasks only retain this registration endpoint.
#[derive(Clone, Default)]
pub struct TaskOwner {
    state: Arc<std::sync::Mutex<TaskState>>,
}

type TaskCompletion = tokio::sync::watch::Receiver<Option<Result<(), Arc<str>>>>;

#[derive(Default)]
struct TaskState {
    sealed: bool,
    sender: Option<tokio::sync::mpsc::UnboundedSender<tokio::task::JoinHandle<()>>>,
    result: Option<TaskCompletion>,
}

impl TaskOwner {
    /// Register and start atomically with respect to sealing.
    pub fn spawn(&self, future: impl Future<Output = ()> + Send + 'static) -> Result<()> {
        self.spawn_with_handle(future).map(|_| ())
    }

    pub fn spawn_with_handle(
        &self,
        future: impl Future<Output = ()> + Send + 'static,
    ) -> Result<tokio::task::AbortHandle> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.sealed {
            bail!("task registration is closed");
        }
        if state.sender.is_none() {
            let (sender, mut receiver) =
                tokio::sync::mpsc::unbounded_channel::<tokio::task::JoinHandle<()>>();
            let (done, result) = tokio::sync::watch::channel(None);
            // This supervisor never owns the registration endpoint or the domain.
            tokio::spawn(async move {
                let mut pending = tokio::task::JoinSet::new();
                let mut error: Option<Arc<str>> = None;
                loop {
                    tokio::select! {
                        handle = receiver.recv() => match handle {
                            Some(handle) => { pending.spawn(handle); }
                            None => break,
                        },
                        result = pending.join_next(), if !pending.is_empty() => {
                            record_task_result(result, &mut error);
                        }
                    }
                }
                while let Some(result) = pending.join_next().await {
                    record_task_result(Some(result), &mut error);
                }
                done.send_replace(Some(error.map_or(Ok(()), Err)));
            });
            state.sender = Some(sender);
            state.result = Some(result);
        }
        let sender = state.sender.as_ref().expect("supervisor initialized above");
        let handle = tokio::spawn(future);
        let abort = handle.abort_handle();
        sender.send(handle).map_err(|error| {
            error.0.abort();
            anyhow::anyhow!("task supervisor stopped")
        })?;
        Ok(abort)
    }

    /// Seal only after every producer has ended. Waiting is cancellation safe:
    /// callers observe a watch value, never take ownership of task handles.
    pub async fn seal_and_join(&self) -> Result<()> {
        let result = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.sealed = true;
            state.sender.take();
            state.result.clone()
        };
        let Some(mut result) = result else {
            return Ok(());
        };
        loop {
            if let Some(done) = result.borrow_and_update().as_ref() {
                return done.clone().map_err(|error| anyhow::anyhow!("{error}"));
            }
            result
                .changed()
                .await
                .map_err(|_| anyhow::anyhow!("task supervisor lost its completion result"))?;
        }
    }
}

fn record_task_result(
    result: Option<Result<Result<(), tokio::task::JoinError>, tokio::task::JoinError>>,
    first_error: &mut Option<Arc<str>>,
) {
    let error = match result {
        Some(Ok(Ok(()))) | None => return,
        Some(Ok(Err(error))) if error.is_cancelled() => return,
        Some(Ok(Err(error)) | Err(error)) => error,
    };
    tracing::error!(%error, "owned task failed");
    if first_error.is_none() {
        *first_error = Some(Arc::from(error.to_string()));
    }
}

/// Execution admission has closed; durable pending work remains pending.
#[derive(Debug, Clone, Copy)]
pub struct Closing;

impl std::fmt::Display for Closing {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("execution admission is closed")
    }
}

impl std::error::Error for Closing {}

/// A short transaction admission, not a session execution-state mirror.
pub struct ExecutionAdmission {
    gate: AdmissionGate,
}

#[derive(Clone, Default)]
pub struct AdmissionGate {
    state: Arc<std::sync::Mutex<AdmissionState>>,
    changed: Arc<tokio::sync::Notify>,
}

#[derive(Default)]
struct AdmissionState {
    closed: bool,
    admitted: usize,
}

impl AdmissionGate {
    pub fn try_admit(&self) -> Result<ExecutionAdmission, Closing> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.closed {
            return Err(Closing);
        }
        state.admitted += 1;
        Ok(ExecutionAdmission { gate: self.clone() })
    }

    /// Run a synchronous registration under the same gate as close.
    pub fn register<Output>(&self, register: impl FnOnce() -> Output) -> Result<Output, Closing> {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.closed {
            drop(state);
            return Err(Closing);
        }
        Ok(register())
    }

    pub fn close(&self) {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).closed = true;
        self.changed.notify_waiters();
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).closed
    }

    pub async fn wait(&self) {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .admitted
                == 0
            {
                return;
            }
            notified.await;
        }
    }
}

impl Drop for ExecutionAdmission {
    fn drop(&mut self) {
        self.gate
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .admitted -= 1;
        self.gate.changed.notify_waiters();
    }
}

/// Look a registered `subagent` tool's runner slot up; `None` until
/// [`crate::register_subagent`] ran (see [`crate::subagent::SubagentHandle`]).
pub type SubagentSlot = Option<std::sync::Arc<crate::subagent::SubagentHandle>>;

/// The session facts a scripted `execute` call passes to its host for one
/// nested tool call. The host owns permission decisions, so tools never see
/// the engine or its gate directly.
pub struct NestedCallContext<'a> {
    pub session_id: &'a str,
    pub directory: &'a Path,
    pub assistant_message_id: &'a str,
    pub parent_call_id: &'a str,
    pub cancellation: CancellationToken,
}

/// The narrow seam between a scriptable tool and the host that runs its
/// nested calls. Implemented in `ox-engine` (authorize + execute) and composed
/// in `ox-server` (progress); `ox-tools` depends on neither.
pub trait ExecuteHost: Send + Sync {
    /// Authorize and run one nested tool, returning its model-facing text or
    /// the failure reason. The parent call's cancellation is in `ctx`.
    fn run_nested<'a>(
        &'a self,
        ctx: NestedCallContext<'a>,
        path: &'a str,
        input: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>>;

    /// Publish one throttled `{toolCalls: [...]}` progress update for the
    /// running parent tool part. No-op until the server composes it.
    fn publish_progress(
        &self,
        session_id: &str,
        assistant_message_id: &str,
        call_id: &str,
        metadata: serde_json::Value,
    );
}

/// One shared cell for the optional host: derived registries clone the cell,
/// not its current value, so installing the host after derivation still
/// reaches every toolset with a single authority.
#[derive(Clone, Default)]
struct ExecuteHostSlot(Arc<std::sync::RwLock<Option<Arc<dyn ExecuteHost>>>>);

impl ExecuteHostSlot {
    fn get(&self) -> Option<Arc<dyn ExecuteHost>> {
        self.0
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn set(&self, host: Arc<dyn ExecuteHost>) {
        *self
            .0
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(host);
    }
}

// ---------------------------------------------------------------------------
// Tools (registry filled by task 7; exercised by tests)
// ---------------------------------------------------------------------------

/// Execution-scoped context handed to [`Tool::execute`].
#[derive(Clone)]
pub struct ToolContext {
    /// Owning session.
    pub session_id: String,
    /// Canonical project directory the server runs in.
    pub directory: PathBuf,
    /// The assistant message that holds the tool call; a tool that reports
    /// `session.tool.progress` addresses its part with it and `call_id`.
    pub assistant_message_id: String,
    /// The assistant tool-call id this execution answers.
    pub call_id: String,
    /// Fires when the turn is interrupted; long tools should poll it.
    pub cancellation: CancellationToken,
    /// The registry the call runs in — the session's live toolset (a
    /// `subagent` child's excludes what the child drops). Only cross-tool
    /// seams read it: `capability_search` indexes the catalog from here, so
    /// MCP and CBM tools are covered exactly as advertised. Most tools never
    /// touch it.
    pub registry: std::sync::Arc<ToolRegistry>,
}

/// One attachment a tool result carries to the model (upstream
/// `Content.File`): a `data:` URI plus the MIME type the client renders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub uri: String,
    pub mime: String,
    pub name: Option<String>,
}

/// A tool's terminal output.
#[derive(Debug)]
pub struct ToolOutput {
    /// Content for the model (JSON text or structured value).
    pub content: Value,
    /// `Some` marks the execution as failed with this message.
    pub error: Option<String>,
    /// Client-facing detail the model never reads: the `metadata` field of the
    /// `session.tool.success` / `session.tool.failed` events, which the
    /// projector stores on the tool part. Upstream uses it for diffs, match
    /// counts and shell status; ox fills it where it has something to say and
    /// leaves it `None` otherwise.
    pub metadata: Option<Value>,
    /// Model-visible attachments (images, PDFs) emitted alongside the text.
    /// Upstream hands these to the provider as `file` content parts.
    pub attachments: Option<Vec<Attachment>>,
}

impl ToolOutput {
    /// A successful output carrying client-facing `metadata`.
    #[must_use]
    pub fn with_metadata(mut self, metadata: Value) -> Self {
        self.metadata = Some(metadata);
        self
    }

    /// A successful output carrying model-visible attachments.
    #[must_use]
    pub fn with_attachments(mut self, attachments: Vec<Attachment>) -> Self {
        self.attachments = Some(attachments);
        self
    }
}

/// A model-invocable unit of work. Task 7 registers real implementations;
/// the runner only needs the name/definition seam plus one async entry.
pub trait Tool: Send + Sync {
    /// Whether this tool owns a future durable wake for the session.
    fn owes_wakeup(&self, _session: &str) -> bool {
        false
    }
    /// Registry key; must equal `definition().function.name`.
    fn name(&self) -> &str;
    /// The OpenAI `tools` array entry advertised to the model.
    fn definition(&self) -> ToolDef;
    /// One line of cross-tool policy appended to the static system layer while
    /// this tool is registered (upstream pi's tool-contributed `guideline`).
    /// Distilled from this tool's own `definition` description — the single
    /// source of truth — and kept to one short sentence: prompt budget, not
    /// documentation. `None` (the default) contributes nothing.
    fn guidance(&self) -> Option<&'static str> {
        None
    }
    /// Run the tool with the parsed `arguments` object.
    /// Cancellation is cooperative: callers must await this future through
    /// cleanup and settlement, not drop or abort it. Once a file tool enters
    /// its commit section it finishes the mutation and stamps before returning.
    fn execute(
        &self,
        ctx: ToolContext,
        input: Value,
    ) -> Pin<Box<dyn Future<Output = ToolOutput> + Send + '_>>;
}

/// The boxed future [`Tool::execute`] returns.
pub type ToolFuture<'a> = Pin<Box<dyn Future<Output = ToolOutput> + Send + 'a>>;

/// Run a synchronous tool body on tokio's blocking pool.
///
/// The file tools (`read`, `write`, `edit`, `patch`, `glob`, `grep`) are plain
/// filesystem work: a `grep` walks the whole tree, a `read` can pull in a
/// large file. Executed inline in the tool task they would hold an async
/// worker thread for that long, stalling every other actor sharing it;
/// here they occupy a blocking thread instead and the executor stays
/// responsive. A body that panics fails the call with the panic message
/// rather than taking the step down with it.
pub fn blocking<F>(ctx: ToolContext, input: Value, run: F) -> ToolFuture<'static>
where
    F: FnOnce(&ToolContext, &Value) -> ToolOutput + Send + 'static,
{
    Box::pin(async move {
        match tokio::task::spawn_blocking(move || {
            if ctx.cancellation.is_cancelled() {
                return crate::fail("Tool execution interrupted");
            }
            run(&ctx, &input)
        })
        .await
        {
            Ok(output) => output,
            Err(error) => ToolOutput {
                content: Value::Null,
                error: Some(format!("tool execution aborted: {error}")),
                metadata: None,
                attachments: None,
            },
        }
    })
}

/// Name-keyed tool registry. Definitions iterate in name order so the wire
/// `tools` array is stable across steps (keeps the provider's cached prefix).
#[derive(Default)]
pub struct ToolRegistry {
    tools: std::collections::BTreeMap<String, Arc<dyn Tool>>,
    /// The advertised definitions, built on first use and invalidated by every
    /// registration change. Definitions are pure functions of the registered
    /// tools, and a request is assembled on every model step, so rebuilding
    /// them per step only re-copies identical schemas.
    definitions_cache: std::sync::OnceLock<Arc<Vec<ToolDef>>>,
    /// The serialized size of the cached array, measured once with it.
    definitions_bytes_cache: std::sync::OnceLock<usize>,
    /// The handle the registered `subagent` tool shares with the runner, so
    /// the runner can attach itself the moment it exists.
    pub subagent_handle: SubagentSlot,
    /// The completion sink the registered `shell` tool reports through, so the
    /// runner can attach its waker the moment it exists.
    pub shell_completion: Option<std::sync::Arc<crate::shell::completion::ShellCompletion>>,
    /// Composition-scoped process domain, shared by tools and HTTP handlers.
    pub shells: Arc<crate::shell::sessions::ShellSessions>,
    /// Shared blocking-job registry; the server's `session.background`
    /// endpoint reaches the foreground tools' registrations through here.
    pub jobs: Arc<crate::jobs::Jobs>,
    /// Per-session file stamps: `read` records what it served, and the writing
    /// tools (`edit`, `write`, `patch`) refuse a file that changed since. One
    /// store per process, keyed by session, so a derived registry
    /// ([`ToolRegistry::without`] / [`ToolRegistry::only`]) shares it.
    pub files: Arc<crate::file_state::FileStates>,
    /// Ephemeral metadata for tool calls currently executing in this process.
    pub live_tool_metadata: Arc<crate::live_tool_metadata::LiveToolMetadata>,
    /// Optional host for nested `execute` calls, shared with every derived
    /// registry through the slot below.
    execute_host: ExecuteHostSlot,
    /// Runtime scope authorities keyed by session and shared by derived registries.
    scope_gates: Arc<std::sync::Mutex<std::collections::HashMap<String, crate::scope::ScopeGate>>>,
}

impl ToolRegistry {
    /// The host currently installed for scripted nested calls, if any.
    /// Callers without one must fail closed rather than create their own.
    #[must_use]
    pub fn execute_host(&self) -> Option<Arc<dyn ExecuteHost>> {
        self.execute_host.get()
    }

    /// Install (or replace) the one host every derived registry shares.
    pub fn set_execute_host(&self, host: Arc<dyn ExecuteHost>) {
        self.execute_host.set(host);
    }

    /// Current scope status for `session_id` without inserting an entry.
    #[must_use]
    pub fn scope_status_for(&self, session_id: &str) -> crate::scope::ScopeStatus {
        let gate = self
            .scope_gates
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .cloned();
        gate.map_or(crate::scope::ScopeStatus::Open, |gate| gate.status())
    }

    /// Authorize a workspace write for `session_id`, checking the session and
    /// every ancestor in `jobs` without allocating new scope gate entries.
    pub fn authorize_scope(&self, session_id: &str) -> Result<(), crate::scope::ScopeError> {
        for gate in self.scope_gates_for_chain(session_id) {
            gate.authorize()?;
        }
        Ok(())
    }

    /// Advance the write generation on existing scope gates for `session_id`
    /// and its ancestors without allocating new entries.
    pub fn record_scope_write(&self, session_id: &str) {
        for gate in self.scope_gates_for_chain(session_id) {
            gate.record_write();
        }
    }

    fn scope_gates_for_chain(&self, session_id: &str) -> Vec<crate::scope::ScopeGate> {
        {
            let map = self
                .scope_gates
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if map.is_empty() {
                return Vec::new();
            }
        }
        let ancestors = self.jobs.ancestors(session_id);
        let map = self
            .scope_gates
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::iter::once(session_id)
            .chain(ancestors.iter().map(String::as_str))
            .filter_map(|id| map.get(id).cloned())
            .collect()
    }

    /// Record that `session_id` started or resumed a review child session.
    pub fn record_review_started(&self, session_id: &str, child_id: &str) {
        self.ensure_scope_gate(session_id)
            .record_review_started(child_id);
    }

    /// Apply a completed review outcome to `session_id`'s scope gate.
    pub fn apply_review_outcome(
        &self,
        session_id: &str,
        child_id: &str,
        report: Option<&crate::review::ReviewReport>,
    ) {
        self.ensure_scope_gate(session_id)
            .apply_review(child_id, report);
    }

    /// Reopen `session_id`'s scope gate for a new user turn, if an entry exists.
    pub fn reset_scope_gate(&self, session_id: &str) {
        let gate = self
            .scope_gates
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .cloned();
        if let Some(gate) = gate {
            gate.reset_for_user_turn();
        }
    }

    /// Drop any scope gate state tracked for `session_id`.
    pub fn forget_scope_gate(&self, session_id: &str) {
        self.scope_gates
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(session_id);
    }

    fn ensure_scope_gate(&self, session_id: &str) -> crate::scope::ScopeGate {
        let mut gates = self
            .scope_gates
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        gates.entry(session_id.to_owned()).or_default().clone()
    }

    /// Read live owners before the caller reads durable pending completions.
    pub fn owes_wakeup(&self, session: &str) -> bool {
        self.subagent_handle
            .as_ref()
            .is_some_and(|handle| handle.owes_wakeup(session))
            || self.tools.values().any(|tool| tool.owes_wakeup(session))
    }

    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a tool; duplicate names fail without replacing the existing
    /// registration.
    pub fn register(&mut self, tool: Arc<dyn Tool>) -> Result<()> {
        let name = tool.name();
        if self.tools.contains_key(name) {
            bail!("tool `{name}` is already registered");
        }
        let name = name.to_owned();
        self.definitions_cache = std::sync::OnceLock::new();
        self.definitions_bytes_cache = std::sync::OnceLock::new();
        self.tools.insert(name, tool);
        Ok(())
    }

    /// Look a tool up by name.
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    /// Drop a tool by name (`true` when it was there). Exists so tests can
    /// pin a toolset after `build_state_with` attaches the wiring-dependent
    /// ones (`subagent`).
    pub fn remove(&mut self, name: &str) -> bool {
        self.definitions_cache = std::sync::OnceLock::new();
        self.definitions_bytes_cache = std::sync::OnceLock::new();
        self.tools.remove(name).is_some()
    }

    /// A copy of this registry without the named tools, sharing the remaining
    /// tool `Arc`s. Spawn-time only (a child session drops tools it cannot
    /// use); the map is rebuilt once per actor, never on a hot path.
    pub fn without(&self, names: &[&str]) -> Self {
        let tools = self
            .tools
            .iter()
            .filter(|(name, _)| !names.contains(&name.as_str()))
            .map(|(name, tool)| (name.clone(), Arc::clone(tool)))
            .collect();
        Self {
            tools,
            definitions_cache: std::sync::OnceLock::new(),
            definitions_bytes_cache: std::sync::OnceLock::new(),
            subagent_handle: self.subagent_handle.clone(),
            shell_completion: self.shell_completion.clone(),
            shells: Arc::clone(&self.shells),
            jobs: Arc::clone(&self.jobs),
            files: Arc::clone(&self.files),
            live_tool_metadata: Arc::clone(&self.live_tool_metadata),
            execute_host: self.execute_host.clone(),
            scope_gates: Arc::clone(&self.scope_gates),
        }
    }

    /// A copy of this registry holding only the named tools (names that are
    /// not registered are skipped), sharing their `Arc`s. The counterpart of
    /// [`ToolRegistry::without`] for allow-lists; built once per services
    /// generation, never on a hot path.
    pub fn only(&self, names: &[&str]) -> Self {
        let tools = self
            .tools
            .iter()
            .filter(|(name, _)| names.contains(&name.as_str()))
            .map(|(name, tool)| (name.clone(), Arc::clone(tool)))
            .collect();
        Self {
            tools,
            definitions_cache: std::sync::OnceLock::new(),
            definitions_bytes_cache: std::sync::OnceLock::new(),
            subagent_handle: self.subagent_handle.clone(),
            shell_completion: self.shell_completion.clone(),
            shells: Arc::clone(&self.shells),
            jobs: Arc::clone(&self.jobs),
            files: Arc::clone(&self.files),
            live_tool_metadata: Arc::clone(&self.live_tool_metadata),
            execute_host: self.execute_host.clone(),
            scope_gates: Arc::clone(&self.scope_gates),
        }
    }

    /// Bulk-register pre-built tools. Names must be unique; a duplicate is a
    /// programming error caught by debug builds (built-ins have fixed names).
    pub fn register_all(&mut self, tools: impl IntoIterator<Item = Arc<dyn Tool>>) {
        self.definitions_cache = std::sync::OnceLock::new();
        self.definitions_bytes_cache = std::sync::OnceLock::new();
        for tool in tools {
            let name = tool.name().to_owned();
            if self.tools.insert(name, tool.clone()).is_some() {
                debug_assert!(false, "duplicate tool name `{}`", tool.name());
            }
        }
    }

    /// Whether no tools are registered (ox ships empty until task 7).
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// Borrow registered names in wire order without rebuilding definitions.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.tools.keys().map(String::as_str)
    }

    /// The OpenAI `tools` array in name order.
    pub fn definitions(&self) -> Vec<ToolDef> {
        self.tools.values().map(|tool| tool.definition()).collect()
    }

    /// The same array, shared rather than rebuilt. A step hands this to the
    /// chat request by `Arc` clone, so advertising the tools costs no schema
    /// copies once the first request has been built.
    pub fn definitions_shared(&self) -> Arc<Vec<ToolDef>> {
        Arc::clone(
            self.definitions_cache
                .get_or_init(|| Arc::new(self.definitions())),
        )
    }

    /// The serialized size of [`Self::definitions_shared`] in bytes: what the
    /// tools array costs on every request, measured once. The size signal the
    /// context budget's baseline is built from.
    pub fn definitions_bytes(&self) -> usize {
        *self.definitions_bytes_cache.get_or_init(|| {
            serde_json::to_vec(&*self.definitions_shared())
                .map(|body| body.len())
                .unwrap_or(0)
        })
    }

    /// Each registered tool's name with the guidance it contributes, in name
    /// order. Borrowed throughout: the static system layer is assembled from
    /// this without cloning tool names.
    pub fn guidances(&self) -> impl Iterator<Item = (&str, Option<&'static str>)> + '_ {
        self.tools
            .iter()
            .map(|(name, tool)| (name.as_str(), tool.guidance()))
    }

    /// Every registered tool's `(name, description)`, in name order —
    /// `capability_search`'s live catalog view. Definitions are rebuilt per
    /// call: the catalog is dozens of entries and the tool is model-invoked,
    /// never a hot path.
    pub fn catalog(&self) -> Vec<(String, String)> {
        self.definitions()
            .into_iter()
            .map(|def| (def.function.name, def.function.description))
            .collect()
    }
}
