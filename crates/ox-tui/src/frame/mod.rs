//! Frame layout: solve the owned bottom band, run the fixed-point that
//! trades released rows against scroll amount, and drive the two-phase
//! resize (light frame while unsettled, probe-driven replay once settled).

pub mod fixed_point;
pub mod layout;

pub use fixed_point::solve_fixed_point;
pub use layout::{FrameLayout, ResizePhase, clamp_viewport};

/// One computed frame solution (fx `CommittedLayoutSnapshot` subset):
/// where the owned band starts and ends, where the footer band starts,
/// and how many rows must scroll this frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameSolution {
    /// First row the frame owns (1-indexed; fx `owned_top`).
    pub owned_top: u16,
    /// Owned band bottom row (1-indexed).
    pub band_bottom: u16,
    /// First footer row (1-indexed).
    pub footer_top: u16,
    /// Rows scrolled into history this frame.
    pub scroll_rows: u16,
    /// Total footer height (dividers + input + hint + extra rows).
    pub footer_height: u16,
}
