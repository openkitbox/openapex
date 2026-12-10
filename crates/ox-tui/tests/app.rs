//! Minimal `app` tests: event-to-model mapping and interrupt/prompt state.
//! No network, no tty, no live server.

use serde_json::json;

use ox_tui::app::App;
use ox_tui::contracts::Viewport;
use ox_tui::model::EntryKind;
use ox_tui::transport::Frame;

fn new_app() -> App {
    App::new(Viewport {
        cols: 100,
        rows: 24,
        composer_lines: 1,
    })
}

fn frame(kind: &str, data: serde_json::Value, seq: Option<i64>) -> Frame {
    Frame {
        seq,
        aggregate_id: None,
        kind: kind.to_owned(),
        data,
    }
}

#[test]
fn text_delta_maps_to_assistant_entry_and_cursor() {
    let mut app = new_app();
    app.on_event(&frame("server.connected", json!({}), None));
    app.on_event(&frame(
        "session.text.delta",
        json!({"text": "hello"}),
        Some(3),
    ));
    assert_eq!(app.last_seq(), Some(3));
    assert_eq!(app.status(), "working");
    assert_eq!(app.store().entries().len(), 1);
    assert_eq!(app.store().entries()[0].kind, EntryKind::AssistantText);
}

#[test]
fn durable_cursor_never_goes_backwards() {
    let mut app = new_app();
    app.on_event(&frame("session.text.delta", json!({"text": "a"}), Some(5)));
    app.on_event(&frame("session.text.delta", json!({"text": "b"}), Some(2)));
    assert_eq!(app.last_seq(), Some(5), "replay must not rewind the cursor");
}

#[test]
fn permission_asked_carries_id_and_fails_closed_until_settled() {
    let mut app = new_app();
    app.on_event(&frame(
        "permission.asked",
        json!({"id": "req-7", "description": "approve?"}),
        None,
    ));
    let approval = app.approval().expect("approval recorded");
    assert_eq!(approval.request_id, "req-7");
    assert_eq!(approval.settled_generation, 0, "not settled yet");
    assert!(!approval.diff_visible);
    app.settle_approval();
    assert_eq!(app.approval().unwrap().settled_generation, 24);
    assert!(app.approval().unwrap().diff_visible);
    app.on_event(&frame("permission.replied", json!({"id": "req-7"}), None));
    assert!(app.approval().is_none(), "reply withdraws the request");
}

#[test]
fn form_and_job_events_are_notices_not_crashes() {
    let mut app = new_app();
    app.on_event(&frame(
        "form.created",
        json!({"id": "q-1", "prompt": "pick"}),
        None,
    ));
    assert_eq!(app.status(), "blocked");
    app.on_event(&frame("shell.exited", json!({}), Some(1)));
    app.on_event(&frame("experimental.job.updated", json!({}), Some(2)));
    app.on_event(&frame("mcp.status.changed", json!({}), None));
    app.on_event(&frame("some.future.event", json!({}), None));
}

#[test]
fn finish_events_flush_markdown_and_set_status() {
    let mut app = new_app();
    app.on_event(&frame("session.execution.succeeded", json!({}), Some(9)));
    assert_eq!(app.status(), "done");
    let mut app = new_app();
    app.on_event(&frame(
        "session.execution.failed",
        json!({"error": "x"}),
        Some(9),
    ));
    assert_eq!(app.status(), "error");
    let mut app = new_app();
    app.on_event(&frame("session.execution.interrupted", json!({}), Some(9)));
    assert_eq!(app.status(), "error");
}

#[test]
fn enter_sets_pending_prompt_and_escape_does_not_crash() {
    let mut app = new_app();
    // "hello\r" = text + Enter
    assert!(!app.on_input(b"hello\r", 100, false).unwrap());
    assert_eq!(app.take_prompt().as_deref(), Some("hello"));
    assert!(app.take_prompt().is_none(), "prompt consumed once");
    // Esc gesture with no prior tap does not interrupt.
    app.on_input(b"\x1b", 200, false).unwrap();
    assert!(!app.take_interrupt());
}

#[test]
fn catalog_is_stored_from_rpc_result() {
    let mut app = new_app();
    assert!(app.catalog().is_none());
    app.set_catalog(Some(json!({
        "models": [{"id": "m1"}],
        "agents": [{"id": "apex"}],
        "providers": [{"id": "p1"}],
    })));
    let catalog = app.catalog().expect("catalog installed");
    assert_eq!(catalog["models"][0]["id"], "m1");
    assert_eq!(catalog["agents"][0]["id"], "apex");
}
