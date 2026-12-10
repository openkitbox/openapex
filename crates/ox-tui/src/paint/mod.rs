//! Paint: pure projection from raw streamed bytes to `PaintEvent`s and
//! folded tool groups. No I/O, no global state — the same bytes always
//! produce the same events, which is what makes streaming reflow safe.

pub mod markdown;
pub mod tool_group;

pub use markdown::MarkdownProcessor;
pub use tool_group::ToolGroupProjector;

/// Pending (not yet deliverable) state of a streamed assistant turn.
#[derive(Debug, Default)]
pub struct PendingTurn {
    /// Accumulating text of the current plain segment.
    pub line_buffer: String,
    /// Whether we are inside a fenced code block.
    pub in_code_block: bool,
}
