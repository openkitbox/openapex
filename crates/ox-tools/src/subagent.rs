//! `subagent`: spawn a child session, run its turn to completion, and fold
//! its final message into the parent's tool result.
//!
//! ox has no in-process agent runtime to reuse, so the tool builds on the two
//! primitives the runner already exposes: `session.create`-style rows (a child
//! session row with `parent_id` set, projected through the same event) and the
//! inbox/drain pipeline (`InboxEnqueued` + `runner.dispatch`), which is exactly
//! how an HTTP prompt drives a session. The tool waits for the child to go
//! idle and then reads its transcript back through the projector.
//!
//! Completion watchers own child work after the tool returns and notify the
//! parent through its inbox when each child goes idle.

use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::HashMap;

use crate::agent::{Agent, Mode};
use crate::contract::{Tool, ToolContext, ToolOutput};
use ox_core::text;
use ox_schema::event::SessionEventData;
use ox_schema::inbox::{UNATTENDED_KEY, UNATTENDED_RULES_KEY};
use ox_schema::permission::Rule;
use ox_schema::support::{LocationRef, ModelRef, SessionMetadata};
use ox_schema::wire::ToolDef;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::sync::TryAcquireError;
use tokio_util::sync::CancellationToken;

use super::{fail, object_param, ok_text, param};

/// The content budget of one child result as its parent sees it: `cap` bytes
/// kept in total, `head` of them from the front and the rest from the back.
///
/// The shape is the only thing that differs between the two delivery paths; the
/// cut, the spill to disk and the marker are one implementation ([`child_view`])
/// so the two paths cannot point a parent at different places for the same
/// text. The child's stored transcript keeps every byte either way (the same
/// rule as the tool-output budget: only this delivery's bytes are traded).
#[derive(Clone, Copy, Debug)]
struct ResultBudget {
    /// Content bytes the view keeps, head plus tail. The marker sits outside
    /// this budget.
    cap: usize,
    /// Bytes taken from the front; the rest of `cap` is the tail. `head == cap`
    /// keeps no tail at all, for a reader that wants the report from its start.
    head: usize,
}

/// Budget for a background child's final message injected into the parent's
/// inbox. A parent routing a dozen children must not have its context drowned
/// by their reports, so the injected view keeps the head (outcome and evidence)
/// and the tail (caveats and open questions).
const INJECT_BUDGET: ResultBudget = ResultBudget {
    cap: 10 * 1024,
    head: 8 * 1024,
};

/// Directory under the ox home where oversized child output is spilled. Each
/// child has a directory of immutable, uniquely named reports that the parent
/// model opens with `read`.
const SUBAGENT_OUTPUT_DIR: &str = "subagent-output";

/// Longest child description repeated in the in-flight line, in characters.
const OUTSTANDING_DESCRIPTION_CHARS: usize = 40;

/// Most completions one startup replays. A dying process can strand every
/// child that settled while it was going down; waking dozens of parents at once
/// would spend their context on notices arriving after the fact, so the replay
/// is capped and the remainder is reported instead of dropped in silence.
const MAX_BACKFILL: usize = 20;

/// Model-facing text when the parent's turn is interrupted while it waits.
/// Deliberately NOT `question`'s sentinel: no question was cancelled here, and
/// borrowing its text whitewashed the trajectory.
const CANCELLED_SENTINEL: &str = "(subagent cancelled by user interrupt)";

/// `metadata.status` of a foreground subagent result, and the `state` the same
/// outcome carries in the completion envelope. A foreground call is itself the
/// delivery of that outcome to the parent (its tool part holds the report), so
/// the startup replay reads these back: [`PENDING_CHILDREN_SQL`] accepts
/// exactly these four literals. A hand-off (`running`, `queued`) is not one of
/// them: the child is still working and the watcher still owes the notice.
const STATUS_COMPLETED: &str = "completed";
/// A foreground child whose turn failed; the parent holds the failure.
const STATUS_ERROR: &str = "error";
/// A foreground child cancelled by the user or with the parent's turn.
const STATUS_CANCELLED: &str = "cancelled";
/// A child whose unproductive-stop streak ran out: it stopped without\n/// satisfying its goal, so the parent must resume it once before trusting
/// the report. Delivered as its own envelope state, never as completed.
const STATUS_INCOMPLETE: &str = "incomplete";

/// Instruction appended to an incomplete child's report: the parent's next
/// move is one resume of the same session, not acceptance of the report.
const INCOMPLETE_RESUME_HINT: &str = "Continue this same session with one more subagent call (pass its sessionID) before \
     trusting this report; the child stopped without satisfying its goal.";

/// Safety fuse for the ancestor walk: a `parent_id` chain that does not
/// terminate within this many hops is corrupt (a cycle), so the walk fails
/// with an error instead of hanging or saturating below a higher limit.
const MAX_DEPTH_WALK: usize = 32;

/// Context prepended to a fresh child's first prompt: who it is, the facts
/// that keep a delegation from hanging or losing its result, and the output
/// contract. The `question` line covers models that still see the tool in a
/// parent-shaped transcript; the transcript line is the output channel (only
/// the final assistant text is folded back into the parent). Four behavioral
/// lines: outcome-then-evidence-then-caveats structure (CodeWhale's
/// five-section output contract), report only verification actually
/// performed (oh-my-pi: "workers don't verify"), no polling or sleeping
/// while blocked (dimcode/opencode subagent discipline), and stay inside the
/// assigned task's files (twelve-repo convergence line; surveys under
/// `.ox/reference/agents/surveys/`). The closing sentence states the
/// round-scoped background-command contract (the shell tool's wake-up notice
/// does not reach a subagent, and a settled child's shells are reclaimed), so
/// a long command belongs in the foreground.
const SPAWN_PREFIX: &str = "You are a subagent spawned by another session.\nDo not call the question tool; the user cannot see forms from a subagent.\nYour final message is the only thing the parent session receives; make it self-contained.\nBegin the final message with the outcome, then the evidence for it, then open questions or caveats.\nReport only verification you actually performed; state explicitly what you did not verify.\nDo not poll or sleep; when blocked on a background task, say so in the final message and end the turn.\nWork only within the assigned task; do not modify files outside it.\nBackground commands are stopped when your round ends; run long commands in the foreground. The shell tool's automatic wake-up notice does not apply to subagents.\n";

/// The engine capabilities a child session needs. Implemented by the
/// runner; the tool only ever sees this trait, which is what breaks the
/// tool → engine dependency without a process-global slot.
pub trait SubagentSpawner: Send + Sync {
    fn try_admit(&self) -> Result<crate::contract::ExecutionAdmission, crate::contract::Closing>;
    fn is_closing(&self) -> bool;
    /// Wake (or start) the session actor for an enqueued inbox row.
    fn dispatch<'a>(
        &'a self,
        session_id: &'a str,
        inbox_id: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>>;
    /// Whether work is scheduled or a busy period is in flight.
    fn is_active(&self, session_id: &str) -> bool;
    /// Resolve once the session has no work scheduled or in flight (at once
    /// for an idle or unknown session). Event-driven on the runner side, so a
    /// waiting parent costs nothing until the child settles.
    fn wait_idle<'a>(&'a self, session_id: &'a str) -> WaitIdle<'a>;
    /// Cancel the session's busy period.
    fn interrupt(&self, session_id: &str) -> bool;
    /// Stop the background shells the session owns, so nothing it started
    /// outlives the round that started it. The subagent module calls it for a
    /// settled child when no new round is active, and unconditionally after
    /// interrupting a cancelled or closing round.
    ///
    /// This call settles only the job rows of the runs its stop silenced. A
    /// shell whose job row is registered by a hand-off still in flight when
    /// the stop returns is therefore not settled here and stays a `Running`
    /// row. Deleting a session tree settles the same way (it settles the ids
    /// its own stop silenced); shutdown cannot settle at all, so a row it
    /// leaves behind is settled by the next `Jobs::load` as interrupted by a
    /// restart.
    fn reclaim<'a>(&'a self, session_id: &'a str) -> Reclaim<'a>;
    /// The rows a settled child is judged by: its newest idle row and its
    /// newest [`is_final_reply`] assistant row, each optional. Never the
    /// whole transcript: several children settling together must not hold
    /// several transcripts at once.
    fn settled_tail<'a>(&'a self, session_id: &'a str) -> SettledTail<'a>;
    /// Resolve an explicit wire model against the engine's current catalogue.
    fn resolve_model(&self, model: &ModelRef) -> Result<ModelRef, String>;
}

/// The boxed future [`SubagentSpawner::wait_idle`] answers with.
pub type WaitIdle<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;

/// The boxed future [`SubagentSpawner::reclaim`] answers with.
pub type Reclaim<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;

/// The boxed future [`SubagentSpawner::settled_tail`] answers with.
pub type SettledTail<'a> = std::pin::Pin<
    Box<
        dyn std::future::Future<Output = anyhow::Result<Vec<ox_schema::message::Message>>>
            + Send
            + 'a,
    >,
>;

/// The pieces of the runner the tool drives a child session through. The
/// runner attaches itself at construction ([`SubagentSpawner`] impl), so the
/// tool never holds the runner that holds the tool.
#[derive(Clone)]
pub struct SubagentHandle {
    db: ox_db::Db,
    bus: ox_core::event_bus::EventBus,
    spawner: std::sync::Arc<std::sync::OnceLock<std::sync::Arc<dyn SubagentSpawner>>>,
    /// One permit per concurrently running child, shared by every clone. A
    /// child holds its permit from dispatch until it settles; tokio's
    /// semaphore wakes waiters in FIFO order.
    slots: Arc<Semaphore>,
    /// The background children still in flight, shared by every clone.
    in_flight: Arc<InFlightRegistry>,
    stop: tokio_util::sync::CancellationToken,
    watchers: crate::contract::TaskOwner,
    jobs: Arc<crate::jobs::Jobs>,
    /// Unattended rules for tool calls in flight, keyed by the parent call id.
    /// The engine marks a `subagent` call before execution and this tool takes
    /// the entry once when it enqueues the child's prompt. A deny or a failed
    /// enqueue lets the engine's cleanup take it, so no entry survives a call.
    unattended_calls: Arc<Mutex<HashMap<String, Vec<Rule>>>>,
}

/// One background child a live completion watcher is still responsible for.
struct InFlight {
    /// The child session this entry belongs to. A resumed child can be in
    /// flight twice, so the id labels the entry rather than keying it.
    child_id: String,
    /// The session that delegated it: only its own children are reported back.
    parent_id: String,
    description: String,
}

/// The children whose completion watchers are alive right now.
///
/// This is a mirror of running watcher tasks, not state of record: it is never
/// persisted and never derived from the database, and an entry disappears when
/// its watcher task ends, so a parent can be told what it is still waiting for
/// without guessing. A child queued for a slot is in here too — its watcher
/// exists from the moment the queue wait starts.
///
/// Entries are keyed by registration, not by child id: a resumed child whose
/// earlier turn is still running has two watchers, and the earlier one ending
/// must not unregister the survivor.
#[derive(Default)]
struct InFlightRegistry {
    entries: Mutex<HashMap<u64, InFlight>>,
    next_registration: AtomicU64,
}

impl InFlightRegistry {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, InFlight>> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Record `child_id` as in flight; the caller must hold the returned guard
    /// for as long as the child's watcher lives.
    fn register(
        self: &Arc<Self>,
        parent_id: &str,
        child_id: &str,
        description: &str,
    ) -> InFlightGuard {
        let registration = self.next_registration.fetch_add(1, Ordering::Relaxed);
        self.lock().insert(
            registration,
            InFlight {
                child_id: child_id.to_owned(),
                parent_id: parent_id.to_owned(),
                description: description.to_owned(),
            },
        );
        InFlightGuard {
            registry: Arc::clone(self),
            registration,
        }
    }

