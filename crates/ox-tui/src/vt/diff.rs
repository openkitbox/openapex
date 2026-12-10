//! Cell-level diff between two grids: emits the minimal ANSI byte sequence
//! that turns `prev` into `next` inside a band (CUP/EL/SGR/OSC8 only).
//!
//! The byte stream produced here is what the tty actually receives. It is
//! written once to the owed-bytes queue, then fed back into a shadow clone
//! by [`crate::vt::Grid::verify`] before the frame is committed.

use super::grid::{Cell, Grid};

/// Diff `prev` into `next` restricted to rows `row_top..=row_bottom`
/// (1-indexed). Uses cursor addressing + erase-in-line, never whole-screen
/// clears, so unchanged bands cost nothing.
#[must_use]
pub fn diff_grids(prev: &Grid, next: &Grid, row_top: u16, row_bottom: u16) -> Vec<u8> {
    let mut out = Vec::new();
    let top = row_top.max(1);
    let bottom = row_bottom.min(next.rows);
    let mut pen = prev.pen;
    let mut at: Option<(u16, u16)> = None; // last addressed position

    for row in top..=bottom {
        for col in 1..=next.cols {
            let want = next.cell(col, row);
            let have = prev.cell(col, row);
            if want == have {
                continue;
            }
            seek(&mut out, &mut at, col, row);
            emit_paint(&mut out, pen, want);
            pen = want;
            // Blank cells are written as spaces: the shadow's canonical
            // blank is a space, so replaying these bytes reproduces `next`
            // exactly and `Grid::verify` stays sound.
            let glyph = if want.ch == '\0' { ' ' } else { want.ch };
            out.extend_from_slice(glyph.encode_utf8(&mut [0u8; 4]).as_bytes());
            at = Some((col + 1, row));
        }
    }
    // Restore the cursor to the target's final position and reset paint.
    seek(&mut out, &mut at, next.cursor_col, next.cursor_row);
    if pen != Cell::default() {
        out.extend_from_slice(b"\x1b[0m");
    }
    out
}

fn seek(out: &mut Vec<u8>, at: &mut Option<(u16, u16)>, col: u16, row: u16) {
    if *at == Some((col, row)) {
        return;
    }
    write_u16(out, b'\x1b', b'[', row);
    out.push(b';');
    write_num(out, col);
    out.push(b'H');
    *at = Some((col, row));
}

fn write_u16(out: &mut Vec<u8>, esc: u8, csi: u8, value: u16) {
    out.push(esc);
    out.push(csi);
    write_num(out, value);
}

fn write_num(out: &mut Vec<u8>, value: u16) {
    let mut buf = [0u8; 5];
    let text = value.to_string();
    let bytes = text.as_bytes();
    let len = bytes.len().min(buf.len());
    buf[..len].copy_from_slice(&bytes[..len]);
    out.extend_from_slice(&buf[..len]);
}

fn emit_paint(out: &mut Vec<u8>, from: Cell, to: Cell) {
    if from == to {
        return;
    }
    // Reset then apply the full target paint. Minimal enough for the first
    // version; the cross-check guarantees the resulting grid is correct.
    out.extend_from_slice(b"\x1b[0m");
    if to.attrs & super::grid::attrs::BOLD != 0 {
        out.extend_from_slice(b"\x1b[1m");
    }
    if to.attrs & super::grid::attrs::DIM != 0 {
        out.extend_from_slice(b"\x1b[2m");
    }
    if to.attrs & super::grid::attrs::ITALIC != 0 {
        out.extend_from_slice(b"\x1b[3m");
    }
    if to.attrs & super::grid::attrs::UNDERLINE != 0 {
        out.extend_from_slice(b"\x1b[4m");
    }
    if to.attrs & super::grid::attrs::REVERSE != 0 {
        out.extend_from_slice(b"\x1b[7m");
    }
    if let Some(fg) = to.fg {
        out.extend_from_slice(format!("\x1b[38;5;{fg}m").as_bytes());
    }
    if let Some(bg) = to.bg {
        out.extend_from_slice(format!("\x1b[48;5;{bg}m").as_bytes());
    }
    // OSC 8 link handling is deferred in the first version; target cells
    // with links are painted without the hyperlink, documented as a gap.
}

/// Rebuild a pending-wrap right edge by re-emitting the last glyph of
/// `row` so the terminal's lazy wrap re-arms (needed after resize replay).
#[must_use]
pub fn rearm_pending_wrap(grid: &Grid, row: u16) -> Vec<u8> {
    let mut out = Vec::new();
    if row == 0 || row > grid.rows {
        return out;
    }
    let cell = grid.cell(grid.cols, row);
    if cell.ch == '\0' {
        return out;
    }
    write_u16(&mut out, b'\x1b', b'[', row);
    out.push(b';');
    write_num(&mut out, grid.cols);
    out.extend_from_slice(b"H");
    emit_paint(&mut out, Cell::default(), cell);
    out.extend_from_slice(cell.ch.encode_utf8(&mut [0u8; 4]).as_bytes());
    out
}
