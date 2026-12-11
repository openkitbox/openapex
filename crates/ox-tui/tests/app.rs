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
    assert_eq!(
        app.approval()
            .expect("test value must be present")
            .settled_generation,
        24
    );
    assert!(
        app.approval()
            .expect("test value must be present")
            .diff_visible
    );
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
fn question_flow_answers_every_field_then_replies_once() {
    let mut app = new_app();
    app.on_event(&frame(
        "form.created",
        json!({"form": {"id": "frm-1", "sessionID": "s-1", "title": "t", "fields": [
            {"type": "string", "key": "q0", "title": "Pick one", "custom": true,
             "options": [{"value": "a", "label": "A"}, {"value": "b", "label": "B"}]},
            {"type": "multiselect", "key": "q1", "title": "Pick many",
             "options": [{"value": "x", "label": "X"}, {"value": "y", "label": "Y"}]},
        ]}}),
        None,
    ));
    assert_eq!(
        app.pending_question().expect("question pending").field_key,
        "q0"
    );
    app.on_input(b"\r", 100, false).expect("input ok");
    assert_eq!(
        app.pending_question().expect("question pending").field_key,
        "q1",
        "single-choice answer advances to the next field"
    );
    assert!(app.take_pending_calls().is_empty(), "still collecting");
    app.on_input(b"\r", 110, false).expect("input ok");
    assert!(app.pending_question().is_some(), "toggle does not settle");
    app.on_input(b"\t", 120, false).expect("input ok");
    assert!(app.pending_question().is_none(), "all fields answered");
    let calls = app.take_pending_calls();
    assert_eq!(calls.len(), 1, "exactly one form.reply");
    assert_eq!(calls[0].0, "form.reply");
    assert_eq!(
        calls[0].1,
        json!({"sessionID": "s-1", "formID": "frm-1", "answer": {"q0": "a", "q1": ["x"]}})
    );
}

#[test]
fn question_freeform_uses_composer_text() {
    let mut app = new_app();
    app.on_event(&frame(
        "form.created",
        json!({"form": {"id": "frm-2", "sessionID": "s-1", "title": "t", "fields": [
            {"type": "string", "key": "q0", "title": "Say something", "custom": true},
        ]}}),
        None,
    ));
    app.on_input(b"hello\r", 100, false).expect("input ok");
    assert!(app.pending_question().is_none());
    let calls = app.take_pending_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1["answer"], json!({"q0": "hello"}));
}

#[test]
fn ctrl_o_toggles_fullscreen_transcript_and_scrolls() {
    let mut app = new_app();
    app.on_event(&frame(
        "session.text.delta",
        json!({"text": "one\ntwo\nthree"}),
        Some(1),
    ));
    app.on_input(b"\x0f", 100, false).expect("input ok");
    assert!(app.fullscreen_transcript(), "Ctrl+O opens the transcript");
    app.on_input(b"\x1b[A", 110, false).expect("input ok");
    assert_eq!(app.transcript_scroll(), 1, "up scrolls away from the tail");
    app.on_input(b"\x0f", 120, false).expect("input ok");
    assert!(!app.fullscreen_transcript(), "Ctrl+O again exits");
    assert_eq!(app.transcript_scroll(), 0, "exit resets the scroll");
}

#[test]
fn usage_and_settings_commands_open_pages() {
    let mut app = new_app();
    app.set_session_id(Some("s-1".to_owned()));
    app.on_input(b"/usage\r", 100, false).expect("input ok");
    app.show_usage(
        &json!({"data": {"id": "s-1", "tokens": {"input": 10, "output": 3}, "cost": 0.5}}),
    );
    assert_eq!(app.page_kind(), Some(ox_tui::app::PageKind::Usage));
    let lines = app.page_lines().expect("page open");
    assert!(lines.iter().any(|line| line.contains("tokens input: 10")));
    assert!(lines.iter().any(|line| line.contains("cost: 0.5")));
    app.on_input(b"/settings\r", 110, false).expect("input ok");
    app.show_settings(None);
    assert_eq!(app.page_kind(), Some(ox_tui::app::PageKind::Settings));
    assert!(
        app.page_lines()
            .expect("page open")
            .iter()
            .any(|line| line.starts_with("viewport:"))
    );
}

/// Row text of a rendered target grid, for footer-band assertions.
fn grid_row_text(target: &ox_tui::vt::Grid, row: u16) -> String {
    let mut text = String::new();
    for col in 1..=target.cols {
        text.push(target.cell(col, row).ch);
    }
    text.trim_end().to_owned()
}