    /// The `outstanding: 2 (ses_ab12:fix parser, ses_cd34:run tests)` line for
    /// `parent_id`, or `None` when it has nothing left in flight (the caller
    /// then appends no line at all).
    fn outstanding(&self, parent_id: &str, exclude: Option<u64>) -> Option<String> {
        let entries = self.lock();
        let mut labels: Vec<String> = entries
            .iter()
            .filter(|(registration, in_flight)| {
                Some(**registration) != exclude && in_flight.parent_id == parent_id
            })
            .map(|(_, in_flight)| outstanding_label(&in_flight.child_id, &in_flight.description))
            .collect();
        drop(entries);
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
}

/// Removes its own registration from the in-flight registry when the watcher
/// task ends — on every return path, including the early returns before the
/// child settles.
struct InFlightGuard {
    registry: Arc<InFlightRegistry>,
    registration: u64,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.registry.lock().remove(&self.registration);
    }
}

/// `ses_ab12:fix parser`: a description squeezed onto one line and cut short
/// so the in-flight list stays a single readable line.
fn outstanding_label(child_id: &str, description: &str) -> String {
    let mut label = format!("{child_id}:");
    for c in description.chars().take(OUTSTANDING_DESCRIPTION_CHARS) {
        label.push(if c.is_whitespace() { ' ' } else { c });
    }
    label
}

impl SubagentHandle {
    pub fn close(&self) {
        self.stop.cancel();
        self.slots.close();
    }

    /// Seal after actors end, including foreground watcher hand-backs.
    pub async fn join(&self) -> anyhow::Result<()> {
        self.close();
        self.watchers.seal_and_join().await
    }

    /// Live watchers retain wake responsibility through durable admission.
    #[must_use]
    pub fn owes_wakeup(&self, parent: &str) -> bool {
        self.in_flight
            .lock()
            .values()
            .any(|entry| entry.parent_id == parent)
    }

    /// `max_active` is the config's `[subagent] max_active`, validated `>= 1`
    /// at load; `0` would queue every call forever, so it is refused here too.
    #[must_use]
    pub fn new(
        db: ox_db::Db,
        bus: ox_core::event_bus::EventBus,
        max_active: usize,
        jobs: Arc<crate::jobs::Jobs>,
    ) -> Self {
        assert!(
            max_active >= 1,
            "subagent max_active must be at least 1, got {max_active}"
        );
        Self {
            db,
            bus,
            spawner: std::sync::Arc::new(std::sync::OnceLock::new()),
            slots: Arc::new(Semaphore::new(max_active)),
            in_flight: Arc::new(InFlightRegistry::default()),
            stop: tokio_util::sync::CancellationToken::new(),
            watchers: crate::contract::TaskOwner::default(),
            jobs,
            unattended_calls: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Mark one call as unattended; the rules are the parent turn's allow set.
    pub fn mark_unattended(&self, call_id: &str, rules: &[Rule]) {
        self.unattended_calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(call_id.to_owned(), rules.to_vec());
    }

    /// Consume the marker once, so a later call with the same id cannot
    /// inherit an earlier turn's authority.
    #[must_use]
    pub fn take_unattended(&self, call_id: &str) -> Option<Vec<Rule>> {
        self.unattended_calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(call_id)
    }

    /// The spawner connecting child dispatches. Registering twice keeps the
    /// first binding (startup happens once).
    pub fn attach(&self, spawner: std::sync::Arc<dyn SubagentSpawner>) {
        let _ = self.spawner.set(spawner);
    }

    /// `None` until the runner attached itself. The tool reports that as a
    /// tool failure rather than panicking: a registry built without a runner
    /// (tests, mis-wiring) must not take the process down.
    fn spawner(&self) -> Option<&std::sync::Arc<dyn SubagentSpawner>> {
        self.spawner.get()
    }

    /// Run one internal child to completion and return its whole final text.
    ///
    /// Unlike the `subagent` tool this call is synchronous and silent: it
    /// publishes no tool progress and leaves no watcher behind, so a harness
    /// decision can consume the verdict directly. The user tool's configured
    /// nesting depth is deliberately not applied here: a child session's own
    /// stop must be reviewable. Slot and execution admission still bound
    /// concurrency, and the harness gate excludes reviewer sessions themselves.
    /// The child's background shells are reclaimed when its round ends: on the
    /// settled path when no new round is already active for the child, and
    /// unconditionally after a cancellation or a runner close.
    pub async fn run_child(
        &self,
        parent_session_id: &str,
        agent: &'static Agent,
        description: &str,
        prompt: &str,
        cancellation: &CancellationToken,
    ) -> Result<String, String> {
        let Some(spawner) = self.spawner().cloned() else {
            return Err("Subagent runner not attached; no child was started".to_owned());
        };
        let _permit = try_slot(&self.slots, cancellation).map_err(slot_error_message)?;
        let _admission = match spawner.try_admit() {
            Ok(admission) if !self.stop.is_cancelled() && !cancellation.is_cancelled() => admission,
            _ => {
                return Err(
                    "Subagent execution admission is closed; no child was started".to_owned(),
                );
            }
        };
        let parent = load_parent(&self.db, parent_session_id)
            .await?
            .ok_or_else(|| format!("Unknown parent session: {parent_session_id}"))?;
        let child_id =
            create_child(self, parent_session_id, description, parent, agent.id, None).await?;
        let inbox_id = ox_schema::id::id("msg");
        self.bus
            .publish(SessionEventData::InboxEnqueued {
                session_id: child_id.clone(),
                inbox_id: inbox_id.clone(),
                item: ox_schema::inbox::Item::User {
                    payload: ox_schema::inbox::UserPayload {
                        prompt: ox_schema::support::Prompt {
                            text: format!("{SPAWN_PREFIX}{prompt}"),
                            files: None,
                            agents: None,
                            skills: None,
                        },
                        metadata: None,
                    },
                    delivery: ox_schema::inbox::Delivery::Steer,
                },
            })
            .await
            .map_err(|error| format!("Unable to enqueue child prompt: {error}"))?;
        spawner
            .dispatch(&child_id, &inbox_id)
            .await
            .map_err(|error| format!("Unable to start child session: {error}"))?;
        let stop = self.stop.clone();
        tokio::select! {
            () = spawner.wait_idle(&child_id) => {}
            () = cancellation.cancelled() => {
                spawner.interrupt(&child_id);
                // The round is over however the child got there, so nothing it
                // started outlives it; a cancelled round has no successor to
                // hand the shells to.
                spawner.reclaim(&child_id).await;
                return Err(format!("Child session {child_id} interrupted by cancellation"));
            }
            () = stop.cancelled() => {
                spawner.interrupt(&child_id);
                spawner.reclaim(&child_id).await;
                return Err(format!("Subagent runner is closing; child {child_id} interrupted"));
            }
        }
        // A cancellation that lands after the settle check terminates the
        // round, so it reclaims there without the activity guard below: a
        // cancelled round has no successor to hand its shells to. This is a
        // deliberate assumption rather than a certainty — a successor round
        // that began in the same instant loses the shells it started, and that
        // is accepted, because the alternative is leaving this round's shells
        // running. Reclaiming once here also keeps the guarded path below from
        // reclaiming a second time.
        if cancellation.is_cancelled() {
            spawner.interrupt(&child_id);
            spawner.reclaim(&child_id).await;
            return Err(format!(
                "Child session {child_id} interrupted by cancellation"
            ));
        }
        // Guarded like the completion watcher: a round already queued for this
        // child owns whatever shell it starts, so only a settled child is
        // reclaimed. It runs before the transcript read, so the report cannot
        // describe a round whose background work is still alive.
        if !spawner.is_active(&child_id) {
            spawner.reclaim(&child_id).await;
        }
        let tail = spawner
            .settled_tail(&child_id)
            .await
            .map_err(|error| format!("Unable to read child transcript: {error}"))?;
        match child_outcome(&tail) {
            ChildOutcome::Completed => {}
            ChildOutcome::Interrupted => {
                return Err(format!("Child session {child_id} was interrupted"));
            }
            ChildOutcome::Failed(error) => {
                return Err(format!("Child session {child_id} failed: {error}"));
            }
            ChildOutcome::Incomplete => {
                return Err(format!(
                    "Child session {child_id} stopped without satisfying its goal; \
                     resume the same session once before trusting its report"
                ));
            }
        }
        final_text(&tail)
            .ok_or_else(|| format!("Child session {child_id} completed without a text response"))
    }
}

pub struct SubagentTool {
    handle: std::sync::Arc<SubagentHandle>,
    depth_limit: usize,
}

impl SubagentTool {
    #[must_use]
    pub fn new(handle: std::sync::Arc<SubagentHandle>, depth_limit: usize) -> Self {
        Self {
            handle,
            depth_limit,
        }
    }
}

impl Tool for SubagentTool {
    fn name(&self) -> &str {
        "subagent"
    }

    fn guidance(&self) -> Option<&'static str> {
        Some(
            "Use the subagent tool for isolated exploration that would flood this context; only its final message comes back.",
        )
    }

    fn definition(&self) -> ToolDef {
        subagent_definition()
    }

    fn execute(
        &self,
        ctx: ToolContext,
        input: Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ToolOutput> + Send + '_>> {
        Box::pin(async move { run(self, &ctx, &input).await })
    }
}

fn subagent_definition() -> ToolDef {
    ToolDef::function(
        "subagent",
        "Spawn a child session, delegate a prompt to it, and wait for its final reply. The child has its own context window and transcript; only its final message returns to this conversation. The output includes a sessionID you can pass back later to continue that specific conversation with the subagent. New child sessions start with fresh context, so include all relevant context and instructions when you don't pass a sessionID.\n\n\
             Subagents always run in the background: the call returns immediately with a sessionID, and you receive a <subagent> message when it goes idle, including after later work. Do not sleep, poll, or proactively check on its progress.\n\n\
             Several subagent calls in one turn run in parallel, up to a server-wide limit of active subagents. Passing the sessionID of a subagent that is still running joins its current run. Set agent=\"explore\" for exploration or review that must not change anything; the child then cannot run shell or edit files. Set agent=\"designer\" for product, interaction or visual design direction and review (read-only, no implementation code).\n\n\
             When to use: an isolated research or exploration burst whose intermediate steps would flood this context (read a broad area, then summarize), an independent subtask that needs the full toolkit but not this conversation's history, or a design-direction review that needs an independent design lens.\n\
             When NOT to use: a question a single read or grep answers (do it directly), work that needs the parent's context, or several rounds of back-and-forth — the child gets one prompt and answers once.",
        object_param(
            vec![
                (
                    "prompt",
                    param(
                        "string",
                        "Complete, self-contained instructions for the child.",
                    ),
                ),
                (
                    "description",
                    param(
                        "string",
                        "Short label for this delegation, shown in the transcript.",
                    ),
                ),
                (
                    "sessionID",
                    param(
                        "string",
                        "Continue a specific previous subagent conversation by passing its sessionID. Calls without a sessionID start a new conversation.",
                    ),
                ),
                (
                    "agent",
                    param(
                        "string",
                        "The type of specialized agent to use for this task. If the user asks for a subagent by a name that is not one of the available subagents, they most likely mean a model: pick a suitable agent and pass the name through the model parameter instead.",
                    ),
                ),
                (
                    "model",
                    param(
                        "string",
                        "NEVER set this unless the user explicitly asks for a particular model or variant. It must be a chat model; image and decision models cannot run subagents. The value is written as `providerID/modelID`, or `providerID/modelID#variant` to include a variant. Do not guess the ID: look the model up with the models tool first.",
                    ),
                ),
            ],
            &["agent", "prompt", "description"],
        ),
    )
}

fn required(input: &Value, key: &str) -> Result<String, ToolOutput> {
    match input.get(key) {
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(text.clone()),
        Some(Value::String(_)) | None => Err(super::invalid_arguments(
            "subagent",
            &[(key, format!("Missing string field `{key}`"))],
            input,
        )),
        Some(other) => Err(super::invalid_arguments(
            "subagent",
            &[(key, format!("Expected a string, got {other}"))],
            input,
        )),
    }
}

/// The agent a child runs as. A bad `agent` value (including the removed
/// `read_only` key) is warned about and normalized to `general`; the other
/// fields keep their strict validation. This is a deliberate deviation from
/// failing closed: a caller asking for a read-only child gets general's
/// toolset, which must not be relied on as a permission boundary.
#[must_use]
fn requested_agent(input: &Value) -> &'static Agent {
    let fallback = |reason: &str| {
        tracing::warn!(reason = %reason, "invalid subagent agent; using general");
        crate::agent::subagent_default()
    };
    if input.get("read_only").is_some() {
        return fallback(
            "`read_only` was removed; pass `agent: \"explore\"` for a read-only subagent",
        );
    }
    let given = match input.get("agent") {
        Some(Value::String(id)) if !id.trim().is_empty() => id.trim(),
        Some(Value::String(_) | Value::Null) | None => {
            return fallback("missing string field `agent`");
        }
        Some(other) => return fallback(&format!("expected a string for `agent`, got {other}")),
    };
    match crate::agent::get(given) {
        Some(agent) if agent.mode == Mode::Subagent => agent,
        Some(_) => fallback(&format!("agent `{given}` cannot run as a subagent")),
        None => fallback(&format!("unknown agent `{given}`")),
    }
}

