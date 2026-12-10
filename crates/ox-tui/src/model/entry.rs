//! Transcript entries: the 8-way tagged union plus per-line provenance.
//! Source text is stored verbatim; wrap/indent is decided only at paint
//! time against the current column count, so resize never loses content.

use std::borrow::Cow;

/// Stable transcript entry identifier.
pub type EntryId = u64;

/// Which kind of content an entry (or a painted row) holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    /// Fixed-shape bytes: banner, notice, spinner, command summary.
    RawBytes,
    /// Semantic notice (topic/body/visibility kept until paint).
    SemanticNotice,
    /// User turn (bordered card, rebuilt per width).
    UserTurn,
    /// Assistant text turn (streaming tail).
    AssistantText,
    /// Assistant markdown table (cells kept, reflowed per width).
    AssistantTable,
    /// Assistant code block (literal source kept).
    AssistantCodeBlock,
    /// Thematic rule (fills terminal width).
    ThematicRule,
    /// Question/answers block.
    QuestionAnswers,
    /// Subagent status line.
    SubagentStatus,
}

/// Where one painted visual row came from.
#[derive(Debug, Clone, PartialEq)]
pub enum LineProvenance {
    /// A row of a transcript entry.
    Entry {
        /// Owning entry.
        entry_id: EntryId,
        /// Entry class.
        class: EntryKind,
        /// Which projected part (head/body/...).
        part: u32,
    },
    /// Blank separator between blocks.
    BlockSeparator,
    /// Blank boundary row.
    BoundaryBlank,
    /// Continuation of a capped line.
    CappedContinuation,
    /// Row folded from command output.
    FoldedCommandOutput,
    /// Unattributed (shell / unknown source).
    Unattributed,
    /// The transcript is currently empty.
    EmptyTranscript,
}

/// One transcript entry. Payloads borrow file-owned strings once; paint
/// borrows or `Cow`s them, never deep-copies per frame.
#[derive(Debug, Clone)]
pub struct Entry {
    /// Stable id.
    pub id: EntryId,
    /// Content class.
    pub kind: EntryKind,
    /// Verbatim source text (markdown not yet wrapped).
    pub source: Cow<'static, str>,
    /// `true` when the entry is settled below the publication floor.
    pub settled: bool,
    /// `true` when this entry must stay out of the inline transcript.
    pub hide_inline: bool,
}
