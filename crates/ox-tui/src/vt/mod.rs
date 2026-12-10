//! Shadow VT: the authoritative model of what the terminal shows. Pure
//! logic, no I/O. `feed` advances the grid over wire bytes; `diff` compares
//! two grids and emits the minimal ANSI that turns one into the other; the
//! owed-bytes queue guarantees nothing is dropped when a write is partial.

pub mod diff;
pub mod grid;

pub use diff::{diff_grids, rearm_pending_wrap};
pub use grid::{BLANK, Cell, CrossCheckError, Grid};

/// Bytes the writer still owes the terminal (partial-write safety). Every
/// emitted frame is appended whole here before it is offered to the tty.
#[derive(Debug, Default)]
pub struct OwedBytes {
    queue: std::collections::VecDeque<Vec<u8>>,
}

impl OwedBytes {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Append one logical frame to the queue.
    pub fn push(&mut self, bytes: Vec<u8>) {
        self.queue.push_back(bytes);
    }

    /// Concatenate and clear everything queued (borrow-first: only the
    /// current frame boundary pays this once).
    pub fn take_all(&mut self) -> Vec<u8> {
        let total: usize = self.queue.iter().map(Vec::len).sum();
        let mut out = Vec::with_capacity(total);
        for chunk in self.queue.drain(..) {
            out.extend_from_slice(&chunk);
        }
        out
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
}