/// A validated `providerID/modelID[#variant]` reference from the subagent wire.
fn parse_model_ref(raw: &str) -> Result<ModelRef, String> {
    let (base, variant) = match raw.split_once('#') {
        Some((base, variant))
            if !base.is_empty() && !variant.is_empty() && !variant.contains('#') =>
        {
            (base, Some(variant.to_owned()))
        }
        Some(_) => {
            return Err(
                "Model must use `providerID/modelID#variant` with non-empty parts".to_owned(),
            );
        }
        None => (raw, None),
    };
    let mut parts = base.split('/');
    let provider_id = parts.next().unwrap_or_default();
    let id = parts.next().unwrap_or_default();
    if provider_id.is_empty() || id.is_empty() || parts.next().is_some() {
        return Err("Model must use `providerID/modelID` with exactly one `/`".to_owned());
    }
    Ok(ModelRef {
        id: id.to_owned(),
        provider_id: provider_id.to_owned(),
        variant,
    })
}

fn requested_model(input: &Value) -> Result<Option<ModelRef>, ToolOutput> {
    let Some(value) = input.get("model") else {
        return Ok(None);
    };
    let Value::String(raw) = value else {
        return Err(super::invalid_arguments(
            "subagent",
            &[("model", format!("Expected a string, got {value}"))],
            input,
        ));
    };
    if raw.trim().is_empty() {
        return Err(super::invalid_arguments(
            "subagent",
            &[("model", "Missing string field `model`".to_owned())],
            input,
        ));
    }
    parse_model_ref(raw)
        .map(Some)
        .map_err(|message| super::invalid_arguments("subagent", &[("model", message)], input))
}

async fn run(tool: &SubagentTool, ctx: &ToolContext, input: &Value) -> ToolOutput {
    // Inherited from the parent turn's unattended marker. Taking it here makes
    // the child's inbox item carry the same authority (or fail closed with an
    // empty rule set if the marker was malformed).
    let unattended = tool.handle.take_unattended(&ctx.call_id);
    let runner_missing =
        || fail("The subagent runner is not attached; the server is mis-configured".to_owned());
    let prompt = match required(input, "prompt") {
        Ok(prompt) => prompt,
        Err(output) => return output,
    };
    let description = match required(input, "description") {
        Ok(description) => description,
        Err(output) => return output,
    };
    // Optional `sessionID`: continue that child conversation instead of
    // spawning a new one. Parsed before the depth guard; validated before
    // any child is touched.
    let resume_id = match input.get("sessionID") {
        Some(Value::String(id)) if !id.trim().is_empty() => Some(id.clone()),
        Some(Value::String(_)) | None => None,
        Some(other) => {
            return super::invalid_arguments(
                "subagent",
                &[("sessionID", format!("Expected a string, got {other}"))],
                input,
            );
        }
    };
    let resumed = resume_id.is_some();
    let agent = requested_agent(input);

    // All invocations are detached; slot admission remains internal.
    // Legacy fields are not part of the wire schema.

    // Nesting guard first, mirroring upstream's order: the parent's ancestor
    // count decides whether another delegation is allowed at all.
    let depth = match nesting_depth(&tool.handle.db, &ctx.session_id).await {
        Ok(depth) => depth,
        Err(error) => return fail(format!("Unable to inspect session nesting: {error}")),
    };
    if depth >= tool.depth_limit {
        return fail(format!(
            "Subagent depth limit reached ({}). Increase the subagent depth limit to allow nested subagents.",
            tool.depth_limit
        ));
    }

    let Some(spawner) = tool.handle.spawner().cloned() else {
        return runner_missing();
    };
    let explicit_model = match requested_model(input) {
        Ok(model) => model,
        Err(output) => return output,
    };
    let explicit_model = match explicit_model {
        Some(model) => match spawner.resolve_model(&model) {
            Ok(model) => Some(model),
            Err(message) => return fail(format!("Unable to resolve subagent model: {message}")),
        },
        None => None,
    };

    // The target child: a provided `sessionID` continues that conversation
    // (validated to exist AND be a child of the current session before it is
    // touched); otherwise a new child is created through the same event as
    // `POST /api/session {parentID}`, inheriting the parent's directory. A
    // new child's row is only created after its slot is held, so a call
    // cancelled in the queue leaves no session behind.
    let target = if let Some(id) = resume_id {
        match load_child_parent(&tool.handle.db, &id).await {
            Ok(None) => return fail(format!("Subagent session not found: {id}")),
            Ok(Some(parent)) if parent.as_deref() != Some(ctx.session_id.as_str()) => {
                return fail(format!(
                    "Session {id} is not a child of the current session"
                ));
            }
            Ok(Some(_)) => Target::Resume(id),
            Err(error) => return fail(format!("Unable to load subagent session: {error}")),
        }
    } else {
        match load_parent(&tool.handle.db, &ctx.session_id).await {
            Ok(Some(parent)) => Target::New(parent),
            Ok(None) => return fail(format!("Unknown parent session: {}", ctx.session_id)),
            Err(error) => return fail(format!("Unable to load parent session: {error}")),
        }
    };
    let active = match &target {
        Target::Resume(id) => spawner.is_active(id),
        Target::New(_) => false,
    };
    let wants_slot = needs_slot(resumed, active);

    // Every invocation returns immediately. A saturated slot pool is handled
    // internally by the completion watcher and never appears in the schema.
    let mut permit: Option<OwnedSemaphorePermit> = None;
    let mut queued = false;
    if wants_slot {
        match try_slot(&tool.handle.slots, &ctx.cancellation) {
            Ok(held) => permit = Some(held),
            Err(SlotError::Capacity) => queued = true,
            Err(error) => return slot_failure(error),
        }
    }

    let _admission = match spawner.try_admit() {
        Ok(admission) if !tool.handle.stop.is_cancelled() => admission,
        _ => return fail("Subagent execution admission is closed"),
    };
    let child_id = match target {
        Target::Resume(id) => id,
        Target::New(parent) => {
            match create_child(
                &tool.handle,
                &ctx.session_id,
                &description,
                parent,
                agent.id,
                explicit_model.clone(),
            )
            .await
            {
                Ok(id) => id,
                Err(message) => return fail(message),
            }
        }
    };

    // A resumed child may switch its agent and/or model before this prompt,
    // exactly like the session switch endpoints. New children persist their
    // selections in SessionCreated instead. Switching the agent alone never
    // changes the model; only an explicit `model` does.
    if resumed {
        let Some(config) = (match load_child_config(&tool.handle.db, &child_id).await {
            Ok(config) => config,
            Err(error) => return fail(format!("Unable to load subagent session: {error}")),
        }) else {
            return fail(format!("Subagent session not found: {child_id}"));
        };
        let switched = config.agent.as_deref() != Some(agent.id);
        if switched
            && let Err(error) = tool
                .handle
                .bus
                .publish(SessionEventData::SessionAgentSelected {
                    session_id: child_id.clone(),
                    agent: agent.id.to_owned(),
                    previous: config.agent.clone(),
                })
                .await
        {
            return fail(format!("Unable to select child agent: {error}"));
        }
        if let Some(model) = explicit_model
            && config.model.as_ref() != Some(&model)
            && let Err(error) = tool
                .handle
                .bus
                .publish(SessionEventData::SessionModelSelected {
                    session_id: child_id.clone(),
                    model,
                    previous: config.model.clone(),
                })
                .await
        {
            return fail(format!("Unable to select child model: {error}"));
        }
    }

    // Name the child on the running part before it can start (upstream
    // `ctx.metadata({ sessionId })`): the same bus orders this ahead of the
    // child's `execution.started`, so a client can count and open a
    // foreground child while it runs. Ephemeral, so a failure only costs the
    // live view; the result's metadata still names the child.
    let progress = SessionEventData::ToolProgress {
        session_id: ctx.session_id.clone(),
        assistant_message_id: ctx.assistant_message_id.clone(),
        id: ctx.call_id.clone(),
        metadata: [
            ("sessionID".to_owned(), json!(child_id)),
            ("description".to_owned(), json!(description)),
        ]
        .into_iter()
        .collect(),
    };
    let job_generation = tool.handle.jobs.record_running_at(
        &child_id,
        &ctx.session_id,
        "subagent",
        &description,
        Some(json!({
            "parentSessionID": ctx.session_id.clone(),
            "childSessionID": child_id.clone(),
            "agent": agent.id,
            "description": description.clone(),
        })),
        Some(ctx.directory.to_string_lossy().into_owned()),
    );
    tool.handle
        .jobs
        .record_session_parent(&child_id, Some(&ctx.session_id));
    tool.handle.jobs.register_cancel(&child_id, {
        let spawner = Arc::clone(&spawner);
        let child_id = child_id.clone();
        Arc::new(move || spawner.interrupt(&child_id))
    });
    if let SessionEventData::ToolProgress { metadata, .. } = &progress {
        ctx.registry.live_tool_metadata.record(
            &ctx.assistant_message_id,
            &ctx.call_id,
            metadata.clone(),
        );
    }
    if let Err(error) = tool.handle.bus.publish(progress).await {
        tracing::warn!(%error, child = %child_id, "subagent progress failed to publish");
    }

    // Enqueue the prompt, then wake the child through the same dispatch path
    // an HTTP prompt uses.
    let message_id = ox_schema::id::id("msg");
    // A resumed conversation already carries the spawn context; only NEW
    // children get the fresh-context notice plus the output contract.
    let text = if resumed {
        prompt
    } else {
        format!("{SPAWN_PREFIX}{prompt}")
    };
    let mut metadata = ox_schema::support::Record::new();
    if let Some(rules) = unattended {
        metadata.insert(UNATTENDED_KEY.to_owned(), json!(true));
        metadata.insert(UNATTENDED_RULES_KEY.to_owned(), json!(rules));
    }
    let payload = ox_schema::inbox::UserPayload {
        prompt: ox_schema::support::Prompt {
            text,
            files: None,
            agents: None,
            skills: None,
        },
        metadata: (!metadata.is_empty()).then_some(metadata),
    };
    let enqueued = SessionEventData::InboxEnqueued {
        session_id: child_id.clone(),
        inbox_id: message_id.clone(),
        item: ox_schema::inbox::Item::User {
            payload,
            delivery: ox_schema::inbox::Delivery::Steer,
        },
    };
    if let Err(error) = tool.handle.bus.publish(enqueued).await {
        tool.handle.jobs.complete(
            &child_id,
            job_generation.generation,
            crate::jobs::JobStatus::Error,
            Some(&format!("Unable to enqueue child prompt: {error}")),
        );
        return fail(format!("Unable to enqueue child prompt: {error}"));
    }
    // A queued child is dispatched by its watcher once a slot frees; an
    // admitted child starts now. Both paths return the same running result.
    if !queued && let Err(error) = spawner.dispatch(&child_id, &message_id).await {
        tool.handle.jobs.complete(
            &child_id,
            job_generation.generation,
            crate::jobs::JobStatus::Error,
            Some(&format!("Unable to start child session: {error}")),
        );
        return fail(format!("Unable to start child session: {error}"));
    }
    let start = if queued {
        WatcherStart::Queued {
            inbox_id: message_id,
        }
    } else {
        WatcherStart::Running(permit)
    };
    drop(_admission);
    spawn_completion_watcher(
        tool.handle.clone(),
        ctx.session_id.clone(),
        child_id.clone(),
        description,
        start,
        job_generation,
    );
    background_output(&child_id)
}

