//! Term: emitted bytes. This module is the single place that knows the
//! exact mode/OSC sequences — startup modes, per-frame sync markers, OSC
//! 7501 status, OSC 7577 resume, inline images gating — and the alternate
//! screen owner state machine (which surface may own the alt buffer).

pub mod osc;
pub mod probe;

pub use osc::{
    Background, ProgramStatus, ResumeReport, Rgb, clipboard_write, colorfgbg_light, parse_osc11,
    theme_override, theme_probe_query, truecolor_supported,
};
pub use probe::{CursorProbe, ProbeFeed, ProbeProtocol};

/// Which surface currently owns the alternate screen (exclusive).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AltOwner {
    /// Nobody: normal inline rendering.
    #[default]
    None,
    /// Interactive file-approval review.
    FileApproval,
    /// Ctrl+O full-transcript view.
    FullTranscript,
    /// A catalog menu taking over the buffer.
    CatalogMenu,
}

/// Alternate-screen ownership + saved inline state. Only one owner at a
/// time; entering always records the owner first (so exit can restore even
/// on failure), and the owner is confirmed cleared only after the restore
/// frame commits.
#[derive(Debug, Default)]
pub struct AltScreen {
    owner: AltOwner,
    /// Committed alt-frame layout snapshot.
    alt_layout: Option<(u16, u16)>,
}

impl AltScreen {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn owner(&self) -> AltOwner {
        self.owner
    }

    /// Enter the alternate screen for `owner`. Records the owner first so
    /// a later write failure can still restore; errors when another owner
    /// (or the same one) already holds the buffer. Returns only the
    /// `?1049h` enter sequence.
    pub fn enter(&mut self, owner: AltOwner) -> Result<Vec<u8>, AltError> {
        if self.owner != AltOwner::None {
            return Err(AltError::AlreadyOwned(self.owner));
        }
        if owner == AltOwner::None {
            return Err(AltError::AlreadyOwned(AltOwner::None));
        }
        self.owner = owner;
        self.alt_layout = None;
        let mut enter = Vec::with_capacity(24);
        enter.extend_from_slice(ALT_MOUSE_ENTER);
        enter.extend_from_slice(b"\x1b[?1049h");
        Ok(enter)
    }

    /// Hand the already-owned buffer to `to` without re-emitting `?1049h`
    /// (FullTranscript -> FileApproval in fx). Only the FullTranscript ->
    /// FileApproval pair is a legal handover; anything else is refused.
    /// Clears the alt layout snapshot; the owner changes at once.
    pub fn handover(&mut self, to: AltOwner) -> Result<Vec<u8>, AltError> {
        if self.owner == AltOwner::FullTranscript && to == AltOwner::FileApproval {
            self.owner = AltOwner::FileApproval;
            self.alt_layout = None;
            return Ok(Vec::new());
        }
        Err(AltError::AlreadyOwned(self.owner))
    }

    /// Leave the alternate screen; returns fx's restore-frame sequence
    /// (mouse off, leave alt, hide cursor). The owner is cleared by
    /// `confirm_restored` once the frame commits. Safe to call when
    /// nothing is owned: emits nothing.
    pub fn leave(&mut self) -> Vec<u8> {
        if self.owner == AltOwner::None {
            return Vec::new();
        }
        self.alt_layout = None;
        alt_frame_restore(true)
    }

    /// Confirm the leave frame committed: only now clear owner + snapshot.
    pub fn confirm_restored(&mut self) {
        self.owner = AltOwner::None;
        self.alt_layout = None;
    }

    /// Whether the buffer is currently owned by someone.
    #[must_use]
    pub fn is_owned(&self) -> bool {
        self.owner != AltOwner::None
    }

    /// Committed alt-frame layout snapshot (`(rows, cols)` when set).
    #[must_use]
    pub fn alt_layout(&self) -> Option<(u16, u16)> {
        self.alt_layout
    }