#[test]
fn approval_band_renders_choices_and_file_context() {
    let mut app = new_app();
    app.on_event(&frame(
        "permission.asked",
        json!({"id": "req-9", "sessionID": "s-1", "action": "edit",
               "resources": ["src/main.rs"], "save": ["src/main.rs"]}),
        None,
    ));
    let prev = ox_tui::vt::Grid::new(100, 24);
    let target = app.render_target(&prev);
    let mut lines = Vec::new();
    for row in 1..=target.rows {
        lines.push(grid_row_text(&target, row));
    }
    assert!(
        lines
            .iter()
            .any(|line| line.contains("approve? src/main.rs")),
        "band names the resource first: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("Yes, allow once")),
        "allow-once choice rendered: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("No, reject")),
        "reject choice rendered: {lines:?}"
    );
}

#[test]
fn approval_affirmative_keys_fail_closed_until_settled() {
    let mut app = new_app();
    app.on_event(&frame(
        "permission.asked",
        json!({"id": "req-9", "sessionID": "s-1", "action": "edit",
               "resources": ["src/main.rs"]}),
        None,
    ));
    // Not settled: y must not produce a decision.
    app.on_input(b"y", 100, false).expect("input ok");
    assert!(
        app.take_approval_decision().is_none(),
        "y before settle is refused fail-closed"
    );
    // n (reject) is always safe.
    app.on_input(b"n", 110, false).expect("input ok");
    let (id, decision) = app
        .take_approval_decision()
        .expect("reject decision recorded");
    assert_eq!(id, "req-9");
    assert_eq!(decision, "reject");
    // After settling at this geometry, y records the allow-once decision.
    app.settle_approval();
    app.on_input(b"y", 120, false).expect("input ok");
    let (_, decision) = app
        .take_approval_decision()
        .expect("allow decision recorded after settle");
    assert_eq!(decision, "once");
}

#[test]
fn approval_long_document_must_be_scrolled_to_end_before_settle() {
    let mut app = new_app();
    // 30-line patch in a 24-row terminal: the review window holds 18
    // lines, so the document cannot be reviewed from scroll 0.
    let patch = (0..30)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.on_event(&frame(
        "permission.asked",
        json!({"id": "req-long", "sessionID": "s-1", "action": "edit",
               "resources": ["src/main.rs"], "patch": patch}),
        None,
    ));
    app.settle_approval();
    let approval = app.approval().expect("approval recorded");
    assert!(!approval.diff_visible, "not reviewed to the end yet");
    assert_eq!(approval.scroll, 0);
    // y stays fail-closed before the end is reached and settled.
    app.on_input(b"y", 100, false).expect("input ok");
    assert!(app.take_approval_decision().is_none());

    // PageUp (ESC[5~) advances the document toward its end.
    app.on_input(b"\x1b[5~", 110, false).expect("input ok");
    let approval = app.approval().expect("approval still pending");
    assert!(
        approval.scroll > 0,
        "document scrolled: {}",
        approval.scroll
    );
    app.settle_approval();
    assert!(
        !app.approval().expect("approval still pending").diff_visible,
        "still not at the end"
    );

    // Repeated PageUp reaches the end; settle then records readiness.
    for t in 120..140 {
        app.on_input(b"\x1b[5~", t, false).expect("input ok");
    }
    app.settle_approval();
    let approval = app.approval().expect("approval still pending");
    assert!(
        approval.diff_visible,
        "end reached and settled: scroll={}",
        approval.scroll
    );
    app.on_input(b"y", 200, false).expect("input ok");
    let (_, decision) = app
        .take_approval_decision()
        .expect("allow decision recorded after end-settle");
    assert_eq!(decision, "once");
}

