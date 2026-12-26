use ox_automation::decision::{
    Decision, DueInput, LATE_AFTER_MS, MAX_ATTEMPTS, MISSED_AFTER_MS, RETRY_BASE_MS, RETRY_MAX_MS,
    RunOutcome, SettleInput, TriggerKind, due_decision, eligible, expire_due, manual_completion,
    next_due, parse_every, retry_delay, settle,
};
use ox_automation::scheduler::RunResult;
use ox_automation::types::{Info, Outcome, Status, Trigger};
use serde_json::json;

fn input(kind: TriggerKind, now_ms: i64) -> DueInput {
    DueInput {
        now_ms,
        kind,
        status: Status::Active,
        enabled: true,
        next_due_at: Some(now_ms),
        expires_at: None,
        retry_at: None,
    }
}

fn info(trigger: Trigger) -> Info {
    serde_json::from_value(json!({
        "id": "a", "name": "report", "projectID": "project", "directory": "/",
        "trigger": {"type": "every", "every": "30m"}, "tz": "UTC",
        "action": {"type": "prompt", "prompt": "check"},
        "status": "active", "runCount": 0, "time": {"created": 1, "updated": 1}
    }))
    .map(|mut info: Info| {
        info.trigger = trigger;
        info
    })
    .expect("valid info fixture")
}

#[test]
fn backoff_constants_and_cap_match_the_contract() {
    assert_eq!(LATE_AFTER_MS, 60_000);
    assert_eq!(MISSED_AFTER_MS, 5 * 60_000);
    assert_eq!(RETRY_BASE_MS, 30_000);
    assert_eq!(RETRY_MAX_MS, 10 * 60_000);
    assert_eq!(MAX_ATTEMPTS, 3);
    assert_eq!(retry_delay(0), 30_000);
    assert_eq!(retry_delay(1), 60_000);
    assert_eq!(retry_delay(2), 120_000);
    assert_eq!(retry_delay(20), RETRY_MAX_MS);
}

#[test]
fn timer_expiry_waits_for_a_late_slot_while_watch_expires_at_its_deadline() {
    let now = 1_000_000;
    let mut near_expiry = input(TriggerKind::Timer, now);
    near_expiry.next_due_at = Some(now - 30_000);
    near_expiry.expires_at = Some(now - 1);
    assert_eq!(
        due_decision(&near_expiry),
        Decision::Fire { late: false },
        "a due slot inside the late window still fires after expiry passed"
    );
    assert!(!expire_due(&near_expiry));

    let mut late_expired = input(TriggerKind::Timer, now);
    late_expired.next_due_at = Some(now - LATE_AFTER_MS);
    late_expired.expires_at = Some(now - 1);
    assert!(expire_due(&late_expired));
    assert_eq!(due_decision(&late_expired), Decision::Expire);

    let mut at_expiry = input(TriggerKind::Timer, now);
    at_expiry.expires_at = Some(now);
    assert_eq!(
        due_decision(&at_expiry),
        Decision::Fire { late: false },
        "timer expiry is strictly past expires_at"
    );

    let mut watch_due = input(TriggerKind::Watch, now);
    watch_due.expires_at = Some(now);
    assert_eq!(
        due_decision(&watch_due),
        Decision::Expire,
        "a watch ends at its expiry even when its deadline equals now"
    );
    watch_due.expires_at = Some(now + 1);
    assert_eq!(due_decision(&watch_due), Decision::Fire { late: false });
}