/// The fixed upstream result for every subagent invocation.
fn background_output(child_id: &str) -> ToolOutput {
    ok_text(format!(
        "The subagent is working in the background (sessionID: {child_id}). You will receive a <subagent> message when it goes idle, and again after each later round of work.\nDO NOT sleep, poll, proactively check on its progress, or duplicate this subagent's work.\nWork on non-overlapping tasks, or briefly tell the user what you launched and end your response.\nTo send it follow-ups or change its instructions while it runs, call subagent again with this sessionID."
    ))
    .with_metadata(json!({ "sessionID": child_id, "status": "running" }))
}

/// What a call runs against once validated.
enum Target {
    /// An existing child of the calling session.
    Resume(String),
    /// A child still to be created under the calling session, from the
    /// parent's inherited row data.
    New(ParentTuple),
}

/// Whether a call must hold a concurrency slot. A resumed child that is
/// already active holds one through the call that started it; every other
/// case (new child, resume of an idle child) adds a running child.
fn needs_slot(resumed: bool, active: bool) -> bool {
    !(resumed && active)
}

/// Admission failures are distinct from the child's eventual outcome.
#[derive(Debug, PartialEq, Eq)]
enum SlotError {
    Cancelled,
    Closed,
    Capacity,
}

fn slot_failure(error: SlotError) -> ToolOutput {
    fail(slot_error_message(error))
}

/// The model-facing slot refusal, shared with the synchronous child API so
/// both paths describe the same refusal in the same words.
fn slot_error_message(error: SlotError) -> String {
    match error {
        SlotError::Cancelled => CANCELLED_SENTINEL.to_owned(),
        SlotError::Closed => "Subagent admission is closed; no child was started".to_owned(),
        SlotError::Capacity => "Subagent Capacity exhausted: nested subagent calls cannot wait for a slot while ancestors hold slots. No child was started.".to_owned(),
    }
}

/// Atomically take a slot without joining the queue. No separate slot count
/// can race admission; cancellation is checked before touching the semaphore.
fn try_slot(
    slots: &Arc<Semaphore>,
    cancellation: &CancellationToken,
) -> Result<OwnedSemaphorePermit, SlotError> {
    if cancellation.is_cancelled() {
        return Err(SlotError::Cancelled);
    }
    Arc::clone(slots)
        .try_acquire_owned()
        .map_err(|error| match error {
            TryAcquireError::Closed => SlotError::Closed,
            TryAcquireError::NoPermits => SlotError::Capacity,
        })
}

/// Create the child session row under `parent_session_id` through the same
/// event as `POST /api/session {parentID}`. Delegation facts ride the title
/// and the parent link; `metadata` stays empty (upstream keeps it
/// host-owned). `agent` is the child's agent id; the engine picks the child's
/// system prompt and toolset from it.
///
/// An explicit model is already resolved by the caller; otherwise the child
/// inherits the parent session's model. A resume never reaches this function,
/// so a resumed child keeps the model persisted on its row.
async fn create_child(
    handle: &SubagentHandle,
    parent_session_id: &str,
    description: &str,
    parent: ParentTuple,
    agent: &str,
    explicit_model: Option<ModelRef>,
) -> Result<String, String> {
    let (project_id, directory, workspace_id, subpath, parent_model) = parent;
    let model = explicit_model.or(parent_model);
    let child_id = ox_schema::id::id("ses");
    let created = SessionEventData::SessionCreated {
        session_id: child_id.clone(),
        project_id,
        location: LocationRef {
            directory,
            workspace_id,
        },
        subpath,
        parent_id: Some(parent_session_id.to_owned()),
        slug: ox_schema::slug::create(),
        title: Some(description.to_owned()),
        agent: Some(agent.to_owned()),
        model,
        metadata: Some(SessionMetadata::default()),
        permissions: None,
        version: env!("CARGO_PKG_VERSION").to_owned(),
    };
    handle
        .bus
        .publish(created)
        .await
        .map_err(|error| format!("Unable to create child session: {error}"))?;
    Ok(child_id)
}

/// `(project_id, directory, workspace_id, subpath, model)` of a session row.
type ParentTuple = (
    String,
    String,
    Option<String>,
    Option<String>,
    Option<ModelRef>,
);

/// How a background watcher begins.
///
/// Background calls never block the parent's turn. When every slot is busy
/// the tool still creates the child and enqueues its prompt at once, then
/// defers the dispatch to this watcher, which waits FIFO for a slot. This
/// keeps the sessionID available to the model immediately and keeps
/// "children started by `subagent` that are active ≤ `max_active`", because
/// a queued child is not dispatched (and so not active) until it holds a
/// permit.
enum WatcherStart {
    /// Already dispatched. Carries the slot it holds, if any (`None` for a
    /// resume of a child that was already active).
    Running(Option<OwnedSemaphorePermit>),
    /// Waiting for a slot; dispatch `inbox_id` once one is granted.
    Queued { inbox_id: String },
}

/// Watch a background child and, when it settles, hand its result to the
/// parent as a synthetic message — which also wakes the parent for a new turn
/// (or steers it if it is already busy; `Runner::dispatch` coalesces).
///
/// A settled child's background shells are stopped first, unless a new round
/// for that child is already active (it owns those shells then). Reclaim runs
/// before delivery, so the parent cannot have based a follow-up on this round
/// yet.
///
/// Two residual limits are deliberate. A round woken by a shell completion or
/// a steer has no watcher, so it is only reclaimed at the next watcher-visible
/// settle. A shell started in the instant between the activity guard and
/// `stop_owned` is stopped with the round.
///
/// Detached on purpose: the parent's turn is over, the child keeps working.
/// Nothing here is persisted, so a restart loses a notification that was still
/// in flight; [`SubagentHandle::backfill_completions`] replays exactly those at
/// the next startup. The slot is held by this task and freed when it ends, on
/// every return path.
fn spawn_completion_watcher(
    handle: std::sync::Arc<SubagentHandle>,
    parent_id: String,
    child_id: String,
    description: String,
    start: WatcherStart,
    generation: crate::jobs::JobGeneration,
) {
    // Registered before the task starts, so a sibling call made later in this
    // same turn already sees this child as in flight. The guard rides the task
    // and unregisters on every one of its return paths.
    let in_flight = handle
        .in_flight
        .register(&parent_id, &child_id, &description);
    let watchers = handle.watchers.clone();
    let failed_jobs = Arc::clone(&handle.jobs);
    let failed_child_id = child_id.clone();
    if let Err(error) = watchers.spawn({
        let handle = Arc::clone(&handle);
        let child_id = child_id.clone();
        async move {
        // Held for the whole task: the entry exists exactly as long as this
        // watcher does.
        let _in_flight = in_flight;
        let Some(spawner) = handle.spawner().cloned() else {
            tracing::warn!(child = %child_id, "subagent runner not attached; dropping completion");
            handle.jobs.complete(
                &child_id,
                generation.generation,
                crate::jobs::JobStatus::Error,
                Some("subagent runner not attached"),
            );
            return;
        };
        // A queued child that cannot start still owes the parent a notice:
        // it was told it would be notified.
        let mut start_error: Option<String> = None;
        let _permit = match start {
            WatcherStart::Running(permit) => permit,
            WatcherStart::Queued { inbox_id } => {
                let Ok(permit) = handle.slots.clone().acquire_owned().await else {
                    tracing::warn!(child = %child_id, "subagent slots closed; queued child never started");
                    handle.jobs.complete(
                        &child_id,
                        generation.generation,
                        crate::jobs::JobStatus::Error,
                        Some("subagent slots closed"),
                    );
                    return;
                };
                let _admission = match spawner.try_admit() {
                    Ok(admission) if !handle.stop.is_cancelled() => admission,
                    _ => {
                        handle.jobs.complete(
                            &child_id,
                            generation.generation,
                            crate::jobs::JobStatus::Cancelled,
                            Some("subagent admission closed"),
                        );
                        return;
                    }
                };
                if let Err(error) = spawner.dispatch(&child_id, &inbox_id).await {
                    if handle.stop.is_cancelled() || spawner.is_closing() {
                        handle.jobs.complete(
                            &child_id,
                            generation.generation,
                            crate::jobs::JobStatus::Error,
                            Some("subagent runner is closing"),
                        );
                        return;
                    }
                    tracing::warn!(child = %child_id, error = %error, "unable to start queued subagent");
                    start_error = Some(format!("Subagent failed to start: {error}"));
                }
                Some(permit)
            }
        };
        let (state, text) = if let Some(text) = start_error {
            ("error", text)
        } else {
            // Park on the runner's settle notification — the DB is not
            // touched until the child has settled.
            spawner.wait_idle(&child_id).await;
            // A new round already active for this child (a follow-up prompt or
            // a steer landed while it settled) owns the shells it started, so
            // only a settled child is reclaimed. Reclaim precedes delivery so
            // the parent cannot have based a follow-up on this round.
            if !spawner.is_active(&child_id) {
                spawner.reclaim(&child_id).await;
            }
            let Ok(tail) = spawner.settled_tail(&child_id).await else {
                tracing::warn!(child = %child_id, "subagent finished but its transcript is unreadable; dropping notification");
                handle.jobs.complete(
                    &child_id,
                    generation.generation,
                    crate::jobs::JobStatus::Error,
                    Some("subagent transcript is unreadable"),
                );
                return;
            };
            completion_state_text(&tail)
        };
        // The parent may have been deleted while the child ran; the check
        // must precede the publish (a dead parent cannot receive).
        match load_parent(&handle.db, &parent_id).await {
            Ok(Some(_)) => {}
            Ok(None) => {
                tracing::warn!(parent = %parent_id, child = %child_id, "parent session gone; dropping subagent completion");
                handle.jobs.complete(
                    &child_id,
                    generation.generation,
                    crate::jobs::JobStatus::Error,
                    Some("parent session gone"),
                );
                return;
            }
            Err(error) => {
                tracing::warn!(parent = %parent_id, error = %error, "unable to check parent session; dropping subagent completion");
                handle.jobs.complete(
                    &child_id,
                    generation.generation,
                    crate::jobs::JobStatus::Error,
                    Some("unable to check parent session"),
                );
                return;
            }
        }
        // Exclude this watcher from the text, not from wake responsibility.
        let item = completion_item(
            &handle,
            &parent_id,
            &child_id,
            &description,
            state,
            &text,
            NoticeDelivery::Live(_in_flight.registration),
        );
        if !enqueue_completion(&handle, &spawner, &parent_id, &child_id, item).await {
            handle.jobs.complete(
                &child_id,
                generation.generation,
                crate::jobs::JobStatus::Error,
                Some("subagent completion delivery failed"),
            );
        } else {
            handle.jobs.complete(
                &child_id,
                generation.generation,
                match state {
                    STATUS_COMPLETED => crate::jobs::JobStatus::Completed,
                    STATUS_CANCELLED => crate::jobs::JobStatus::Cancelled,
                    _ => crate::jobs::JobStatus::Error,
                },
                // Error and incomplete both carry their reason into the job
                // record: a streak-out child is not a success the parent can
                // file away, and the hint is what the parent acts on.
                (state == STATUS_ERROR || state == STATUS_INCOMPLETE)
                    .then_some(text.as_str()),
            );
        }
        }
    }) {
        tracing::error!(%error, "subagent cleanup watcher registration failed");
        failed_jobs.complete(
            &failed_child_id,
            generation.generation,
            crate::jobs::JobStatus::Error,
            Some("subagent watcher registration failed"),
        );
    }
}