#[test]
fn help_command_opens_fullscreen_help_page() {
    let mut app = new_app();
    app.on_input(b"/help\r", 100, false).expect("input ok");
    assert_eq!(app.page_kind(), Some(ox_tui::app::PageKind::Help));
    let lines = app.page_lines().expect("help page open");
    assert!(lines.iter().any(|line| line.contains("/model")));
    assert!(lines.iter().any(|line| line.contains("Ctrl+O")));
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
    assert!(
        !app.on_input(b"hello\r", 100, false)
            .expect("test value must be present")
    );
    assert_eq!(app.take_prompt().as_deref(), Some("hello"));
    assert!(app.take_prompt().is_none(), "prompt consumed once");
    // Esc gesture with no prior tap does not interrupt.
    app.on_input(b"\x1b", 200, false)
        .expect("test value must be present");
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

#[test]
fn empty_first_frame_shows_divider_and_hint() {
    let app = new_app();
    let prev = ox_tui::vt::Grid::new(100, 24);
    let target = app.render_target(&prev);
    // Comma-free direct row read: divider row is footer_top; look for the glyph.
    let mut found_divider = false;
    let mut found_hint = false;
    for row in 0..target.rows {
        for col in 0..target.cols {
            let ch = target.cell(col + 1, row + 1).ch;
            if ch == '\u{2500}' {
                found_divider = true;
            }
        }
    }
    let mut hint = String::new();
    // Under compact_until_full the hint sits at the band bottom, which is
    // above the shell line on an empty first frame: scan every row.
    for row in 0..target.rows {
        let mut line = String::new();
        for col in 0..target.cols {
            line.push(target.cell(col + 1, row + 1).ch);
        }
        if line.contains("Ctrl-C") {
            found_hint = true;
            hint = line;
        }
    }
    assert!(
        found_divider,
        "footer divider must be visible on the first frame"
    );
    assert!(
        found_hint,
        "hint row must be visible on the first frame, got {hint:?}"
    );
}

#[test]
fn clamp_viewport_falls_back_and_preserves() {
    assert_eq!(ox_tui::frame::clamp_viewport(0, 0), (80, 24));
    assert_eq!(ox_tui::frame::clamp_viewport(120, 40), (120, 40));
    assert_eq!(ox_tui::frame::clamp_viewport(1, 1), (1, 1));
}

fn catalog_app() -> App {
    let mut app = new_app();
    app.set_session_id(Some("ses1".to_owned()));
    app.set_catalog(Some(json!({
        "models": [
            {"id": "m1", "providerID": "p1", "name": "Model One", "variants": []},
            {"id": "m2", "providerID": "p1", "name": "Model Two", "variants": [{"id": "low"}, {"id": "high"}]},
            {"id": "slim", "providerID": "p1", "name": "Slim", "variants": []}
        ],
        "agents": [
            {"id": "apex", "name": "apex", "mode": "primary"},
            {"id": "review", "name": "review", "mode": "subagent"}
        ],
        "providers": [{"id": "p1"}]
    })));
    app
}

fn enter(app: &mut App) {
    assert!(
        !app.on_input(b"\r", 500, false)
            .expect("test value must be present"),
        "enter must not quit"
    );
}

#[test]
fn model_picker_then_effort_picker_queues_variant() {
    let mut app = catalog_app();
    assert!(
        !app.on_input(b"/model\r", 100, false)
            .expect("test value must be present")
    );
    assert!(app.picker_is_open(), "/model opens picker");
    // Down to second model (has variants), Enter opens effort picker.
    assert!(
        !app.on_input(b"\x1b[B", 110, false)
            .expect("test value must be present")
    );
    enter(&mut app);
    assert!(app.picker_is_open(), "variants continue into effort picker");
    enter(&mut app);
    assert!(!app.picker_is_open(), "effort confirmed closes picker");
    let calls = app.take_pending_calls();
    assert_eq!(
        calls.len(),
        1,
        "one session.model call queued, got {calls:?}"
    );
    assert_eq!(calls[0].0, "session.model");
    assert_eq!(calls[0].1["sessionID"], "ses1");
    assert_eq!(calls[0].1["model"]["providerID"], "p1");
    assert_eq!(calls[0].1["model"]["id"], "m2");
    assert_eq!(calls[0].1["model"]["variant"], "low");
    assert!(app.take_prompt().is_none(), "slash command is not a prompt");
}

#[test]
fn model_picker_without_variants_queues_directly() {
    let mut app = catalog_app();
    assert!(
        !app.on_input(b"/model\r", 100, false)
            .expect("test value must be present")
    );
    enter(&mut app);
    let calls = app.take_pending_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1["model"]["id"], "m1");
    assert!(calls[0].1["model"].get("variant").is_none());
}

#[test]
fn agent_picker_queues_session_agent() {
    let mut app = catalog_app();
    assert!(
        !app.on_input(b"/agent\r", 100, false)
            .expect("test value must be present")
    );
    assert!(app.picker_is_open());
    assert!(
        !app.on_input(b"\x1b[B", 110, false)
            .expect("test value must be present")
    );
    enter(&mut app);
    let calls = app.take_pending_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "session.agent");
    assert_eq!(calls[0].1["agent"], "review");
}

#[test]
fn fork_and_compact_and_new_queue_expected_methods() {
    let mut app = catalog_app();
    for (input, _method) in [
        ("/fork\r", "session.fork"),
        ("/compact\r", "session.compact"),
        ("/new\r", "session.create"),
    ] {
        assert!(
            !app.on_input(input.as_bytes(), 100, false)
                .expect("test value must be present")
        );
    }
    let calls = app.take_pending_calls();
    let methods: Vec<&str> = calls.iter().map(|(m, _)| m.as_str()).collect();
    assert_eq!(
        methods,
        ["session.fork", "session.compact", "session.create"]
    );
    assert_eq!(calls[0].1["sessionID"], "ses1");
    assert_eq!(calls[1].1["sessionID"], "ses1");
}

#[test]
fn slim_queues_slim_model_and_quit_returns_true() {
    let mut app = catalog_app();
    assert!(
        !app.on_input(b"/slim\r", 100, false)
            .expect("test value must be present")
    );
    let calls = app.take_pending_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "session.model");
    assert_eq!(calls[0].1["model"]["id"], "slim");
    assert!(
        app.on_input(b"/quit\r", 200, false)
            .expect("test value must be present"),
        "/quit quits"
    );
}