#[test]
fn due_decision_orders_skip_retry_missed_and_late_fire() {
    let now = 1_000_000;
    let mut inactive = input(TriggerKind::Timer, now);
    inactive.status = Status::Paused;
    inactive.expires_at = Some(now - 1);
    assert_eq!(due_decision(&inactive), Decision::Skip);

    let mut disabled = input(TriggerKind::Timer, now);
    disabled.enabled = false;
    assert_eq!(due_decision(&disabled), Decision::Skip);

    let mut waiting_retry = input(TriggerKind::Timer, now);
    waiting_retry.retry_at = Some(now + 1);
    assert!(!eligible(&waiting_retry));
    assert_eq!(due_decision(&waiting_retry), Decision::Skip);

    let mut retry_due = input(TriggerKind::Timer, now);
    retry_due.retry_at = Some(now);
    assert!(eligible(&retry_due));
    assert_eq!(due_decision(&retry_due), Decision::Fire { late: false });

    let mut not_due = input(TriggerKind::Timer, now);
    not_due.next_due_at = Some(now + 1);
    assert_eq!(due_decision(&not_due), Decision::Skip);

    let mut early_future = input(TriggerKind::Timer, now);
    early_future.next_due_at = Some(now + 1);
    early_future.retry_at = Some(now + 1);
    assert_eq!(due_decision(&early_future), Decision::Skip);

    let mut late = input(TriggerKind::Timer, now);
    late.next_due_at = Some(now - LATE_AFTER_MS);
    assert_eq!(due_decision(&late), Decision::Fire { late: true });

    let mut boundary = input(TriggerKind::Timer, now);
    boundary.next_due_at = Some(now - MISSED_AFTER_MS);
    assert_eq!(
        due_decision(&boundary),
        Decision::Fire { late: true },
        "missed requires age strictly beyond MISSED_AFTER_MS"
    );

    let mut missed = input(TriggerKind::Timer, now);
    missed.next_due_at = Some(now - MISSED_AFTER_MS - 1);
    assert_eq!(due_decision(&missed), Decision::Missed);
}

#[test]
fn settle_marks_only_late_success_as_late() {
    let now = 1_000_000;
    let late_success = settle(&SettleInput {
        now_ms: now,
        outcome: RunOutcome::Succeeded,
        failures: 0,
        next_due_at: Some(now + 10_000),
        one_shot: false,
        late: true,
    });
    assert_eq!(late_success.outcome, Outcome::Late);

    let late_failure = settle(&SettleInput {
        now_ms: now,
        outcome: RunOutcome::Failed,
        failures: 0,
        next_due_at: Some(now + 10_000),
        one_shot: false,
        late: true,
    });
    assert_eq!(late_failure.outcome, Outcome::Failed);
}

#[test]
fn settle_never_expires_and_uses_explicit_one_shot_failures() {
    let now = 1_000_000;
    let repeating = |outcome, failures| SettleInput {
        now_ms: now,
        outcome,
        failures,
        next_due_at: Some(now + 10_000),
        one_shot: false,
        late: false,
    };

    let success = settle(&repeating(RunOutcome::Succeeded, 0));
    assert_eq!(success.status, Status::Active);
    assert_eq!(success.outcome, Outcome::Fired);
    assert_eq!(success.next_due_at, Some(now + 10_000));
    assert_eq!(success.retry_at, None);

    let first_failure = settle(&repeating(RunOutcome::Failed, 0));
    assert_eq!(first_failure.status, Status::Active);
    assert_eq!(first_failure.outcome, Outcome::Failed);
    assert_eq!(first_failure.next_due_at, Some(now + 10_000));
    assert_eq!(first_failure.retry_at, Some(now + RETRY_BASE_MS));

    let second_failure = settle(&repeating(RunOutcome::Failed, 1));
    assert_eq!(second_failure.retry_at, Some(now + 2 * RETRY_BASE_MS));

    let exhausted = settle(&repeating(RunOutcome::Failed, 2));
    assert_eq!(exhausted.status, Status::Done);
    assert_eq!(exhausted.outcome, Outcome::Failed);
    assert_eq!(exhausted.next_due_at, None);
    assert_eq!(exhausted.retry_at, None);

    let one_shot_success = settle(&SettleInput {
        one_shot: true,
        ..repeating(RunOutcome::Succeeded, 0)
    });
    assert_eq!(one_shot_success.status, Status::Done);
    assert_eq!(one_shot_success.outcome, Outcome::Fired);
    assert_eq!(one_shot_success.next_due_at, None);

    let one_shot_failure = settle(&SettleInput {
        one_shot: true,
        ..repeating(RunOutcome::Failed, 0)
    });
    assert_eq!(one_shot_failure.status, Status::Done);
    assert_eq!(one_shot_failure.outcome, Outcome::Failed);
    assert_eq!(one_shot_failure.retry_at, None);
}

