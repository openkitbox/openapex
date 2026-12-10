//! Layout solve: input visual lines -> footer height -> owned-band bottom
//! -> body area; and the resize phase machine (light while unsettled,
//! probe + replay once settled). Pure functions of geometry.
//!
//! Footer sits at the bottom of fx's *owned band*, not necessarily at the
//! terminal's last row: with a short transcript the band ends above the
//! shell line, and only when the band fills the terminal does the footer
//! land on the final row.

use crate::contracts::Viewport;

use super::FrameSolution;

/// Two rows of dividers (top + bottom) plus a one-row hint line. The input
/// itself adds `composer_lines`; a picker/banner adds its own rows.
const FOOTER_CHROME_ROWS: u16 = 3;

/// The two resize phases (fx `FrameCommit`/`RedrawMode` equivalent).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizePhase {
    /// Terminal resized but not yet settled: layout only, grid untouched.
    Light,
    /// Probe measured, replay the whole band with the real delta.
    Settled,
}

/// Full layout for one frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameLayout {
    /// Owned band bottom row (1-indexed).
    pub band_bottom: u16,
    /// Body occupies rows `1..footer_top`.
    pub footer_top: u16,
    /// Whether this layout was settled by a probe (vs. a light frame).
    pub settled: bool,
}

impl FrameLayout {
    /// Footer height for a viewport: chrome + composer lines, clamped to
    /// the terminal height minus one body row.
    #[must_use]
    pub fn footer_height(viewport: &Viewport, extra_rows: u16) -> u16 {
        let wanted = FOOTER_CHROME_ROWS
            .saturating_add(viewport.composer_lines)
            .saturating_add(extra_rows);
        wanted.min(viewport.rows.saturating_sub(1).max(1))
    }

    /// Solve footer placement for `viewport` + `footer_height`.
    /// `band_bottom` is the last row fx owns; with a full-height transcript
    /// it is the terminal's last row, otherwise it stops above the shell
    /// line. `footer_top = band_bottom - footer_height + 1`.
    #[must_use]
    pub fn solve(viewport: &Viewport, footer_height: u16) -> (Self, FrameSolution) {
        let band_bottom = viewport.rows;
        let height = footer_height.min(band_bottom.max(1));
        let footer_top = band_bottom.saturating_sub(height).saturating_add(1).max(1);
        let body_rows = footer_top.saturating_sub(1);
        let layout = Self {
            band_bottom,
            footer_top,
            settled: true,
        };
        let solution = FrameSolution {
            footer_top,
            scroll_rows: 0,
            footer_height: height,
        };
        let _ = body_rows;
        (layout, solution)
    }

    /// Solve with an explicit owned-band bottom (short transcript leaves
    /// shell rows below the band).
    #[must_use]
    pub fn solve_in_band(
        viewport: &Viewport,
        footer_height: u16,
        band_bottom: u16,
    ) -> (Self, FrameSolution) {
        let bottom = band_bottom.min(viewport.rows).max(1);
        let height = footer_height.min(bottom.max(1));
        let footer_top = bottom.saturating_sub(height).saturating_add(1).max(1);
        let layout = Self {
            band_bottom: bottom,
            footer_top,
            settled: true,
        };
        let solution = FrameSolution {
            footer_top,
            scroll_rows: 0,
            footer_height: height,
        };
        (layout, solution)
    }
}

/// Advance the resize phase machine on SIGWINCH / debounce / probe reply.
#[derive(Debug, Default)]
pub struct ResizeDriver {
    phase: ResizePhaseHelper,
    rows: u16,
    cols: u16,
    pending_scroll: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ResizePhaseHelper {
    #[default]
    Idle,
    Unsettled,
    Probing,
    Settled,
}

impl ResizeDriver {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// SIGWINCH arrived: go unsettled (light frame, shadow untouched).
    /// The new geometry is recorded but no scroll amount is applied until
    /// the probe answers.
    pub fn on_winch(&mut self, rows: u16, cols: u16) {
        self.rows = rows;
        self.cols = cols;
        self.phase = ResizePhaseHelper::Unsettled;
        self.pending_scroll = 0;
    }

    /// The probe was sent; wait for the two CPR answers.
    pub fn on_probe_sent(&mut self) {
        if self.phase == ResizePhaseHelper::Unsettled {
            self.phase = ResizePhaseHelper::Probing;
        }
    }

    /// Probe answer measured the real reflow delta: settle and replay the
    /// whole band. Positive delta means the terminal reflowed more rows
    /// than we predicted, so that many history rows now scroll off.
    pub fn on_probe_settled(&mut self, row_delta: i32) -> FrameSolution {
        self.phase = ResizePhaseHelper::Settled;
        self.pending_scroll = row_delta.max(0).clamp(0, i32::from(u16::MAX)) as u16;
        let viewport = Viewport {
            cols: self.cols,
            rows: self.rows,
            composer_lines: 1,
        };
        let (_, mut solution) =
            FrameLayout::solve(&viewport, FrameLayout::footer_height(&viewport, 0));
        solution.scroll_rows = self.pending_scroll;
        solution
    }

    /// Abandon a pending resize (e.g. another SIGWINCH arrived first).
    pub fn on_probe_timeout(&mut self) {
        if self.phase == ResizePhaseHelper::Probing {
            self.phase = ResizePhaseHelper::Unsettled;
        }
    }

    #[must_use]
    pub fn phase(&self) -> ResizePhase {
        match self.phase {
            ResizePhaseHelper::Unsettled | ResizePhaseHelper::Probing => ResizePhase::Light,
            _ => ResizePhase::Settled,
        }
    }

    #[must_use]
    pub fn geometry(&self) -> (u16, u16) {
        (self.rows, self.cols)
    }
}