/// The notification's `(state, text)` for a settled child's tail: the envelope
/// attribute and the body the parent reads. Shared by the live watcher and the
/// startup replay so a replayed notice says exactly what it would have said.
fn completion_state_text(tail: &[ox_schema::message::Message]) -> (&'static str, String) {
    match child_outcome(tail) {
        ChildOutcome::Completed => (
            STATUS_COMPLETED,
            final_text(tail)
                .unwrap_or_else(|| "Subagent completed without a text response.".to_owned()),
        ),
        ChildOutcome::Failed(error) => (STATUS_ERROR, format!("Subagent failed: {error}")),
        ChildOutcome::Interrupted => (STATUS_CANCELLED, "Subagent cancelled".to_owned()),
        ChildOutcome::Incomplete => {
            let report = final_text(tail)
                .unwrap_or_else(|| "Subagent stopped without a text response.".to_owned());
            (
                STATUS_INCOMPLETE,
                format!("{report}\n{INCOMPLETE_RESUME_HINT}"),
            )
        }
    }
}

/// Whether a notification is the live watcher's or a replay of one a restart
/// lost. Only the metadata key differs; the parent reads the same envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoticeDelivery {
    Live(u64),
    Backfilled,
}

/// The parent's inbox item for one settled child: the `<subagent>` envelope
/// around a bounded view of the child's report, plus this parent's still
/// outstanding children — which is the parent's own view, so it sits outside
/// the envelope.
fn completion_item(
    handle: &SubagentHandle,
    parent_id: &str,
    child_id: &str,
    description: &str,
    state: &str,
    text: &str,
    delivery: NoticeDelivery,
) -> ox_schema::inbox::Item {
    // The body is child-authored and can be arbitrarily long: keep only a
    // bounded view of it in the parent's context, whose marker names the file
    // holding the full text, then close the envelope.
    let body = child_view(text, child_id, &output_dir(), INJECT_BUDGET);
    let mut wrapper = envelope(child_id, state, Some(description), &body);
    let exclude = match delivery {
        NoticeDelivery::Live(registration) => Some(registration),
        NoticeDelivery::Backfilled => None,
    };
    if let Some(outstanding) = handle.in_flight.outstanding(parent_id, exclude) {
        wrapper.push('\n');
        wrapper.push_str(&outstanding);
    }
    let mut metadata = vec![
        ("source", json!("subagent")),
        ("childID", json!(child_id)),
        ("state", json!(state)),
    ];
    if delivery == NoticeDelivery::Backfilled {
        // Troubleshooting only: whether a notice was replayed is never the
        // delivery key — the child id in the parent's own rows is.
        metadata.push(("backfilled", json!(true)));
    }
    ox_schema::inbox::Item::Synthetic {
        payload: ox_schema::inbox::SyntheticPayload {
            text: wrapper,
            description: Some(description.to_owned()),
            metadata: Some(record(&metadata)),
        },
        delivery: ox_schema::inbox::Delivery::Steer,
    }
}

/// Enqueue one completion into the parent's inbox and wake it. Every failure is
/// warned about and never takes a caller down.
///
/// Answers whether the notice reached the parent's inbox. The wake is
/// best-effort: a queued item already counts as delivered, because the parent
/// reads it on its next turn. A caller that counts replays must count only what
/// this reports, or a swallowed enqueue would be reported as a replay.
async fn enqueue_completion(
    handle: &SubagentHandle,
    spawner: &std::sync::Arc<dyn SubagentSpawner>,
    parent_id: &str,
    child_id: &str,
    item: ox_schema::inbox::Item,
) -> bool {
    let inbox_id = ox_schema::id::id("msg");
    if let Err(error) = handle
        .bus
        .publish(SessionEventData::InboxEnqueued {
            session_id: parent_id.to_owned(),
            inbox_id: inbox_id.clone(),
            item,
        })
        .await
    {
        tracing::warn!(parent = %parent_id, child = %child_id, error = %error, "unable to enqueue subagent completion");
        return false;
    }
    if handle.stop.is_cancelled() || spawner.is_closing() {
        return false;
    }
    if let Err(error) = spawner.dispatch(parent_id, &inbox_id).await {
        tracing::warn!(parent = %parent_id, child = %child_id, error = %error, "unable to wake parent for subagent completion");
        return false;
    }
    true
}

/// A `Record` from literal pairs (the schema's metadata map).
fn record(pairs: &[(&str, serde_json::Value)]) -> ox_schema::support::Record {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

// ---------------------------------------------------------------------------
// Replaying the completions a restart lost
// ---------------------------------------------------------------------------

/// One child session's replay candidacy, as the database reports it.
#[derive(Debug)]
struct PendingChild {
    /// The session that delegated the child.
    parent_id: String,
    /// The child session the notification would be about.
    child_id: String,
    /// The delegation description (the child's session title), which the
    /// envelope repeats as an attribute.
    description: Option<String>,
    /// The child's transcript holds a terminal (`idle`) row, so its turn ended.
    settled: bool,
    /// The parent already has this child's notification — promoted into its
    /// transcript, or still queued in its inbox. Sending it again would report
    /// the same result twice.
    delivered: bool,
    /// The parent session row still exists; a deleted parent cannot receive.
    parent_exists: bool,
    /// The parent's last activity: the replay's recency key.
    parent_activity: i64,
    /// No message row of the parent was created after the child settled, so the
    /// parent is still stopped where it asked for this result.
    ///
    /// Derived from the two transcripts, never stored: a child that settled
    /// while the process was dying left the parent waiting, while a child whose
    /// outcome already reached the parent — a foreground result written by a
    /// version that predates the delivery metadata is the case that motivated
    /// this — has a parent that produced a row after that settle.
    parent_waiting: bool,
}

/// What one startup replays: the children still owed a notification, how many
/// the cap left out, how many had no parent left to tell, and how many parents
/// had already moved on.
#[derive(Debug, Default)]
struct BackfillPlan<'child> {
    due: Vec<&'child PendingChild>,
    /// Eligible children the cap dropped, reported so nothing vanishes in
    /// silence.
    dropped: usize,
    /// Settled, undelivered children whose parent row is gone: undeliverable,
    /// counted so the replay can report what it skipped and why.
    orphaned: usize,
    /// Settled, undelivered children whose parent's transcript moved after the
    /// settle: the parent is not waiting, so a notice would arrive after the
    /// fact. Counted for the same reason as `orphaned`.
    not_waiting: usize,
}

/// The children a restart owes a completion notification: settled, not yet
/// delivered, with a living parent still waiting on them, newest parent
/// activity first, at most [`MAX_BACKFILL`] of them.
///
/// Pure: it decides over facts the caller already read, so the entire
/// selection — settledness, delivery, a missing parent, a parent that moved on,
/// the order, the cap — is testable without a database. The gate comes before
/// the cap, so the newest [`MAX_BACKFILL`] *waiting* parents are served rather
/// than the newest [`MAX_BACKFILL`] candidates of which most had moved on.
///
/// Its only idempotency key is the child id in the parent's own rows: no replay
/// state is stored anywhere. The `delivered` fact covers every path a notice
/// reaches a parent by — a promoted synthetic message, a queued inbox item, and
/// a foreground result whose tool-part metadata names the child — so one child
/// id yields at most one notification, however often this runs.
///
/// Known false negative of the `parent_waiting` gate: a notice lost after the
/// parent produced a row of its own (a user message typed meanwhile, a step that
/// ran while the child was still working) is never replayed. The alternative is
/// announcing outcomes the parent's transcript already accounts for, which is
/// what the gate exists to stop.
#[must_use]
fn backfill_plan(children: &[PendingChild]) -> BackfillPlan<'_> {
    let mut orphaned = 0usize;
    let mut not_waiting = 0usize;
    let mut due: Vec<&PendingChild> = Vec::new();
    for child in children {
        if !child.settled || child.delivered {
            continue;
        }
        if !child.parent_exists {
            orphaned += 1;
            continue;
        }
        if !child.parent_waiting {
            not_waiting += 1;
            continue;
        }
        due.push(child);
    }
    // Newest parent activity first: the parents most likely to still be waiting
    // are the ones that were active when the process died. The child id breaks
    // ties, so the order is total and two replays over one database agree.
    due.sort_by(|left, right| {
        right
            .parent_activity
            .cmp(&left.parent_activity)
            .then_with(|| left.child_id.cmp(&right.child_id))
    });
    let dropped = due.len().saturating_sub(MAX_BACKFILL);
    due.truncate(MAX_BACKFILL);
    BackfillPlan {
        due,
        dropped,
        orphaned,
        not_waiting,
    }
}

/// Every child session, with the facts the replay decision needs: whether its
/// transcript holds a terminal row (`settled`), whether its parent already
/// carries a notification for it (`delivered`), and whether the parent is still
/// stopped where it asked for the result (`parent_waiting`).
///
/// The parent-waiting fact compares two transcripts: the newest `time_created`
/// of any parent message row against the `time_created` of the child's `idle`
/// row. A parent that produced a row at or after the settle has moved on — it
/// wrote a step, a user message, or the idle row ending its turn — while a
/// parent whose rows all predate the settle is still parked on this child.
///
/// The clock is `time_created`, not `time_updated`, because
/// `message_updater::store_assistant` sets `time_updated` from the message's own
/// creation time when it rewrites an assistant row in place. An in-place rewrite
/// therefore moves no clock at all: a tool result settling into the parent's
/// existing assistant row is invisible here, and the row that proves the parent
/// moved on is the one it produced next. The comparison is strict on purpose —
/// a same-millisecond tie is unreadable, and a parent not provably waiting is a
/// parent the replay does not wake.
///
/// `delivered` is read from the authoritative rows — a synthetic message in the
/// parent's transcript (a delivered notice), a synthetic inbox item still
/// queued (a notice waiting for the parent's next turn), or a foreground tool
/// result whose metadata names the child (the parent already holds that
/// outcome). The first two are cheap indexed lookups in this query; the
/// foreground fact needs a transcript JSON scan and is filled in afterwards,
/// only for children that pass every other gate. A parent row that is gone
/// reports `parent_exists = false` rather
/// than disappearing from the result, so the decision stays in [`backfill_plan`].
///
/// The `WHERE` clause only narrows the rows: a child with no `idle` row can
/// never be due, so it need not be materialized. The settled decision itself
/// stays in [`backfill_plan`].
///
const PENDING_CHILDREN_SQL: &str = "\
    SELECT c.id, c.parent_id, c.title, p.id IS NOT NULL, COALESCE(p.time_updated, 0), \
           COALESCE((SELECT MAX(a.time_created) FROM session_message a \
                      WHERE a.session_id = c.parent_id), 0) \
             < COALESCE((SELECT MAX(s.time_created) FROM session_message s \
                          WHERE s.session_id = c.id AND s.type = 'idle'), 0), \
           EXISTS (SELECT 1 FROM session_message m \
                    WHERE m.session_id = c.id AND m.type = 'idle'), \
           EXISTS (SELECT 1 FROM session_message n \
                    WHERE n.session_id = c.parent_id AND n.type = 'synthetic' \
                      AND json_extract(n.data, '$.metadata.source') = 'subagent' \
                      AND json_extract(n.data, '$.metadata.childID') = c.id) \
        OR EXISTS (SELECT 1 FROM session_inbox i \
                    WHERE i.session_id = c.parent_id AND i.type = 'synthetic' \
                      AND json_extract(i.payload, '$.metadata.source') = 'subagent' \
                      AND json_extract(i.payload, '$.metadata.childID') = c.id) \
      FROM session_v2 c \
      LEFT JOIN session_v2 p ON p.id = c.parent_id \
     WHERE c.parent_id IS NOT NULL \
       AND EXISTS (SELECT 1 FROM session_message s \
                    WHERE s.session_id = c.id AND s.type = 'idle')";

