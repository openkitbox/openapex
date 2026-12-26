//! Server-side automation composition.
//!
//! The scheduler's DB lease makes one process the holder at a time; every
//! instance still watches the config gate so a reload can disable automations
//! without a restart. All run dispatch goes through one `Scheduler`, which owns
//! the ticket guards and the lease renewal.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use futures_core::future::BoxFuture;
use serde_json::{Value, json};
use tokio::task::JoinHandle;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use ox_automation::action::code::CodeExecutor;
use ox_automation::action::prompt::{
    PromptExecutor, PromptPort, SessionPromptRequest, SubagentRequest,
};
use ox_automation::action::shell::{ShellExecutor, ShellJob, ShellOutcome, ShellRequest};
use ox_automation::action::{
    ActionContext, ActionExecutor, ActionLimits, Authorizer, GrantAuthorizer, RunTicket,
    bounded_output,
};
use ox_automation::decision::manual_completion;
use ox_automation::lease::Lease;
use ox_automation::scheduler::{
    ClaimedRun, Clock, RunResult, Scheduler, SchedulerConfig, SystemClock,
};
use ox_automation::store::{AutomationStore, Completion};
use ox_automation::types::{Info, Outcome, Status, Trigger};
use ox_codemode::Completion as CodemodeCompletion;
use ox_core::event_bus::EventBus;
use ox_db::Db;
use ox_engine::runner::{Runner, ToolRegistry};
use ox_schema::event::SessionEventData;
use ox_schema::id::now_millis;
use ox_schema::inbox::{Delivery, Item, UNATTENDED_KEY, UNATTENDED_RULES_KEY, UserPayload};
use ox_schema::support::{Prompt as PromptPayload, Record};
use ox_tools::session_ops::{
    AgentConstraint, ChildMetadataPolicy, ChildModelPolicy, ChildPermissionsPolicy,
    ChildSessionSpec, create_child_session,
};

use crate::automation_host::{HostError, RunningBook};

#[cfg(test)]
mod tests;

const LEASE_NAME: &str = "scheduler";
const MCP_EVENT_KIND: &str = "experimental.mcp.event";

/// A config gate consulted before every lease acquisition and every dispatch.
pub(crate) type Gate = Arc<dyn Fn() -> bool + Send + Sync>;

/// Wiring-time options for one scheduler instance. Test code shortens the
/// deadlines so takeover can be observed without waiting the production TTL.
pub(crate) struct SchedulerOptions {
    pub owner: String,
    pub config: SchedulerConfig,
    pub gate: Gate,
    pub limits: ActionLimits,
    pub running: Arc<RunningBook>,
}

impl Default for SchedulerOptions {
    fn default() -> Self {
        Self {
            owner: "ox".to_owned(),
            config: SchedulerConfig::new(),
            gate: Arc::new(|| true),
            limits: ActionLimits::default(),
            running: Arc::new(RunningBook::default()),
        }
    }
}

/// Spawn one scheduler. The handle is adopted by `Runtime`, so the composition
/// joins it before releasing the database.
pub(crate) fn spawn_scheduler(
    db: Db,
    executor: Arc<dyn ActionExecutor>,
    options: SchedulerOptions,
    stop: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if let Err(error) = scheduler_loop(&db, executor, &options, &stop).await {
            tracing::warn!(%error, "automation scheduler stopped");
        }
        stop.cancel();
    })
}