    /// Record the layout of the alt frame that just committed.
    pub fn commit_alt_layout(&mut self, rows: u16, cols: u16) {
        self.alt_layout = Some((rows, cols));
    }
}

#[derive(Debug)]
pub enum AltError {
    /// Another surface already owns the alternate screen.
    AlreadyOwned(AltOwner),
}

/// Enter/exit for the alternate screen, mirroring fx's
/// `alternate_mouse_tracking_enter` + `?1049h`: fx turns mouse tracking on
/// inside the alt buffer and turns it off again before leaving, so the
/// inline surface outside never sees mouse bytes.
pub const ALT_MOUSE_ENTER: &[u8] = b"\x1b[?1000h\x1b[?1006h";
/// fx's `alternate_mouse_tracking_leave_sequence`.
pub const ALT_MOUSE_LEAVE: &[u8] = b"\x1b[?1000l\x1b[?1006l";
/// fx's restore frame sequence (`alternateScreenFrameRestoreSequence`):
/// mouse off, leave alt, hide cursor.
#[must_use]
pub fn alt_frame_restore(mouse_tracking_active: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(40);
    if mouse_tracking_active {
        out.extend_from_slice(ALT_MOUSE_LEAVE);
    }
    out.extend_from_slice(b"\x1b[?1049l\x1b[?25l");
    out
}
impl std::fmt::Display for AltError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "alternate screen already owned by {self:?}")
    }
}

impl std::error::Error for AltError {}

/// Startup mode bytes (inline mode). Byte-for-byte fx's
/// `interactiveModeEnableSequence` (`src/ui/terminal/terminal.zig`):
/// kitty keyboard (`>4;2m`, `>1u`), bracketed paste (`?2004h`), paste
/// events (`?5522h`) and wrap off (`?7l`). Deliberately no `?1049h` and no
/// mouse tracking (`?1000h`/`?1002h`/`?1006h`): normal frames must never
/// touch the alternate screen or scrollback.
#[must_use]
pub fn startup_modes() -> Vec<u8> {
    b"\x1b[>4;2m\x1b[>1u\x1b[?2004h\x1b[?5522h\x1b[?7l".to_vec()
}

/// Startup bytes with paste events off (fx's
/// `interactiveModeEnableSequenceWithPasteEvents(tmux, false)` without
/// tmux): kitty keyboard + bracketed paste only, no `?5522h`.
#[must_use]
pub fn startup_modes_no_paste_events() -> Vec<u8> {
    b"\x1b[>4;2m\x1b[>1u\x1b[?2004h\x1b[?7l".to_vec()
}

/// Startup bytes inside tmux (fx's `tmux_interactive_mode_enable_sequence`):
/// `>1u` and the paste-events negotiation are left to tmux; only
/// modifyOtherKeys (`>4;2m`), bracketed paste and wrap-off go out.
#[must_use]
pub fn startup_modes_tmux() -> Vec<u8> {
    b"\x1b[>4;2m\x1b[?2004h\x1b[?7l".to_vec()
}

/// Pick the startup sequence for the current environment, mirroring fx's
/// `interactiveModeEnableSequenceWithPasteEvents(getenv("TMUX"), …)`.
/// `paste_events_enabled` is the session toggle (fx defaults it on and
/// turns it off only after the terminal denies a paste-event read).
#[must_use]
pub fn startup_modes_for_env(in_tmux: bool, paste_events_enabled: bool) -> Vec<u8> {
    if in_tmux {
        startup_modes_tmux()
    } else if paste_events_enabled {
        startup_modes()
    } else {
        startup_modes_no_paste_events()
    }
}

/// Bracketed-paste re-arm bytes after resuming from a job (fx's
/// `bracketedPasteRearmSequence`): paste events are re-armed only outside
/// tmux and only while enabled.
#[must_use]
pub fn bracketed_paste_rearm(in_tmux: bool, paste_events_enabled: bool) -> &'static [u8] {
    if !in_tmux && paste_events_enabled {
        b"\x1b[?2004h\x1b[?5522h"
    } else {
        b"\x1b[?2004h"
    }
}

