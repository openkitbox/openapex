//! In-flight watcher registry, steer attach guards, and subtree cancellation target collection.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::output::{format_outstanding, outstanding_label};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ExistingWatcher {
    Queued,
    Running,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SettleTransition {
    Settling,
    Cancelled,
    Steered,
}

struct InFlight {
    registration: u64,
    child_id: String,
    parent_id: String,
    description: String,
    queued: bool,
    settling: bool,
    pending_steers: usize,
    steer_epoch: u64,
    cancel_token: CancellationToken,
    quiet: Arc<AtomicBool>,
}

impl InFlight {
    fn matches_live(&self, parent_id: &str, child_id: &str) -> bool {
        self.parent_id == parent_id
            && self.child_id == child_id
            && !self.settling
            && !self.cancel_token.is_cancelled()
    }

    fn mode(&self) -> ExistingWatcher {
        if self.queued {
            ExistingWatcher::Queued
        } else {
            ExistingWatcher::Running
        }
    }
}

pub(super) struct CancelTarget {
    pub(super) child_id: String,
    pub(super) cancel_token: CancellationToken,
    pub(super) quiet: Arc<AtomicBool>,
    pub(super) apply_quiet: bool,
}

#[derive(Default)]
pub(super) struct InFlightRegistry {
    entries: Mutex<HashMap<u64, InFlight>>,
    next_registration: AtomicU64,
    pub(super) steer_notify: Notify,
}

impl InFlightRegistry {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, InFlight>> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(super) fn register(
        self: &Arc<Self>,
        parent_id: &str,
        child_id: &str,
        description: &str,
        queued: bool,
    ) -> InFlightGuard {
        let registration = self.next_registration.fetch_add(1, Ordering::Relaxed);
        let cancel_token = CancellationToken::new();
        let quiet = Arc::new(AtomicBool::new(false));
        self.lock().insert(
            registration,
            InFlight {
                registration,
                child_id: child_id.to_owned(),
                parent_id: parent_id.to_owned(),
                description: description.to_owned(),
                queued,
                settling: false,
                pending_steers: 0,
                steer_epoch: 0,
                cancel_token: cancel_token.clone(),
                quiet: Arc::clone(&quiet),
            },
        );
        InFlightGuard {
            registry: Arc::clone(self),
            registration,
            cancel_token,
            quiet,
        }
    }

    pub(super) fn existing_for(&self, parent_id: &str, child_id: &str) -> Option<ExistingWatcher> {
        self.lock()
            .values()
            .find(|entry| entry.matches_live(parent_id, child_id))
            .map(InFlight::mode)
    }

    pub(super) fn try_attach_steer(
        self: &Arc<Self>,
        parent_id: &str,
        child_id: &str,
        description: &str,
    ) -> Option<SteerAttachGuard> {
        let mut entries = self.lock();
        let entry = entries
            .values_mut()
            .find(|entry| entry.matches_live(parent_id, child_id))?;
        description.clone_into(&mut entry.description);
        entry.pending_steers += 1;
        entry.steer_epoch += 1;
        let registration = entry.registration;
        drop(entries);
        Some(SteerAttachGuard {
            registry: Arc::clone(self),
            registration,
        })
    }

    pub(super) fn owes_wakeup(&self, parent_id: &str) -> bool {
        self.lock()
            .values()
            .any(|entry| entry.parent_id == parent_id && !entry.quiet.load(Ordering::Acquire))
    }

    pub(super) fn outstanding(&self, parent_id: &str, exclude: Option<u64>) -> Option<String> {
        let labels: Vec<String> = self
            .lock()
            .values()
            .filter(|entry| {
                Some(entry.registration) != exclude
                    && entry.parent_id == parent_id
                    && !entry.quiet.load(Ordering::Acquire)
            })
            .map(|entry| outstanding_label(&entry.child_id, &entry.description))
            .collect();
        format_outstanding(labels)
    }

