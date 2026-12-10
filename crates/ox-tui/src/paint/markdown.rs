//! Streaming markdown: bytes in, `PaintEvent`s out. Control bytes, C1 and
//! invalid UTF-8 are first escaped to visible text — the model can never
//! clear the screen or erase scrollback through this path.
//!
//! Visualization scheme (stable, pinned by tests): every character below
//! U+0020 except `\n`, plus DEL (U+007F) and C1 (U+0080..=U+009F), is
//! rendered as `<0xNN>` with uppercase hex of the code point (at least two
//! digits). So ESC becomes `<0x1B>` and `ESC[2J` is shown literally as
//! `<0x1B>[2J`. Invalid UTF-8 bytes in the line buffer surface as U+FFFD
//! via `String::from_utf8_lossy` at line-commit time.
//!
//! Unclosed-surface flush semantics: a confirmed table (header + separator
//! seen) is delivered as a `Table` with the rows collected so far; a lone
//! candidate header line (no separator yet) is downgraded to `Text` with
//! its raw line preserved; an unclosed fenced code block is downgraded to
//! `Text` (opening fence line + collected lines) so no half code-block
//! event is ever produced and no line is lost.

use std::borrow::Cow;
use std::mem;

use crate::contracts::PaintEvent;

/// A pipe line held back until the next line decides whether it is a table
/// header (separator follows) or plain text.
#[derive(Debug, Clone)]
struct Candidate {
    cells: Vec<String>,
    raw: String,
}

/// Incremental markdown processor. `push` accumulates per line; completed
/// tables and code blocks are delivered as independent events (prior text
/// flushed first), so paint-time reflow never loses the source.
#[derive(Debug, Clone, Default)]
pub struct MarkdownProcessor {
    line_buf: Vec<u8>,
    text_buf: String,
    candidate: Option<Candidate>,
    table_rows: Vec<Vec<String>>,
    in_table: bool,
    in_code: bool,
    code_lang: Option<String>,
    code_fence: String,
    code_buf: String,
    pending: Vec<PaintEvent<'static>>,
}

impl MarkdownProcessor {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one streamed chunk; completed blocks become events.
    pub fn push(&mut self, text: &str) -> Vec<PaintEvent<'static>> {
        self.line_buf.extend_from_slice(text.as_bytes());
        while let Some(pos) = self.line_buf.iter().position(|&b| b == b'\n') {
            let mut raw: Vec<u8> = self.line_buf.drain(..=pos).collect();
            raw.pop();
            if raw.last() == Some(&b'\r') {
                raw.pop();
            }
            let line = String::from_utf8_lossy(&raw);
            let clean = sanitize_visible(&line);
            self.process_line(&clean);
        }
        // Streaming tail must be visible now, not only at flush(): deliver
        // the accumulated text span, but keep a candidate/table/code marker
        // queued so push() and flush() semantics stay identical (the event
        // stream is text* -> table/code). Taking pending here is safe
        // because finish_* calls flush_text() before pushing the block and
        // the block events go out in the same drain.
        self.flush_text();
        mem::take(&mut self.pending)
    }

    /// Flush unclosed lines/tables/code at turn end.
    pub fn flush(&mut self) -> Vec<PaintEvent<'static>> {
        if !self.line_buf.is_empty() {
            let mut raw = mem::take(&mut self.line_buf);
            if raw.last() == Some(&b'\r') {
                raw.pop();
            }
            let line = String::from_utf8_lossy(&raw);
            let clean = sanitize_visible(&line);
            self.process_line(&clean);
        }
        if let Some(candidate) = self.candidate.take() {
            self.text_buf.push_str(&candidate.raw);
            self.text_buf.push('\n');
        }
        if self.in_table {
            self.finish_table();
        }
        if self.in_code {
            let fence = mem::take(&mut self.code_fence);
            let code = mem::take(&mut self.code_buf);
            self.code_lang = None;
            self.in_code = false;
            self.text_buf.push_str(&fence);
            self.text_buf.push('\n');
            self.text_buf.push_str(&code);
        }
        self.flush_text();
        mem::take(&mut self.pending)
    }

    /// Clone-and-preview without consuming: render only decided lines
    /// (used for the provisional tail while streaming). The clone deep-copies
    /// `line_buf`, `text_buf`, `candidate`, `table_rows`, `code_buf` and
    /// `pending`; that copy is isolated to this preview call and never
    /// touches the live processor. The undecided partial line and any
    /// unresolved table candidate are dropped from the preview.
    #[must_use]
    pub fn render_provisional(&self) -> Vec<PaintEvent<'static>> {
        let mut clone = self.clone();
        let mut out: Vec<PaintEvent<'static>> = mem::take(&mut clone.pending);
        clone.line_buf.clear();
        clone.candidate = None;
        if clone.in_table {
            if !clone.text_buf.is_empty() {
                out.push(PaintEvent::Text(Cow::Owned(mem::take(&mut clone.text_buf))));
            }
            let rows = mem::take(&mut clone.table_rows);
            out.push(PaintEvent::Table {
                rows: owned_rows(rows),
            });
        } else if clone.in_code {
            let mut preview = mem::take(&mut clone.text_buf);
            preview.push_str(&clone.code_fence);
            preview.push('\n');
            preview.push_str(&clone.code_buf);
            if !preview.is_empty() {
                out.push(PaintEvent::Text(Cow::Owned(preview)));
            }
        } else if !clone.text_buf.is_empty() {
            out.push(PaintEvent::Text(Cow::Owned(mem::take(&mut clone.text_buf))));
        }
        out
    }

    fn process_line(&mut self, line: &str) {
        if self.in_code {
            if is_closing_fence(line, &self.code_fence) {
                self.finish_code_block();
            } else {
                self.code_buf.push_str(line);
                self.code_buf.push('\n');
            }
            return;
        }

        if let Some(candidate) = self.candidate.take() {
            if is_separator_row(line, candidate.cells.len()) {
                self.flush_text();
                self.in_table = true;
                self.table_rows = vec![candidate.cells];
                return;
            }
            self.text_buf.push_str(&candidate.raw);
            self.text_buf.push('\n');
        }

        if self.in_table {
            if is_pipe_line(line) {
                self.table_rows.push(parse_pipe_row(line));
                return;
            }
            self.finish_table();
        }

        if let Some(language) = fence_open(line) {
            self.flush_text();
            self.in_code = true;
            self.code_lang = language;
            self.code_buf.clear();
            self.code_fence = line.to_owned();
            return;
        }
        if is_thematic_break(line) {
            self.flush_text();
            self.pending.push(PaintEvent::Rule);
            return;
        }
        if is_pipe_line(line) {
            self.candidate = Some(Candidate {
                cells: parse_pipe_row(line),
                raw: line.to_owned(),
            });
            return;
        }
        self.text_buf.push_str(line);
        self.text_buf.push('\n');
    }

    fn flush_text(&mut self) {
        if !self.text_buf.is_empty() {
            self.pending
                .push(PaintEvent::Text(Cow::Owned(mem::take(&mut self.text_buf))));
        }
    }

    fn finish_table(&mut self) {
        self.flush_text();
        let rows = mem::take(&mut self.table_rows);
        self.in_table = false;
        self.pending.push(PaintEvent::Table {
            rows: owned_rows(rows),
        });
    }

    fn finish_code_block(&mut self) {
        self.flush_text();
        let code = mem::take(&mut self.code_buf);
        let language = self.code_lang.take();
        self.code_fence.clear();
        self.in_code = false;
        self.pending.push(PaintEvent::CodeBlock {
            language: language.map(Cow::Owned),
            code: Cow::Owned(code),
        });
    }
}

