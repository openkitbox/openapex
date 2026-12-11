//! The shadow grid: cells + 1-indexed cursor + autowrap/pending-wrap +
//! SGR/OSC8 paint state. `feed` consumes emitted wire bytes so a clone can
//! be cross-checked against the local target every frame (fail closed).
//!
//! Cell stores one Unicode scalar (`char`) plus paint state and stays `Copy`,
//! so diffing never clones cells. Wide/combining graphemes are out of scope
//! for the first version: every scalar occupies one cell. Since the shadow
//! and the target are fed the *same* wire bytes, the self-check stays exact
//! even for wide glyphs — width only matters to layout, not to comparison.

use std::fmt;

/// Why a shadow cross-check failed (the frame must not be submitted).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CrossCheckError {
    /// Cell count or geometry differs between shadow and target.
    GeometryMismatch {
        shadow: (u16, u16),
        target: (u16, u16),
    },
    /// A cell's glyph or attributes differ.
    CellMismatch { col: u16, row: u16 },
    /// Cursor position differs.
    CursorMismatch {
        shadow: (u16, u16),
        target: (u16, u16),
    },
}

impl fmt::Display for CrossCheckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for CrossCheckError {}

/// SGR attribute bits (kept in one byte so `Cell` stays `Copy`).
pub mod attrs {
    /// Bold.
    pub const BOLD: u8 = 1 << 0;
    /// Dim.
    pub const DIM: u8 = 1 << 1;
    /// Italic.
    pub const ITALIC: u8 = 1 << 2;
    /// Underline.
    pub const UNDERLINE: u8 = 1 << 3;
    /// Reverse video.
    pub const REVERSE: u8 = 1 << 4;
}

/// One terminal cell: one Unicode scalar plus its SGR paint and optional
/// OSC 8 link. `Copy` so diffing and cross-checking never clone cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Cell {
    /// Scalar shown in this cell; NUL means blank.
    pub ch: char,
    /// SGR attribute bits.
    pub attrs: u8,
    /// Foreground palette index (0..=255); `None` = default.
    pub fg: Option<u8>,
    /// Background palette index (0..=255); `None` = default.
    pub bg: Option<u8>,
    /// OSC 8 link id, `None` = no link.
    pub link: Option<u16>,
}

/// The canonical blank cell used by the grid: a literal space so a
/// byte-feedback replay of a diff that writes spaces lands on the same cell.
pub const BLANK: Cell = Cell {
    ch: ' ',
    attrs: 0,
    fg: None,
    bg: None,
    link: None,
};

impl Cell {
    /// Whether this cell is visually blank with default paint.
    #[must_use]
    pub fn is_plain_blank(self) -> bool {
        self.ch == '\0'
            || self.ch == ' '
                && self.attrs == 0
                && self.fg.is_none()
                && self.bg.is_none()
                && self.link.is_none()
    }
}

/// The authoritative grid. Scrolling rotates `row_origin` instead of
/// shifting cells (`mem::take` semantics, no copies on the hot path).
#[derive(Debug, Clone)]
pub struct Grid {
    /// Row-major cells, `cols * rows`.
    pub cells: Vec<Cell>,
    /// Width in cells.
    pub cols: u16,
    /// Height in cells.
    pub rows: u16,
    /// 1-indexed cursor column (`1` when positioned).
    pub cursor_col: u16,
    /// 1-indexed cursor row.
    pub cursor_row: u16,
    /// DECSET 7 state (autowrap enabled). Inline mode runs with `?7l`.
    pub autowrap: bool,
    /// Lazy-wrap flag: last column filled, wrap armed on next printable.
    pub pending_wrap: bool,
    /// Index of the first logical row (scroll offset into the ring).
    pub row_origin: usize,
    /// Current SGR paint applied to new cells.
    pub pen: Cell,
    /// Saved cursor position (`ESC 7` / `ESC 8`), used by resize probes.
    pub saved: Option<(u16, u16)>,
}