/// One-shot full reset emitted on abnormal shutdown. Byte-for-byte fx's
/// `abnormal_exit_restore` (`src/core/app/app_lifecycle.zig`): sync update
/// off, mouse + focus + cursor-key modes off (fx sends `?1000l ?1002l
/// ?1004l ?1006l ?1l >` — note: no `?1004h` restart), leave alt screen,
/// wrap on, insert off, origin off, bracketed paste off, foreground /
/// background reset, title clear, OSC 7501 clear, then paste-events off,
/// kitty keyboard pop and a final newline before the shell prompt.
#[must_use]
pub fn shutdown_reset() -> Vec<u8> {
    let mut prefix: Vec<u8> = Vec::with_capacity(256);
    prefix.extend_from_slice(ABNORMAL_RESTORE_PREFIX);
    prefix.extend_from_slice(b"\x1b[?5522l\x1b[<u\x1b[>4;0m\n");
    prefix
}

/// fx's `abnormal_exit_restore_prefix` (see `shutdown_reset`).
const ABNORMAL_RESTORE_PREFIX: &[u8] = b"\x1b[?2026l\x1b[?1000l\x1b[?1002l\x1b[?1004l\x1b[?1006l\x1b[?1l\x1b>\x1b[?1049l\x1b[?7h\x1b[4l\x1b[?6l\x1b[0m\x1b[?25h\x1b[?2031l\x1b[?2004l\x1b]110\x1b\\\x1b]111\x1b\\\x1b]0;\x1b\\\x1b]7501;state=clear\x1b\\";

/// Normal-exit reset (fx's `normal_exit_restore`): theme-notification-off
/// prefix (no `?1049l`/`?25h` dance, no trailing newline), then
/// paste-events off, kitty keyboard pop.
#[must_use]
pub fn normal_exit_reset() -> Vec<u8> {
    let mut prefix: Vec<u8> = Vec::with_capacity(256);
    prefix.extend_from_slice(b"\x1b[?2031l");
    prefix.extend_from_slice(NORMAL_RESTORE_PREFIX);
    prefix.extend_from_slice(b"\x1b[?5522l\x1b[<u\x1b[>4;0m");
    prefix
}

/// fx's `normal_exit_restore_prefix` (theme-off handled by caller prefix).
const NORMAL_RESTORE_PREFIX: &[u8] = b"\x1b[?2026l\x1b[?1000l\x1b[?1002l\x1b[?1004l\x1b[?1006l\x1b[?1l\x1b>\x1b[4l\x1b[?6l\x1b[?2004l\x1b]110\x1b\\\x1b]111\x1b\\\x1b]7501;state=clear\x1b\\";

/// tmux variants of the exit sequences: fx leaves the kitty/paste-event
/// teardown to tmux and ends with `ESC[>4;0m` (plus newline on abnormal).
#[must_use]
pub fn tmux_shutdown_reset() -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(ABNORMAL_RESTORE_PREFIX);
    out.extend_from_slice(b"\x1b[>4;0m\n");
    out
}

/// tmux normal-exit variant (see [`tmux_shutdown_reset`]).
#[must_use]
pub fn tmux_normal_exit_reset() -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(b"\x1b[?2031l");
    out.extend_from_slice(NORMAL_RESTORE_PREFIX);
    out.extend_from_slice(b"\x1b[>4;0m");
    out
}

/// Pick the abnormal-shutdown reset for the environment (fx selects by
/// whether it is inside tmux).
#[must_use]
pub fn shutdown_reset_for_env(in_tmux: bool) -> Vec<u8> {
    if in_tmux {
        tmux_shutdown_reset()
    } else {
        shutdown_reset()
    }
}

/// Pick the normal-exit reset for the environment.
#[must_use]
pub fn normal_exit_reset_for_env(in_tmux: bool) -> Vec<u8> {
    if in_tmux {
        tmux_normal_exit_reset()
    } else {
        normal_exit_reset()
    }
}
