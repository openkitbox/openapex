//! Term: emitted bytes. This module is the single place that knows the
//! exact mode/OSC sequences — startup modes, per-frame sync markers, OSC
//! 7501 status, OSC 7577 resume, inline images gating — and the alternate
//! screen owner state machine (which surface may own the alt buffer).

pub mod osc;

pub use osc::{ProgramStatus, ResumeReport};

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
        Ok(b"\x1b[?1049h".to_vec())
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

    /// Leave the alternate screen; returns the restore sequence. The owner
    /// is cleared by `confirm_restored` once the frame commits. Safe to
    /// call when nothing is owned: emits nothing.
    pub fn leave(&mut self) -> Vec<u8> {
        if self.owner == AltOwner::None {
            return Vec::new();
        }
        self.alt_layout = None;
        b"\x1b[?1000l\x1b[?1006l\x1b[?1049l".to_vec()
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

/// Why entering/leaving failed.
impl std::fmt::Display for AltError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "alternate screen already owned by {self:?}")
    }
}

impl std::error::Error for AltError {}

/// Startup mode bytes (inline mode: paste on, wrap off, keyboard protocols
/// on by default; the app gates the optional kitty group out under tmux).
/// Deliberately no `?1049h` and no mouse tracking (`?1000h`/`?1006h`):
/// normal frames must never touch the alternate screen.
#[must_use]
pub fn startup_modes() -> Vec<u8> {
    b"\x1b[?2004h\x1b[?7l\x1b[>4;2m\x1b[>1u".to_vec()
}

/// Startup modes with the optional keyboard protocols suppressed (tmux
/// gate: `>1u` and the modifyOtherKeys group are left to tmux). Still no
/// alt-screen or mouse.
#[must_use]
pub fn startup_modes_no_optional_keyboard() -> Vec<u8> {
    b"\x1b[?2004h\x1b[?7l".to_vec()
}

/// One-shot full reset emitted on abnormal shutdown; leaves the alternate
/// screen, restores modes and shows the cursor in a single byte string.
#[must_use]
pub fn shutdown_reset() -> &'static [u8] {
    b"\x1b[?1000l\x1b[?1006l\x1b[?1049l\x1b[?2004l\x1b[?7h\x1b[?25h"
}