/// The foreground delivery fact for one child. Its statuses are exactly
/// [`STATUS_COMPLETED`], [`STATUS_ERROR`] and [`STATUS_CANCELLED`]: a
/// [`STATUS_INCOMPLETE`] joins them — a streak-out foreground result is a
/// delivered outcome the parent already holds, so the replay must not
/// re-notify it as a background completion. A
/// `running`/`queued` hand-off names the child too, but its watcher still owes
/// the notice. `json_each` materializes the parent's transcript JSON, so this
/// must stay out of the all-children query above.
const FOREGROUND_DELIVERY_SQL: &str = "\
    SELECT 1 FROM session_message t, json_each(t.data, '$.content') AS part \
     WHERE t.session_id = ?1 AND t.type = 'assistant' \
       AND json_extract(part.value, '$.type') = 'tool' \
       AND json_extract(part.value, '$.state.metadata.sessionID') = ?2 \
       AND json_extract(part.value, '$.state.metadata.status') \
           IN ('completed', 'error', 'cancelled', 'incomplete') \
     LIMIT 1";

/// Read every child session's replay candidacy. Read-only, and quiet about
/// nothing: a database error is the caller's to warn about.
async fn pending_children(db: &ox_db::Db) -> Result<Vec<PendingChild>, String> {
    let conn = db.acquire().await.map_err(|error| error.to_string())?;
    let mut stmt = conn
        .prepare(PENDING_CHILDREN_SQL)
        .await
        .map_err(|error| error.to_string())?;
    let mut rows = stmt.query(()).await.map_err(|error| error.to_string())?;
    let mut children: Vec<PendingChild> = Vec::new();
    while let Some(row) = rows.next().await.map_err(|error| error.to_string())? {
        children.push(PendingChild {
            child_id: row.get::<String>(0).map_err(|error| error.to_string())?,
            parent_id: row.get::<String>(1).map_err(|error| error.to_string())?,
            description: row
                .get::<Option<String>>(2)
                .map_err(|error| error.to_string())?,
            parent_exists: row.get::<i64>(3).map_err(|error| error.to_string())? != 0,
            parent_activity: row.get::<i64>(4).map_err(|error| error.to_string())?,
            parent_waiting: row.get::<i64>(5).map_err(|error| error.to_string())? != 0,
            settled: row.get::<i64>(6).map_err(|error| error.to_string())? != 0,
            delivered: row.get::<i64>(7).map_err(|error| error.to_string())? != 0,
        });
    }
    // A foreground result settles into the parent's existing assistant row, so
    // it moves no clock the `parent_waiting` gate can see. Check it only for a
    // child that can still be due — settled, not yet notified, with a living
    // parent still waiting — rather than rescanning every parent's transcript
    // for every child that ever ran. On a database whose parents all moved on,
    // this loop is empty.
    let mut foreground = conn
        .prepare(FOREGROUND_DELIVERY_SQL)
        .await
        .map_err(|error| error.to_string())?;
    for child in &mut children {
        if !child.settled || child.delivered || !child.parent_exists || !child.parent_waiting {
            continue;
        }
        child.delivered = ox_db::optional(
            &mut foreground,
            (child.parent_id.clone(), child.child_id.clone()),
        )
        .await
        .map_err(|error| error.to_string())?
        .is_some();
    }
    Ok(children)
}

impl SubagentHandle {
    /// Replay the child completions a restart lost: children that settled while
    /// the previous process was going down, whose notification never reached
    /// the parent. Spawned once from the server's startup path, after the
    /// runner attached itself, so recovery never delays the listener.
    ///
    /// Each replay publishes the same envelope and inbox item the live watcher
    /// would have, marked `backfilled` for troubleshooting, and wakes the
    /// parent. A child the parent already accounts for is skipped, and so is one
    /// whose parent's transcript moved after the child settled — the parent is
    /// no longer parked on that result — so running this twice notifies once.
    /// Every failure — a missing runner, an unreadable database, an unreadable
    /// child transcript, a parent that vanished — warns and moves on: startup
    /// recovery must never keep the server from serving.
    ///
    /// Deliberate blind spots: a child that died mid-turn with the process is
    /// not replayed (no terminal row, so no honest outcome to report); a notice
    /// the user cancelled while it was still queued comes back (a cancellation
    /// leaves no trace outside the event log, which is replay history, not
    /// state); a child that was resumed, whose *second* notice was lost, is not
    /// replayed either — the judgement is per child id, and the first round
    /// already named it; and a notice lost after the parent wrote a row of its
    /// own (see [`backfill_plan`]) stays lost. Re-notifying either of the last
    /// two would need per-round delivery state, which is exactly what this
    /// design refuses to store.
    pub async fn backfill_completions(&self) {
        let Some(spawner) = self.spawner().cloned() else {
            tracing::warn!("subagent runner not attached; skipping the completion replay");
            return;
        };
        let children = match pending_children(&self.db).await {
            Ok(children) => children,
            Err(error) => {
                tracing::warn!(error = %error, "unable to read child sessions; skipping the completion replay");
                return;
            }
        };
        let plan = backfill_plan(&children);
        if plan.dropped > 0 {
            tracing::warn!(
                dropped = plan.dropped,
                cap = MAX_BACKFILL,
                "more subagent completions are owed than one startup replays"
            );
        }
        if plan.orphaned > 0 {
            tracing::warn!(
                orphaned = plan.orphaned,
                "settled subagents have no parent session left; their notices are unreachable"
            );
        }
        if plan.not_waiting > 0 {
            // Not a fault: these are outcomes the parent's own transcript
            // already moved past, most of them foreground results written
            // before the delivery metadata existed. Logged so an operator
            // wondering about a missing notice has the count.
            tracing::info!(
                moved_on = plan.not_waiting,
                "settled subagents whose parent already moved on; not replaying their notices"
            );
        }
        let mut replayed = 0usize;
        for child in plan.due {
            let tail = match spawner.settled_tail(&child.child_id).await {
                Ok(tail) => tail,
                Err(error) => {
                    tracing::warn!(
                        parent = %child.parent_id,
                        child = %child.child_id,
                        error = %error,
                        "unable to read the settled subagent's tail; skipping its replay"
                    );
                    continue;
                }
            };
            // The database said the child has a terminal row; the read that
            // carries the report must agree, or there is no outcome to report.
            if !tail
                .iter()
                .any(|message| matches!(message, ox_schema::message::Message::Idle { .. }))
            {
                tracing::warn!(child = %child.child_id, "settled subagent has no terminal row; skipping its replay");
                continue;
            }
            let (state, text) = completion_state_text(&tail);
            let description = child
                .description
                .clone()
                .unwrap_or_else(|| child.child_id.clone());
            let item = completion_item(
                self,
                &child.parent_id,
                &child.child_id,
                &description,
                state,
                &text,
                NoticeDelivery::Backfilled,
            );
            if enqueue_completion(self, &spawner, &child.parent_id, &child.child_id, item).await {
                replayed += 1;
            }
        }
        if replayed > 0 {
            tracing::info!(replayed, "replayed subagent completions a restart lost");
        }
    }
}

/// Ancestor hops from `session_id` up the `parent_id` chain. A root session is
/// `0`; an unknown session is also `0` (nothing to nest under). A chain that
/// does not terminate within [`MAX_DEPTH_WALK`] hops is an error (a corrupt
/// cycle), not a saturating count — the fuse must fail closed for any
/// configured depth limit.
async fn nesting_depth(db: &ox_db::Db, session_id: &str) -> Result<usize, String> {
    let conn = db.acquire().await.map_err(|error| error.to_string())?;
    let mut stmt = conn
        .prepare("SELECT parent_id FROM session_v2 WHERE id = ?1")
        .await
        .map_err(|error| error.to_string())?;
    let mut current = session_id.to_owned();
    let mut depth = 0usize;
    while depth < MAX_DEPTH_WALK {
        let Some(row) = ox_db::optional(&mut stmt, (current.clone(),))
            .await
            .map_err(|error| error.to_string())?
        else {
            break;
        };
        let Some(parent) = row
            .get::<Option<String>>(0)
            .map_err(|error| error.to_string())?
        else {
            break;
        };
        depth += 1;
        current = parent;
    }
    if depth >= MAX_DEPTH_WALK {
        return Err(format!(
            "session parent chain does not terminate within {MAX_DEPTH_WALK} hops (corrupt cycle?)"
        ));
    }
    Ok(depth)
}

async fn load_parent(db: &ox_db::Db, session_id: &str) -> Result<Option<ParentTuple>, String> {
    let conn = db.acquire().await.map_err(|error| error.to_string())?;
    let mut stmt = conn
        .prepare(
            "SELECT project_id, directory, workspace_id, path, model
             FROM session_v2 WHERE id = ?1",
        )
        .await
        .map_err(|error| error.to_string())?;
    let row = ox_db::optional(&mut stmt, (session_id,))
        .await
        .map_err(|error| error.to_string())?;
    let Some(row) = row else {
        return Ok(None);
    };
    let model = row
        .get::<Option<String>>(4)
        .map_err(|error| error.to_string())?
        .as_deref()
        .map(serde_json::from_str::<ModelRef>)
        .transpose()
        .map_err(|error| error.to_string())?;
    Ok(Some((
        row.get::<String>(0).map_err(|error| error.to_string())?,
        row.get::<String>(1).map_err(|error| error.to_string())?,
        row.get::<Option<String>>(2)
            .map_err(|error| error.to_string())?,
        row.get::<Option<String>>(3)
            .map_err(|error| error.to_string())?,
        model,
    )))
}

#[derive(Debug)]
struct ChildConfig {
    parent_id: Option<String>,
    agent: Option<String>,
    model: Option<ModelRef>,
}