async fn scheduler_loop(
    db: &Db,
    executor: Arc<dyn ActionExecutor>,
    options: &SchedulerOptions,
    stop: &CancellationToken,
) -> Result<()> {
    let clock = SystemClock;
    let ttl_ms = i64::try_from(options.config.ttl.as_millis())?;
    loop {
        if stop.is_cancelled() {
            return Ok(());
        }
        if !(options.gate)() {
            tokio::select! {
                () = stop.cancelled() => return Ok(()),
                () = sleep(options.config.poll) => {}
            }
            continue;
        }
        let Some(lease) =
            Lease::acquire(db, LEASE_NAME, &options.owner, clock.now_ms(), ttl_ms).await?
        else {
            tokio::select! {
                () = stop.cancelled() => return Ok(()),
                () = sleep(options.config.poll) => {}
            }
            continue;
        };

        let gate = Arc::clone(&options.gate);
        let cancelled = stop.clone();
        let limits = options.limits;
        let executor_for_handler = Arc::clone(&executor);
        let handler = move |run: Arc<ClaimedRun>| {
            let executor = Arc::clone(&executor_for_handler);
            let gate = Arc::clone(&gate);
            let cancelled = cancelled.clone();
            async move {
                if cancelled.is_cancelled() || !gate() {
                    return Ok(RunResult::cancelled(Some(
                        "automations are disabled or shutting down".to_owned(),
                    )));
                }
                let authorizer = run.info.grant.as_ref().map(GrantAuthorizer::new);
                let context = ActionContext::new(
                    now_millis(),
                    authorizer.as_ref().map(|value| value as &dyn Authorizer),
                    &limits,
                )
                .with_cancellation(cancelled.clone());
                let result = match executor.execute(&run, context).await {
                    Ok(result) => result,
                    Err(error) => RunResult::failed(Some(
                        bounded_output(&error.to_string(), limits.output_bytes).into_owned(),
                    )),
                };
                Ok(result)
            }
        };

        let scheduler =
            scheduler_with_running(db, lease, options.config, Arc::clone(&options.running));
        let gate = Arc::clone(&options.gate);
        let cancelled = stop.clone();
        let poll = options.config.poll;
        let shutdown = async move {
            loop {
                if cancelled.is_cancelled() || !gate() {
                    return;
                }
                sleep(poll).await;
            }
        };
        // `serve` releases the lease only on its shutdown branch; an error exit
        // leaves it to expire at the TTL instead.
        scheduler.serve_claimed(clock, handler, shutdown).await?;
    }
}

fn scheduler_with_running<'a>(
    db: &'a Db,
    lease: Lease<'a>,
    config: SchedulerConfig,
    running: Arc<RunningBook>,
) -> Scheduler<'a> {
    let store = AutomationStore::new(db);
    Scheduler::new(db, store, lease)
        .with_config(config)
        .with_running_book(running)
}

/// Translate one published MCP event into a due tick for matching event
/// automations. The store's revision guard uses the observed run count, so
/// duplicate events and two processes seeing the same frame cannot run the
/// same row twice.
async fn fire_mcp_event(db: &Db, data: &Value) -> Result<usize> {
    let (Some(server), Some(event)) = (
        data.get("server").and_then(Value::as_str),
        data.get("name").and_then(Value::as_str),
    ) else {
        return Ok(0);
    };
    let store = AutomationStore::new(db);
    let now_ms = now_millis();
    let mut fired = 0;
    for project in store.active_projects().await? {
        for info in store.list(&project).await? {
            let matches = info.status == Status::Active
                && matches!(&info.trigger, Trigger::Event { server: s, event: e, .. } if s == server && e == event);
            if !matches {
                continue;
            }
            if store
                .queue_event_due(&info.id, now_ms, info.run_count)
                .await?
            {
                fired += 1;
            }
        }
    }
    Ok(fired)
}

/// Bridge the event bus into the automation table. The scheduler remains the
/// only dispatcher: this task never runs an action itself.
pub(crate) fn spawn_event_bridge(db: Db, bus: EventBus, stop: CancellationToken) -> JoinHandle<()> {
    // Subscribe before spawning: a broadcast published immediately after this
    // call must not be lost to a subscriber that has not been installed yet.
    let mut events = bus.subscribe();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = stop.cancelled() => return,
                event = events.recv() => match event {
                    Ok(envelope) if envelope.kind == MCP_EVENT_KIND => {
                        if let Err(error) = fire_mcp_event(&db, &envelope.data).await {
                            tracing::warn!(%error, "automation event trigger failed");
                        }
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(skipped, "automation event bridge lagged");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            }
        }
    })
}

/// The production gate: a config reload can disable automations, and closing
/// admissions is always final.
pub(crate) fn production_gate(state: &crate::api::AppState) -> Gate {
    let state = state.clone();
    Arc::new(move || state.services().config.automations && !state.runtime.is_closing())
}

