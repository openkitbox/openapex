//! `subagent`: spawn or steer a child session in the background and deliver
//! its completion notice into the parent's inbox when it settles.

mod backfill;
mod input;
mod output;
mod registry;
mod tool;
mod watcher;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::Ordering;

use ox_core::event_bus::EventBus;
use ox_db::Db;
use ox_schema::event::SessionEventData;
use ox_schema::inbox::{Delivery, Item, UNATTENDED_KEY, UNATTENDED_RULES_KEY, UserPayload};
use ox_schema::message::Message;
use ox_schema::permission::Rule;
use ox_schema::support::{ModelRef, Prompt, Record};
use ox_schema::wire::ToolDef;
use serde_json::{Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError};
use tokio_util::sync::CancellationToken;

use crate::agent::Agent;
use crate::contract::{Closing, ExecutionAdmission, TaskOwner, Tool, ToolContext, ToolOutput};
use crate::jobs::Jobs;
use crate::session_ops::{
    AgentConstraint, ChildMetadataPolicy, ChildModelPolicy, ChildPermissionsPolicy,
    ChildSessionSpec, CreateChildError, create_child_session,
};

pub use output::{is_final_reply, purge_spill, spill_dir};

/// Model-facing text when the parent's turn is interrupted while it waits.
const CANCELLED_SENTINEL: &str = "(subagent cancelled by user interrupt)";

/// Context prepended to a fresh child's first prompt.
const SPAWN_PREFIX: &str = "You are a subagent spawned by another session.\nDo not call the question tool; the user cannot see forms from a subagent.\nYour final message is the only thing the parent session receives; make it self-contained.\nBegin the final message with the outcome, then the evidence for it, then open questions or caveats.\nReport only verification you actually performed; state explicitly what you did not verify.\nDo not poll or sleep; when blocked on a background task, say so in the final message and end the turn.\nWork only within the assigned task; do not modify files outside it.\nBackground commands are stopped when your round ends; run long commands in the foreground. The shell tool's automatic wake-up notice does not apply to subagents.\n";

/// Context prepended when steering a child that is currently running or queued.
const STEER_PREFIX: &str = "New instructions sent by the parent session while you were working on this task. Take them into account for your remaining steps; this message does not end your task:\n\n";

/// The engine capabilities a child session needs.
pub trait SubagentSpawner: Send + Sync {
    fn try_admit(&self) -> Result<ExecutionAdmission, Closing>;
    fn is_closing(&self) -> bool;
    /// Wake (or start) the session actor for an enqueued inbox row.
    fn dispatch<'a>(
        &'a self,
        session_id: &'a str,
        inbox_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>>;
    /// Whether work is scheduled or a busy period is in flight.
    fn is_active(&self, session_id: &str) -> bool;
    /// Resolve once the session has no work scheduled or in flight.
    fn wait_idle<'a>(&'a self, session_id: &'a str) -> WaitIdle<'a>;
    /// Cancel the session's busy period.
    fn interrupt(&self, session_id: &str) -> bool;
    /// Stop the background shells the session owns.
    fn reclaim<'a>(&'a self, session_id: &'a str) -> Reclaim<'a>;
    /// The rows a settled child is judged by: its newest idle row and its
    /// newest [`is_final_reply`] assistant row, each optional.
    fn settled_tail<'a>(&'a self, session_id: &'a str) -> SettledTail<'a>;
    /// Resolve an explicit wire model against the engine's current catalogue.
    fn resolve_model(&self, model: &ModelRef) -> Result<ModelRef, String>;
}

/// The boxed future [`SubagentSpawner::wait_idle`] answers with.
pub type WaitIdle<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

/// The boxed future [`SubagentSpawner::reclaim`] answers with.
pub type Reclaim<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

/// The boxed future [`SubagentSpawner::settled_tail`] answers with.
pub type SettledTail<'a> = Pin<Box<dyn Future<Output = anyhow::Result<Vec<Message>>> + Send + 'a>>;

