//! Minimal `term` tests: startup bytes, alt-screen ownership, OSC 7501
//! golden/limits, OSC 7577 golden (mac computed independently).

use ox_tui::term::osc::{ProgramStatus, ResumeReport, StatusError};
use ox_tui::term::{
    AltError, AltOwner, AltScreen, shutdown_reset, startup_modes,
    startup_modes_no_optional_keyboard,
};

#[test]
fn startup_modes_have_no_alt_screen_or_mouse() {
    let bytes = startup_modes();
    assert!(
        !String::from_utf8_lossy(&bytes).contains("?1049"),
        "no alt screen: {bytes:?}"
    );
    let s = String::from_utf8_lossy(&bytes);
    assert!(
        !s.contains("?1000h") && !s.contains("?1006h"),
        "no mouse: {s:?}"
    );
    assert!(
        s.contains("?2004h") && s.contains("?7l"),
        "paste+wrapoff: {s:?}"
    );
    let minimal = startup_modes_no_optional_keyboard();
    assert_eq!(minimal, b"\x1b[?2004h\x1b[?7l".to_vec());
}

#[test]
fn alt_owner_exclusive_and_confirm_clears() {
    let mut alt = AltScreen::new();
    assert_eq!(alt.owner(), AltOwner::None);
    let enter = alt.enter(AltOwner::FullTranscript).unwrap();
    assert!(!enter.is_empty());
    assert!(String::from_utf8_lossy(&enter).contains("?1049h"));
    assert_eq!(alt.owner(), AltOwner::FullTranscript);
    // Second owner refused.
    match alt.enter(AltOwner::FileApproval) {
        Err(AltError::AlreadyOwned(o)) => assert_eq!(o, AltOwner::FullTranscript),
        other => panic!("expected AlreadyOwned, got {other:?}"),
    }
    // Handover FT->FA emits nothing and stays owned.
    let handover = alt.handover(AltOwner::FileApproval).unwrap();
    assert!(handover.is_empty(), "handover must not re-emit 1049");
    assert_eq!(alt.owner(), AltOwner::FileApproval);
    // Leave emits restore sequence but keeps owner until confirm.
    let leave = alt.leave();
    let s = String::from_utf8(leave).unwrap();
    assert!(
        s.contains("?1000l") && s.contains("?1006l") && s.contains("?1049l"),
        "leave: {s:?}"
    );
    assert_eq!(
        alt.owner(),
        AltOwner::FileApproval,
        "owner kept until confirm"
    );
    alt.confirm_restored();
    assert_eq!(alt.owner(), AltOwner::None);
    assert!(!alt.is_owned());
    // Leave with nothing owned is a no-op.
    assert!(alt.leave().is_empty());
}

#[test]
fn shutdown_reset_restores_everything() {
    let s = String::from_utf8_lossy(shutdown_reset());
    for needle in ["?1000l", "?1006l", "?1049l", "?2004l", "?7h", "?25h"] {
        assert!(s.contains(needle), "missing {needle} in {s:?}");
    }
}

#[test]
fn osc7501_done_golden_and_probe_and_clear() {
    let status = ProgramStatus {
        state: "done",
        id: None,
        kind: None,
        progress: None,
        app: "ox",
        title: None,
        msg: Some("Upgraded 12 packages".to_owned()),
    };
    let bytes = status.to_bytes().unwrap();
    assert_eq!(
        bytes,
        b"\x1b]7501;state=done:app=ox:msg=VXBncmFkZWQgMTIgcGFja2FnZXM=\x1b\\".to_vec()
    );
    assert_eq!(
        ox_tui::term::osc::status_probe(),
        b"\x1b]7501;?\x1b\\".to_vec()
    );
    let clear = ProgramStatus::clear(None);
    assert_eq!(clear, b"\x1b]7501;state=clear\x1b\\".to_vec());
    let clear_child = ProgramStatus::clear(Some("build/test"));
    assert!(
        String::from_utf8(clear_child)
            .unwrap()
            .contains(":id=build/test")
    );
}

