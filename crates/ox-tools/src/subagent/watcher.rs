//! Background completion watcher lifecycle, queued slot wait, and settle loop.

use std::sync::Arc;

use tokio::sync::OwnedSemaphorePermit;

use crate::jobs::{JobGeneration, JobStatus};

use super::backfill::{LiveNotice, deliver_live_notice, settle_live_notice};
use super::output::{STATUS_CANCELLED, STATUS_ERROR, completion_state_text};
use super::registry::{InFlightGuard, SettleTransition};
use super::{SubagentHandle, SubagentSpawner};

pub(super) enum WatcherStart {
    Running(Option<OwnedSemaphorePermit>),
    Queued { inbox_id: String },
}

pub(super) struct WatcherContext {
    pub(super) parent_id: String,
    pub(super) child_id: String,
    pub(super) in_flight: InFlightGuard,
    pub(super) start: WatcherStart,
    pub(super) generation: JobGeneration,
}

enum QueuedOutcome {
    Started(OwnedSemaphorePermit),
    StartFailed(OwnedSemaphorePermit, String),
    Aborted,
}

pub(super) fn spawn_completion_watcher(handle: Arc<SubagentHandle>, context: WatcherContext) {
    let watchers = handle.watchers.clone();
    let failed_jobs = Arc::clone(&handle.jobs);
    let failed_child_id = context.child_id.clone();
    let generation = context.generation;
    if let Err(error) = watchers.spawn(async move { run_watcher(handle, context).await }) {
        tracing::error!(%error, "subagent cleanup watcher registration failed");
        failed_jobs.complete(
            &failed_child_id,
            generation.generation,
            JobStatus::Error,
            Some("subagent watcher registration failed"),
        );
    }
}

struct WatcherRun {
    handle: Arc<SubagentHandle>,
    spawner: Arc<dyn SubagentSpawner>,
    parent_id: String,
    child_id: String,
    in_flight: InFlightGuard,
    generation: i64,
}

impl WatcherRun {
    fn fail_job(&self, reason: &str) {
        self.handle.jobs.complete(
            &self.child_id,
            self.generation,
            JobStatus::Error,
            Some(reason),
        );
    }

    fn cancel_job(&self, reason: &str, quiet: bool) {
        self.handle.jobs.complete_with_quiet(
            &self.child_id,
            self.generation,
            JobStatus::Cancelled,
            Some(reason),
            quiet,
        );
    }