// ---------------------------------------------------------------------------
// Server ports for the action executors
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct ServerPrompt {
    state: crate::api::AppState,
    db: Db,
    bus: EventBus,
    runner: Runner,
}

impl ServerPrompt {
    #[must_use]
    fn new(state: &crate::api::AppState) -> Self {
        Self {
            state: state.clone(),
            db: state.db.clone(),
            bus: state.bus.clone(),
            runner: state.runner.clone(),
        }
    }

    async fn automation_project(&self, ticket: &RunTicket<'_>) -> Result<Info> {
        AutomationStore::new(&self.db)
            .get(ticket.id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("automation {} no longer exists", ticket.id))
    }

    async fn session_project_id(&self, session_id: &str) -> Result<String> {
        let conn = self.db.acquire().await?;
        let mut statement = conn
            .prepare("SELECT project_id FROM session_v2 WHERE id = ?1")
            .await?;
        let row = ox_db::optional(&mut statement, (session_id,)).await?;
        let Some(row) = row else {
            bail!("session {session_id} does not exist");
        };
        Ok(row.get(0)?)
    }

    async fn enqueue(
        &self,
        session_id: &str,
        message_id: &str,
        text: &str,
        unattended: bool,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        if cancellation.is_cancelled() {
            bail!("automation action cancelled");
        }
        let metadata = unattended.then(|| {
            let mut metadata = Record::default();
            metadata.insert(UNATTENDED_KEY.to_owned(), json!(true));
            // Approval to deliver a prompt grants no additional tools to the turn.
            metadata.insert(UNATTENDED_RULES_KEY.to_owned(), json!([]));
            metadata
        });
        let event = SessionEventData::InboxEnqueued {
            session_id: session_id.to_owned(),
            inbox_id: message_id.to_owned(),
            item: Item::User {
                payload: UserPayload {
                    prompt: PromptPayload {
                        text: text.to_owned(),
                        files: None,
                        agents: None,
                        skills: None,
                    },
                    metadata: Some(metadata.unwrap_or_default()),
                },
                delivery: Delivery::Steer,
            },
        };
        self.bus.publish(event).await?;
        if cancellation.is_cancelled() {
            self.bus
                .publish(SessionEventData::InboxCancelled {
                    session_id: session_id.to_owned(),
                    inbox_id: message_id.to_owned(),
                })
                .await?;
            bail!("automation action cancelled");
        }
        let dispatch_result = self.runner.dispatch(session_id, message_id).await;
        if cancellation.is_cancelled() {
            if let Err(cleanup_error) = self
                .bus
                .publish(SessionEventData::InboxCancelled {
                    session_id: session_id.to_owned(),
                    inbox_id: message_id.to_owned(),
                })
                .await
            {
                tracing::warn!(
                    session = %session_id,
                    inbox = %message_id,
                    error = %cleanup_error,
                    "failed to compensate cancelled automation prompt"
                );
            }
            return Err(anyhow::anyhow!("automation action cancelled"));
        }
        if let Err(error) = dispatch_result {
            if let Err(cleanup_error) = self
                .bus
                .publish(SessionEventData::InboxCancelled {
                    session_id: session_id.to_owned(),
                    inbox_id: message_id.to_owned(),
                })
                .await
            {
                tracing::warn!(
                    session = %session_id,
                    inbox = %message_id,
                    error = %cleanup_error,
                    "failed to compensate automation prompt enqueue"
                );
            }
            return Err(error);
        }
        Ok(())
    }
}

impl PromptPort for ServerPrompt {
    fn prompt_session<'a>(&'a self, req: SessionPromptRequest<'a>) -> BoxFuture<'a, Result<()>> {
        self.prompt_session_with_cancellation(req, CancellationToken::new())
    }

    fn start_subagent<'a>(&'a self, req: SubagentRequest<'a>) -> BoxFuture<'a, Result<()>> {
        self.start_subagent_with_cancellation(req, CancellationToken::new())
    }