fn owned_rows(rows: Vec<Vec<String>>) -> Vec<Vec<Cow<'static, str>>> {
    let mut out: Vec<Vec<Cow<'static, str>>> = Vec::with_capacity(rows.len());
    for row in rows {
        let mut owned_row: Vec<Cow<'static, str>> = Vec::with_capacity(row.len());
        for cell in row {
            owned_row.push(Cow::Owned(cell));
        }
        out.push(owned_row);
    }
    out
}

fn is_pipe_line(line: &str) -> bool {
    line.contains('|')
}

fn parse_pipe_row(line: &str) -> Vec<String> {
    let trimmed = line.trim();
    let trimmed = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let trimmed = trimmed.strip_suffix('|').unwrap_or(trimmed);
    let mut cells: Vec<String> = Vec::new();
    for cell in trimmed.split('|') {
        cells.push(cell.trim().to_owned());
    }
    cells
}

fn is_separator_row(line: &str, header_cells: usize) -> bool {
    if !line.contains('-') {
        return false;
    }
    let cells = parse_pipe_row(line);
    !cells.is_empty() && cells.len() == header_cells && cells.iter().all(|cell| is_dash_cell(cell))
}

fn is_dash_cell(cell: &str) -> bool {
    let cell = cell.trim();
    let cell = cell.strip_prefix(':').unwrap_or(cell);
    let cell = cell.strip_suffix(':').unwrap_or(cell);
    !cell.is_empty() && cell.chars().all(|c| c == '-')
}

fn fence_open(line: &str) -> Option<Option<String>> {
    let trimmed = line.trim_start();
    let rest = trimmed
        .strip_prefix("```")
        .or_else(|| trimmed.strip_prefix("~~~"))?;
    let language = rest.split_whitespace().next().map(ToOwned::to_owned);
    Some(language)
}

fn is_closing_fence(line: &str, opening: &str) -> bool {
    let trimmed = line.trim_start();
    match opening.trim_start().chars().next() {
        Some('~') => trimmed.starts_with("~~~"),
        Some(_) => trimmed.starts_with("```"),
        None => trimmed.starts_with("```") || trimmed.starts_with("~~~"),
    }
}

fn is_thematic_break(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    let mut marker: Option<char> = None;
    let mut count: usize = 0;
    for c in trimmed.chars() {
        if c == ' ' || c == '\t' {
            continue;
        }
        if c != '-' && c != '*' && c != '_' {
            return false;
        }
        match marker {
            None => marker = Some(c),
            Some(existing) if existing != c => return false,
            Some(_) => {}
        }
        count += 1;
    }
    count >= 3
}

/// Escape control bytes / C1 / invalid UTF-8 to visible text.
#[must_use]
pub fn sanitize_visible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let cp = ch as u32;
        if ch != '\n' && (cp < 0x20 || (0x7f..=0x9f).contains(&cp)) {
            out.push_str(&format!("<0x{cp:02X}>"));
        } else {
            out.push(ch);
        }
    }
    out
}
