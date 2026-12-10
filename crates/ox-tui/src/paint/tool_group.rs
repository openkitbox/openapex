//! Tool-group projection: folds command output (default 5 rows shown) and
//! implements `replaceSuffix` — keep the prefix, replace everything from an
//! index onward, so streaming updates never repaint the whole transcript.

use crate::contracts::ToolGroup;
use crate::model::EntryId;

/// Groups tool calls into foldable blocks with an expand/collapse state.
#[derive(Debug, Default)]
pub struct ToolGroupProjector {
    groups: Vec<ToolGroup>,
    open: Option<EntryId>,
    /// Compact rows kept when folded (fx uses 5).
    pub compact_limit: usize,
}

impl ToolGroupProjector {
    #[must_use]
    pub fn new() -> Self {
        Self {
            compact_limit: 5,
            ..Self::default()
        }
    }

    /// Append or extend the group for one tool call (keyed by name +
    /// args_summary; an existing group with the same key is replaced in
    /// place — output lines/status advance without reordering).
    pub fn upsert(&mut self, group: ToolGroup) {
        if let Some(existing) = self
            .groups
            .iter_mut()
            .find(|g| g.name == group.name && g.args_summary == group.args_summary)
        {
            *existing = group;
        } else {
            self.groups.push(group);
        }
    }

    /// Replace all entries from `start` onward, moving suffix ownership
    /// without copying the preserved prefix. `EntryId == index + 1`.
    pub fn replace_suffix(&mut self, start: EntryId, replacement: Vec<ToolGroup>) {
        let index = if start == 0 { 0 } else { (start - 1) as usize };
        let index = index.min(self.groups.len());
        self.groups.splice(index.., replacement);
        if let Some(open) = self.open
            && open >= start
        {
            self.open = None;
        }
    }

    /// Rows actually painted for a folded group (header + first N output
    /// rows). When folded, emits the header status line plus at most
    /// `limit` output lines; when the group is the open one (expanded),
    /// all output lines follow the header.
    #[must_use]
    pub fn visible_lines(group: &ToolGroup, limit: usize) -> Vec<String> {
        let mut lines: Vec<String> = Vec::with_capacity(group.output_lines.len() + 1);
        lines.push(header_line(group));
        for line in group.output_lines.iter().take(limit) {
            lines.push(line.clone());
        }
        lines
    }

    /// Number of groups currently held.
    #[must_use]
    pub fn len(&self) -> usize {
        self.groups.len()
    }

    /// Whether no groups are held.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    /// All groups in order.
    #[must_use]
    pub fn groups(&self) -> &[ToolGroup] {
        &self.groups
    }

    /// The `EntryId` of the group at `index` (`index + 1`), if present.
    #[must_use]
    pub fn entry_id_at(&self, index: usize) -> Option<EntryId> {
        if index < self.groups.len() {
            Some(index as u64 + 1)
        } else {
            None
        }
    }

    /// Mark the group with `id` open (expanded to full output).
    pub fn set_open(&mut self, id: Option<EntryId>) {
        self.open = id;
    }

    /// Whether the group with `id` is open (expanded).
    #[must_use]
    pub fn is_open(&self, id: EntryId) -> bool {
        self.open == Some(id)
    }

    /// Visible lines for the group at `index`, honoring the open state:
    /// open groups show every output line, folded groups only the first
    /// `compact_limit`.
    #[must_use]
    pub fn visible_lines_at(&self, index: usize) -> Option<Vec<String>> {
        let group = self.groups.get(index)?;
        let id = index as u64 + 1;
        let limit = if self.is_open(id) {
            group.output_lines.len()
        } else {
            self.compact_limit
        };
        Some(Self::visible_lines(group, limit))
    }
}

fn header_line(group: &ToolGroup) -> String {
    let mut line = group.name.clone();
    if !group.args_summary.is_empty() {
        line.push(' ');
        line.push_str(&group.args_summary);
    }
    if !group.status.is_empty() {
        line.push_str(" — ");
        line.push_str(&group.status);
    }
    if let Some(note) = &group.note {
        line.push_str(" (");
        line.push_str(note);
        line.push(')');
    }
    line
}