    fn prompt_session_with_cancellation<'a>(
        &'a self,
        req: SessionPromptRequest<'a>,
        cancellation: CancellationToken,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let automation = self.automation_project(&req.ticket).await?;
            let project_id = self.session_project_id(req.session_id).await?;
            ensure!(
                project_id == automation.project_id,
                "target session {} left the automation's project",
                req.session_id
            );
            let prompt = self.clone();
            let session_id = req.session_id.to_owned();
            let message_id = req.message_id;
            let text = req.text.to_owned();
            let unattended = req.unattended;
            let task = tokio::spawn(async move {
                prompt
                    .enqueue(&session_id, &message_id, &text, unattended, &cancellation)
                    .await
            });
            task.await
                .map_err(|error| anyhow::anyhow!("prompt delivery task failed: {error}"))?
        })
    }

    fn start_subagent_with_cancellation<'a>(
        &'a self,
        req: SubagentRequest<'a>,
        cancellation: CancellationToken,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let automation = self.automation_project(&req.ticket).await?;
            let project_id = self.session_project_id(req.parent_id).await?;
            ensure!(
                project_id == automation.project_id,
                "the parent session left the automation's project"
            );
            if cancellation.is_cancelled() {
                bail!("automation action cancelled");
            }
            let prompt = self.clone();
            let child_id = req.child_id.clone();
            let message_id = req.message_id.clone();
            let text = req.text.to_owned();
            let unattended = req.unattended;
            let parent_id = req.parent_id.to_owned();
            let agent = req.agent.to_owned();
            let task_cancellation = cancellation.clone();
            let task = tokio::spawn(async move {
                let _ = create_child_session(
                    &prompt.db,
                    &prompt.bus,
                    ChildSessionSpec {
                        parent_id,
                        session_id: Some(child_id.clone()),
                        project_override: None,
                        title: Some(format!("automation {agent}")),
                        agent: Some(agent),
                        agent_constraint: AgentConstraint::SubagentOnly,
                        model_policy: ChildModelPolicy::Explicit(None),
                        metadata_policy: ChildMetadataPolicy::HostDefault,
                        permissions_policy: ChildPermissionsPolicy::None,
                        version: env!("CARGO_PKG_VERSION").to_owned(),
                    },
                )
                .await?;
                let result = prompt
                    .enqueue(
                        &child_id,
                        &message_id,
                        &text,
                        unattended,
                        &task_cancellation,
                    )
                    .await;
                if let Err(error) = result {
                    if let Err(cleanup_error) =
                        crate::api::session::delete_session_tree(&prompt.state, &child_id).await
                    {
                        tracing::warn!(session = %child_id, error = %cleanup_error, "failed to clean up cancelled automation child");
                    }
                    return Err(error);
                }
                Ok(())
            });
            task.await
                .map_err(|error| anyhow::anyhow!("subagent delivery task failed: {error}"))?
        })
    }
}

struct ServerShell {
    shells: Arc<ox_tools::shell::sessions::ShellSessions>,
}

impl ShellJob for ServerShell {
    fn run<'a>(&'a self, req: ShellRequest<'a>) -> BoxFuture<'a, Result<ShellOutcome>> {
        Box::pin(async move {
            let timeout_ms = req
                .timeout
                .map(|timeout| {
                    u64::try_from(timeout.as_millis())
                        .map(|millis| millis.max(1))
                        .map_err(|error| anyhow::anyhow!("shell timeout out of range: {error}"))
                })
                .transpose()?;
            let session = self.shells.spawn(ox_tools::shell::sessions::SpawnRequest {
                command: req.command.to_owned(),
                cwd: PathBuf::from(req.cwd),
                timeout_ms,
                completion: None,
                foreground: false,
                owner: None,
                metadata: Record::default(),
            })?;
            while !session.settled() {
                tokio::select! {
                    () = req.cancellation.cancelled() => {
                        session.stop(false).await;
                    }
                    () = session.wait_change(Duration::from_millis(50)) => {}
                }
            }
            let exit = session.exit();
            Ok(ShellOutcome {
                exit_code: exit.code,
                output: session.tail(),
                timed_out: matches!(
                    exit.status,
                    Some(ox_schema::support::ShellStatus::Timeout)
                        | Some(ox_schema::support::ShellStatus::Killed)
                ),
            })
        })
    }
}