#[test]
fn session_picker_sets_switch_and_reset_clears_transcript() {
    let mut app = catalog_app();
    app.on_event(&frame(
        "session.text.delta",
        json!({"text": "old"}),
        Some(7),
    ));
    assert_eq!(app.store().entries().len(), 1);
    app.open_picker_from_sessions(&json!({"data": [{"id": "ses99", "title": "Other"}]}));
    assert!(app.picker_is_open());
    enter(&mut app);
    assert_eq!(app.take_switch().as_deref(), Some("ses99"));
    app.reset_for_session("ses99".to_owned());
    assert_eq!(app.session_id(), Some("ses99"));
    assert!(
        app.store().entries().is_empty(),
        "old transcript dropped on switch"
    );
    assert_eq!(app.last_seq(), None);
    assert_eq!(app.composer(), "");
}

#[test]
fn skill_picker_attaches_to_next_prompt_state() {
    let mut app = catalog_app();
    app.open_picker_from_skills(
        &json!({"data": [{"id": "sk1", "name": "Skill One", "description": "d"}]}),
    );
    assert!(app.picker_is_open());
    enter(&mut app);
    assert_eq!(app.take_pending_skill().as_deref(), Some("sk1"));
}

#[test]
fn mcp_picker_toggles_by_connected_flag() {
    let mut app = catalog_app();
    // Object-shaped status {"status":"connected"} is the compat.rs mcp.list shape.
    app.open_picker_from_mcp(&json!({"data": [
        {"name": "live", "status": {"status": "connected"}},
        {"name": "down", "status": {"status": "failed", "error": "boom"}}
    ]}));
    enter(&mut app);
    let mut calls = app.take_pending_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "mcp.disconnect");
    assert_eq!(calls[0].1["server"], "live");
    // Second row (string/object failed) reconnects.
    app.open_picker_from_mcp(&json!({"data": [{"name": "down", "status": "failed"}]}));
    enter(&mut app);
    calls = app.take_pending_calls();
    assert_eq!(calls[0].0, "mcp.connect");
    assert_eq!(calls[0].1["server"], "down");
}

#[test]
fn probe_pair_completes_and_timeout_polls_once() {
    let mut app = catalog_app();
    assert!(app.probe_can_begin());
    assert!(app.begin_probe(1_000), "first begin succeeds");
    assert!(!app.begin_probe(1_010), "second begin while waiting fails");
    // Dual-column CPR pair at row 12: col1 then col2.
    assert!(
        !app.on_input(b"\x1b[12;1R\x1b[12;2R", 1_020, false)
            .expect("test value must be present")
    );
    assert_eq!(
        app.take_probe_result(),
        Some(12),
        "matching pair completes probe"
    );
    assert_eq!(app.composer(), "", "CPR bytes never reach composer");
    assert!(app.probe_can_begin(), "probe idle after completion");
    // Timeout path: 100ms idle window, polls true exactly once.
    assert!(app.begin_probe(2_000));
    assert!(!app.poll_probe(2_050));
    assert!(app.poll_probe(2_100), "deadline expiry reported");
    assert!(!app.poll_probe(2_200), "expiry reported exactly once");
}

#[test]
fn picker_escape_closes_without_queueing() {
    let mut app = catalog_app();
    assert!(
        !app.on_input(b"/model\r", 100, false)
            .expect("test value must be present")
    );
    assert!(app.picker_is_open());
    // Bare ESC needs the 30ms quiet flush in on_input terms: feed then flush time.
    app.on_input(b"\x1b", 200, false)
        .expect("test value must be present");
    // Next input after quiet period flushes the staged ESC.
    app.on_input(b"x", 300, false)
        .expect("test value must be present");
    assert!(!app.picker_is_open(), "escape closes picker");
    assert!(app.take_pending_calls().is_empty(), "escape queues nothing");
}