impl Grid {
    /// A blank grid with autowrap off (inline mode) and cursor at (1, 1).
    #[must_use]
    pub fn new(cols: u16, rows: u16) -> Self {
        let len = usize::from(cols) * usize::from(rows);
        Self {
            cells: vec![BLANK; len],
            cols,
            rows,
            cursor_col: 1,
            cursor_row: 1,
            autowrap: false,
            pending_wrap: false,
            row_origin: 0,
            pen: Cell::default(),
            saved: None,
        }
    }

    /// Advance the grid over emitted wire bytes (CUP/EL/SGR/OSC8/CR/LF/BS,
    /// printable scalars). Unknown/incomplete sequences are ignored, so a
    /// clone fed the same bytes always reaches the same state.
    pub fn feed(&mut self, bytes: &[u8]) {
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                0x1b => {
                    if let Some(consumed) = self.feed_escape(&bytes[i..]) {
                        i += consumed;
                    } else {
                        i += 1;
                    }
                }
                0x08 => {
                    self.pending_wrap = false;
                    self.cursor_col = self.cursor_col.saturating_sub(1).max(1);
                    i += 1;
                }
                b'\r' => {
                    self.pending_wrap = false;
                    self.cursor_col = 1;
                    i += 1;
                }
                b'\n' => {
                    self.pending_wrap = false;
                    self.line_feed();
                    i += 1;
                }
                0x00..=0x1f | 0x7f => {
                    // Control bytes do not paint cells.
                    i += 1;
                }
                _ => {
                    let (ch, width) = decode_scalar(&bytes[i..]);
                    self.put_scalar(ch);
                    i += width;
                }
            }
        }
    }

    fn feed_escape(&mut self, bytes: &[u8]) -> Option<usize> {
        if bytes.len() < 2 {
            return None;
        }
        match bytes[1] {
            b'[' => self.feed_csi(bytes),
            b']' => self.feed_osc(bytes),
            b'M' => {
                self.line_feed();
                Some(2)
            }
            b'D' => {
                self.line_feed();
                Some(2)
            }
            b'7' => {
                self.save_cursor();
                Some(2)
            }
            b'8' => {
                self.restore_cursor();
                Some(2)
            }
            _ => Some(2),
        }
    }

    fn feed_csi(&mut self, bytes: &[u8]) -> Option<usize> {
        let mut idx = 2;
        while idx < bytes.len() && !(0x40..=0x7e).contains(&bytes[idx]) {
            idx += 1;
        }
        if idx >= bytes.len() {
            return None;
        }
        let final_byte = bytes[idx];
        let params = &bytes[2..idx];
        match final_byte {
            b'H' | b'f' => {
                let mut nums = parse_params(params);
                let row = nums.next().unwrap_or(1).max(1);
                let col = nums.next().unwrap_or(1).max(1);
                self.cursor_row = row.min(self.rows);
                self.cursor_col = col.min(self.cols);
                self.pending_wrap = false;
            }
            b'A' => {
                let n = first_param(params, 1);
                self.cursor_row = self.cursor_row.saturating_sub(n).max(1);
                self.pending_wrap = false;
            }
            b'B' | b'e' => {
                let n = first_param(params, 1);
                self.cursor_row = (self.cursor_row + n).min(self.rows);
                self.pending_wrap = false;
            }
            b'C' | b'a' => {
                let n = first_param(params, 1);
                self.cursor_col = (self.cursor_col + n).min(self.cols);
                self.pending_wrap = false;
            }
            b'D' => {
                let n = first_param(params, 1);
                self.cursor_col = self.cursor_col.saturating_sub(n).max(1);
                self.pending_wrap = false;
            }
            b'G' | b'`' => {
                self.cursor_col = first_param(params, 1).clamp(1, self.cols);
                self.pending_wrap = false;
            }
            b'd' => {
                self.cursor_row = first_param(params, 1).clamp(1, self.rows);
                self.pending_wrap = false;
            }
            b'K' => {
                // Erase in line: 0 = to end, 1 = to start, 2 = whole line.
                let mode = first_param(params, 0);
                let row = usize::from(self.cursor_row - 1);
                let base = row * usize::from(self.cols);
                let from = if mode == 1 {
                    0
                } else {
                    usize::from(self.cursor_col - 1)
                };
                let to = if mode == 0 {
                    usize::from(self.cols)
                } else {
                    usize::from(self.cursor_col)
                };
                for col in from..to.min(usize::from(self.cols)) {
                    self.cells[base + col] = Cell::default();
                }
            }
            b'X' => {
                // Erase N characters from cursor.
                let n = first_param(params, 1);
                let row = usize::from(self.cursor_row - 1);
                let base = row * usize::from(self.cols);
                for col in usize::from(self.cursor_col - 1)
                    ..usize::from(self.cols).min(usize::from(self.cursor_col - 1) + usize::from(n))
                {
                    self.cells[base + col] = Cell::default();
                }
            }
            b'm' => self.apply_sgr(params),
            b'h' | b'l' => self.apply_decset(params, final_byte == b'h'),
            // DSR/CPR and other replies do not paint cells.
            _ => {}
        }
        Some(idx + 1)
    }

    fn feed_osc(&mut self, bytes: &[u8]) -> Option<usize> {
        let mut idx = 2;
        while idx < bytes.len() {
            match bytes[idx] {
                0x07 => return Some(idx + 1),
                0x1b if bytes.get(idx + 1) == Some(&b'\\') => return Some(idx + 2),
                _ => idx += 1,
            }
        }
        None
    }

    fn apply_sgr(&mut self, params: &[u8]) {
        let mut nums = parse_params(params);
        while let Some(code) = nums.next() {
            match code {
                0 => self.pen = Cell::default(),
                1 => self.pen.attrs |= attrs::BOLD,
                2 => self.pen.attrs |= attrs::DIM,
                3 => self.pen.attrs |= attrs::ITALIC,
                4 => self.pen.attrs |= attrs::UNDERLINE,
                7 => self.pen.attrs |= attrs::REVERSE,
                22 => self.pen.attrs &= !(attrs::BOLD | attrs::DIM),
                23 => self.pen.attrs &= !attrs::ITALIC,
                24 => self.pen.attrs &= !attrs::UNDERLINE,
                27 => self.pen.attrs &= !attrs::REVERSE,
                30..=37 => self.pen.fg = Some((code - 30) as u8),
                38 => {
                    if nums.next() == Some(5) {
                        self.pen.fg = nums.next().and_then(|v| u8::try_from(v).ok());
                    }
                }
                39 => self.pen.fg = None,
                40..=47 => self.pen.bg = Some((code - 40) as u8),
                48 => {
                    if nums.next() == Some(5) {
                        self.pen.bg = nums.next().and_then(|v| u8::try_from(v).ok());
                    }
                }
                49 => self.pen.bg = None,
                _ => {}
            }
        }
    }

    fn apply_decset(&mut self, params: &[u8], set: bool) {
        let raw = std::str::from_utf8(params).unwrap_or("");
        let code = raw.strip_prefix('?').and_then(|r| r.parse::<u16>().ok());
        if code == Some(7) {
            self.autowrap = set;
            if !set {
                self.pending_wrap = false;
            }
        }
    }

    fn put_scalar(&mut self, ch: char) {
        if self.pending_wrap {
            self.pending_wrap = false;
            self.line_feed();
            self.cursor_col = 1;
        }
        let row = usize::from(self.cursor_row - 1);
        let col = usize::from(self.cursor_col - 1);
        let idx = row * usize::from(self.cols) + col;
        if idx < self.cells.len() {
            let mut cell = self.pen;
            cell.ch = ch;
            self.cells[idx] = cell;
        }
        if self.cursor_col == self.cols {
            if self.autowrap {
                self.pending_wrap = true;
            }
            // With `?7l` the cursor stays on the last cell; no implicit LF.
        } else {
            self.cursor_col += 1;
        }
    }

    fn line_feed(&mut self) {
        self.pending_wrap = false;
        if self.cursor_row < self.rows {
            self.cursor_row += 1;
            return;
        }
        // Scroll: rotate the logical origin and blank the newly exposed row.
        self.row_origin += 1;
        let width = usize::from(self.cols);
        let total = self.cells.len();
        if total > width {
            self.cells.copy_within(width.., 0);
        }
        let last = total - width;
        self.cells[last..].fill(BLANK);
    }

    fn save_cursor(&mut self) {
        self.saved = Some((self.cursor_row, self.cursor_col));
    }

    fn restore_cursor(&mut self) {
        if let Some((row, col)) = self.saved {
            self.cursor_row = row;
            self.cursor_col = col;
            self.pending_wrap = false;
        }
    }

    /// Current cell at (col, row), 1-indexed both.
    #[must_use]
    pub fn cell(&self, col: u16, row: u16) -> Cell {
        if col == 0 || row == 0 || col > self.cols || row > self.rows {
            return Cell::default();
        }
        let idx = usize::from(row - 1) * usize::from(self.cols) + usize::from(col - 1);
        self.cells.get(idx).copied().unwrap_or_default()
    }

    /// Cross-check without cloning: feed `wire_bytes` into this grid in
    /// place, then compare cell-by-cell and cursor-by-cursor against
    /// `target`. On mismatch the grid is left advanced (fail closed: the
    /// caller must not commit the frame or keep using the shadow).
    pub fn verify_in_place(
        &mut self,
        wire_bytes: &[u8],
        target: &Grid,
    ) -> Result<(), CrossCheckError> {
        self.feed(wire_bytes);
        if self.cols != target.cols || self.rows != target.rows {
            return Err(CrossCheckError::GeometryMismatch {
                shadow: (self.cols, self.rows),
                target: (target.cols, target.rows),
            });
        }
        for (idx, (a, b)) in self.cells.iter().zip(&target.cells).enumerate() {
            if a != b {
                let col = (idx % usize::from(self.cols)) as u16 + 1;
                let row = (idx / usize::from(self.cols)) as u16 + 1;
                return Err(CrossCheckError::CellMismatch { col, row });
            }
        }
        if (self.cursor_col, self.cursor_row) != (target.cursor_col, target.cursor_row) {
            return Err(CrossCheckError::CursorMismatch {
                shadow: (self.cursor_col, self.cursor_row),
                target: (target.cursor_col, target.cursor_row),
            });
        }
        Ok(())
    }

    /// Cross-check: feed `wire_bytes` into a clone and compare cell-by-cell
    /// and cursor-by-cursor against `target`. Any difference is a hard error
    /// so the caller must not commit the frame.
    pub fn verify(&self, wire_bytes: &[u8], target: &Grid) -> Result<(), CrossCheckError> {
        let mut shadow = self.clone();
        shadow.feed(wire_bytes);
        if shadow.cols != target.cols || shadow.rows != target.rows {
            return Err(CrossCheckError::GeometryMismatch {
                shadow: (shadow.cols, shadow.rows),
                target: (target.cols, target.rows),
            });
        }
        for (idx, (a, b)) in shadow.cells.iter().zip(&target.cells).enumerate() {
            if a != b {
                let col = (idx % usize::from(shadow.cols)) as u16 + 1;
                let row = (idx / usize::from(shadow.cols)) as u16 + 1;
                return Err(CrossCheckError::CellMismatch { col, row });
            }
        }
        if (shadow.cursor_col, shadow.cursor_row) != (target.cursor_col, target.cursor_row) {
            return Err(CrossCheckError::CursorMismatch {
                shadow: (shadow.cursor_col, shadow.cursor_row),
                target: (target.cursor_col, target.cursor_row),
            });
        }
        Ok(())
    }
}

fn decode_scalar(bytes: &[u8]) -> (char, usize) {
    for width in 1..=4 {
        if bytes.len() < width {
            break;
        }
        if let Ok(text) = std::str::from_utf8(&bytes[..width])
            && let Some(ch) = text.chars().next()
        {
            return (ch, width);
        }
    }
    ('\u{fffd}', 1)
}

fn parse_params(bytes: &[u8]) -> impl Iterator<Item = u16> + '_ {
    bytes.split(|b| *b == b';').map(|part| {
        let part = part.strip_prefix(b"?").unwrap_or(part);
        std::str::from_utf8(part)
            .ok()
            .and_then(|s| s.trim().parse::<u16>().ok())
            .unwrap_or(0)
    })
}

fn first_param(bytes: &[u8], default: u16) -> u16 {
    let value = parse_params(bytes).next().unwrap_or(default);
    if value == 0 { default } else { value }
}
