//! Minimal `vt` tests: grid state, pending-wrap under `?7l`, byte-feedback
//! self-check, minimal cell diff, and the owed-bytes write queue.

use ox_tui::vt::{CrossCheckError, Grid, OwedBytes, diff_grids, rearm_pending_wrap};

#[test]
fn grid_starts_blank_with_autowrap_off() {
    let grid = Grid::new(4, 2);
    assert_eq!((grid.cols, grid.rows), (4, 2));
    assert!(!grid.autowrap);
    assert_eq!((grid.cursor_col, grid.cursor_row), (1, 1));
    assert_eq!(
        grid.cell(1, 1).ch,
        ' ',
        "blank cells are spaces so diff replay is exact"
    );
}

#[test]
fn printable_and_cup_are_parsed() {
    let mut grid = Grid::new(5, 3);
    grid.feed(b"ab");
    assert_eq!(grid.cell(1, 1).ch, 'a');
    assert_eq!(grid.cell(2, 1).ch, 'b');
    assert_eq!((grid.cursor_col, grid.cursor_row), (3, 1));
    // CUP to row 2 col 4
    grid.feed(b"\x1b[2;4H");
    assert_eq!((grid.cursor_col, grid.cursor_row), (4, 2));
    grid.feed(b"Z");
    assert_eq!(grid.cell(4, 2).ch, 'Z');
}

#[test]
fn autowrap_off_keeps_cursor_on_last_column() {
    let mut grid = Grid::new(3, 2);
    grid.feed(b"abc");
    assert_eq!(
        (grid.cursor_col, grid.cursor_row),
        (3, 1),
        "?7l: no implicit wrap"
    );
    assert!(!grid.pending_wrap, "?7l: no lazy wrap armed");
    grid.feed(b"d");
    // Last column overwritten, no row change.
    assert_eq!(grid.cell(3, 1).ch, 'd');
    assert_eq!((grid.cursor_col, grid.cursor_row), (3, 1));
}

#[test]
fn autowrap_on_uses_pending_wrap_then_line_feed() {
    let mut grid = Grid::new(3, 2);
    grid.feed(b"\x1b[?7h");
    assert!(grid.autowrap);
    grid.feed(b"abc");
    assert_eq!((grid.cursor_col, grid.cursor_row), (3, 1));
    assert!(grid.pending_wrap, "armed after filling right edge");
    // Next printable wraps: new row, no double-feed on the following char.
    grid.feed(b"d");
    assert_eq!((grid.cursor_col, grid.cursor_row), (2, 2));
    assert_eq!(grid.cell(1, 2).ch, 'd');
    assert!(!grid.pending_wrap);
}

#[test]
fn sgr_paint_is_tracked() {
    use ox_tui::vt::grid::attrs;
    let mut grid = Grid::new(3, 1);
    grid.feed(b"\x1b[1;38;5;42mX");
    let cell = grid.cell(1, 1);
    assert_ne!(cell.attrs & attrs::BOLD, 0);
    assert_eq!(cell.fg, Some(42));
    grid.feed(b"\x1b[0mY");
    let plain = grid.cell(2, 1);
    assert_eq!(plain.attrs, 0);
    assert_eq!(plain.fg, None);
}

#[test]
fn verify_round_trips_and_detects_mismatch() {
    let mut before = Grid::new(3, 2);
    before.feed(b"abc");
    let mut target = before.clone();
    let bytes = b"\x1b[2;1Hxyz";
    target.feed(bytes);
    assert!(before.verify(bytes, &target).is_ok());

    let mut wrong = target.clone();
    wrong.feed(b"Q");
    assert!(matches!(
        before.verify(bytes, &wrong),
        Err(CrossCheckError::CursorMismatch { .. }) | Err(CrossCheckError::CellMismatch { .. })
    ));
    let other_size = Grid::new(4, 2);
    assert!(matches!(
        before.verify(b"", &other_size),
        Err(CrossCheckError::GeometryMismatch { .. })
    ));
}

#[test]
fn diff_only_touches_changed_cell() {
    let mut prev = Grid::new(4, 2);
    prev.feed(b"abcd");
    let mut next = prev.clone();
    let bytes = b"\x1b[1;2HZ";
    next.feed(bytes);
    let diff = diff_grids(&prev, &next, 1, 2);
    // One CUP + one glyph + final cursor restore + SGR reset at most.
    assert!(diff.len() < 40, "diff must be small, got {diff:?}");
    assert!(
        prev.verify(&diff, &next).is_ok(),
        "diff must reproduce the target"
    );
}

#[test]
fn owed_bytes_preserve_order_across_partial_writes() {
    let mut owed = OwedBytes::new();
    assert!(owed.is_empty());
    owed.push(b"abc".to_vec());
    owed.push(b"def".to_vec());
    owed.push(b"gh".to_vec());
    assert_eq!(owed.take_all(), b"abcdefgh".to_vec());
    assert!(owed.is_empty());
    assert!(owed.take_all().is_empty());
}

#[test]
fn rearm_pending_wrap_rewrites_last_cell() {
    let mut grid = Grid::new(3, 1);
    grid.feed(b"abc");
    let bytes = rearm_pending_wrap(&grid, 1);
    let text = String::from_utf8(bytes.clone()).unwrap();
    assert!(text.contains('c'), "must re-emit the last glyph: {text:?}");
    // Replaying the rearm bytes leaves the grid unchanged.
    let mut after = grid.clone();
    after.feed(&bytes);
    assert_eq!(after.cell(3, 1), grid.cell(3, 1));
}
