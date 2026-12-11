//! Minimal `input` tests: ESC disambiguation, unread guard, epoch isolation,
//! bracketed paste and gesture boundaries (all timestamps injected).

use ox_tui::input::decoder::ReplyKind;
use ox_tui::input::gestures::Gesture;
use ox_tui::input::{Action, Decoder, GestureState};

#[test]
fn split_arrow_key_is_one_action_not_esc_plus_text() {
    let mut decoder = Decoder::new();
    decoder.feed_at(b"\x1b", 0);
    decoder.feed_at(b"[", 1);
    decoder.feed_at(b"A", 2);
    let actions = decoder.drain();
    assert!(
        actions.contains(&Action::Key("up")),
        "split CSI must decode as Up: {actions:?}"
    );
    assert!(
        !actions.contains(&Action::Key("escape")),
        "no stray Esc: {actions:?}"
    );
}

#[test]
fn bare_esc_needs_30ms_quiet_and_no_unread_bytes() {
    let mut decoder = Decoder::new();
    decoder.feed_at(b"\x1b", 0);
    assert!(decoder.flush_due(10, false).is_empty(), "10ms is too early");
    assert!(
        decoder.flush_due(40, true).is_empty(),
        "unread bytes block flush"
    );
    let actions = decoder.flush_due(40, false);
    assert!(
        actions.contains(&Action::Key("escape")),
        "quiet bare Esc flushes: {actions:?}"
    );
}

#[test]
fn half_csi_is_not_emitted_until_the_final_byte() {
    let mut decoder = Decoder::new();
    decoder.feed_at(b"\x1b[1", 0);
    assert!(decoder.drain().is_empty(), "incomplete CSI must wait");
    decoder.feed_at(b"~", 1);
    let actions = decoder.drain();
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Key(_) | Action::Move { .. })),
        "CSI 1~ completes: {actions:?}"
    );
}

#[test]
fn cpr_reply_is_isolated_from_text() {
    let mut decoder = Decoder::new();
    let epoch = decoder.begin_epoch();
    decoder.feed_at(b"\x1b[12;34R", 0);
    let replies = decoder.drain_replies();
    assert!(
        replies
            .iter()
            .any(|(_, kind)| matches!(kind, ReplyKind::Cpr { row: 12, col: 34 })),
        "CPR must be consumed as a reply: {replies:?}"
    );
    assert!(
        decoder
            .drain()
            .iter()
            .all(|a| !matches!(a, Action::Text(_))),
        "no CPR bytes leak into composer text"
    );
    assert!(
        decoder.settle_epoch() >= epoch,
        "epoch advances at the boundary"
    );
}

#[test]
fn paste_bytes_are_literal_even_with_escape() {
    let mut decoder = Decoder::new();
    decoder.feed_at(b"\x1b[200~hello\x1bworld\x1b[201~", 0);
    let actions = decoder.drain();
    let pasted: String = actions
        .iter()
        .filter_map(|a| match a {
            Action::Paste(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        pasted.contains("hello"),
        "paste content delivered: {actions:?}"
    );
    assert!(
        pasted.contains("world"),
        "ESC inside paste is literal: {actions:?}"
    );
    assert!(!decoder.paste_active(), "201~ closes the paste");
}

#[test]
fn unknown_csi_is_discarded_without_stalling() {
    let mut decoder = Decoder::new();
    decoder.feed_at(b"\x1b[99999Zok", 0);
    let actions = decoder.drain();
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Text(t) if t == "ok")),
        "text after unknown CSI survives: {actions:?}"
    );
}

#[test]
fn gesture_windows_and_disarm_are_pinned() {
    let mut gestures = GestureState::new();
    assert_eq!(gestures.on_esc(0), Gesture::None);
    assert_eq!(gestures.on_esc(499), Gesture::ClearComposer);
    assert_eq!(gestures.on_esc(1000), Gesture::None); // arm expired
    assert_eq!(gestures.on_esc(1600), Gesture::InterruptTurn); // 600ms after re-arm
    gestures.disarm();
    assert_eq!(gestures.on_ctrl_c(2000), Gesture::None);
    assert_eq!(gestures.on_ctrl_c(2999), Gesture::Quit);
    // A fresh Ctrl-C after a quit arms again rather than quitting twice.
    assert_eq!(gestures.on_ctrl_c(3200), Gesture::None);
}

#[test]
fn paste_event_packet_and_mode_report_are_consumed_replies() {
    let mut decoder = Decoder::new();
    decoder.feed_at(
        b"\x1b]5522;status=DATA:mime=dGV4dC9wbGFpbg==;aGVsbG8\x1b\\",
        0,
    );
    decoder.feed_at(b"\x1b[?5522;2$y", 1);
    let replies = decoder.drain_replies();
    let paste_events = replies
        .iter()
        .filter(|(_, kind)| matches!(kind, ReplyKind::PasteEvent))
        .count();
    assert_eq!(paste_events, 2, "packet + mode report: {replies:?}");
    assert!(
        decoder
            .drain()
            .iter()
            .all(|a| !matches!(a, Action::Text(_))),
        "paste-event bytes never leak into composer text"
    );
}
