//! Fullscreen app definition rendered by nsh's terminal backend.
//!
//! Signals are the only state: RPC frames arrive as host events and set them;
//! components read them and call the host for prompt submit / quit. No module
//! here owns a terminal, socket, or thread.

use nsh_core::prelude::*;

/// Newest assistant text of the turn, published by the host bridge.
fn transcript_line(data: &serde_json::Value) -> String {
    data.get("text")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// The fullscreen surface: transcript above, one-line composer at the bottom.
#[component]
pub fn Root() -> impl IntoElement {
    let lines = signal(Vec::<String>::new());
    let status = signal("idle".to_owned());

    on_host_event("ox.text.delta", move |data| {
        let text = transcript_line(data);
        if !text.is_empty() {
            lines.update(|all| all.push(text));
        }
    });
    on_host_event("ox.status", move |data| {
        if let Some(s) = data.get("status").and_then(serde_json::Value::as_str) {
            status.set(s.to_owned());
        }
    });

    view()
        .flex_1()
        .child(view().flex_1().child(text(move || lines.get().join("\n"))))
        .child(
            view()
                .h(px(1.0))
                .child(text(move || format!("{} >", status.get()))),
        )
}

/// nsh root with the host capabilities the composer needs.
#[must_use]
pub fn app_root() -> nsh_engine::Root {
    nsh_engine::Root::of::<Root>().capabilities_json(crate::host::capabilities_json())
}
