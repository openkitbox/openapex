//! Minimal `model` tests: tail append, entry kinds, floors, and frozen cache.

use std::borrow::Cow;

use ox_tui::contracts::{PaintEvent, Viewport};
use ox_tui::model::{EntryKind, TranscriptStore};

#[test]
fn stream_append_reuses_the_tail_and_keeps_exact_text() {
    let mut store = TranscriptStore::new();
    store.stream_append("Hello ");
    store.stream_append("world");
    assert_eq!(store.entries().len(), 1);
    assert_eq!(store.entries()[0].kind, EntryKind::AssistantText);
    assert_eq!(store.entries()[0].source.as_ref(), "Hello world");
    // A paint event ends the tail; the next delta starts a new entry.
    store.apply(PaintEvent::Text(Cow::Borrowed("done\n")));
    store.stream_append("again");
    assert_eq!(store.entries().len(), 2);
    assert_eq!(store.entries()[1].source.as_ref(), "done\nagain");
}

#[test]
fn paint_events_become_typed_entries() {
    let mut store = TranscriptStore::new();
    store.apply(PaintEvent::Table {
        rows: vec![
            vec![Cow::Borrowed("h1"), Cow::Borrowed("h2")],
            vec![Cow::Borrowed("1"), Cow::Borrowed("2")],
        ],
    });
    store.apply(PaintEvent::CodeBlock {
        language: Some(Cow::Borrowed("rust")),
        code: Cow::Borrowed("fn main() {}"),
    });
    store.apply(PaintEvent::Rule);
    assert_eq!(store.entries()[0].kind, EntryKind::AssistantTable);
    assert!(store.entries()[0].source.contains("|h1|h2|"));
    assert_eq!(store.entries()[1].kind, EntryKind::AssistantCodeBlock);
    assert_eq!(
        store.entries()[1].source.as_ref(),
        "```rust\nfn main() {}\n```"
    );
    assert_eq!(store.entries()[2].kind, EntryKind::ThematicRule);
}

#[test]
fn immutable_prefix_is_never_appended_to() {
    let mut store = TranscriptStore::new();
    let first = store.push_entry(EntryKind::UserTurn, "question", false);
    store.finalize(first);
    assert_eq!(store.finality_floor(), 1);
    // stream_append must start a new tail, not mutate the finalized user turn.
    store.stream_append("answer");
    assert_eq!(store.entries()[0].source.as_ref(), "question");
    assert_eq!(store.entries()[1].source.as_ref(), "answer");
}

#[test]
fn settle_marks_only_fully_scrolled_entries() {
    let mut store = TranscriptStore::new();
    for i in 0..4 {
        let id = store.push_entry(EntryKind::RawBytes, &format!("line{i}\n"), false);
        store.finalize(id);
    }
    // 3 rows of history: first three entries (1 row each) settle.
    store.settle(3);
    assert!(store.entries()[..3].iter().all(|e| e.settled));
    assert!(!store.entries()[3].settled);
    assert_eq!(store.publication_floor(), 3);
    // Floor never rewinds.
    store.settle(1);
    assert_eq!(store.publication_floor(), 3);
}

#[test]
fn frozen_prefix_hit_tracks_source_and_viewport() {
    let mut store = TranscriptStore::new();
    let settled_id = store.push_entry(EntryKind::RawBytes, "settled\n", false);
    store.finalize(settled_id);
    store.stream_append("tail");
    store.settle(1);
    let v1 = Viewport {
        cols: 100,
        rows: 24,
        composer_lines: 1,
    };
    assert!(!store.frozen_prefix_hit(v1), "no cache before confirmation");
    store.confirm_frozen_prefix(v1);
    assert!(store.frozen_prefix_hit(v1), "same bytes + geometry hits");
    let v2 = Viewport { cols: 80, ..v1 };
    assert!(!store.frozen_prefix_hit(v2), "width change invalidates");
    store.stream_append("!"); // mutates the tail only
    assert!(
        store.frozen_prefix_hit(v1),
        "settled prefix unaffected by tail"
    );
    store.finalize(store.entries().last().map(|e| e.id).unwrap());
    store.settle(2);
    assert!(
        !store.frozen_prefix_hit(v1),
        "new settled entry invalidates prefix"
    );
}