    pub(super) fn collect_targets(
        &self,
        root_id: &str,
        direct_child_quiet: Option<bool>,
        subtree_parents: HashSet<String>,
    ) -> Vec<CancelTarget> {
        let entries = self.lock();
        let mut visited = subtree_parents;
        visited.insert(root_id.to_owned());
        let mut pending: Vec<String> = visited.iter().cloned().collect();
        while let Some(parent) = pending.pop() {
            for entry in entries.values() {
                if entry.parent_id == parent && visited.insert(entry.child_id.clone()) {
                    pending.push(entry.child_id.clone());
                }
            }
        }
        entries
            .values()
            .filter_map(|entry| {
                let apply_quiet = match direct_child_quiet {
                    Some(quiet) if entry.child_id == root_id => quiet,
                    _ if visited.contains(&entry.parent_id) => true,
                    _ => return None,
                };
                let already_satisfied = entry.cancel_token.is_cancelled()
                    && (!apply_quiet || entry.quiet.load(Ordering::Acquire));
                if already_satisfied {
                    return None;
                }
                Some(CancelTarget {
                    child_id: entry.child_id.clone(),
                    cancel_token: entry.cancel_token.clone(),
                    quiet: Arc::clone(&entry.quiet),
                    apply_quiet,
                })
            })
            .collect()
    }
}

pub(super) struct SteerAttachGuard {
    registry: Arc<InFlightRegistry>,
    registration: u64,
}

impl SteerAttachGuard {
    pub(super) fn mode_if_live(&self) -> Option<ExistingWatcher> {
        let entries = self.registry.lock();
        let entry = entries.get(&self.registration)?;
        (!entry.settling && !entry.cancel_token.is_cancelled()).then(|| entry.mode())
    }
}

impl Drop for SteerAttachGuard {
    fn drop(&mut self) {
        let notify = {
            let mut entries = self.registry.lock();
            if let Some(entry) = entries.get_mut(&self.registration) {
                entry.pending_steers = entry.pending_steers.saturating_sub(1);
                entry.pending_steers == 0
            } else {
                true
            }
        };
        if notify {
            self.registry.steer_notify.notify_waiters();
        }
    }
}

pub(super) struct InFlightGuard {
    pub(super) registry: Arc<InFlightRegistry>,
    pub(super) registration: u64,
    pub(super) cancel_token: CancellationToken,
    quiet: Arc<AtomicBool>,
}

impl InFlightGuard {
    pub(super) fn is_cancelled(&self) -> bool {
        self.cancel_token.is_cancelled()
    }

    pub(super) fn is_quiet(&self) -> bool {
        self.quiet.load(Ordering::Acquire)
    }

    pub(super) fn mark_running(&self) -> bool {
        let mut entries = self.registry.lock();
        let Some(entry) = entries.get_mut(&self.registration) else {
            return false;
        };
        if entry.cancel_token.is_cancelled() {
            return false;
        }
        entry.queued = false;
        true
    }

    pub(super) fn pending_steer_epoch(&self) -> Option<u64> {
        let entries = self.registry.lock();
        let Some(entry) = entries.get(&self.registration) else {
            return Some(0);
        };
        (entry.pending_steers == 0).then_some(entry.steer_epoch)
    }

    pub(super) fn try_begin_settling(&self, expected_epoch: u64) -> SettleTransition {
        let mut entries = self.registry.lock();
        let Some(entry) = entries.get_mut(&self.registration) else {
            return SettleTransition::Settling;
        };
        if entry.cancel_token.is_cancelled() {
            return SettleTransition::Cancelled;
        }
        if entry.pending_steers != 0 || entry.steer_epoch != expected_epoch {
            return SettleTransition::Steered;
        }
        entry.settling = true;
        SettleTransition::Settling
    }

    pub(super) fn description(&self) -> String {
        self.registry
            .lock()
            .get(&self.registration)
            .map(|entry| entry.description.clone())
            .unwrap_or_default()
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.registry.lock().remove(&self.registration);
    }
}