/// Shared subagent runtime handle attached by the runner at startup.
#[derive(Clone)]
pub struct SubagentHandle {
    db: Db,
    bus: EventBus,
    spawner: Arc<OnceLock<Arc<dyn SubagentSpawner>>>,
    slots: Arc<Semaphore>,
    in_flight: Arc<registry::InFlightRegistry>,
    stop: CancellationToken,
    watchers: TaskOwner,
    jobs: Arc<Jobs>,
    unattended_calls: Arc<Mutex<HashMap<String, Vec<Rule>>>>,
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
        self.in_flight.owes_wakeup(parent)
    }

    #[must_use]
    pub fn new(db: Db, bus: EventBus, max_active: usize, jobs: Arc<Jobs>) -> Self {
        assert!(
            max_active >= 1,
            "subagent max_active must be at least 1, got {max_active}"
        );
        Self {
            db,
            bus,
            spawner: Arc::new(OnceLock::new()),
            slots: Arc::new(Semaphore::new(max_active)),
            in_flight: Arc::new(registry::InFlightRegistry::default()),
            stop: CancellationToken::new(),
            watchers: TaskOwner::default(),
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

    /// Attach the spawner connecting child dispatches.
    pub fn attach(&self, spawner: Arc<dyn SubagentSpawner>) {
        let _ = self.spawner.set(spawner);
    }

    fn spawner(&self) -> Option<&Arc<dyn SubagentSpawner>> {
        self.spawner.get()
    }

    /// Cancel `child_id` (queued or running) and recursively silence any
    /// in-flight descendants it spawned.
    fn cancel_child(&self, child_id: &str, quiet: bool) -> bool {
        let descendants = self.jobs.descendant_sessions(child_id);
        let targets = self
            .in_flight
            .collect_targets(child_id, Some(quiet), descendants);
        self.execute_cancel_targets(targets)
    }

    /// Quietly cancel every queued or running child (and recursive descendant)
    /// delegated under `parent_session_id` without waking the parent.
    #[must_use]
    pub fn cancel_children_quiet(&self, parent_session_id: &str) -> bool {
        let descendants = self.jobs.descendant_sessions(parent_session_id);
        let targets = self
            .in_flight
            .collect_targets(parent_session_id, None, descendants);
        self.execute_cancel_targets(targets)
    }

    fn execute_cancel_targets(&self, targets: Vec<registry::CancelTarget>) -> bool {
        if targets.is_empty() {
            return false;
        }
        let spawner = self.spawner().cloned();
        for target in &targets {
            if target.apply_quiet {
                target.quiet.store(true, Ordering::Release);
            }
            target.cancel_token.cancel();
            if let Some(spawner) = &spawner {
                spawner.interrupt(&target.child_id);
            }
        }
        true
    }

    /// Run one internal child to completion and return its whole final text.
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
        let child_id = create_child(self, parent_session_id, description, agent.id, None).await?;
        let inbox_id = ox_schema::id::id("msg");
        enqueue_child_prompt(
            self,
            &child_id,
            &inbox_id,
            format!("{SPAWN_PREFIX}{prompt}"),
            None,
        )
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
                let _ = self.cancel_children_quiet(&child_id);
                spawner.reclaim(&child_id).await;
                return Err(format!("Child session {child_id} interrupted by cancellation"));
            }
            () = stop.cancelled() => {
                spawner.interrupt(&child_id);
                let _ = self.cancel_children_quiet(&child_id);
                spawner.reclaim(&child_id).await;
                return Err(format!("Subagent runner is closing; child {child_id} interrupted"));
            }
        }
        if cancellation.is_cancelled() {
            spawner.interrupt(&child_id);
            let _ = self.cancel_children_quiet(&child_id);
            spawner.reclaim(&child_id).await;
            return Err(format!(
                "Child session {child_id} interrupted by cancellation"
            ));
        }
        if !spawner.is_active(&child_id) {
            spawner.reclaim(&child_id).await;
        }
        let tail = spawner
            .settled_tail(&child_id)
            .await
            .map_err(|error| format!("Unable to read child transcript: {error}"))?;
        match output::child_outcome(&tail) {
            output::ChildOutcome::Completed => {}
            output::ChildOutcome::Interrupted => {
                return Err(format!("Child session {child_id} was interrupted"));
            }
            output::ChildOutcome::Failed(error) => {
                return Err(format!("Child session {child_id} failed: {error}"));
            }
        }
        output::final_text(&tail)
            .ok_or_else(|| format!("Child session {child_id} completed without a text response"))
    }
}

