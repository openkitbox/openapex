//! Layout solve: owned band (`compact_until_full`) + footer height + the
//! resize phase machine (light while unsettled, probe + replay once
//! settled). Pure functions of geometry, mirroring fx's
//! `src/ui/render_engine/frame_layout.zig` (`FramePlacementPolicy.
//! compact_until_full`, `solve`, `solveWithPreservedRowRelease`) and
//! `src/ui/resize_runtime.zig` phases.
//!
//! The owned band starts at `owned_top` (fx keeps it sticky across frames
//! until released rows move it). With a short transcript the band is only
//! as tall as the content needs, so the footer stops above the shell
//! line; it lands on the terminal's last row only when the band fills
//! the terminal (`compact_until_full`).

use crate::contracts::Viewport;

use super::FrameSolution;

/// Two divider rows (top + bottom) plus one hint row of footer chrome.
/// The input itself adds `composer_lines`; a picker/banner adds rows.
pub const FOOTER_CHROME_ROWS: u16 = 3;

/// Fallback geometry when the terminal reports no size (not a tty, or a
/// zero winsize). Chosen so a piped/redirected run still paints a usable
/// 80x24 band instead of a degenerate zero-size grid.
#[must_use]
pub fn clamp_viewport(cols: u16, rows: u16) -> (u16, u16) {
    (
        if cols == 0 { 80 } else { cols },
        if rows == 0 { 24 } else { rows },
    )
}

/// fx `clampOwnedTop`: 0 rows -> 0, 0 top -> 1, otherwise min(top, rows).
#[must_use]
pub fn clamp_owned_top(owned_top: u16, terminal_rows: u16) -> u16 {
    if terminal_rows == 0 {
        return 0;
    }
    if owned_top == 0 {
        return 1;
    }
    owned_top.min(terminal_rows)
}

/// The two resize phases (fx light / settled-replay equivalent).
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
    /// First row the frame owns (1-indexed; fx `owned_top`).
    pub owned_top: u16,
    /// Owned band bottom row (1-indexed).
    pub band_bottom: u16,
    /// First footer row (1-indexed).
    pub footer_top: u16,
    /// Footer height actually used (chrome + input + extra, clamped).
    pub footer_height: u16,
    /// Body capacity in rows (`footer_top - owned_top`, floored at 0).
    pub body_rows: u16,
    /// Whether this layout was settled by a probe (vs. a light frame).
    pub settled: bool,
}

impl FrameLayout {
    /// Footer height for a viewport: chrome + composer lines + extra
    /// rows, clamped to the terminal height minus one body row.
    #[must_use]
    pub fn footer_height(viewport: &Viewport, extra_rows: u16) -> u16 {
        let wanted = FOOTER_CHROME_ROWS
            .saturating_add(viewport.composer_lines)
            .saturating_add(extra_rows);
        wanted.min(viewport.rows.saturating_sub(1).max(1))
    }

    /// Solve placement under `compact_until_full`: the owned band is
    /// `max(content_rows, footer_height)` tall starting at `owned_top`,
    /// clamped to the terminal. Short content leaves shell rows below
    /// the band; a full transcript fills to the last row. This is the
    /// geometry-only core of fx's `frameLayout.solve`.
    #[must_use]
    pub fn solve(
        viewport: &Viewport,
        owned_top: u16,
        footer_height: u16,
        natural_body_rows: u16,
    ) -> (Self, FrameSolution) {
        let top = clamp_owned_top(owned_top, viewport.rows);
        let available = rows_below(viewport.rows, top);
        let height = footer_height.min(available.max(1));
        let body_capacity = available.saturating_sub(height);
        let body = natural_body_rows.min(body_capacity);
        let content_rows = body.saturating_add(height);
        let band_height = content_rows.max(height).min(available.max(1));
        let band_bottom = top.saturating_add(band_height).saturating_sub(1);
        let footer_top = band_bottom.saturating_sub(height).saturating_add(1).max(1);
        let body_rows = footer_top.saturating_sub(top);
        let layout = Self {
            owned_top: top,
            band_bottom,
            footer_top,
            footer_height: height,
            body_rows,
            settled: true,
        };
        let solution = FrameSolution {
            owned_top: top,
            band_bottom,
            footer_top,
            scroll_rows: 0,
            footer_height: height,
        };
        (layout, solution)
    }

    /// Solve with an explicit owned-band bottom (short transcript leaves
    /// shell rows below the band). `solve` with `owned_top = 1` and the
    /// band pinned at `band_bottom` derives the same footer placement.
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
            owned_top: 1,
            band_bottom: bottom,
            footer_top,
            footer_height: height,
            body_rows: footer_top.saturating_sub(1),
            settled: true,
        };
        let solution = FrameSolution {
            owned_top: 1,
            band_bottom: bottom,
            footer_top,
            scroll_rows: 0,
            footer_height: height,
        };
        (layout, solution)
    }
}

