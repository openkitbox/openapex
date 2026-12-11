//! Transcript model: semantic entries, streaming tail append, and the two
//! floors that decide when a row may be handed to the terminal's own
//! scrollback (finality floor) and served from the frozen prefix.
//!
//! Invariants:
//! - The last `assistant_text` entry is the streaming tail; appends to it
//!   reserve capacity once and then append in place (zero alloc per chunk).
//! - Entries below the publication floor are immutable source text; only
//!   paint-time geometry changes for them.
//! - `LineProvenance` attributes every visual row back to its entry so
//!   reflow, selection and folding stay exact.
//! - The frozen prefix is keyed by (entry ids, source hash, viewport), so a
//!   stale key can never serve a frame painted at a different width.

pub mod entry;

use std::borrow::Cow;

pub use entry::{Entry, EntryId, EntryKind, LineProvenance};

use crate::contracts::{PaintEvent, Viewport};

/// The store behind the transcript. `app` owns one; nothing else mutates it.
#[derive(Debug, Default)]
pub struct TranscriptStore {
    entries: Vec<Entry>,
    next_id: EntryId,
    /// Earliest entry index a mutation may still rewrite (publication floor).
    publication_floor: usize,
    /// Earliest entry index that is mutable at all (finality floor).
    finality_floor: usize,
    /// Key of the frozen prefix (entry count + source bytes + viewport).
    frozen_key: Option<(u64, Viewport)>,
    /// Visual row offset already handed to native scrollback.
    history_rows: usize,
}

impl TranscriptStore {
    #[must_use]
    pub fn new() -> Self {
        Self {
            next_id: 1,
            ..Self::default()
        }
    }

    /// Drop every entry and floor, back to the freshly-created state.
    /// Used when the app switches sessions: the new session's transcript
    /// must not inherit rows (or floors) from the previous one.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Append one streamed text chunk to the assistant tail (or start one).
    /// The chunk is copied exactly once into the tail's buffer; repeated
    /// chunks reuse the reserved capacity.
    pub fn stream_append(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let tail = self
            .entries
            .last_mut()
            .filter(|e| e.kind == EntryKind::AssistantText);
        match tail {
            Some(entry) => match &mut entry.source {
                Cow::Owned(buffer) => buffer.push_str(text),
                Cow::Borrowed(existing) => {
                    let mut owned = String::with_capacity(existing.len() + text.len());
                    owned.push_str(existing);
                    owned.push_str(text);
                    entry.source = Cow::Owned(owned);
                }
            },
            None => {
                let id = self.take_id();
                self.entries.push(Entry {
                    id,
                    kind: EntryKind::AssistantText,
                    source: Cow::Owned(text.to_owned()),
                    settled: false,
                    hide_inline: false,
                });
            }
        }
    }

    /// Consume one `PaintEvent` into a transcript entry. Tables and code
    /// blocks get their own entry so paint-time reflow keeps the source.
    pub fn apply(&mut self, event: PaintEvent<'_>) {
        let (kind, source) = match event {
            PaintEvent::Text(text) => (EntryKind::AssistantText, text.into_owned()),
            PaintEvent::Table { rows } => {
                let mut out = String::new();
                for row in rows {
                    out.push('|');
                    for (i, cell) in row.iter().enumerate() {
                        if i > 0 {
                            out.push('|');
                        }
                        out.push_str(cell);
                    }
                    out.push_str("|\n");
                }
                (EntryKind::AssistantTable, out)
            }
            PaintEvent::CodeBlock { language, code } => {
                let mut out = String::new();
                out.push_str("```");
                if let Some(language) = language {
                    out.push_str(&language);
                }
                out.push('\n');
                out.push_str(&code);
                if !code.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str("```");
                (EntryKind::AssistantCodeBlock, out)
            }
            PaintEvent::Rule => (EntryKind::ThematicRule, "---".to_owned()),
        };
        let id = self.take_id();
        self.entries.push(Entry {
            id,
            kind,
            source: Cow::Owned(source),
            settled: false,
            hide_inline: false,
        });
        self.frozen_key = None;
    }

    /// Append a semantic entry of an explicit kind (user turn, notice, raw
    /// bytes, question, subagent status). Source is copied once.
    pub fn push_entry(&mut self, kind: EntryKind, source: &str, hide_inline: bool) -> EntryId {
        let id = self.take_id();
        self.entries.push(Entry {
            id,
            kind,
            source: Cow::Owned(source.to_owned()),
            settled: false,
            hide_inline,
        });
        self.frozen_key = None;
        id
    }

    /// Mark an entry as the final version of a mutable block (tool turn,
    /// provisional text). Entries below `finality_floor` are immutable.
    pub fn finalize(&mut self, id: EntryId) {
        if let Some(index) = self.entries.iter().position(|entry| entry.id == id)
            && index >= self.finality_floor
            && index < self.entries.len()
        {
            self.finality_floor = index + 1;
        }
    }

    /// Rebase: entries whose rows have all entered native scrollback may be
    /// dropped from the mutable window (never from the durable source).
    pub fn settle(&mut self, history_visual_offset: usize) {
        if history_visual_offset < self.history_rows {
            // Never rewind the floor.
            return;
        }
        self.history_rows = history_visual_offset;
        let mut rows = 0usize;
        let mut cutoff = 0usize;
        for (index, entry) in self.entries.iter().enumerate() {
            let entry_rows = entry.source.matches('\n').count().max(1);
            if rows + entry_rows > history_visual_offset {
                break;
            }
            rows += entry_rows;
            cutoff = index + 1;
        }
        if cutoff > self.publication_floor {
            self.publication_floor = cutoff;
            for entry in &mut self.entries[..cutoff] {
                entry.settled = true;
            }
            self.frozen_key = None;
        }
    }

    /// Entries available for painting in the current frame.
    #[must_use]
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Rows already handed to native scrollback.
    #[must_use]
    pub fn history_rows(&self) -> usize {
        self.history_rows
    }

    /// Finality floor: earliest entry index that may still be mutated.
    #[must_use]
    pub fn finality_floor(&self) -> usize {
        self.finality_floor
    }

    /// Publication floor: earliest entry index still in the mutable window.
    #[must_use]
    pub fn publication_floor(&self) -> usize {
        self.publication_floor
    }

    /// Whether the frozen-prefix cache covers everything above `floor` for
    /// `viewport`. A different width always invalidates the cache.
    #[must_use]
    pub fn frozen_prefix_hit(&self, viewport: Viewport) -> bool {
        let key = (self.source_hash(), viewport);
        self.frozen_key == Some(key)
    }

    /// Confirm that the current prefix was painted for `viewport`.
    pub fn confirm_frozen_prefix(&mut self, viewport: Viewport) {
        self.frozen_key = Some((self.source_hash(), viewport));
    }

    fn source_hash(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for entry in &self.entries[..self.publication_floor.min(self.entries.len())] {
            entry.id.hash(&mut hasher);
            entry.source.as_ref().hash(&mut hasher);
        }
        hasher.finish()
    }

    fn take_id(&mut self) -> EntryId {
        let id = self.next_id;
        self.next_id += 1;
        id
    }
}
