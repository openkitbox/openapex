//! Dual-column cursor probe for resize settling, mirroring fx's
//! `src/ui/terminal/cursor_probe.zig`.
//!
//! A probe emits two cursor-position reports tagged by column: the first
//! at column 1, the confirmation at column 2. Only that matching pair
//! (same row) is protocol traffic; a lone CPR-shaped sequence is ordinary
//! input and is forwarded. The query bytes optionally sit inside a
//! synchronized update (`?2026h/l`), gated by the same setting as frames.

/// Which CPR dialect to request: fx uses the private (`?`-prefixed)
/// protocol outside tmux and the ANSI-tagged one inside tmux.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeProtocol {
    /// `ESC[?{row};{col}R` reports (fx `.private`).
    Private,
    /// `ESC[{row};{col}R` reports (fx `.ansi_tagged`).
    AnsiTagged,
}

/// Column of the first probe report (fx `first_tag_column`).
pub const FIRST_TAG_COLUMN: u16 = 1;
/// Column of the confirmation report (fx `confirmation_tag_column`).
pub const CONFIRMATION_TAG_COLUMN: u16 = 2;
/// Idle window for the pair before the probe times out (fx
/// `response_idle_timeout_ms`).
pub const RESPONSE_IDLE_TIMEOUT_MS: u64 = 100;

/// The exact probe query bytes (fx `queryBytes`): save cursor, go to
/// column 1, query, go to column 2, query, restore — inside `?2026` when
/// synchronized updates are on.
#[must_use]
pub fn query_bytes(protocol: ProbeProtocol, synchronized: bool) -> Vec<u8> {
    let query: &[u8] = match protocol {
        ProbeProtocol::Private => b"\x1b7\x1b[1G\x1b[?6n\x1b[2G\x1b[?6n\x1b8",
        ProbeProtocol::AnsiTagged => b"\x1b7\x1b[1G\x1b[6n\x1b[2G\x1b[6n\x1b8",
    };
    if synchronized {
        let mut out = Vec::with_capacity(query.len() + 16);
        out.extend_from_slice(b"\x1b[?2026h");
        out.extend_from_slice(query);
        out.extend_from_slice(b"\x1b[?2026l");
        out
    } else {
        query.to_vec()
    }
}

/// Pick the probe protocol for the environment (fx
/// `resizeCursorProbeProtocol`: ansi-tagged inside tmux).
#[must_use]
pub fn protocol_for_env(in_tmux: bool) -> ProbeProtocol {
    if in_tmux {
        ProbeProtocol::AnsiTagged
    } else {
        ProbeProtocol::Private
    }
}

/// Outcome of feeding one CPR reply into [`CursorProbe::feed_reply`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeFeed {
    /// Pair incomplete; keep waiting.
    Pending,
    /// Matching pair measured: the cursor sits at this row.
    Complete(u16),
    /// Not probe traffic; forward to the normal input path unchanged.
    Forward(u16, u16),
}

/// Probe state machine. Pure logic; `app` owns the tty and the clock.
#[derive(Debug, Default)]
pub struct CursorProbe {
    deadline_ms: Option<u64>,
    first_row: Option<u16>,
}

impl CursorProbe {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether a probe can begin now (fx `canBegin`: idle).
    #[must_use]
    pub fn can_begin(&self) -> bool {
        self.deadline_ms.is_none()
    }

    /// Whether a probe is waiting for its pair.
    #[must_use]
    pub fn is_waiting(&self) -> bool {
        self.deadline_ms.is_some()
    }

    /// Begin waiting; the caller sends [`query_bytes`] for the protocol.
    /// Returns false when a probe is already in flight.
    pub fn begin(&mut self, now_ms: u64) -> bool {
        if !self.can_begin() {
            return false;
        }
        self.deadline_ms = Some(now_ms.saturating_add(RESPONSE_IDLE_TIMEOUT_MS));
        self.first_row = None;
        true
    }

    /// Feed one CPR reply. A matching pair (column 1 then column 2, same
    /// row) completes; anything else is forwarded as ordinary input.
    pub fn feed_reply(&mut self, row: u16, col: u16) -> ProbeFeed {
        if self.deadline_ms.is_none() {
            return ProbeFeed::Forward(row, col);
        }
        match self.first_row {
            None => {
                if col == FIRST_TAG_COLUMN {
                    self.first_row = Some(row);
                    ProbeFeed::Pending
                } else {
                    ProbeFeed::Forward(row, col)
                }
            }
            Some(first) => {
                self.first_row = None;
                if col == CONFIRMATION_TAG_COLUMN && row == first {
                    self.deadline_ms = None;
                    ProbeFeed::Complete(row)
                } else {
                    ProbeFeed::Forward(row, col)
                }
            }
        }
    }

    /// Poll the idle deadline. Returns true exactly once when the window
    /// expires (fx `poll`/`probe_timed_out`).
    pub fn poll(&mut self, now_ms: u64) -> bool {
        if let Some(deadline) = self.deadline_ms
            && now_ms >= deadline
        {
            self.deadline_ms = None;
            self.first_row = None;
            return true;
        }
        false
    }

    /// Abandon the probe (stale observation, paste suspension).
    pub fn cancel(&mut self) {
        self.deadline_ms = None;
        self.first_row = None;
    }
}