#[test]
fn theme_probe_settles_from_osc11_and_fence() {
    use ox_tui::app::Theme;
    use ox_tui::term::Rgb;

    let mut app = new_app();
    app.begin_theme_probe(None);
    assert!(app.theme_probing(), "unpinned probe waits for the reply");
    assert!(
        app.feed_theme_reply("11;rgb:ffff/ffff/ffff"),
        "OSC 11 settles"
    );
    assert_eq!(
        app.theme(),
        Theme::Light(Some(Rgb {
            r: 0xff,
            g: 0xff,
            b: 0xff
        }))
    );
    // A late reply after settling changes nothing.
    assert!(!app.feed_theme_reply("11;rgb:0000/0000/0000"));
    assert_eq!(
        app.theme(),
        Theme::Light(Some(Rgb {
            r: 0xff,
            g: 0xff,
            b: 0xff
        }))
    );

    // DA fence with no OSC 11 answer: COLORFGBG decides, else dark guess.
    let mut app = new_app();
    app.begin_theme_probe(None);
    assert!(app.settle_theme_from_colorfgbg(Some("15;15")));
    assert_eq!(app.theme(), Theme::Light(None));

    let mut app = new_app();
    app.begin_theme_probe(None);
    assert!(app.settle_theme_from_colorfgbg(Some("15;0")));
    assert_eq!(app.theme(), Theme::Dark(None));

    let mut app = new_app();
    app.begin_theme_probe(None);
    assert!(app.settle_theme_from_colorfgbg(None));
    assert_eq!(app.theme(), Theme::Dark(None), "dark is the silent guess");

    // Pin wins over every probe reply.
    let mut app = new_app();
    app.begin_theme_probe(Some(false));
    assert_eq!(app.theme(), Theme::Dark(None));
    assert!(!app.feed_theme_reply("11;rgb:ffff/ffff/ffff"));
    assert_eq!(app.theme(), Theme::Dark(None));
}

#[test]
fn osc11_reply_bytes_drive_the_theme_probe() {
    use ox_tui::app::Theme;

    let mut app = new_app();
    app.begin_theme_probe(None);
    app.on_input(b"\x1b]11;rgb:1c1c/1c1c/1c1c\x07", 100, false)
        .expect("input ok");
    assert_eq!(
        app.theme(),
        Theme::Dark(Some(ox_tui::term::Rgb {
            r: 0x1c,
            g: 0x1c,
            b: 0x1c
        }))
    );
    assert!(!app.theme_probing());
}

#[test]
fn copy_command_queues_clipboard_text() {
    let mut app = new_app();
    app.on_event(&frame(
        "session.text.delta",
        json!({"text": "the answer"}),
        Some(1),
    ));
    app.on_input(b"/copy\r", 100, false).expect("input ok");
    assert_eq!(app.take_clipboard().as_deref(), Some("the answer"));

    app.on_input(b"/copy explicit text\r", 110, false)
        .expect("input ok");
    assert_eq!(app.take_clipboard().as_deref(), Some("explicit text"));

    // Empty transcript: nothing queued, no panic.
    let mut app = new_app();
    app.on_input(b"/copy\r", 100, false).expect("input ok");
    assert_eq!(app.take_clipboard(), None);
}

#[test]
fn activity_label_tracks_turn_clock_blink_and_tokens() {
    let mut app = new_app();
    // Submit a prompt at t=1000: the turn clock starts there.
    app.on_input(b"hello\r", 1_000, false).expect("input ok");
    assert_eq!(app.status(), "working");
    // t=1400: 0s elapsed, lit half blink, no tokens yet.
    app.tick(1_400);
    assert_eq!(
        app.activity_label().as_deref(),
        Some("\u{2022} Thinking (0s)")
    );
    // t=2000: 1s elapsed; blink is locked to the seconds digit
    // ((2000-1000)/500 = 2, even) -> lit again.
    app.tick(2_000);
    assert_eq!(
        app.activity_label().as_deref(),
        Some("\u{2022} Thinking (1s)")
    );
    // A step streams and ends with tokens: phase flips and the token
    // suffix appears; step.ended accumulates.
    app.on_event(&frame("session.step.streamed", json!({}), Some(1)));
    app.on_event(&frame(
        "session.step.ended",
        json!({"tokens": {"input": 1200, "output": 340}}),
        Some(2),
    ));
    app.tick(2_400);
    // (2400-1000)/500 = 2 (even) -> lit.
    assert_eq!(
        app.activity_label().as_deref(),
        Some("\u{2022} Generating (1s) (\u{2191}1.2k \u{2193}340)")
    );
    // Usage-updated replaces (cumulative) rather than accumulating.
    app.on_event(&frame(
        "session.usage.updated",
        json!({"tokens": {"input": 2000, "output": 500}}),
        Some(3),
    ));
    assert_eq!(
        app.activity_label().as_deref(),
        Some("\u{2022} Generating (1s) (\u{2191}2k \u{2193}500)")
    );
}

#[test]
fn turn_clock_freezes_while_blocked_on_approval() {
    let mut app = new_app();
    app.on_input(b"hello\r", 1_000, false).expect("input ok");
    app.tick(3_000);
    assert_eq!(
        app.activity_label().as_deref(),
        Some("\u{2022} Thinking (2s)")
    );
    // Approval at t=3000 freezes the clock (steady lit, 2s held).
    app.on_event(&frame(
        "permission.asked",
        json!({"id": "req-1", "sessionID": "s-1", "action": "edit",
               "resources": ["src/main.rs"]}),
        Some(1),
    ));
    app.tick(9_000);
    assert_eq!(
        app.activity_label().as_deref(),
        Some("\u{2022} Thinking (2s)"),
        "wait excluded: clock holds at 2s for the whole approval"
    );
    // Reply at t=9000 resumes from 2s.
    app.on_event(&frame("permission.replied", json!({}), Some(2)));
    app.tick(10_000);
    assert_eq!(
        app.activity_label().as_deref(),
        Some("\u{2022} Thinking (3s)")
    );
}