    fn notice<'a>(
        &'a self,
        description: &'a str,
        state: &'a str,
        text: &'a str,
        cancelled: bool,
    ) -> LiveNotice<'a> {
        LiveNotice {
            parent_id: &self.parent_id,
            child_id: &self.child_id,
            description,
            state,
            text,
            registration: self.in_flight.registration,
            cancelled,
        }
    }

    async fn abort_cancelled(&self) -> QueuedOutcome {
        if !self.in_flight.is_quiet() {
            let description = self.in_flight.description();
            let notice = self.notice(&description, STATUS_CANCELLED, "Subagent cancelled", true);
            let _result = deliver_live_notice(&self.handle, &self.spawner, &notice).await;
        }
        self.cancel_job("subagent cancelled", self.in_flight.is_quiet());
        QueuedOutcome::Aborted
    }

    async fn start_queued(&self, inbox_id: &str) -> QueuedOutcome {
        let acquired = tokio::select! {
            biased;
            () = self.in_flight.cancel_token.cancelled() => return self.abort_cancelled().await,
            () = self.handle.stop.cancelled() => {
                self.cancel_job("subagent runner is closing", false);
                return QueuedOutcome::Aborted;
            }
            permit = Arc::clone(&self.handle.slots).acquire_owned() => permit,
        };
        let Ok(permit) = acquired else {
            tracing::warn!(child = %self.child_id, "subagent slots closed; queued child never started");
            self.fail_job("subagent slots closed");
            return QueuedOutcome::Aborted;
        };
        if !self.in_flight.mark_running() {
            drop(permit);
            return self.abort_cancelled().await;
        }
        let _admission = match self.spawner.try_admit() {
            Ok(admission) if !self.handle.stop.is_cancelled() => admission,
            _ => {
                self.cancel_job("subagent admission closed", false);
                return QueuedOutcome::Aborted;
            }
        };
        if self.in_flight.is_cancelled() {
            drop(_admission);
            drop(permit);
            return self.abort_cancelled().await;
        }
        if let Err(error) = self.spawner.dispatch(&self.child_id, inbox_id).await {
            if self.handle.stop.is_cancelled() || self.spawner.is_closing() {
                self.fail_job("subagent runner is closing");
                return QueuedOutcome::Aborted;
            }
            tracing::warn!(child = %self.child_id, error = %error, "unable to start queued subagent");
            return QueuedOutcome::StartFailed(
                permit,
                format!("Subagent failed to start: {error}"),
            );
        }
        QueuedOutcome::Started(permit)
    }

    async fn wait_for_settle(&self) -> bool {
        loop {
            let steer_notified = self.in_flight.registry.steer_notify.notified();
            tokio::pin!(steer_notified);
            steer_notified.as_mut().enable();

            tokio::select! {
                biased;
                () = self.in_flight.cancel_token.cancelled() => {
                    self.spawner.interrupt(&self.child_id);
                    tokio::select! {
                        () = self.spawner.wait_idle(&self.child_id) => {}
                        () = self.handle.stop.cancelled() => {}
                    }
                    return true;
                }
                () = self.spawner.wait_idle(&self.child_id) => {}
            }

            let Some(epoch) = self.in_flight.pending_steer_epoch() else {
                tokio::select! {
                    biased;
                    () = self.in_flight.cancel_token.cancelled() => continue,
                    () = self.handle.stop.cancelled() => return false,
                    () = &mut steer_notified => continue,
                }
            };
            if self.spawner.is_active(&self.child_id) {
                continue;
            }
            if self.in_flight.try_begin_settling(epoch) == SettleTransition::Settling {
                return false;
            }
        }
    }
}

async fn run_watcher(handle: Arc<SubagentHandle>, context: WatcherContext) {
    let Some(spawner) = handle.spawner().cloned() else {
        tracing::warn!(child = %context.child_id, "subagent runner not attached; dropping completion");
        handle.jobs.complete(
            &context.child_id,
            context.generation.generation,
            JobStatus::Error,
            Some("subagent runner not attached"),
        );
        return;
    };
    let start = context.start;
    let run = WatcherRun {
        handle,
        spawner,
        parent_id: context.parent_id,
        child_id: context.child_id,
        in_flight: context.in_flight,
        generation: context.generation.generation,
    };

    let mut start_error: Option<String> = None;
    let _permit = match start {
        WatcherStart::Running(permit) => permit,
        WatcherStart::Queued { inbox_id } => match run.start_queued(&inbox_id).await {
            QueuedOutcome::Started(permit) => Some(permit),
            QueuedOutcome::StartFailed(permit, message) => {
                start_error = Some(message);
                Some(permit)
            }
            QueuedOutcome::Aborted => return,
        },
    };

    let mut was_cancelled = false;
    let (state, text) = if let Some(text) = start_error {
        (STATUS_ERROR, text)
    } else {
        was_cancelled = run.wait_for_settle().await;
        if was_cancelled || !run.spawner.is_active(&run.child_id) {
            run.spawner.reclaim(&run.child_id).await;
        }
        if run.in_flight.is_quiet() {
            run.cancel_job("subagent cancelled", true);
            return;
        }
        if was_cancelled {
            (STATUS_CANCELLED, "Subagent cancelled".to_owned())
        } else {
            let Ok(tail) = run.spawner.settled_tail(&run.child_id).await else {
                tracing::warn!(child = %run.child_id, "subagent finished but its transcript is unreadable");
                run.fail_job("subagent transcript is unreadable");
                return;
            };
            completion_state_text(&tail)
        }
    };

    let description = run.in_flight.description();
    settle_live_notice(
        &run.handle,
        &run.spawner,
        run.generation,
        || run.in_flight.is_quiet(),
        run.notice(&description, state, &text, was_cancelled),
    )
    .await;
}
