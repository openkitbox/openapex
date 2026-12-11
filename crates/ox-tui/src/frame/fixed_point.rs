//! Fixed point: input growth changes the footer height, which changes how
//! much must scroll, which changes the input's visual lines… Iterate until
//! stable (bounded) so body / picker / banner never overwrite each other.

use crate::contracts::Viewport;

use super::FrameSolution;

/// Maximum rounds; a layout that has not settled by then is returned as-is
/// rather than looping forever (fail closed, no overlap).
const MAX_ROUNDS: u8 = 8;

/// Iterate `step` until the solution stops changing (max `MAX_ROUNDS`
/// rounds). `step` takes the current height and returns `(next_height,
/// solution)`; the last solution is returned regardless.
pub fn solve_fixed_point(
    viewport: &Viewport,
    initial_height: u16,
    step: impl Fn(&Viewport, u16) -> (u16, FrameSolution),
) -> FrameSolution {
    let mut height = initial_height.min(viewport.rows.max(1));
    let mut solution = FrameSolution {
        owned_top: 1,
        band_bottom: height,
        footer_top: 1,
        scroll_rows: 0,
        footer_height: height,
    };
    for _ in 0..MAX_ROUNDS {
        let (next_height, next_solution) = step(viewport, height);
        let next_height = next_height.min(viewport.rows.max(1));
        if next_height == height && next_solution == solution {
            return next_solution;
        }
        height = next_height;
        solution = next_solution;
    }
    solution
}