/// Bridge a scanned tool path to the live tool registry. `invoke` is the
/// synchronous fallback; `start` moves the call onto the composition runtime so
/// several tools can be in flight while the QuickJS task awaits them. The
/// `Tools::Only` filter is applied by `server_actions`, never here.
struct RegistryInvoker {
    tools: Arc<ToolRegistry>,
    directory: PathBuf,
}

impl ox_codemode::ToolInvoker for RegistryInvoker {
    fn invoke(&self, path: &str, args: &str) -> Result<String> {
        let handle = tokio::runtime::Handle::try_current()?;
        let path = path.to_owned();
        let arguments: Value = serde_json::from_str(args)?;
        handle.block_on(async move {
            let tools = Arc::clone(&self.tools);
            let tool = tools
                .get(&path)
                .ok_or_else(|| anyhow::anyhow!("tool {path} is not registered"))?;
            let output = tool
                .execute(
                    ox_tools::contract::ToolContext {
                        session_id: "automation".to_owned(),
                        directory: self.directory.clone(),
                        assistant_message_id: format!("automation_{path}"),
                        call_id: format!("automation_{path}"),
                        cancellation: CancellationToken::new(),
                        registry: tools,
                    },
                    arguments,
                )
                .await;
            if let Some(error) = output.error {
                bail!("{error}");
            }
            Ok(output.content.to_string())
        })
    }

    fn start(&self, path: &str, args: &str, done: ox_codemode::Completion) -> anyhow::Result<()> {
        self.start_with_cancellation(path, args, &ox_codemode::CancellationToken::new(), done)
    }