#[test]
fn completed_turn_shows_token_summary_without_clock() {
    let mut app = new_app();
    app.on_input(b"hello\r", 1_000, false).expect("input ok");
    app.on_event(&frame(
        "session.step.ended",
        json!({"tokens": {"input": 100, "output": 20}}),
        Some(1),
    ));
    app.on_event(&frame("session.execution.succeeded", json!({}), Some(2)));
    app.tick(5_000);
    assert_eq!(
        app.activity_label().as_deref(),
        Some("  (\u{2191}100 \u{2193}20)")
    );
    // And it renders into the footer band.
    let prev = ox_tui::vt::Grid::new(100, 24);
    let target = app.render_target(&prev);
    assert!(
        (1..=target.rows).any(|r| grid_row_text(&target, r).contains("\u{2191}100")),
        "activity summary rendered in the footer band"
    );
}

#[test]
fn interrupt_rename_theme_version_clear_commands() {
    use ox_tui::app::Theme;

    let mut app = catalog_app();
    // /interrupt queues session.interrupt with the current session.
    app.on_input(b"/interrupt\r", 100, false).expect("input ok");
    let calls = app.take_pending_calls();
    assert_eq!(calls.len(), 1, "interrupt queued, got {calls:?}");
    assert_eq!(calls[0].0, "session.interrupt");
    assert_eq!(calls[0].1["sessionID"], "ses1");

    // /rename without a title queues nothing; with one it queues update.
    app.on_input(b"/rename\r", 110, false).expect("input ok");
    assert!(
        app.take_pending_calls().is_empty(),
        "bare /rename is a usage notice"
    );
    app.on_input(b"/rename My Title\r", 120, false)
        .expect("input ok");
    let calls = app.take_pending_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "session.update");
    assert_eq!(calls[0].1["title"], "My Title");

    // /theme pins explicitly; bare /theme only reads.
    app.on_input(b"/theme light\r", 130, false)
        .expect("input ok");
    assert_eq!(app.theme(), Theme::Light(None));
    app.on_input(b"/theme\r", 140, false).expect("input ok");
    assert_eq!(app.theme(), Theme::Light(None));

    // /version queues nothing (notice only) and does not quit.
    assert!(
        !app.on_input(b"/version\r", 150, false).expect("input ok"),
        "/version does not quit"
    );
    assert!(app.take_pending_calls().is_empty());

    // /clear drops transcript entries (the notice itself lands after reset).
    app.on_event(&frame(
        "session.text.delta",
        json!({"text": "old"}),
        Some(9),
    ));
    assert!(!app.store().entries().is_empty());
    app.on_input(b"/clear\r", 160, false).expect("input ok");
    assert_eq!(
        app.store().entries().len(),
        1,
        "only the cleared notice remains"
    );
    assert!(app.store().entries()[0].source.contains("cleared"));
}

#[test]
fn saved_permissions_picker_clears_selected() {
    let mut app = catalog_app();
    app.open_picker_from_permissions(&json!({"data": [
        {"id": "psv_1", "action": "edit", "resource": "src/main.rs"},
        {"id": "psv_2", "action": "shell", "resource": "cargo test"}
    ]}));
    assert!(app.picker_is_open(), "/permissions rows open the picker");
    enter(&mut app);
    let calls = app.take_pending_calls();
    assert_eq!(calls.len(), 1, "one clear queued, got {calls:?}");
    assert_eq!(calls[0].0, "permission.saved.clear");
    assert_eq!(calls[0].1["id"], "psv_1");
}

#[test]
fn status_stats_agents_reset_commands() {
    // /agents aliases the /agent picker.
    let mut app = catalog_app();
    app.on_input(b"/agents\r", 100, false).expect("input ok");
    assert!(app.picker_is_open(), "/agents opens the agent picker");

    // /stats opens the local counters page without any RPC.
    let mut app = catalog_app();
    app.on_input(b"/stats\r", 110, false).expect("input ok");
    assert_eq!(app.page_kind(), Some(ox_tui::app::PageKind::Stats));
    let lines = app.page_lines().expect("stats page open");
    assert!(
        lines.iter().any(|line| line.contains("transcript entries")),
        "stats shows transcript count: {lines:?}"
    );

    // /reset queues a fresh-session create like /new.
    let mut app = catalog_app();
    app.on_input(b"/reset\r", 120, false).expect("input ok");
    let calls = app.take_pending_calls();
    assert_eq!(calls.len(), 1, "one create queued, got {calls:?}");
    assert_eq!(calls[0].0, "session.create");

    // /status page renders session info supplied by session.get.
    let mut app = catalog_app();
    app.show_status(Some(&json!({
        "data": {"id": "ses1", "agent": "apex", "model": {"id": "m1"}}
    })));
    assert_eq!(app.page_kind(), Some(ox_tui::app::PageKind::Status));
    let lines = app.page_lines().expect("status page open");
    assert!(
        lines.iter().any(|line| line.contains("session: ses1")),
        "status shows session id: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("model: m1")),
        "status shows model: {lines:?}"
    );
}

