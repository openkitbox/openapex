//! Minimal `paint` tests: sanitization, event sequencing, unclosed flush,
//! `replace_suffix` prefix preservation, and folded visible lines.

use std::borrow::Cow;

use ox_tui::contracts::{PaintEvent, ToolGroup};
use ox_tui::paint::MarkdownProcessor;
use ox_tui::paint::ToolGroupProjector;
use ox_tui::paint::markdown::sanitize_visible;

fn text<'a>(event: &'a PaintEvent<'a>) -> &'a str {
    match event {
        PaintEvent::Text(t) => t,
        other => panic!("expected Text, got {other:?}"),
    }
}

fn group(name: &str, args: &str, lines: Vec<&str>, status: &str) -> ToolGroup {
    ToolGroup {
        name: name.to_owned(),
        args_summary: args.to_owned(),
        output_lines: lines.into_iter().map(ToOwned::to_owned).collect(),
        status: status.to_owned(),
        note: None,
    }
}

#[test]
fn esc_clear_is_shown_literally() {
    let mut proc = MarkdownProcessor::new();
    let mut events = proc.push("\u{1b}[2Jhello\n");
    let extra = proc.flush();
    events.extend(extra);
    assert_eq!(
        events.len(),
        1,
        "expected one flushed text event, got {events:?}"
    );
    assert_eq!(text(&events[0]), "<0x1B>[2Jhello\n");
}

#[test]
fn sanitize_covers_controls_c1_and_keeps_newline() {
    assert_eq!(sanitize_visible("\t"), "<0x09>");
    assert_eq!(sanitize_visible("\u{7f}"), "<0x7F>");
    assert_eq!(sanitize_visible("\u{85}"), "<0x85>");
    assert_eq!(sanitize_visible("\nplain"), "\nplain");
}

#[test]
fn table_flushes_prior_text_first() {
    let mut p = MarkdownProcessor::new();
    let mut events = p.push("before\n| a | b |\n| --- | --- |\n| 1 | 2 |\n");
    events.extend(p.flush());
    assert_eq!(events.len(), 2, "expected text then table, got {events:?}");
    assert_eq!(text(&events[0]), "before\n");
    match &events[1] {
        PaintEvent::Table { rows } => {
            let cells: Vec<Vec<&str>> = rows
                .iter()
                .map(|row| row.iter().map(Cow::as_ref).collect())
                .collect();
            assert_eq!(cells, vec![vec!["a", "b"], vec!["1", "2"]]);
        }
        other => panic!("expected Table, got {other:?}"),
    }
}

#[test]
fn code_block_flushes_prior_text_first() {
    let mut p = MarkdownProcessor::new();
    let mut events = p.push("lead\n```rust\nfn main() {}\n```\n");
    events.extend(p.flush());
    assert_eq!(events.len(), 2, "expected text then code, got {events:?}");
    assert_eq!(text(&events[0]), "lead\n");
    match &events[1] {
        PaintEvent::CodeBlock { language, code } => {
            assert_eq!(language.as_deref(), Some("rust"));
            assert_eq!(code.as_ref(), "fn main() {}\n");
        }
        other => panic!("expected CodeBlock, got {other:?}"),
    }
}

#[test]
fn flush_unclosed_table_keeps_header_no_half_code() {
    let mut p = MarkdownProcessor::new();
    let mut events = p.push("| h1 | h2 |\n| --- | --- |\n| x | y |\n");
    events.extend(p.flush());
    assert!(
        events.iter().any(|e| matches!(e, PaintEvent::Table { .. })),
        "confirmed table must survive flush, got {events:?}"
    );
}

#[test]
fn flush_lone_candidate_header_downgrades_to_text() {
    let mut p = MarkdownProcessor::new();
    let events1 = p.push("| only | header |\n");
    assert!(events1.is_empty(), "candidate must wait, got {events1:?}");
    let mut events = events1;
    let extra = p.flush();
    events.extend(extra);
    assert_eq!(events.len(), 1, "expected one text event, got {events:?}");
    assert_eq!(text(&events[0]), "| only | header |\n");
}

#[test]
fn flush_unclosed_code_downgrades_to_text() {
    let mut p = MarkdownProcessor::new();
    let mut events = p.push("```zig\nvar x = 1;\n");
    let extra = p.flush();
    events.extend(extra);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, PaintEvent::CodeBlock { .. })),
        "unclosed code must not emit a half CodeBlock, got {events:?}"
    );
    let joined: String = events.iter().map(text).collect();
    assert_eq!(joined, "```zig\nvar x = 1;\n");
}

#[test]
fn thematic_break_becomes_rule() {
    let mut binding = MarkdownProcessor::new();
    let mut events = binding.push("a\n---\nb\n");
    let extra = binding.flush();
    events.extend(extra);
    assert_eq!(events.len(), 3, "expected text, rule, text, got {events:?}");
    assert_eq!(text(&events[0]), "a\n");
    assert!(matches!(events[1], PaintEvent::Rule));
    assert_eq!(text(&events[2]), "b\n");
}

#[test]
fn render_provisional_keeps_decided_and_skips_partial() {
    let mut p = MarkdownProcessor::new();
    let _ = p.push("decided\npartial-without-newline");
    let preview = p.render_provisional();
    assert!(
        preview.is_empty(),
        "decided text already streamed; partial line must not preview, got {preview:?}"
    );
    let rest = p.flush();
    let joined: String = rest.iter().map(text).collect();
    assert_eq!(joined, "partial-without-newline\n");
}

#[test]
fn upsert_replaces_same_key_in_place() {
    let mut projector = ToolGroupProjector::new();
    projector.upsert(group("bash", "ls", vec!["a"], "running"));
    projector.upsert(group("bash", "ls", vec!["a", "b"], "done"));
    projector.upsert(group("bash", "pwd", vec![], "done"));
    assert_eq!(projector.len(), 2);
    assert_eq!(projector.groups()[0].output_lines, vec!["a", "b"]);
    assert_eq!(projector.groups()[0].status, "done");
    assert_eq!(projector.entry_id_at(0), Some(1));
    assert_eq!(projector.entry_id_at(1), Some(2));
}

#[test]
fn replace_suffix_preserves_public_prefix() {
    let mut projector = ToolGroupProjector::new();
    projector.upsert(group("bash", "one", vec!["1"], "done"));
    projector.upsert(group("bash", "two", vec!["2"], "done"));
    projector.upsert(group("bash", "three", vec!["3"], "done"));
    projector.replace_suffix(2, vec![group("bash", "two-v2", vec!["2v2"], "done")]);
    assert_eq!(projector.len(), 2);
    assert_eq!(projector.groups()[0].args_summary, "one");
    assert_eq!(projector.groups()[0].output_lines, vec!["1"]);
    assert_eq!(projector.groups()[1].args_summary, "two-v2");
}

#[test]
fn folded_visible_lines_are_header_plus_first_five() {
    let mut projector = ToolGroupProjector::new();
    projector.upsert(group(
        "bash",
        "ls",
        vec!["l1", "l2", "l3", "l4", "l5", "l6", "l7"],
        "done",
    ));
    let lines = projector.visible_lines_at(0).expect("group 0 must exist");
    assert_eq!(lines.len(), 6, "header + 5 rows, got {lines:?}");
    assert_eq!(lines[0], "bash ls — done");
    assert_eq!(lines[5], "l5");

    projector.set_open(Some(1));
    let expanded = projector.visible_lines_at(0).expect("group 0 must exist");
    assert_eq!(
        expanded.len(),
        8,
        "header + 7 rows when open, got {expanded:?}"
    );
}
