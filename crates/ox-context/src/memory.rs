//! Closed memory category vocabulary, independent of storage and ownership.

/// The closed project category set, in pinboard render order.
pub const CATEGORIES: [&str; 5] = [
    "PROJECT_RULES",
    "ARCHITECTURE",
    "CONSTRAINTS",
    "CONFIG_VALUES",
    "NAMING",
];

/// The one user-owned category: universal observations about how the user
/// works, independent of any project.
pub const USER_PROFILE: &str = "USER_PROFILE";
/// The user-owned category set.
pub const USER_CATEGORIES: [&str; 1] = [USER_PROFILE];

/// Whether `category` is one a memory may carry, in either owner.
#[must_use]
pub fn is_known_category(category: &str) -> bool {
    CATEGORIES.contains(&category) || USER_CATEGORIES.contains(&category)
}

/// The fields the pinboard selection needs from a memory row.
///
/// The row owns its data; selection only borrows it and performs no I/O.
pub trait MemoryCandidate {
    /// Whether the row is confirmed and may ride every request.
    fn is_confirmed(&self) -> bool;
    /// Selection weight from the classify task.
    fn importance(&self) -> f64;
    /// Latest of the row's write, verification and retrieval watermarks.
    fn last_touch(&self) -> i64;
    /// `#N` handle body, used as the numeric tie-break.
    fn id(&self) -> &str;
    /// Fact text, the only part the token budget bounds.
    fn content(&self) -> &str;
}

/// Choose which memories a budget can carry.
///
/// Order: importance descending, then last touch descending, then numeric id
/// ascending (`#9` before `#10`), then the raw id for non-numeric handles.
/// Unconfirmed rows are not candidates. A row that does not fit is skipped, not
/// truncated, and the walk continues so a short fact behind a long one still
/// makes it in; only the fact text counts against the budget.
///
/// Pure: no I/O and no content copy — the result is a list of borrows.
#[must_use]
pub fn select_memories<'a, M: MemoryCandidate>(
    memories: &'a [M],
    budget_tokens: usize,
    count_tokens: &dyn Fn(&str) -> usize,
) -> Vec<&'a M> {
    let mut ordered: Vec<&M> = memories
        .iter()
        .filter(|memory| memory.is_confirmed())
        .collect();
    ordered.sort_by(|left, right| selection_order(*left, *right));

    let mut used = 0usize;
    let mut selected = Vec::new();
    for memory in ordered {
        let cost = count_tokens(memory.content());
        if used + cost > budget_tokens {
            continue;
        }
        used += cost;
        selected.push(memory);
    }
    selected
}

fn selection_order<M: MemoryCandidate>(left: &M, right: &M) -> std::cmp::Ordering {
    right
        .importance()
        .total_cmp(&left.importance())
        .then_with(|| right.last_touch().cmp(&left.last_touch()))
        .then_with(|| numeric_id(left.id()).cmp(&numeric_id(right.id())))
        // Non-numeric ids must not make the selection depend on row order.
        .then_with(|| left.id().cmp(right.id()))
}

/// Sort key for a handle id: numeric ids order numerically, anything else
/// sorts after them.
#[must_use]
pub fn numeric_id(id: &str) -> i64 {
    id.parse().unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::{MemoryCandidate, select_memories};

    #[derive(Debug)]
    struct TestMemory {
        id: &'static str,
        content: &'static str,
        confirmed: bool,
        importance: f64,
        touched: i64,
    }

    impl MemoryCandidate for TestMemory {
        fn is_confirmed(&self) -> bool {
            self.confirmed
        }
        fn importance(&self) -> f64 {
            self.importance
        }
        fn last_touch(&self) -> i64 {
            self.touched
        }
        fn id(&self) -> &str {
            self.id
        }
        fn content(&self) -> &str {
            self.content
        }
    }

    fn row(id: &'static str, content: &'static str) -> TestMemory {
        TestMemory {
            id,
            content,
            confirmed: true,
            importance: 0.0,
            touched: 0,
        }
    }

    #[test]
    fn selection_orders_by_importance_touch_and_numeric_id() {
        let rows = [
            TestMemory {
                importance: 0.5,
                touched: 1,
                ..row("10", "ten")
            },
            TestMemory {
                importance: 0.5,
                touched: 2,
                ..row("2", "two")
            },
            TestMemory {
                importance: 0.9,
                ..row("1", "one")
            },
            TestMemory {
                confirmed: false,
                importance: 1.0,
                touched: 9,
                ..row("3", "hidden")
            },
        ];
        let selected = select_memories(&rows, 100, &str::len);
        let ids: Vec<&str> = selected.iter().map(|memory| memory.id).collect();
        assert_eq!(ids, ["1", "2", "10"]);
    }

    #[test]
    fn oversized_row_is_skipped_without_stopping_the_walk() {
        let rows = [row("1", "aaaa"), row("2", "b")];
        let selected = select_memories(&rows, 1, &str::len);
        let ids: Vec<&str> = selected.iter().map(|memory| memory.id).collect();
        assert_eq!(ids, ["2"], "the short fact behind the long one still fits");
    }

    #[test]
    fn selection_borrows_rows_without_copying_them() {
        let rows = [row("1", "one")];
        let selected = select_memories(&rows, 100, &str::len);
        assert_eq!(selected.len(), 1);
        assert!(std::ptr::eq(selected[0], &rows[0]));
    }
}
