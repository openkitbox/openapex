//! Double-tap gestures, mirroring fx's `src/core/input/gesture_state.zig`:
//! three independent arms — Esc-clear (500 ms), Esc-interrupt (1000 ms) and
//! Ctrl-C-exit (3000 ms). Each arm is armed by its first press and fires on
//! a second press inside its window; the caller selects which Esc arm to
//! press based on UI context (fx's `resolveEscape`), exactly as fx does.
//!
//! Boundary semantics (fx `pressEscapeClear`/`pressEscapeInterrupt` use
//! `<=`, `pressCtrlCExit` uses `<`):
//! - Esc-clear: `delta <= 500` ms -> activated (arm consumed).
//! - Esc-interrupt: `delta <= 1000` ms -> activated (arm consumed).
//! - Ctrl-C: `delta < 3000` ms -> activated (arm consumed).
//! - No arm, or window expired: re-arm at `now_ms`, report not activated.
//! - A backwards timestamp is treated as expired: re-arm at `now_ms`.
//!
//! `on_esc` is the collapsed single-arm convenience the app uses when no
//! UI context selects an arm: it arms both Esc arms together, clear wins
//! inside 500 ms, interrupt fires in (500, 1000] ms. `on_esc_clear` /
//! `on_esc_interrupt` press one arm only, for context-selected routing.
//! Any non-gesture input disarms (fx disarms Ctrl-C on raw input and the
//! Esc arms on non-Esc actions); the app calls `disarm_for_input`.

/// Esc second-tap window for clearing the composer (ms), inclusive (fx).
pub const ESC_CLEAR_WINDOW_MS: u64 = 500;
/// Esc second-tap window for interrupting the turn (ms), inclusive (fx).
pub const ESC_INTERRUPT_WINDOW_MS: u64 = 1000;
/// Ctrl-C second-tap window for quitting (ms), exclusive (fx).
pub const CTRL_C_QUIT_WINDOW_MS: u64 = 3000;

/// Gesture state machine (no I/O, no globals). Three independent arms,
/// one per fx gesture.
#[derive(Debug, Default)]
pub struct GestureState {
    escape_clear_armed_ms: Option<u64>,
    escape_interrupt_armed_ms: Option<u64>,
    ctrl_c_exit_armed_ms: Option<u64>,
}

/// What a finished gesture should cause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gesture {
    /// Nothing (single tap, or window expired and re-armed).
    None,
    /// Esc double-tap: clear the composer.
    ClearComposer,
    /// Esc double-tap: interrupt the running turn.
    InterruptTurn,
    /// Ctrl-C double-tap: quit.
    Quit,
}

