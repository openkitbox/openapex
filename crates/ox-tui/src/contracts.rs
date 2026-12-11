//! Cross-module contracts: the `PaintEvent` stream that `paint` produces and
//! `model` consumes, the pane of work that `app` hands to `frame`, and the
//! approval/readiness facts that `ui` shares with `app`. These types are the
//! only surface the parallel task batches depend on, so they are defined here
//! once and must not be changed by individual tasks.

use std::borrow::Cow;

use serde_json::Value;

/// One piece of rendered assistant content, produced by `paint` from a raw
/// streamed byte chunk and consumed by `model` into a transcript entry.
///
/// `Cow` borrows from the server JSON payload whenever the payload is still
/// alive; text is cloned exactly once, when it enters an entry.
#[derive(Debug, Clone)]
pub enum PaintEvent<'a> {
    /// Plain (non-table, non-code) text span for the current assistant turn.
    Text(Cow<'a, str>),
    /// A completed markdown pipe table: each row is the cell texts in order,
    /// header first.
    Table {
        /// Table rows (header first), each a list of cell texts.
        rows: Vec<Vec<Cow<'a, str>>>,
    },
    /// A completed fenced code block, literal source preserved.
    CodeBlock {
        /// Optional info-string language tag.
        language: Option<Cow<'a, str>>,
        /// Literal code source (without fences).
        code: Cow<'a, str>,
    },
    /// A thematic break (`---` / `***` / `___` line).
    Rule,
}

/// Geometry the frame solver needs on every frame: terminal size in cells
/// and the composer's current visual line count.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Viewport {
    /// Terminal columns.
    pub cols: u16,
    /// Terminal rows.
    pub rows: u16,
    /// Composer visual lines (hard + soft wrap).
    pub composer_lines: u16,
}

/// The approval context recorded when a `permission.asked` arrives: the
/// fields needed to decide whether the "yes" choices may be offered.
#[derive(Debug, Clone)]
pub struct ApprovalFacts {
    /// Server request id the decision replies with (`permission.asked` id).
    pub request_id: String,
    /// Render generation at which the diff was fully visible.
    pub settled_generation: u64,
    /// Marker of the file being reviewed, if any.
    pub file: Option<String>,
    /// Whether the complete diff hunk is visible in the current layout.
    pub diff_visible: bool,
    /// Whether all decision controls are fully rendered.
    pub controls_visible: bool,
    /// Review document lines (description, patch/diff/command text when the
    /// request carries it, resources). The approval screen scrolls these.
    pub document: Vec<String>,
    /// First visible document line in the approval screen.
    pub scroll: u64,
}

/// A pending question to answer, transported between `model` and `ui`.
#[derive(Debug, Clone)]
pub struct Question {
    /// Stable id of the form this question belongs to.
    pub id: String,
    /// Owning session id the reply is addressed to.
    pub session_id: String,
    /// Answer-map key for this field (`q0`, `q1`, … from the question tool).
    pub field_key: String,
    /// Prompt text.
    pub prompt: String,
    /// Named option values (empty for free-form).
    pub options: Vec<String>,
    /// Free-form answer accepted when no option is chosen.
    pub freeform: bool,
    /// Multiple selections are collected as one answer array.
    pub multiple: bool,
}

/// One command invocation and its (possibly folded) output, projected
/// between `paint` and `model`.
#[derive(Debug, Clone)]
pub struct ToolGroup {
    /// Tool name as shown to the user.
    pub name: String,
    /// Short argument summary.
    pub args_summary: String,
    /// Output lines (first `5` are shown when folded).
    pub output_lines: Vec<String>,
    /// Terminal status text (running / done / error).
    pub status: String,
    /// Human-readable elapsed metadata, if any.
    pub note: Option<String>,
}

/// Server-native catalog rows the `ui` pickers display.
#[derive(Debug, Clone)]
pub struct CatalogRow {
    /// Stable id returned on selection.
    pub id: String,
    /// Primary display text.
    pub title: String,
    /// Secondary display text.
    pub subtitle: Option<String>,
}

/// The raw JSON of one server event envelope (type lives in `type`, data in
/// `data`), re-exported so task files do not duplicate the shape.
pub type EventData = Value;
