//! Minimal `frame` tests: footer band, fixed-point convergence, and the
//! two-phase resize state machine.

use ox_tui::contracts::Viewport;
use ox_tui::frame::layout::{FrameLayout, ResizeDriver, ResizePhase};
use ox_tui::frame::{FrameSolution, solve_fixed_point};

fn viewport() -> Viewport {
    Viewport {
        cols: 100,
        rows: 24,
        composer_lines: 1,
    }
}

#[test]
fn footer_sits_at_band_bottom_and_leaves_body() {
    let v = viewport();
    let height = FrameLayout::footer_height(&v, 0);
    let (layout, solution) = FrameLayout::solve(&v, 1, height, v.rows);
    assert_eq!(layout.band_bottom, 24);
    assert_eq!(solution.footer_top, 24_u16.saturating_sub(height) + 1);
    assert!(layout.footer_top > 1, "body must have at least one row");
    assert_eq!(solution.footer_height, height);
}

#[test]
fn short_transcript_leaves_shell_rows_below_band() {
    let v = viewport();
    let height = FrameLayout::footer_height(&v, 0);
    let (layout, _) = FrameLayout::solve_in_band(&v, height, 18);
    assert_eq!(layout.band_bottom, 18, "band ends above shell line");
    assert_eq!(layout.footer_top, 18 - height + 1);
}

#[test]
fn footer_height_tracks_composer_and_picker() {
    let base = FrameLayout::footer_height(&viewport(), 0);
    let grown = FrameLayout::footer_height(
        &Viewport {
            composer_lines: 4,
            ..viewport()
        },
        0,
    );
    assert!(grown > base, "multiline composer needs more rows");
    let picker = FrameLayout::footer_height(&viewport(), 6);
    assert_eq!(picker, base + 6);
    let tall = FrameLayout::footer_height(
        &Viewport {
            rows: 4,
            composer_lines: 20,
            ..viewport()
        },
        0,
    );
    assert!(tall <= 3, "footer clamped when terminal is tiny");
}

#[test]
fn fixed_point_converges_with_bounded_rounds() {
    let v = viewport();
    let rounds = std::cell::Cell::new(0u32);
    let solution = solve_fixed_point(&v, 3, |vp, _height| {
        rounds.set(rounds.get() + 1);
        let next = FrameLayout::footer_height(vp, 2).min(vp.rows - 1);
        (
            next,
            FrameSolution {
                owned_top: 1,
                band_bottom: vp.rows,
                footer_top: vp.rows - next + 1,
                scroll_rows: 0,
                footer_height: next,
            },
        )
    });
    assert_eq!(solution.footer_height, FrameLayout::footer_height(&v, 2));
    assert!(rounds.get() <= 8, "must converge within the bound");
}

#[test]
fn resize_goes_light_then_settles_with_probe_delta() {
    let mut driver = ResizeDriver::new();
    assert_eq!(driver.phase(), ResizePhase::Settled);
    driver.on_winch(30, 120, 0, 100);
    driver.set_expected_row(Some(10));
    assert_eq!(
        driver.phase(),
        ResizePhase::Light,
        "unsettled must not touch shadow"
    );
    assert_eq!(driver.geometry(), (30, 120));
    driver.on_probe_sent();
    assert_eq!(driver.phase(), ResizePhase::Light);
    driver.on_probe_timeout();
    assert_eq!(driver.phase(), ResizePhase::Light, "timeout stays light");
    // Expected row 10, actual 8: delta = 2 rows scroll into history.
    let solution = driver.on_probe_settled(8);
    assert_eq!(driver.phase(), ResizePhase::Settled);
    assert_eq!(solution.scroll_rows, 2, "measured delta drives replay");
    // Negative delta means fewer reflow rows; never scroll backwards.
    assert_eq!(driver.on_probe_settled(13).scroll_rows, 0);
}
