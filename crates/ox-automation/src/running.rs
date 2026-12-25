//! Process-local tracking of automations currently executing.
//!
//! Shared by the scheduler and manual-run callers so at most one execution of
//! an automation id is in flight at a time, from pre-claim through settlement.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};

/// The set of automation ids currently executing in this process. An RAII
/// guard keeps the marker until execution settles.
#[derive(Debug, Default)]
pub struct RunningBook {
    running: Mutex<HashSet<String>>,
}

/// RAII marker holding one automation id in [`RunningBook`] until dropped.
#[derive(Debug)]
#[must_use = "dropping the guard releases the automation"]
pub struct RunningGuard {
    book: Arc<RunningBook>,
    id: String,
}

impl RunningBook {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn contains(&self, id: &str) -> bool {
        self.running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(id)
    }

    #[must_use = "dropping the guard releases the automation"]
    pub fn try_begin(self: &Arc<Self>, id: &str) -> Option<RunningGuard> {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        if !running.insert(id.to_owned()) {
            return None;
        }
        Some(RunningGuard {
            book: Arc::clone(self),
            id: id.to_owned(),
        })
    }
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.book
            .running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.id);
    }
}