#[test]
fn provider_picker_narrows_to_model_picker() {
    let mut app = catalog_app();
    app.open_picker_from_providers(&json!({"data": [{"id": "p1", "name": "Provider One"}]}));
    assert!(app.picker_is_open(), "/provider rows open the picker");
    enter(&mut app);
    assert!(
        app.picker_is_open(),
        "provider choice opens the model picker"
    );
    enter(&mut app);
    let calls = app.take_pending_calls();
    assert_eq!(calls.len(), 1, "one model call queued, got {calls:?}");
    assert_eq!(calls[0].0, "session.model");
    assert_eq!(calls[0].1["model"]["providerID"], "p1");
    assert_eq!(calls[0].1["model"]["id"], "m1");
}

#[test]
fn server_stats_page_renders_aggregates() {
    let mut app = catalog_app();
    app.show_server_stats(&json!({"data": {
        "range": {"from": 1, "to": 9},
        "sessions": 3,
        "steps": 12,
        "tokens": {"input": 100, "output": 40, "reasoning": 5, "cache": {"read": 7, "write": 2}},
        "cost": 1.25,
        "tools": {"mode": "summary", "totals": {"calls": 8, "succeeded": 7, "failed": 1, "unfinished": 0}},
        "models": [{"model": {"id": "m1", "providerID": "p1"}, "steps": 4, "cost": 0.5}]
    }}));
    assert_eq!(app.page_kind(), Some(ox_tui::app::PageKind::Stats));
    let lines = app.page_lines().expect("server stats page open");
    for needle in [
        "sessions: 3",
        "steps: 12",
        "tokens input: 100",
        "tokens cache read/write: 7/2",
        "cost: 1.25",
        "tools succeeded: 7",
        "model m1:",
        "transcript entries:",
    ] {
        assert!(
            lines.iter().any(|line| line.contains(needle)),
            "stats page shows {needle:?}: {lines:?}"
        );
    }
}

#[test]
fn latest_user_message_id_skips_assistant_rows() {
    let id = App::latest_user_message_id(&json!({
        "data": [
            {"type": "assistant", "id": "msg_a"},
            {"type": "user", "id": "msg_u"},
            {"type": "user", "id": "msg_old"}
        ],
        "cursor": {"previous": null, "next": "c1"}
    }));
    assert_eq!(id.as_deref(), Some("msg_u"), "newest user message wins");

    let none = App::latest_user_message_id(&json!({
        "data": [{"type": "assistant", "id": "msg_a"}]
    }));
    assert_eq!(none, None, "no user message means nothing to undo");
}

#[test]
fn close_image_images_shell_commands() {
    // /close quits the TUI instance like /quit.
    let mut app = catalog_app();
    assert!(
        app.on_input(b"/close\r", 100, false).expect("input ok"),
        "/close quits"
    );

    // /image attaches a file URI to the pending set for the next prompt.
    let mut app = catalog_app();
    app.on_input(b"/image /tmp/a.png\r", 110, false)
        .expect("input ok");
    app.on_input(b"/img file:///tmp/b.png\r", 120, false)
        .expect("input ok");
    let files = app.take_pending_files();
    assert_eq!(
        files,
        vec![
            "file:///tmp/a.png".to_owned(),
            "file:///tmp/b.png".to_owned()
        ],
        "pending file URIs queued in order"
    );

    // /images clear drops pending attachments.
    app.on_input(b"/image /tmp/c.png\r", 130, false)
        .expect("input ok");
    app.on_input(b"/images clear\r", 140, false)
        .expect("input ok");
    assert!(
        app.take_pending_files().is_empty(),
        "/images clear empties pending attachments"
    );

    // Bare /image and /shell only print usage, queueing nothing.
    let mut app = catalog_app();
    app.on_input(b"/image\r", 150, false).expect("input ok");
    assert!(
        app.take_pending_files().is_empty(),
        "bare /image attaches nothing"
    );
    app.on_input(b"/shell\r", 160, false).expect("input ok");
    assert!(
        app.take_pending_calls().is_empty(),
        "bare /shell queues no call"
    );

    // /shell queues a session.shell call for this session.
    let mut app = catalog_app();
    app.on_input(b"/shell ls -la\r", 170, false)
        .expect("input ok");
    let calls = app.take_pending_calls();
    assert_eq!(calls.len(), 1, "one shell call queued, got {calls:?}");
    assert_eq!(calls[0].0, "session.shell");
    assert_eq!(calls[0].1["sessionID"], "ses1");
    assert_eq!(calls[0].1["command"], "ls -la");
}