/// Rows available from `owned_top` to the terminal bottom (fx
/// `rowsAvailableBelow`).
#[must_use]
pub fn rows_below(terminal_rows: u16, owned_top: u16) -> u16 {
    if terminal_rows == 0 || owned_top == 0 || owned_top > terminal_rows {
        return 0;
    }
    terminal_rows - owned_top + 1
}

/// Advance the resize phase machine on SIGWINCH / debounce / probe reply.
/// Mirrors fx `resize_runtime`: signals are debounced, a dual-column CPR
/// probe measures the real reflow delta, and the settled replay uses
/// `max(0, expected_row - actual_row)` as the scroll amount.
#[derive(Debug, Default)]
pub struct ResizeDriver {
    phase: ResizePhaseHelper,
    rows: u16,
    cols: u16,
    pending_scroll: u16,
    /// Expected cursor row the probe should report after reflow, if the
    /// geometry change is one the prediction covers (fx `expected_row`).
    expected_row: Option<u32>,
    /// Debounce deadline (ms) before the probe may settle the resize.
    apply_after_ms: u64,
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
    /// the probe answers. `apply_after_ms` is `now + debounce` (fx admits
    /// the signal but does not apply geometry until the deadline).
    pub fn on_winch(&mut self, rows: u16, cols: u16, now_ms: u64, debounce_ms: u64) {
        self.rows = rows;
        self.cols = cols;
        self.expected_row = None;
        self.phase = ResizePhaseHelper::Unsettled;
        self.pending_scroll = 0;
        self.apply_after_ms = now_ms.saturating_add(debounce_ms);
    }

    /// Record the row the cursor is expected to occupy at the new width
    /// after reflow (fx `expectedResizeCursorRow`). Only meaningful while
    /// unsettled/probing.
    pub fn set_expected_row(&mut self, expected_row: Option<u32>) {
        self.expected_row = expected_row;
    }

    /// Debounce deadline: true when `now_ms` has passed it.
    #[must_use]
    pub fn due(&self, now_ms: u64) -> bool {
        now_ms >= self.apply_after_ms
    }

    /// The probe was sent; wait for the two CPR answers.
    pub fn on_probe_sent(&mut self) {
        if self.phase == ResizePhaseHelper::Unsettled {
            self.phase = ResizePhaseHelper::Probing;
        }
    }

    /// Whether the probe can begin: unsettled and the terminal is wide
    /// enough for the confirmation column (fx requires cols >= 2 for the
    /// dual-column tags, and `probe.canBegin()`).
    #[must_use]
    pub fn probe_eligible(&self) -> bool {
        self.cols >= 2 && self.phase == ResizePhaseHelper::Unsettled
    }

    /// Probe answer measured the real cursor row at the new geometry:
    /// settle with fx's `measuredCursorRowDelta` (`expected - actual`,
    /// clamped to i32, negative never scrolls backwards). Returns the
    /// frame solution for a settled replay.
    pub fn on_probe_settled(&mut self, actual_row: u16) -> FrameSolution {
        let row_delta: i32 = match self.expected_row {
            Some(expected) => {
                let delta = i64::from(expected) - i64::from(actual_row);
                i32::try_from(delta.clamp(i64::from(i32::MIN), i64::from(i32::MAX)))
                    .unwrap_or(i32::MAX)
            }
            None => 0,
        };
        self.phase = ResizePhaseHelper::Settled;
        self.pending_scroll = row_delta.max(0).clamp(0, i32::from(u16::MAX)) as u16;
        let viewport = Viewport {
            cols: self.cols,
            rows: self.rows,
            composer_lines: 1,
        };
        let (_, mut solution) = FrameLayout::solve(
            &viewport,
            1,
            FrameLayout::footer_height(&viewport, 0),
            viewport.rows,
        );
        solution.scroll_rows = self.pending_scroll;
        solution
    }

    /// Settle without a measurement (probe unavailable / timed out once
    /// the deadline passes): replay at the new geometry with no scroll.
    /// fx still owes the settled replay in this case.
    pub fn on_probe_unavailable(&mut self) -> FrameSolution {
        self.on_probe_settled_row_delta(0)
    }

    /// Settle with an explicit measured row delta (already fx-clamped).
    pub fn on_probe_settled_row_delta(&mut self, row_delta: i32) -> FrameSolution {
        self.phase = ResizePhaseHelper::Settled;
        self.pending_scroll = row_delta.max(0).clamp(0, i32::from(u16::MAX)) as u16;
        let viewport = Viewport {
            cols: self.cols,
            rows: self.rows,
            composer_lines: 1,
        };
        let (_, mut solution) = FrameLayout::solve(
            &viewport,
            1,
            FrameLayout::footer_height(&viewport, 0),
            viewport.rows,
        );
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

    /// Expected reflow cursor row recorded for the pending probe.
    #[must_use]
    pub fn expected_row(&self) -> Option<u32> {
        self.expected_row
    }

    /// Debounce deadline in ms.
    #[must_use]
    pub fn apply_after_ms(&self) -> u64 {
        self.apply_after_ms
    }
}