    fn start_with_cancellation(
        &self,
        path: &str,
        args: &str,
        cancellation: &ox_codemode::CancellationToken,
        done: CodemodeCompletion,
    ) -> Result<()> {
        // No runtime means no place to drive the tool; returning `Err` lets the
        // runtime settle the call with an error instead of leaving it pending.
        let handle = tokio::runtime::Handle::try_current()?;
        let path = path.to_owned();
        let arguments: Value = serde_json::from_str(args)?;
        let tools = Arc::clone(&self.tools);
        let directory = self.directory.clone();
        let cancellation = cancellation.clone();
        let tool_cancellation = CancellationToken::new();
        let call_id = format!("automation_{path}");
        handle.spawn(async move {
            let result: Result<String, String> = async {
                let tool = tools
                    .get(&path)
                    .ok_or_else(|| format!("tool {path} is not registered"))?;
                let tool_cancellation_for_context = tool_cancellation.clone();
                let execute = tool.execute(
                    ox_tools::contract::ToolContext {
                        session_id: "automation".to_owned(),
                        directory,
                        assistant_message_id: call_id.clone(),
                        call_id,
                        cancellation: tool_cancellation_for_context,
                        registry: Arc::clone(&tools),
                    },
                    arguments,
                );
                let output = tokio::select! {
                    () = async {
                        while !cancellation.is_cancelled() {
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                    } => {
                        tool_cancellation.cancel();
                        return Err("nested tool cancelled".to_owned());
                    }
                    output = execute => output,
                };
                match output.error {
                    Some(error) => Err(error),
                    None => Ok(output.content.to_string()),
                }
            }
            .await;
            done(result);
        });
        Ok(())
    }
}

fn server_actions(
    state: &crate::api::AppState,
) -> ox_automation::action::Actions<ServerPrompt, ServerShell> {
    let prompt = Arc::new(PromptExecutor::new(Arc::new(ServerPrompt::new(state))));
    let shell = Arc::new(ShellExecutor::new(Arc::new(ServerShell {
        shells: Arc::clone(&state.services().tools.shells),
    })));
    // `Tools::Only` is the complete unattended toolset: a script must not
    // reach the primary session's tools through the live registry.
    let allowed: &[&str] = match ox_tools::agent::AUTOMATION_TOOLS {
        ox_tools::agent::Tools::Only(names) => names,
        _ => &[],
    };
    let unattended = state.services().tools.only(allowed);
    let invoker = Arc::new(RegistryInvoker {
        tools: Arc::new(unattended),
        directory: state.directory.clone(),
    });
    let code = Arc::new(CodeExecutor::new(
        Arc::clone(&prompt),
        invoker,
        ox_codemode::Limits::default(),
    ));
    ox_automation::action::Actions {
        prompt,
        shell,
        code,
    }
}

fn scheduler_options(gate: Gate, running: Arc<RunningBook>) -> SchedulerOptions {
    SchedulerOptions {
        owner: format!("ox-{}-{}", std::process::id(), ox_schema::id::id("own")),
        gate,
        running,
        ..SchedulerOptions::default()
    }
}

/// All background tasks the composition owns for automations. Both are
/// adopted by `Runtime` at startup and join on the same stop signal.
pub(crate) fn spawn_tasks(state: &crate::api::AppState) -> Vec<JoinHandle<()>> {
    let stop = state.runtime.stop().clone();
    let scheduler = spawn_scheduler(
        state.db.clone(),
        Arc::new(server_actions(state)),
        scheduler_options(
            production_gate(state),
            Arc::clone(&state.automation_running),
        ),
        stop.clone(),
    );
    vec![
        scheduler,
        spawn_event_bridge(state.db.clone(), state.bus.clone(), stop),
    ]
}

fn attach_running(mut info: Info, running: &RunningBook) -> Info {
    if running.contains(&info.id) {
        info.running = Some(true);
    }
    info
}

/// The single authoritative manual-run implementation shared by HTTP callers.
/// It runs an active timer automation without consuming its schedule slot.
pub(crate) async fn run_now(
    state: &crate::api::AppState,
    project_id: &str,
    id: &str,
) -> Result<Info> {
    let guard = state
        .automation_running
        .try_begin(id)
        .ok_or_else(|| HostError::invalid("The automation is already running"))?;
    let store = AutomationStore::new(&state.db);
    let claimed = loop {
        let Some(current) = store.get(id).await? else {
            return Err(HostError::not_found(id));
        };
        if current.project_id != project_id {
            return Err(HostError::not_found(id));
        }
        if current.status != Status::Active {
            return Err(HostError::invalid(
                "Resume the automation before running it",
            ));
        }
        if matches!(current.trigger, Trigger::Event { .. }) {
            return Err(HostError::invalid(
                "An event automation runs only when its event arrives",
            ));
        }
        if let Some(claimed) = store
            .claim_manual(id, now_millis(), current.run_count)
            .await?
        {
            break claimed;
        }
    };
    let limits = ActionLimits::default();
    if !tokio::fs::metadata(&claimed.directory)
        .await
        .is_ok_and(|metadata| metadata.is_dir())
    {
        let reason = format!("Directory no longer exists: {}", claimed.directory);
        let output = bounded_output(&reason, limits.output_bytes).into_owned();
        let completion = Completion {
            id: &claimed.id,
            run_count: claimed.run_count,
            status: Status::Paused,
            next_due_at: claimed.next_due_at,
            retry_at: None,
            outcome: Outcome::Failed,
            output: Some(output),
            state: None,
            now_ms: now_millis(),
            count_failure: false,
            trigger: &claimed.trigger,
            state_snapshot: claimed.state.as_ref(),
            expires_snapshot: claimed.expires_at,
            fence: None,
        };
        let _ = store.finish(&completion).await?;
        drop(guard);
        let fresh = store
            .get(id)
            .await?
            .ok_or_else(|| HostError::not_found(id))?;
        return Ok(attach_running(fresh, &state.automation_running));
    }

    let run = Arc::new(ClaimedRun {
        info: claimed,
        late: false,
        fence: None,
    });
    let actions = server_actions(state);
    let authorizer = run.info.grant.as_ref().map(GrantAuthorizer::new);
    let context = ActionContext::new(
        now_millis(),
        authorizer.as_ref().map(|value| value as &dyn Authorizer),
        &limits,
    );
    let result = match actions.execute(&run, context).await {
        Ok(result) => result,
        Err(error) => RunResult::failed(Some(error.to_string())),
    };
    let completion = manual_completion(&run.info, result, limits.output_bytes, now_millis());
    let _ = store.finish(&completion).await?;
    drop(guard);
    let fresh = store
        .get(id)
        .await?
        .ok_or_else(|| HostError::not_found(id))?;
    Ok(attach_running(fresh, &state.automation_running))
}