#[test]
fn next_due_comes_from_cron_every_and_at_single_sources() {
    let now = 1_700_000_000_000;
    let at = info(Trigger::At {
        at: "2026-12-20T00:00".to_owned(),
        tz: None,
    });
    assert_eq!(next_due(&at, now).expect("at is valid"), None);
    let event = info(Trigger::Event {
        server: "mcp".to_owned(),
        event: "tick".to_owned(),
        args: None,
    });
    assert_eq!(next_due(&event, now).expect("event is valid"), None);

    let every = info(Trigger::Every {
        every: "30m".to_owned(),
        tz: None,
    });
    assert_eq!(
        next_due(&every, now).expect("every is valid"),
        Some(now + 1_800_000)
    );
    let cron = info(Trigger::Cron {
        cron: "0 * * * *".to_owned(),
        tz: Some("UTC".to_owned()),
    });
    let next = next_due(&cron, now)
        .expect("cron is valid")
        .expect("cron has a next slot");
    assert!(
        next > now,
        "cron next slot must be after now: {next} <= {now}"
    );
    assert_eq!(next % 3_600_000, 0, "cron slot lands on an hour boundary");
}

#[test]
fn parse_every_accepts_unit_durations_and_bare_milliseconds_and_rejects_invalid() {
    let valid = [
        ("5 minutes", 300_000),
        ("1800000ms", 1_800_000),
        ("1w", 604_800_000),
        ("1.5h", 5_400_000),
        ("1800000", 1_800_000),
        ("30m", 1_800_000),
        (" 5 minutes ", 300_000),
        (" 1800000 ", 1_800_000),
    ];
    for (input, expected) in valid {
        assert_eq!(
            parse_every(input).expect("valid every duration"),
            expected,
            "every {input:?} should parse to {expected} ms"
        );
    }

    let invalid = [
        "",
        "   ",
        "0",
        "0m",
        "-5m",
        "-100",
        "1.5",
        "abc",
        "10 fortnights",
        "1..2s",
        "99999999999999999999999",
    ];
    for input in invalid {
        assert!(
            parse_every(input).is_err(),
            "every {input:?} must be rejected"
        );
    }
}

#[test]
fn manual_completion_preserves_repeating_schedule_and_completes_one_shot() {
    let mut repeating = info(Trigger::Every {
        every: "5 minutes".to_owned(),
        tz: None,
    });
    repeating.run_count = 3;
    repeating.next_due_at = Some(500_000);
    repeating.expires_at = Some(900_000);

    let mut succeeded = RunResult::success(Some("0123456789abcdefghij".to_owned()));
    succeeded.state = Some(json!({"step": 2}));
    let settled = manual_completion(&repeating, succeeded, 15, 42_000);
    assert_eq!(settled.id, "a");
    assert_eq!(settled.run_count, 3);
    assert_eq!(settled.status, Status::Active);
    assert_eq!(settled.next_due_at, Some(500_000));
    assert_eq!(settled.retry_at, None);
    assert_eq!(settled.outcome, Outcome::Fired);
    assert_eq!(settled.output.as_deref(), Some("0123[truncated]"));
    assert_eq!(settled.state, Some(json!({"step": 2})));
    assert_eq!(settled.now_ms, 42_000);
    assert!(!settled.count_failure);
    assert_eq!(settled.expires_snapshot, Some(900_000));

    let failed = manual_completion(
        &repeating,
        RunResult::failed(Some("boom".to_owned())),
        1024,
        43_000,
    );
    assert_eq!(failed.status, Status::Active);
    assert_eq!(failed.next_due_at, Some(500_000));
    assert_eq!(failed.retry_at, None);
    assert_eq!(failed.outcome, Outcome::Failed);
    assert_eq!(failed.output.as_deref(), Some("boom"));
    assert!(!failed.count_failure);

    let mut terminal_result = RunResult::success(Some("done".to_owned()));
    terminal_result.terminal = true;
    let terminal = manual_completion(&repeating, terminal_result, 1024, 44_000);
    assert_eq!(terminal.status, Status::Done);
    assert_eq!(terminal.next_due_at, None);
    assert_eq!(terminal.outcome, Outcome::Fired);

    let mut one_shot = info(Trigger::At {
        at: "2026-12-20T00:00".to_owned(),
        tz: None,
    });
    one_shot.next_due_at = Some(100_000);
    let at_failed = manual_completion(
        &one_shot,
        RunResult::failed(Some("err".to_owned())),
        1024,
        45_000,
    );
    assert_eq!(at_failed.status, Status::Done);
    assert_eq!(at_failed.next_due_at, None);
    assert_eq!(at_failed.retry_at, None);
    assert_eq!(at_failed.outcome, Outcome::Failed);
    assert!(!at_failed.count_failure);
}