/// The persisted agent and model of a resume target.
async fn load_child_config(
    db: &ox_db::Db,
    session_id: &str,
) -> Result<Option<ChildConfig>, String> {
    let conn = db.acquire().await.map_err(|error| error.to_string())?;
    let mut stmt = conn
        .prepare("SELECT parent_id, agent, model FROM session_v2 WHERE id = ?1")
        .await
        .map_err(|error| error.to_string())?;
    let row = ox_db::optional(&mut stmt, (session_id,))
        .await
        .map_err(|error| error.to_string())?;
    let Some(row) = row else {
        return Ok(None);
    };
    let model = row
        .get::<Option<String>>(2)
        .map_err(|error| error.to_string())?
        .as_deref()
        .map(serde_json::from_str::<ModelRef>)
        .transpose()
        .map_err(|error| error.to_string())?;
    Ok(Some(ChildConfig {
        parent_id: row
            .get::<Option<String>>(0)
            .map_err(|error| error.to_string())?,
        agent: row
            .get::<Option<String>>(1)
            .map_err(|error| error.to_string())?,
        model,
    }))
}

/// The `parent_id` of a session row: the outer `None` means the session is
/// unknown, the inner `None` that the row has no parent (a root session).
/// A root must read as "known but parentless" so a resume target that is a
/// root is rejected as not-a-child, not as not-found.
async fn load_child_parent(
    db: &ox_db::Db,
    session_id: &str,
) -> Result<Option<Option<String>>, String> {
    Ok(load_child_config(db, session_id)
        .await?
        .map(|config| config.parent_id))
}

/// The child's settle state, decided from persisted traces only — no new
/// state is invented for it.
#[derive(Debug, PartialEq, Eq)]
enum ChildOutcome {
    /// Turn ended clean: fold the final message.
    Completed,
    /// Turn failed: keep the child's sessionID visible so the model can resume.
    Failed(String),
    /// Child was interrupted (e.g. directly through the API).
    Interrupted,
    /// Turn ended clean but its goal streak ran out without a verdict: the
    /// final message is a stall report, not a result. The parent resumes the
    /// same session once instead of trusting it.
    Incomplete,
}