#[test]
fn settings_page_enter_opens_selected_picker() {
    use ox_tui::app::PageKind;

    // Default selection is agent: Enter closes the page and opens the agent picker.
    let mut app = catalog_app();
    app.show_settings(None);
    assert_eq!(app.page_kind(), Some(PageKind::Settings));
    enter(&mut app);
    assert!(app.page_kind().is_none(), "enter closes the settings page");
    assert!(app.picker_is_open(), "agent row opens the agent picker");
    enter(&mut app);
    let calls = app.take_pending_calls();
    assert_eq!(calls.len(), 1, "agent confirm queues one call: {calls:?}");
    assert_eq!(calls[0].0, "session.agent");

    // Down selects model: Enter opens the model picker instead.
    let mut app = catalog_app();
    app.show_settings(None);
    app.on_input(b"\x1b[B", 100, false).expect("input ok");
    assert_eq!(
        app.page_kind(),
        Some(PageKind::Settings),
        "down keeps the page open"
    );
    enter(&mut app);
    assert!(app.picker_is_open(), "model row opens the model picker");
    enter(&mut app);
    let calls = app.take_pending_calls();
    assert_eq!(calls.len(), 1, "model confirm queues one call: {calls:?}");
    assert_eq!(calls[0].0, "session.model");

    // Esc closes the page without opening a picker. A bare ESC is staged by
    // the decoder until 30 ms of quiet (ESC_QUIET_MS), so advance the clock.
    let mut app = catalog_app();
    app.show_settings(None);
    app.on_input(b"\x1b", 110, false).expect("input ok");
    app.on_input(b"", 150, false).expect("input ok");
    assert!(app.page_kind().is_none(), "esc closes the settings page");
    assert!(!app.picker_is_open(), "esc opens no picker");
}

#[test]
fn settings_page_marks_selected_row() {
    let mut app = catalog_app();
    app.show_settings(Some(&json!({
        "data": {"id": "ses1", "agent": "apex", "model": {"id": "m1"}}
    })));
    let prev = ox_tui::vt::Grid::new(100, 24);
    let target = app.render_target(&prev);
    let mut rows = Vec::new();
    for row in 1..=target.rows {
        rows.push(grid_row_text(&target, row));
    }
    let agent_row = rows
        .iter()
        .find(|line| line.contains("agent:"))
        .expect("agent row rendered");
    assert!(
        agent_row.starts_with('›'),
        "agent selected by default: {agent_row:?}"
    );
    let model_row = rows
        .iter()
        .find(|line| line.contains("model:"))
        .expect("model row rendered");
    assert!(
        !model_row.contains('›'),
        "model not selected: {model_row:?}"
    );

    app.on_input(b"\x1b[B", 100, false).expect("input ok");
    let target = app.render_target(&prev);
    let mut rows = Vec::new();
    for row in 1..=target.rows {
        rows.push(grid_row_text(&target, row));
    }
    let model_row = rows
        .iter()
        .find(|line| line.contains("model:"))
        .expect("model row rendered");
    assert!(
        model_row.contains('›'),
        "down marks the model row: {model_row:?}"
    );
}

#[test]
fn fullscreen_transcript_and_pages_page_by_ten() {
    // Fullscreen transcript: PageUp moves 10 rows toward the head, PageDown
    // back toward the tail, both saturating at zero.
    let mut app = new_app();
    app.on_input(b"/transcript\r", 110, false)
        .expect("input ok");
    assert!(app.fullscreen_transcript(), "transcript open");
    app.on_input(b"\x1b[5~", 120, false).expect("pageup");
    assert_eq!(app.transcript_scroll(), 10, "pageup advances 10 rows");
    app.on_input(b"\x1b[6~", 130, false).expect("pagedown");
    assert_eq!(app.transcript_scroll(), 0, "pagedown returns toward tail");

    // Read-only page: PageDown advances 10 lines, PageUp rewinds.
    let mut app = catalog_app();
    app.show_help();
    assert_eq!(app.page_kind(), Some(ox_tui::app::PageKind::Help));
    app.on_input(b"\x1b[6~", 140, false).expect("pagedown");
    let target = app.render_target(&ox_tui::vt::Grid::new(100, 24));
    assert!(
        grid_row_text(&target, 2).is_empty() || !grid_row_text(&target, 2).contains("commands:"),
        "pagedown scrolled the help page"
    );
}
