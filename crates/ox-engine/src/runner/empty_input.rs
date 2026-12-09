//! Turn-local breaker for tool calls that arrive without arguments.
//!
//! Owns: the consecutive-step count of steps whose tool calls were refused for
//! carrying no arguments, and the verdict (`Continue` / `Stop`) derived from it.
//! Pure: no I/O, no DB, no events, no globals.
//!
//! Why a separate guard: the repeated-call detector in [`super::loop_guard`]
//! counts identical calls and only reacts once a call recurs, which never
//! happens when the model produces nothing to repeat — the argument-free calls
//! differ in name, or arrive on successive steps. A model that cannot produce
//! arguments at all is a model-level defect, so two consecutive steps are
//! enough to stop the turn and say so.
//!
//! Invariants:
//! - State lives and dies with the turn; it is never persisted.
//! - Only a step with at least one refused call counts as empty; a step that
//!   produced arguments resets the streak, so an occasional slip (a model that
//!   drops one call) still continues.
//! - The verdict is monotonic within the streak: once `Stop` is returned the
//!   drain ends the turn, so no later call can revive it.

/// Consecutive argument-free steps after which the turn stops.
const STOP_AFTER: u32 = 2;

/// What the drain should do after a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EmptyInputVerdict {
    Continue,
    Stop,
}

/// Consecutive-step counter for argument-free tool calls.
#[derive(Debug, Default)]
pub(crate) struct EmptyInputGuard {
    streak: u32,
}

impl EmptyInputGuard {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Feed one step's refused-call count and return the verdict.
    pub(crate) fn observe(&mut self, empty_calls: u32) -> EmptyInputVerdict {
        if empty_calls == 0 {
            self.streak = 0;
            return EmptyInputVerdict::Continue;
        }
        self.streak += 1;
        if self.streak >= STOP_AFTER {
            EmptyInputVerdict::Stop
        } else {
            EmptyInputVerdict::Continue
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_single_empty_step_continues() {
        let mut guard = EmptyInputGuard::new();
        assert_eq!(guard.observe(1), EmptyInputVerdict::Continue);
    }

    #[test]
    fn two_consecutive_empty_steps_stop() {
        let mut guard = EmptyInputGuard::new();
        assert_eq!(guard.observe(2), EmptyInputVerdict::Continue);
        assert_eq!(guard.observe(1), EmptyInputVerdict::Stop);
    }

    #[test]
    fn a_step_with_arguments_resets_the_streak() {
        let mut guard = EmptyInputGuard::new();
        assert_eq!(guard.observe(3), EmptyInputVerdict::Continue);
        assert_eq!(guard.observe(0), EmptyInputVerdict::Continue);
        assert_eq!(guard.observe(1), EmptyInputVerdict::Continue);
        assert_eq!(guard.observe(1), EmptyInputVerdict::Stop);
    }

    #[test]
    fn empty_steps_are_counted_per_step_not_per_call() {
        let mut guard = EmptyInputGuard::new();
        // Four refused calls in one step are one step, not a stop.
        assert_eq!(guard.observe(4), EmptyInputVerdict::Continue);
    }
}