impl GestureState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the Esc-clear arm is currently armed (fx `escapeClearArmed`).
    #[must_use]
    pub fn escape_clear_armed(&self) -> bool {
        self.escape_clear_armed_ms.is_some()
    }

    /// Whether the Esc-interrupt arm is currently armed.
    #[must_use]
    pub fn escape_interrupt_armed(&self) -> bool {
        self.escape_interrupt_armed_ms.is_some()
    }

    /// Whether the Ctrl-C-exit arm is currently armed (fx `ctrlCExitArmed`).
    #[must_use]
    pub fn ctrl_c_exit_armed(&self) -> bool {
        self.ctrl_c_exit_armed_ms.is_some()
    }

    /// Press the Esc-clear arm only (context-selected routing).
    /// Returns `true` when activated (second tap within 500 ms).
    pub fn press_escape_clear(&mut self, now_ms: u64) -> bool {
        press_arm(
            &mut self.escape_clear_armed_ms,
            now_ms,
            ESC_CLEAR_WINDOW_MS,
            true,
        )
    }

    /// Press the Esc-interrupt arm only (context-selected routing).
    /// Returns `true` when activated (second tap within 1000 ms).
    pub fn press_escape_interrupt(&mut self, now_ms: u64) -> bool {
        press_arm(
            &mut self.escape_interrupt_armed_ms,
            now_ms,
            ESC_INTERRUPT_WINDOW_MS,
            true,
        )
    }

    /// Record an Esc tap at `now_ms` and classify (collapsed single-arm
    /// form; see module docs). Clear wins inside its window.
    pub fn on_esc(&mut self, now_ms: u64) -> Gesture {
        let clear_hit = self
            .escape_clear_armed_ms
            .is_some_and(|armed| now_ms >= armed && now_ms - armed <= ESC_CLEAR_WINDOW_MS);
        let interrupt_hit = self
            .escape_interrupt_armed_ms
            .is_some_and(|armed| now_ms >= armed && now_ms - armed <= ESC_INTERRUPT_WINDOW_MS);
        if clear_hit {
            self.escape_clear_armed_ms = None;
            self.escape_interrupt_armed_ms = None;
            return Gesture::ClearComposer;
        }
        if interrupt_hit {
            self.escape_clear_armed_ms = None;
            self.escape_interrupt_armed_ms = None;
            return Gesture::InterruptTurn;
        }
        self.escape_clear_armed_ms = Some(now_ms);
        self.escape_interrupt_armed_ms = Some(now_ms);
        Gesture::None
    }

    /// Record a Ctrl-C tap at `now_ms`; `Quit` on a second tap within
    /// 3000 ms (exclusive, as in fx). A quit consumes the arm.
    pub fn on_ctrl_c(&mut self, now_ms: u64) -> Gesture {
        if press_arm(
            &mut self.ctrl_c_exit_armed_ms,
            now_ms,
            CTRL_C_QUIT_WINDOW_MS,
            false,
        ) {
            Gesture::Quit
        } else {
            Gesture::None
        }
    }

    /// Disarm the Ctrl-C-exit arm (fx `disarmCtrlCExit`): called on any
    /// intervening non-Ctrl-C input.
    pub fn disarm_ctrl_c(&mut self) {
        self.ctrl_c_exit_armed_ms = None;
    }

    /// Disarm both Esc arms (fx disarms the pending double-Esc clear /
    /// interrupt on non-Esc actions).
    pub fn disarm_escape(&mut self) {
        self.escape_clear_armed_ms = None;
        self.escape_interrupt_armed_ms = None;
    }

    /// Disarm every arm after intervening non-gesture input.
    pub fn disarm_for_input(&mut self) {
        self.disarm_ctrl_c();
        self.disarm_escape();
    }

    /// Disarm after an intervening non-gesture action (all arms).
    pub fn disarm(&mut self) {
        self.disarm_for_input();
    }

    /// Expire arms whose windows have passed at `now_ms` (fx `expire*`):
    /// clear/interrupt expire strictly after their inclusive windows,
    /// Ctrl-C at or after 3000 ms. Returns whether anything was cleared.
    pub fn expire(&mut self, now_ms: u64) -> bool {
        let mut cleared = false;
        if let Some(armed) = self.escape_clear_armed_ms
            && (now_ms < armed || now_ms - armed > ESC_CLEAR_WINDOW_MS)
        {
            self.escape_clear_armed_ms = None;
            cleared = true;
        }
        if let Some(armed) = self.escape_interrupt_armed_ms
            && (now_ms < armed || now_ms - armed > ESC_INTERRUPT_WINDOW_MS)
        {
            self.escape_interrupt_armed_ms = None;
            cleared = true;
        }
        if let Some(armed) = self.ctrl_c_exit_armed_ms
            && (now_ms < armed || now_ms - armed >= CTRL_C_QUIT_WINDOW_MS)
        {
            self.ctrl_c_exit_armed_ms = None;
            cleared = true;
        }
        cleared
    }
}

/// One fx arm press: if armed and inside the window, consume and report
/// activation; otherwise (re)arm at `now_ms`. `inclusive` picks fx's
/// Esc `<=` vs Ctrl-C `<` boundary.
fn press_arm(arm: &mut Option<u64>, now_ms: u64, window_ms: u64, inclusive: bool) -> bool {
    if let Some(armed_ms) = *arm
        && now_ms >= armed_ms
    {
        let delta = now_ms - armed_ms;
        if (inclusive && delta <= window_ms) || (!inclusive && delta < window_ms) {
            *arm = None;
            return true;
        }
    }
    *arm = Some(now_ms);
    false
}
