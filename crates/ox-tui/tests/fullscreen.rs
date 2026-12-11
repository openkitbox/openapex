//! Headless nsh terminal tests for the fullscreen rebuild.

use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use nsh_engine::HostChannel;
use nsh_platform_tui::{AppOptions, AppView};
use ox_tui::components::app_root;
use ox_tui::transport::Frame;
use ratatui_core::backend::TestBackend;
use ratatui_core::terminal::Terminal;
use serde_json::json;

fn render_until(host: &HostChannel, wanted: &str) -> String {
    let (tx, rx) = mpsc::channel();
    let mut options = AppOptions::default();
    options.host = host.clone();
    options.wake = Some(Arc::new(move || {
        let _ = tx.send(());
    }));
    let mut view = AppView::new(options);
    view.load(app_root()).expect("load fullscreen app");
    let backend = TestBackend::new(100, 24);
    let mut terminal = Terminal::new(backend).expect("test terminal");

    // A host event sent before the listener exists is queued by nsh and
    // delivered once the component has rendered and subscribed.
    host.send("ox.text.delta", json!({ "text": wanted }))
        .expect("send delta");

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        terminal
            .draw(|frame| view.render(frame, frame.area()))
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let screen: String = buffer.content.iter().map(|c| c.symbol()).collect();
        if screen.contains(wanted) {
            return screen;
        }
        assert!(Instant::now() < deadline, "never rendered {wanted:?}");
        let _ = rx.recv_timeout(Duration::from_millis(20));
    }
}

#[test]
fn host_delta_event_renders_in_fullscreen_surface() {
    let host = HostChannel::new();
    let screen = render_until(&host, "hello from rpc");
    assert!(screen.contains("idle >"), "status line renders: {screen:?}");
}

#[test]
fn frame_kind_is_the_event_name() {
    let frame = Frame {
        seq: Some(1),
        aggregate_id: Some("ses1".to_owned()),
        kind: "session.text.delta".to_owned(),
        data: json!({ "text": "x" }),
    };
    assert_eq!(frame.kind, "session.text.delta");
}
