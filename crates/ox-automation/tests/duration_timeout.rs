use std::time::Duration;

use anyhow::Result;
use ox_automation::duration::{parse_timeout, parse_timeout_ms, resolve_timeout};
use ox_automation::types::{Action, Info, TimeoutChange};
use serde_json::{Value, json};

fn invalid(input: &str) -> String {
    format!(
        "Invalid timeout: {input}. Use a positive duration like \"10 minutes\", or omit for no limit."
    )
}

fn code() -> Action {
    Action::Code {
        code: "return".to_owned(),
        args: None,
    }
}

fn shell() -> Action {
    Action::Shell {
        command: "echo ok".to_owned(),
    }
}

fn prompt() -> Action {
    Action::Prompt {
        prompt: "check".to_owned(),
        to: None,
    }
}

#[test]
fn duration_parses_upstream_and_compact_syntax() -> Result<()> {
    let cases = [
        ("500 millis", 500),
        ("500ms", 500),
        ("2 seconds", 2_000),
        ("30s", 30_000),
        ("10 minutes", 600_000),
        ("10m", 600_000),
        ("1.5 minutes", 90_000),
        ("2 hours", 7_200_000),
        ("1 day", 86_400_000),
        ("1 week", 604_800_000),
        (" 5 minutes ", 300_000),
    ];
    for (input, expected) in cases {
        assert_eq!(
            parse_timeout_ms(input)?,
            expected,
            "duration {input:?} should parse to {expected} ms"
        );
    }
    assert_eq!(parse_timeout("2 seconds")?, Duration::from_secs(2));
    Ok(())
}

#[test]
fn duration_rejects_non_positive_and_malformed_inputs() {
    let cases = [
        "",
        "   ",
        "0 seconds",
        "-5 seconds",
        "10",
        "soon",
        "10 fortnights",
        "1..2 seconds",
        "999999999999999999999 weeks",
    ];
    for input in cases {
        let error = parse_timeout_ms(input).expect_err("input must be rejected");
        assert_eq!(error.to_string(), invalid(input), "input {input:?}");
    }
    assert!(parse_timeout("never").is_err());
}

#[test]
fn timeout_resolution_keeps_clears_and_validates_by_action() -> Result<()> {
    let set = TimeoutChange::Set(" 10 minutes ".to_owned());
    assert_eq!(
        resolve_timeout(&code(), Some(&set), None)?,
        Some("10 minutes".to_owned())
    );
    assert_eq!(
        resolve_timeout(&shell(), Some(&set), None)?,
        Some("10 minutes".to_owned())
    );
    assert_eq!(
        resolve_timeout(&code(), None, Some("5 minutes"))?,
        Some("5 minutes".to_owned()),
        "omitted update timeout keeps the previous value"
    );
    assert_eq!(
        resolve_timeout(&code(), Some(&TimeoutChange::Clear), Some("5 minutes"))?,
        None
    );
    assert_eq!(
        resolve_timeout(&prompt(), Some(&TimeoutChange::Clear), Some("5 minutes"))?,
        None,
        "switching to prompt with timeout: false clears it"
    );
    assert_eq!(resolve_timeout(&prompt(), None, None)?, None);
    Ok(())
}

#[test]
fn timeout_resolution_reports_exact_prompt_and_invalid_errors() {
    let timeout_error = "timeout is only allowed for code and shell actions";
    let switch_error = "timeout is only allowed for code and shell actions; pass timeout: false when switching to prompt";
    let set = TimeoutChange::Set("5 minutes".to_owned());

    let error =
        resolve_timeout(&prompt(), Some(&set), None).expect_err("prompt must reject a timeout");
    assert_eq!(error.to_string(), timeout_error);

    let error = resolve_timeout(&prompt(), None, Some("5 minutes"))
        .expect_err("switching to prompt while retaining timeout must be explicit");
    assert_eq!(error.to_string(), switch_error);

    let error = resolve_timeout(&code(), Some(&TimeoutChange::Set("soon".to_owned())), None)
        .expect_err("invalid timeout must be rejected");
    assert_eq!(error.to_string(), invalid("soon"));
}

#[test]
fn info_serializes_timeout_and_only_a_true_running_flag() -> Result<()> {
    let mut info: Info = serde_json::from_value(json!({
        "id": "a", "name": "report", "projectID": "project", "directory": "/",
        "trigger": {"type": "every", "every": "30m"}, "tz": "UTC",
        "action": {"type": "shell", "command": "echo ok"},
        "status": "active", "runCount": 0, "time": {"created": 1, "updated": 1}
    }))?;
    assert_eq!(info.timeout, None);
    assert_eq!(info.running, None);
    let omitted = serde_json::to_value(&info)?;
    assert!(omitted.get("timeout").is_none(), "unset timeout is omitted");
    assert!(omitted.get("running").is_none(), "unset running is omitted");

    info.timeout = Some("10 minutes".to_owned());
    info.running = Some(false);
    let false_running: Value = serde_json::to_value(&info)?;
    assert_eq!(false_running["timeout"], "10 minutes");
    assert!(
        false_running.get("running").is_none(),
        "false running is not serialized"
    );

    info.running = Some(true);
    let running = serde_json::to_value(&info)?;
    assert_eq!(running["running"], true);
    Ok(())
}
