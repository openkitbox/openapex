//! Frame layout: solve the owned bottom band, run the fixed-point that
//! trades released rows against scroll amount, and drive the two-phase
//! resize (light frame while unsettled, probe-driven replay once settled).

pub mod fixed_point;
pub mod layout;

pub use fixed_point::solve_fixed_point;
pub use layout::{FrameLayout, ResizePhase};

/// One computed frame: where the body ends, where the footer band starts,
/// and how many rows must scroll this frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameSolution {
    /// First footer row (1-indexed).
    pub footer_top: u16,
    /// Rows scrolled into history this frame.
    pub scroll_rows: u16,
    /// Total footer height (dividers + input + hint).
    pub footer_height: u16,
}
