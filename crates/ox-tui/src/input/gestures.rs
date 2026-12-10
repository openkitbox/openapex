//! Double-tap gestures: Esc clears the composer on a second tap within
//! 500 ms and interrupts the turn within 1000 ms; Ctrl-C quits on a second
//! tap within 3000 ms. Timestamps are injected so the logic is testable
//! without a clock or a sleep.
//!
//! Boundary semantics (pinned by `tests/input.rs`):
//! - Esc: delta `< 500` ms -> `ClearComposer`; `500 <= delta < 1000` ->
//!   `InterruptTurn`; delta `>= 1000` (or no armed tap) -> `None` and the
//!   tap re-arms at `now_ms`. An activated Esc gesture consumes the arm, so
//!   the next Esc starts a fresh gesture.
//! - Ctrl-C: delta `< 3000` ms -> `Quit` (consumes the arm); delta
//!   `>= 3000` (or no armed tap) -> `None` and re-arms at `now_ms`.
//! - A backwards timestamp (`now_ms` before the armed tap) is treated as
//!   expired: `None` and re-arm at `now_ms`.
//!
//! fx keeps two independent Esc arms (clear vs interrupt) selected by UI
//! context; this skeleton has a single Esc arm, so the collapsed priority
//! above (clear wins inside 500 ms) is the deliberate simplification.

/// Esc second-tap window for clearing the composer (ms), exclusive.
const ESC_CLEAR_WINDOW_MS: u64 = 500;
/// Esc second-tap window for interrupting the turn (ms), exclusive.
const ESC_INTERRUPT_WINDOW_MS: u64 = 1000;
/// Ctrl-C second-tap window for quitting (ms), exclusive.
const CTRL_C_QUIT_WINDOW_MS: u64 = 3000;

/// Gesture state machine (no I/O, no globals).
#[derive(Debug, Default)]
pub struct GestureState {
    last_esc_ms: Option<u64>,
    last_ctrl_c_ms: Option<u64>,
}

/// What a finished gesture should cause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gesture {
    /// Nothing (single tap).
    None,
    /// Esc double-tap within 500 ms: clear the composer.
    ClearComposer,
    /// Esc double-tap within 1000 ms: interrupt the running turn.
    InterruptTurn,
    /// Ctrl-C double-tap within 3000 ms: quit.
    Quit,
}

impl GestureState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record an Esc tap at `now_ms` and classify.
    pub fn on_esc(&mut self, now_ms: u64) -> Gesture {
        let Some(prev_ms) = self.last_esc_ms else {
            self.last_esc_ms = Some(now_ms);
            return Gesture::None;
        };
        if now_ms < prev_ms {
            self.last_esc_ms = Some(now_ms);
            return Gesture::None;
        }
        let delta_ms = now_ms - prev_ms;
        if delta_ms < ESC_CLEAR_WINDOW_MS {
            self.last_esc_ms = None;
            Gesture::ClearComposer
        } else if delta_ms < ESC_INTERRUPT_WINDOW_MS {
            self.last_esc_ms = None;
            Gesture::InterruptTurn
        } else {
            self.last_esc_ms = Some(now_ms);
            Gesture::None
        }
    }

    /// Record a Ctrl-C tap at `now_ms` and classify.
    pub fn on_ctrl_c(&mut self, now_ms: u64) -> Gesture {
        let Some(prev_ms) = self.last_ctrl_c_ms else {
            self.last_ctrl_c_ms = Some(now_ms);
            return Gesture::None;
        };
        if now_ms < prev_ms {
            self.last_ctrl_c_ms = Some(now_ms);
            return Gesture::None;
        }
        if now_ms - prev_ms < CTRL_C_QUIT_WINDOW_MS {
            self.last_ctrl_c_ms = None;
            Gesture::Quit
        } else {
            self.last_ctrl_c_ms = Some(now_ms);
            Gesture::None
        }
    }

    /// Disarm after an intervening non-gesture action.
    pub fn disarm(&mut self) {
        self.last_esc_ms = None;
        self.last_ctrl_c_ms = None;
    }
}