#[test]
fn osc7501_blocked_permission_and_kind_gating() {
    let blocked = ProgramStatus {
        state: "blocked",
        id: Some("eu-west".to_owned()),
        kind: Some("permission"),
        progress: Some(40),
        app: "deploy",
        title: Some("EU West".to_owned()),
        msg: Some("Approve deploy?".to_owned()),
    };
    let s = String::from_utf8(blocked.to_bytes().unwrap()).unwrap();
    assert!(
        s.starts_with(
            "\x1b]7501;state=blocked:id=eu-west:kind=permission:progress=40:app=deploy:title="
        ),
        "{s:?}"
    );
    // kind/progress are suppressed outside blocked/working.
    let idle = ProgramStatus {
        state: "idle",
        kind: Some("permission"),
        progress: Some(10),
        ..blocked.clone()
    };
    let s = String::from_utf8(idle.to_bytes().unwrap()).unwrap();
    assert!(
        !s.contains("kind=") && !s.contains("progress="),
        "idle must not carry kind/progress: {s:?}"
    );
}

#[test]
fn osc7501_rejects_control_oversize_and_bad_values() {
    let base = ProgramStatus {
        state: "working",
        id: None,
        kind: None,
        progress: Some(50),
        app: "ox",
        title: None,
        msg: Some("ok".to_owned()),
    };
    // control char in msg
    let bad = ProgramStatus {
        msg: Some("bad\nline".to_owned()),
        ..base.clone()
    };
    assert_eq!(bad.to_bytes(), Err(StatusError::ControlCharacter));
    // unknown state
    let bad = ProgramStatus {
        state: "sleeping",
        ..base.clone()
    };
    assert!(bad.to_bytes().is_err());
    // clear via to_bytes refused
    let bad = ProgramStatus {
        state: "clear",
        ..base.clone()
    };
    assert!(bad.to_bytes().is_err());
    // progress > 100
    let bad = ProgramStatus {
        progress: Some(101),
        ..base.clone()
    };
    assert!(bad.to_bytes().is_err());
    // oversize msg (>2048 decoded)
    let big = "x".repeat(2049);
    let bad = ProgramStatus {
        msg: Some(big),
        ..base.clone()
    };
    assert!(bad.to_bytes().is_err());
    // invalid app (space)
    let bad = ProgramStatus { app: "o x", ..base };
    assert!(bad.to_bytes().is_err());
}

#[test]
fn osc7577_golden_mac_and_clear() {
    // mac = hex(SHA256(body + ":" + token)); body before ":mac=".
    // body: pid=74877:time=1765000000:argv=aGk= (b64 of "hi"), token "test-token"
    // -> f332f43eaf25ffdd7f56ff8dfbd2e9ddf8e25e9d87d5ff9653d13bb810dacb44
    let report = ResumeReport {
        pid: 74877,
        session_id: None,
        argv: vec!["hi".to_owned()],
        cwd: None,
    };
    let bytes = report.to_bytes("test-token", 1_700_000_001).unwrap();
    assert_eq!(
        bytes,
        b"\x1b]7577;pid=74877:time=1700000001:argv=aGk=:mac=f332f43eaf25ffdd7f56ff8dfbd2e9ddf8e25e9d87d5ff9653d13bb810dacb44\x1b\\".to_vec()
    );
    let clear = ResumeReport::clear(74877, "test-token", 1_700_000_001);
    assert_eq!(
        clear,
        b"\x1b]7577;pid=74877:time=1700000001:clear=1:mac=9183968e3511a15ab32fd315af1ec5f4174ee390c414c350803f2ed2bba85cec\x1b\\".to_vec()
    );
}

#[test]
fn osc7577_rejects_bad_program_and_relative_cwd() {
    let mk = |argv: Vec<String>, cwd: Option<String>| ResumeReport {
        pid: 1,
        session_id: None,
        argv,
        cwd,
    };
    // dash-first bare name
    assert!(mk(vec!["-rf".into()], None).to_bytes("t", 1).is_err());
    // relative path with slash
    assert!(mk(vec!["./bin/ox".into()], None).to_bytes("t", 1).is_err());
    // bare name with slash
    assert!(mk(vec!["bin/ox".into()], None).to_bytes("t", 1).is_err());
    // empty argv
    assert!(mk(vec![], None).to_bytes("t", 1).is_err());
    // relative cwd
    assert!(
        mk(vec!["ox".into()], Some("relative/dir".into()))
            .to_bytes("t", 1)
            .is_err()
    );
    // control char in an element
    assert!(
        mk(vec!["ox".into(), "bad\narg".into()], None)
            .to_bytes("t", 1)
            .is_err()
    );
    // absolute program + absolute cwd is accepted
    assert!(
        mk(
            vec!["/usr/local/bin/ox".into()],
            Some("/home/u/proj".into())
        )
        .to_bytes("t", 1)
        .is_ok()
    );
}