/// Read the settle state off the transcript's trailing `idle` row. A
/// transcript with no idle row reads as completed.
fn child_outcome(messages: &[ox_schema::message::Message]) -> ChildOutcome {
    use ox_schema::message::{IdleOutcome, Message};
    match messages.iter().rev().find_map(|message| match message {
        Message::Idle { outcome, error, .. } => Some((*outcome, error)),
        _ => None,
    }) {
        // The exhaustion marker outranks a clean idle: the drain writes both
        // on a streak-out turn, and the marker is the honest verdict.
        _ if goal_exhausted(messages) => ChildOutcome::Incomplete,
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

/// Whether the tail carries the drain's goal-exhaustion marker. The key is
/// the engine's producer constant (`goal::GOAL_EXHAUSTED_MARKER`); ox-tools
/// cannot import the engine, so the literal is duplicated here and pinned by
/// an engine-side test that the two agree.
fn goal_exhausted(messages: &[ox_schema::message::Message]) -> bool {
    const GOAL_EXHAUSTED_MARKER: &str = "goal_exhausted";
    messages.iter().any(|message| {
        let ox_schema::message::Message::Synthetic { metadata, .. } = message else {
            return false;
        };
        metadata
            .as_ref()
            .and_then(|record| record.get(GOAL_EXHAUSTED_MARKER))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    })
}

/// Whether `message` can carry a child's final reply: an assistant row
/// without an error and with at least one non-blank text part. The engine's
/// settle-tail read keeps the newest such row; [`final_text`] reads it.
#[must_use]
pub fn is_final_reply(message: &ox_schema::message::Message) -> bool {
    reply_text(message).is_some()
}

/// The non-blank text parts of an error-free assistant row, joined.
fn reply_text(message: &ox_schema::message::Message) -> Option<String> {
    use ox_schema::message::{AssistantContent, Message};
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

/// The newest completed assistant text, whole (no preview) — the notification
/// body for background completions, matching upstream's completion text.
fn final_text(messages: &[ox_schema::message::Message]) -> Option<String> {
    messages.iter().rev().find_map(reply_text)
}

/// Where this process spills oversized child output. One directory for both
/// delivery paths, so live and replayed notices use the same layout.
fn output_dir() -> std::path::PathBuf {
    ox_core::config::ox_home().join(SUBAGENT_OUTPUT_DIR)
}

/// The parent-facing view of a child's report: byte-identical to `full` when it
/// fits `budget`, otherwise its head and tail around a marker naming where the
/// whole text was spilled.
///
/// Both delivery paths go through here — the foreground fold and the background
/// notification — so a report is cut, spilled and described in exactly one way,
/// and the child's stored transcript keeps every byte regardless.
#[must_use]
fn child_view<'text>(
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
pub fn spill_dir(child_id: &str) -> std::path::PathBuf {
    output_dir().join(child_id)
}

/// Remove all spilled reports for a deleted child session. Repeated cleanup is
/// successful whether or not the child ever produced a report.
pub fn purge_spill(child_id: &str) -> std::io::Result<()> {
    match std::fs::remove_dir_all(spill_dir(child_id)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Spill `full` to a unique report under `output_dir/<child>/` and describe
/// what the view kept: the content byte counts, the absolute path of the full
/// text (the parent model opens it with `read`), and the child session to
/// resume instead.
///
/// A failed write says so rather than naming a path: a marker that points at a
/// file the parent cannot open spends a turn discovering that. The background
/// path has no other channel to the full text — the parent cannot read a child's
/// transcript through `ctx_search`, which is scoped to the caller's own session.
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

/// Publish one immutable report. Writing a sibling temporary file and renaming
/// it keeps concurrent readers from ever observing a partial report.
fn publish_spill(
    full: &str,
    child_id: &str,
    output_dir: &Path,
) -> std::io::Result<std::path::PathBuf> {
    create_private_dir(output_dir)?;
    let child_dir = output_dir.join(child_id);
    create_private_dir(&child_dir)?;
    let delivery_id = ox_schema::id::id("notice");
    let path = child_dir.join(format!("{delivery_id}.md"));
    let temporary = child_dir.join(format!(".{delivery_id}.tmp"));
    let result = write_private_file(&temporary, full)
        .and_then(|()| std::fs::rename(&temporary, &path))
        .map(|()| path);
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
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
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn write_private_file(path: &Path, full: &str) -> std::io::Result<()> {
    use std::io::Write;

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(full.as_bytes())
}

/// Wrap child output in the `<subagent>` envelope the parent model reads.
/// The body and description are child-controlled, so both are escaped: a
/// body containing `</subagent>` must not close the envelope early.
fn envelope(child_id: &str, state: &str, description: Option<&str>, body: &str) -> String {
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

/// Escape `&`, `<`, `>` for element text; borrows when nothing needs escaping.
fn escape_text(raw: &str) -> Cow<'_, str> {
    escape(raw, |c| matches!(c, '&' | '<' | '>'))
}

/// Escape element-text characters plus `"` for a double-quoted attribute.
fn escape_attr(raw: &str) -> Cow<'_, str> {
    escape(raw, |c| matches!(c, '&' | '<' | '>' | '"'))
}

fn escape(raw: &str, needs_escape: fn(char) -> bool) -> Cow<'_, str> {
    let Some(first) = raw.find(needs_escape) else {
        return Cow::Borrowed(raw);
    };
    let mut out = String::with_capacity(raw.len() + 16);
    out.push_str(&raw[..first]);
    for c in raw[first..].chars() {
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

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use ox_core::event_bus::EventBus;
    use ox_schema::event::SessionEventData;
    use ox_schema::message::{
        AssistantContent, AssistantMessage, AssistantTime, IdleOutcome, Message, TimeCreated,
    };
    use ox_schema::support::{FinishReason, LocationRef, ModelRef, SessionMetadata};

    use super::*;
    use crate::agent;
    use crate::contract::{AdmissionGate, Closing, ExecutionAdmission};
    use crate::jobs::Jobs;

    struct StubSpawner {
        admit: bool,
        never_idles: bool,
        cancel_on_idle: Option<CancellationToken>,
        active: AtomicBool,
        dispatches: AtomicUsize,
        interrupts: AtomicUsize,
        reclaims: AtomicUsize,
        tail: Vec<Message>,
    }

    impl StubSpawner {
        fn new(admit: bool, tail: Vec<Message>) -> Arc<Self> {
            Arc::new(Self {
                admit,
                never_idles: false,
                cancel_on_idle: None,
                active: AtomicBool::new(false),
                dispatches: AtomicUsize::new(0),
                interrupts: AtomicUsize::new(0),
                reclaims: AtomicUsize::new(0),
                tail,
            })
        }

        fn never_idles(admit: bool, cancel_on_idle: CancellationToken) -> Arc<Self> {
            Arc::new(Self {
                admit,
                never_idles: true,
                cancel_on_idle: Some(cancel_on_idle),
                active: AtomicBool::new(false),
                dispatches: AtomicUsize::new(0),
                interrupts: AtomicUsize::new(0),
                reclaims: AtomicUsize::new(0),
                tail: settled_review("APPROVED"),
            })
        }

        /// Make the stub report a new round for every session, the way a
        /// follow-up prompt or a steer landing while the child settles does.
        fn set_active(&self, active: bool) {
            self.active.store(active, Ordering::Relaxed);
        }
    }

    impl SubagentSpawner for StubSpawner {
        fn try_admit(&self) -> Result<ExecutionAdmission, Closing> {
            if self.admit {
                AdmissionGate::default().try_admit()
            } else {
                Err(Closing)
            }
        }

        fn is_closing(&self) -> bool {
            false
        }

        fn dispatch<'a>(
            &'a self,
            _session_id: &'a str,
            _inbox_id: &'a str,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>> {
            self.dispatches.fetch_add(1, Ordering::Relaxed);
            Box::pin(async { Ok(()) })
        }

        fn is_active(&self, _session_id: &str) -> bool {
            self.active.load(Ordering::Relaxed)
        }

        fn wait_idle<'a>(&'a self, _session_id: &'a str) -> WaitIdle<'a> {
            if self.never_idles {
                if let Some(token) = &self.cancel_on_idle {
                    token.cancel();
                }
                Box::pin(std::future::pending())
            } else {
                Box::pin(async {})
            }
        }

        fn interrupt(&self, _session_id: &str) -> bool {
            self.interrupts.fetch_add(1, Ordering::Relaxed);
            false
        }

        fn reclaim<'a>(&'a self, _session_id: &'a str) -> Reclaim<'a> {
            Box::pin(async move {
                self.reclaims.fetch_add(1, Ordering::Relaxed);
            })
        }

        fn settled_tail<'a>(&'a self, _session_id: &'a str) -> SettledTail<'a> {
            let tail = self.tail.clone();
            Box::pin(async move { Ok(tail) })
        }

        fn resolve_model(&self, model: &ModelRef) -> Result<ModelRef, String> {
            Ok(model.clone())
        }
    }

    async fn seed_session(bus: &EventBus, session_id: &str, parent_id: Option<&str>) {
        bus.publish(SessionEventData::SessionCreated {
            session_id: session_id.to_owned(),
            project_id: "proj".to_owned(),
            location: LocationRef {
                directory: "/tmp".to_owned(),
                workspace_id: None,
            },
            subpath: None,
            parent_id: parent_id.map(ToOwned::to_owned),
            slug: ox_schema::slug::create(),
            title: None,
            agent: None,
            model: None,
            metadata: Some(SessionMetadata::default()),
            permissions: None,
            version: env!("CARGO_PKG_VERSION").to_owned(),
        })
        .await
        .expect("seed session");
    }

    async fn child_count(db: &ox_db::Db, parent_id: &str) -> usize {
        let conn = db.acquire().await.expect("database connection");
        let mut stmt = conn
            .prepare("SELECT COUNT(*) FROM session_v2 WHERE parent_id = ?1")
            .await
            .expect("count statement");
        let row = ox_db::optional(&mut stmt, (parent_id,))
            .await
            .expect("count query")
            .expect("COUNT always returns a row");
        row.get::<i64>(0).expect("count value") as usize
    }

    fn review_agent() -> &'static Agent {
        agent::get(agent::REVIEW_AGENT).expect("review agent exists")
    }

    fn settled_review(text: &str) -> Vec<Message> {
        vec![
            Message::Assistant(Box::new(AssistantMessage {
                id: "msg_review".to_owned(),
                metadata: None,
                time: AssistantTime {
                    created: 1,
                    streamed: None,
                    completed: Some(2),
                },
                agent: agent::REVIEW_AGENT.to_owned(),
                model: ModelRef {
                    id: "review-model".to_owned(),
                    provider_id: "provider".to_owned(),
                    variant: None,
                },
                content: vec![AssistantContent::Text {
                    text: text.to_owned(),
                    state: None,
                }],
                snapshot: None,
                finish: Some(FinishReason::Stop),
                raw_finish: None,
                provider_state: None,
                cost: None,
                tokens: None,
                error: None,
                retry: None,
            })),
            Message::Idle {
                id: "msg_idle".to_owned(),
                metadata: None,
                time: TimeCreated { created: 3 },
                outcome: IdleOutcome::Succeeded,
                error: None,
            },
        ]
    }

    #[tokio::test]
    async fn run_child_without_spawner_rejects_without_a_session() {
        let db = ox_db::Db::open_in_memory().await.expect("in-memory db");
        let bus = EventBus::new(db.clone());
        seed_session(&bus, "ses_root", None).await;
        let handle = SubagentHandle::new(db.clone(), bus, 1, Arc::new(Jobs::default()));

        let error = handle
            .run_child(
                "ses_root",
                review_agent(),
                "review",
                "brief",
                &CancellationToken::new(),
            )
            .await
            .expect_err("no runner attached");

        assert!(error.contains("runner"), "{error}");
        assert_eq!(child_count(&db, "ses_root").await, 0);
    }

    #[tokio::test]
    async fn run_child_without_a_slot_rejects_immediately() {
        let db = ox_db::Db::open_in_memory().await.expect("in-memory db");
        let bus = EventBus::new(db.clone());
        seed_session(&bus, "ses_root", None).await;
        let handle = SubagentHandle::new(db.clone(), bus.clone(), 1, Arc::new(Jobs::default()));
        let spawner = StubSpawner::new(true, settled_review("APPROVED"));
        let attached: Arc<dyn SubagentSpawner> = spawner.clone();
        handle.attach(attached);
        let _permit = try_slot(&handle.slots, &CancellationToken::new()).expect("the only slot");

        let error = handle
            .run_child(
                "ses_root",
                review_agent(),
                "review",
                "brief",
                &CancellationToken::new(),
            )
            .await
            .expect_err("no slot available");

        assert!(error.contains("Capacity"), "{error}");
        assert_eq!(spawner.dispatches.load(Ordering::Relaxed), 0);
        assert_eq!(child_count(&db, "ses_root").await, 0);
    }

    #[tokio::test]
    async fn run_child_with_closed_admission_rejects_without_a_session() {
        let db = ox_db::Db::open_in_memory().await.expect("in-memory db");
        let bus = EventBus::new(db.clone());
        seed_session(&bus, "ses_root", None).await;
        let handle = SubagentHandle::new(db.clone(), bus.clone(), 1, Arc::new(Jobs::default()));
        let spawner = StubSpawner::new(false, settled_review("APPROVED"));
        let attached: Arc<dyn SubagentSpawner> = spawner.clone();
        handle.attach(attached);

        let error = handle
            .run_child(
                "ses_root",
                review_agent(),
                "review",
                "brief",
                &CancellationToken::new(),
            )
            .await
            .expect_err("admission closed");

        assert!(error.contains("admission"), "{error}");
        assert_eq!(spawner.dispatches.load(Ordering::Relaxed), 0);
        assert_eq!(child_count(&db, "ses_root").await, 0);
    }

    #[tokio::test]
    async fn run_child_reviews_a_subagent_parent() {
        let db = ox_db::Db::open_in_memory().await.expect("in-memory db");
        let bus = EventBus::new(db.clone());
        seed_session(&bus, "ses_root", None).await;
        seed_session(&bus, "ses_child", Some("ses_root")).await;
        let handle = SubagentHandle::new(db.clone(), bus.clone(), 1, Arc::new(Jobs::default()));
        let verdict = "APPROVED\nPASS: criterion one";
        let spawner = StubSpawner::new(true, settled_review(verdict));
        let attached: Arc<dyn SubagentSpawner> = spawner.clone();
        handle.attach(attached);

        let text = handle
            .run_child(
                "ses_child",
                review_agent(),
                "review",
                "brief",
                &CancellationToken::new(),
            )
            .await
            .expect("a subagent's stop is reviewable");

        assert_eq!(text, verdict);
        assert_eq!(spawner.dispatches.load(Ordering::Relaxed), 1);
        assert_eq!(child_count(&db, "ses_child").await, 1);
    }

    #[tokio::test]
    async fn run_child_returns_the_whole_settled_text() {
        let db = ox_db::Db::open_in_memory().await.expect("in-memory db");
        let bus = EventBus::new(db.clone());
        seed_session(&bus, "ses_root", None).await;
        let mut events = bus.subscribe();
        let handle = SubagentHandle::new(db.clone(), bus, 1, Arc::new(Jobs::default()));
        let verdict = "APPROVED\nPASS: criterion one\nPASS: criterion two";
        let spawner = StubSpawner::new(true, settled_review(verdict));
        let attached: Arc<dyn SubagentSpawner> = spawner.clone();
        handle.attach(attached);

        let text = handle
            .run_child(
                "ses_root",
                review_agent(),
                "independent review",
                "review the diff",
                &CancellationToken::new(),
            )
            .await
            .expect("settled review");

        assert_eq!(text, verdict);
        assert_eq!(spawner.dispatches.load(Ordering::Relaxed), 1);
        assert_eq!(
            spawner.reclaims.load(Ordering::Relaxed),
            1,
            "a settled child's background work is reclaimed exactly once"
        );
        assert_eq!(child_count(&db, "ses_root").await, 1);
        let mut saw_prompt = false;
        while let Ok(event) = events.try_recv() {
            if let SessionEventData::InboxEnqueued {
                session_id, item, ..
            } = event.parse_typed().data
                && session_id != "ses_root"
                && let ox_schema::inbox::Item::User { payload, .. } = item
            {
                assert_eq!(
                    payload.prompt.text,
                    format!("{SPAWN_PREFIX}review the diff")
                );
                saw_prompt = true;
            }
        }
        assert!(
            saw_prompt,
            "child prompt was enqueued with the spawn contract"
        );
    }

    #[tokio::test]
    async fn run_child_skips_reclaim_while_a_new_round_is_active() {
        let db = ox_db::Db::open_in_memory().await.expect("in-memory db");
        let bus = EventBus::new(db.clone());
        seed_session(&bus, "ses_root", None).await;
        let handle = SubagentHandle::new(db.clone(), bus, 1, Arc::new(Jobs::default()));
        let verdict = "APPROVED\nPASS: criterion one";
        let spawner = StubSpawner::new(true, settled_review(verdict));
        spawner.set_active(true);
        let attached: Arc<dyn SubagentSpawner> = spawner.clone();
        handle.attach(attached);

        let text = handle
            .run_child(
                "ses_root",
                review_agent(),
                "review",
                "brief",
                &CancellationToken::new(),
            )
            .await
            .expect("a settled review is still returned");

        assert_eq!(text, verdict);
        assert_eq!(
            spawner.reclaims.load(Ordering::Relaxed),
            0,
            "a new round owns the shells it started, so the settle reclaim must not stop them"
        );
    }

    #[tokio::test]
    async fn run_child_interrupts_the_child_on_cancellation() {
        let db = ox_db::Db::open_in_memory().await.expect("in-memory db");
        let bus = EventBus::new(db.clone());
        seed_session(&bus, "ses_root", None).await;
        let handle = SubagentHandle::new(db.clone(), bus, 1, Arc::new(Jobs::default()));
        let cancellation = CancellationToken::new();
        let spawner = StubSpawner::never_idles(true, cancellation.clone());
        let attached: Arc<dyn SubagentSpawner> = spawner.clone();
        handle.attach(attached);

        let error = handle
            .run_child("ses_root", review_agent(), "review", "brief", &cancellation)
            .await
            .expect_err("cancelled child");

        assert!(error.contains("cancellation"), "{error}");
        assert_eq!(spawner.interrupts.load(Ordering::Relaxed), 1);
        assert_eq!(
            spawner.reclaims.load(Ordering::Relaxed),
            1,
            "a cancelled round reclaims its background work unconditionally"
        );
    }

    #[tokio::test]
    async fn completion_watcher_reclaims_the_childs_background_work() {
        let db = ox_db::Db::open_in_memory().await.expect("in-memory db");
        let bus = EventBus::new(db.clone());
        seed_session(&bus, "ses_root", None).await;
        seed_session(&bus, "ses_child", Some("ses_root")).await;
        let mut events = bus.subscribe();
        let jobs = Arc::new(Jobs::default());
        let generation =
            jobs.register_running("ses_child", "ses_child", "subagent", "review", None);
        let handle = Arc::new(SubagentHandle::new(db.clone(), bus, 1, Arc::clone(&jobs)));
        let spawner = StubSpawner::new(true, settled_review("APPROVED"));
        let attached: Arc<dyn SubagentSpawner> = spawner.clone();
        handle.attach(attached);

        spawn_completion_watcher(
            Arc::clone(&handle),
            "ses_root".to_owned(),
            "ses_child".to_owned(),
            "review".to_owned(),
            WatcherStart::Running(None),
            generation,
        );

        // Bounded wait on the bus, not polling: the notice the parent reads is
        // the last thing the watcher does, so seeing it proves reclaim already
        // ran.
        let noticed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let Ok(event) = events.recv().await else {
                    return false;
                };
                if let SessionEventData::InboxEnqueued { session_id, .. } = event.parse_typed().data
                    && session_id == "ses_root"
                {
                    return true;
                }
            }
        })
        .await
        .expect("the parent is told the child settled");
        assert!(noticed, "the completion reached the parent's inbox");
        assert_eq!(
            spawner.reclaims.load(Ordering::Relaxed),
            1,
            "the watcher reclaims a settled child before it delivers"
        );
    }

    fn exhausted_tail(text: &str) -> Vec<Message> {
        let mut tail = settled_review(text);
        let mut metadata = ox_schema::support::Record::new();
        metadata.insert("goal_exhausted".to_owned(), serde_json::Value::Bool(true));
        tail.push(Message::Synthetic {
            id: "msg_exhausted".to_owned(),
            metadata: Some(metadata),
            time: TimeCreated { created: 4 },
            text: String::new(),
            description: Some("Goal not met".to_owned()),
        });
        tail
    }

    #[test]
    fn streak_out_child_is_incomplete_not_completed() {
        let tail = exhausted_tail("Step 79 batch: working on it");
        assert_eq!(
            child_outcome(&tail),
            ChildOutcome::Incomplete,
            "a streak-out child's clean idle must not read as completion"
        );
        let (state, text) = completion_state_text(&tail);
        assert_eq!(state, STATUS_INCOMPLETE);
        assert!(
            text.contains("Continue this same session"),
            "the parent must be told to resume once: {text}"
        );
    }

    #[test]
    fn completed_child_stays_completed_without_the_marker() {
        let tail = settled_review("APPROVED");
        assert_eq!(child_outcome(&tail), ChildOutcome::Completed);
        let (state, _) = completion_state_text(&tail);
        assert_eq!(state, STATUS_COMPLETED);
    }
}