pub struct SubagentTool {
    handle: Arc<SubagentHandle>,
    depth_limit: usize,
}

impl SubagentTool {
    #[must_use]
    pub fn new(handle: Arc<SubagentHandle>, depth_limit: usize) -> Self {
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
        input::subagent_definition()
    }

    fn execute(
        &self,
        ctx: ToolContext,
        input: Value,
    ) -> Pin<Box<dyn Future<Output = ToolOutput> + Send + '_>> {
        Box::pin(async move { tool::run(self, &ctx, &input).await })
    }
}

#[derive(Debug, PartialEq, Eq)]
enum SlotError {
    Cancelled,
    Closed,
    Capacity,
}

fn slot_error_message(error: SlotError) -> String {
    match error {
        SlotError::Cancelled => CANCELLED_SENTINEL.to_owned(),
        SlotError::Closed => "Subagent admission is closed; no child was started".to_owned(),
        SlotError::Capacity => "Subagent Capacity exhausted: nested subagent calls cannot wait for a slot while ancestors hold slots. No child was started.".to_owned(),
    }
}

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

fn check_cancelled(cancellation: &CancellationToken) -> Result<(), ToolOutput> {
    if cancellation.is_cancelled() {
        Err(crate::fail(slot_error_message(SlotError::Cancelled)))
    } else {
        Ok(())
    }
}

fn acquire_or_queue(
    slots: &Arc<Semaphore>,
    cancellation: &CancellationToken,
) -> Result<(Option<OwnedSemaphorePermit>, bool), ToolOutput> {
    match try_slot(slots, cancellation) {
        Ok(held) => Ok((Some(held), false)),
        Err(SlotError::Capacity) => Ok((None, true)),
        Err(error) => Err(crate::fail(slot_error_message(error))),
    }
}

async fn create_child(
    handle: &SubagentHandle,
    parent_session_id: &str,
    description: &str,
    agent: &str,
    explicit_model: Option<ModelRef>,
) -> Result<String, String> {
    create_child_session(
        &handle.db,
        &handle.bus,
        ChildSessionSpec {
            parent_id: parent_session_id.to_owned(),
            session_id: None,
            project_override: None,
            title: Some(description.to_owned()),
            agent: Some(agent.to_owned()),
            agent_constraint: AgentConstraint::SubagentOnly,
            model_policy: ChildModelPolicy::ExplicitOrInheritParent(explicit_model),
            metadata_policy: ChildMetadataPolicy::HostDefault,
            permissions_policy: ChildPermissionsPolicy::None,
            version: env!("CARGO_PKG_VERSION").to_owned(),
        },
    )
    .await
    .map(|created| created.session_id)
    .map_err(|error| match error {
        CreateChildError::ParentNotFound(parent_id) => {
            format!("Unknown parent session: {parent_id}")
        }
        other => format!("Unable to create child session: {other}"),
    })
}

async fn enqueue_child_prompt(
    handle: &SubagentHandle,
    child_id: &str,
    message_id: &str,
    text: String,
    unattended: Option<Vec<Rule>>,
) -> anyhow::Result<()> {
    let mut metadata = Record::new();
    if let Some(rules) = unattended {
        metadata.insert(UNATTENDED_KEY.to_owned(), json!(true));
        metadata.insert(UNATTENDED_RULES_KEY.to_owned(), json!(rules));
    }
    let payload = UserPayload {
        prompt: Prompt {
            text,
            files: None,
            agents: None,
            skills: None,
        },
        metadata: (!metadata.is_empty()).then_some(metadata),
    };
    handle
        .bus
        .publish(SessionEventData::InboxEnqueued {
            session_id: child_id.to_owned(),
            inbox_id: message_id.to_owned(),
            item: Item::User {
                payload,
                delivery: Delivery::Steer,
            },
        })
        .await
}
