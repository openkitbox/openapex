use ox_context::budget::{Budget, BudgetConfig};
use ox_llm::chat_completions::wire::{ChatMessage, UserContent};

use super::*;

fn tool_output(call_id: &str, tag: &str, payload_bytes: usize) -> ChatMessage {
    let prefix = format!(r#"{{"output":"{tag}:"#);
    let suffix = r#""}"#;
    let fill = payload_bytes.saturating_sub(prefix.len() + suffix.len());
    let body = "x".repeat(fill);
    ChatMessage::Tool {
        tool_call_id: call_id.to_owned(),
        content: format!("{prefix}{body}{suffix}"),
    }
}

fn tool_error(call_id: &str, payload_bytes: usize) -> ChatMessage {
    let prefix = r#"{"error":"failed:"#;
    let suffix = r#""}"#;
    let fill = payload_bytes.saturating_sub(prefix.len() + suffix.len());
    let body = "e".repeat(fill);
    ChatMessage::Tool {
        tool_call_id: call_id.to_owned(),
        content: format!("{prefix}{body}{suffix}"),
    }
}

fn shell_notice(id: &str, tag: &str, payload_bytes: usize) -> ChatMessage {
    let header = format!(r#"<shell id="{id}" state="completed" command="cmd-{id}">"#);
    let tail = "\n</shell>";
    let fill = payload_bytes.saturating_sub(header.len() + 1 + tag.len() + 1 + tail.len());
    let body = "s".repeat(fill);
    ChatMessage::user(format!("{header}\n{tag}:{body}{tail}"))
}

fn clone_state(state: &ReliefState) -> ReliefState {
    ReliefState {
        entries: state.entries.clone(),
    }
}

fn apply_patches(messages: &mut [ChatMessage], patches: &[(usize, String)]) {
    for (index, text) in patches {
        set_elided(&mut messages[*index], text);
    }
}

fn message_text(message: &ChatMessage) -> &str {
    match message {
        ChatMessage::Tool { content, .. } => content,
        ChatMessage::User {
            content: UserContent::Text(text),
        } => text,
        _ => "",
    }
}

#[test]
fn should_sweep_fails_closed_when_window_is_unknown() {
    let unknown = Budget::derive(BudgetConfig::default(), None, None);
    assert!(
        !should_sweep(&unknown, None, 0),
        "unknown window must never trigger proactive sweep"
    );
    assert!(
        !should_sweep(&unknown, Some(i64::MAX), u64::MAX),
        "unknown window must fail closed even at extreme inputs"
    );
}

#[test]
fn should_sweep_uses_exact_60_percent_ceiling_and_max_input() {
    let even = Budget::derive(BudgetConfig::default(), Some(100), None);
    assert!(!should_sweep(&even, None, 59), "59 < ceil(100*60/100)=60");
    assert!(should_sweep(&even, None, 60), "60 == 60 must sweep");
    assert!(
        should_sweep(&even, Some(60), 10),
        "reported input above watermark must trigger even when estimate is lower"
    );
    assert!(
        should_sweep(&even, Some(10), 60),
        "estimated input above watermark must trigger even when reported is lower"
    );
    assert!(!should_sweep(&even, Some(59), 59));
    assert!(
        !should_sweep(&even, Some(-500), 59),
        "negative reported value must clamp to 0"
    );
    assert!(should_sweep(&even, Some(-500), 60));

    // Odd window rounds up: ceil(101 * 60 / 100) = ceil(6060 / 100) = 61.
    let odd = Budget::derive(BudgetConfig::default(), Some(101), None);
    assert!(!should_sweep(&odd, None, 60), "60 < ceil(101*60/100)=61");
    assert!(should_sweep(&odd, None, 61), "61 == ceil(101*60/100)=61");

    // 262,144-token window: ceil(262_144 * 60 / 100) = 157,287.
    let prod = Budget::derive(BudgetConfig::default(), Some(262_144), None);
    assert!(!should_sweep(&prod, None, 157_286));
    assert!(should_sweep(&prod, None, 157_287));
}

#[test]
fn plan_proactive_sweep_refuses_when_reclaim_below_minimum_threshold() {
    let newest_len = TOOL_OUTPUT_TOTAL_BUDGET_BYTES;
    let just_under = RELIEF_MIN_RECLAIM_BYTES + AGGREGATE_MARKER.len() - 1;
    let messages_under = vec![
        ChatMessage::user("start"),
        tool_output("c1", "old", just_under),
        tool_output("c2", "newest", newest_len),
    ];
    assert!(
        plan_proactive_sweep(None, &messages_under).is_none(),
        "reclaiming 1 byte under 32 KiB must refuse sweep to avoid cache bust"
    );

    let exact_min = RELIEF_MIN_RECLAIM_BYTES + AGGREGATE_MARKER.len();
    let messages_exact = vec![
        ChatMessage::user("start"),
        tool_output("c1", "old", exact_min),
        tool_output("c2", "newest", newest_len),
    ];
    let plan =
        plan_proactive_sweep(None, &messages_exact).expect("exact 32 KiB reclaim must sweep");
    assert_eq!(plan.outcome.elided_count, 1);
    assert_eq!(plan.outcome.reclaimed_bytes, RELIEF_MIN_RECLAIM_BYTES);
    assert_eq!(plan.patches, vec![(1, AGGREGATE_MARKER.to_owned())]);
}

#[test]
fn plan_proactive_sweep_preserves_newest_errors_and_pairing_placeholders() {
    let old_size = 50 * 1024;
    let error_size = 45 * 1024;
    let recent_size = 60 * 1024;
    let newest_size = 40 * 1024;
    let messages = vec![
        ChatMessage::user("run tools"),
        tool_output("call-old", "old", old_size),
        tool_error("call-err", error_size),
        tool_output("call-recent", "recent", recent_size),
        tool_output("call-newest", "newest", newest_size),
        ChatMessage::Tool {
            tool_call_id: "call-placeholder".to_owned(),
            content: "Tool call was interrupted before producing output.".to_owned(),
        },
    ];
    let plan = plan_proactive_sweep(None, &messages).expect("old completed output exceeds 32 KiB");

    assert_eq!(plan.outcome.elided_count, 1);
    assert_eq!(
        plan.outcome.reclaimed_bytes,
        old_size - AGGREGATE_MARKER.len()
    );
    assert_eq!(plan.patches, vec![(1, AGGREGATE_MARKER.to_owned())]);

    let entries = plan.state.entries.as_ref().expect("entries snapshot");
    assert_eq!(entries.len(), 3, "only completed outputs enter snapshot");
    assert_eq!(
        entries.values().filter(|value| value.is_some()).count(),
        1,
        "only call-old is elided"
    );
    assert_eq!(
        entries.values().filter(|value| value.is_none()).count(),
        2,
        "call-recent and call-newest stay verbatim"
    );
    assert!(
        entries
            .keys()
            .all(|key| !key.contains("call-err") && !key.contains("call-placeholder")),
        "errors and pairing placeholders never enter relief snapshot"
    );
}

#[test]
fn plan_proactive_sweep_elides_old_background_shell_notices_preserving_header() {
    let size = 60 * 1024;
    let messages = vec![
        shell_notice("sh1", "first", size),
        shell_notice("sh2", "second", size),
        shell_notice("sh3", "third", size),
    ];
    let expected_header = r#"<shell id="sh1" state="completed" command="cmd-sh1">"#;
    let expected_elided = format!("{expected_header}\n{AGGREGATE_MARKER}");

    let plan = plan_proactive_sweep(None, &messages).expect("oldest shell notice exceeds budget");
    assert_eq!(plan.outcome.elided_count, 1);
    assert_eq!(
        plan.outcome.reclaimed_bytes,
        message_text(&messages[0]).len() - expected_elided.len()
    );
    assert_eq!(plan.patches, vec![(0, expected_elided.clone())]);

    let mut live = messages.clone();
    apply_patches(&mut live, &plan.patches);
    assert_eq!(message_text(&live[0]), expected_elided);
    assert_eq!(live[1], messages[1]);
    assert_eq!(live[2], messages[2]);

    // Preview/next-turn projection from raw history matches byte-for-byte.
    let mut from_raw = messages;
    let (_, changed) = derive_relief_projection(Some(plan.state), &mut from_raw);
    assert!(!changed, "saved snapshot already covers all shell notices");
    assert_eq!(from_raw, live);
}

#[test]
fn plan_proactive_sweep_is_monotonic_across_sweeps_and_matches_preview_byte_for_byte() {
    // Wave 1: three 60 KiB tool outputs + three 60 KiB shell notices.
    let mut raw_history = vec![
        ChatMessage::user("wave 1"),
        tool_output("t1", "tool-1", 60 * 1024),
        shell_notice("s1", "shell-1", 60 * 1024),
        tool_output("t2", "tool-2", 60 * 1024),
        shell_notice("s2", "shell-2", 60 * 1024),
        tool_output("t3", "tool-3", 60 * 1024),
        shell_notice("s3", "shell-3", 60 * 1024),
    ];

    // Sweep #1 on initial live request.
    let mut live_wave1 = raw_history.clone();
    let plan1 = plan_proactive_sweep(None, &live_wave1).expect("wave 1 must sweep");
    assert_eq!(plan1.outcome.elided_count, 2, "t1 and s1 elided");
    apply_patches(&mut live_wave1, &plan1.patches);
    assert_eq!(message_text(&live_wave1[1]), AGGREGATE_MARKER);
    assert!(message_text(&live_wave1[2]).contains(AGGREGATE_MARKER));
    assert_eq!(live_wave1[3], raw_history[3]);
    assert_eq!(live_wave1[4], raw_history[4]);
    assert_eq!(live_wave1[5], raw_history[5]);
    assert_eq!(live_wave1[6], raw_history[6]);

    // Record the exact keys elided in Sweep #1.
    let wave1_elided: Vec<(String, String)> = plan1
        .state
        .entries
        .as_ref()
        .expect("wave 1 entries")
        .iter()
        .filter_map(|(k, v)| v.as_ref().map(|marker| (k.clone(), marker.clone())))
        .collect();
    assert_eq!(wave1_elided.len(), 2);

    // Append Wave 2 verbatim outputs (two more 60 KiB tools and shells).
    raw_history.extend([
        ChatMessage::user("wave 2"),
        tool_output("t4", "tool-4", 60 * 1024),
        shell_notice("s4", "shell-4", 60 * 1024),
        tool_output("t5", "tool-5", 60 * 1024),
        shell_notice("s5", "shell-5", 60 * 1024),
    ]);

    // Simulate next turn's `apply_relief_commit` before `admit` calls `plan_proactive_sweep`:
    // Wave 1's elided items become markers; Wave 2's new items freeze as verbatim (`None`).
    let mut live_wave2 = raw_history.clone();
    let (state_before_sweep2, changed) =
        derive_relief_projection(Some(clone_state(&plan1.state)), &mut live_wave2);
    assert!(changed, "new wave 2 items were added to snapshot");
    assert_eq!(message_text(&live_wave2[1]), AGGREGATE_MARKER);
    assert!(message_text(&live_wave2[2]).contains(AGGREGATE_MARKER));

    // Sweep #2 runs on the already-projected live request.
    let plan2 = plan_proactive_sweep(Some(state_before_sweep2), &live_wave2)
        .expect("wave 2 must trigger second sweep");
    assert_eq!(
        plan2.outcome.elided_count, 4,
        "t2, t3, s2, s3 elided in wave 2"
    );
    apply_patches(&mut live_wave2, &plan2.patches);

    // Monotonicity: every Sweep #1 `Some(marker)` key must survive untouched in plan2.state.
    let state2_entries = plan2.state.entries.as_ref().expect("wave 2 entries");
    for (key, marker) in &wave1_elided {
        assert_eq!(
            state2_entries.get(key).and_then(Option::as_deref),
            Some(marker.as_str()),
            "previously elided key {key} must never be dropped or resurrected"
        );
    }

    // Newest two of each class (t4, t5, s4, s5) remain verbatim; older six are elided.
    assert_eq!(message_text(&live_wave2[1]), AGGREGATE_MARKER);
    assert!(message_text(&live_wave2[2]).contains(AGGREGATE_MARKER));
    assert_eq!(message_text(&live_wave2[3]), AGGREGATE_MARKER);
    assert!(message_text(&live_wave2[4]).contains(AGGREGATE_MARKER));
    assert_eq!(message_text(&live_wave2[5]), AGGREGATE_MARKER);
    assert!(message_text(&live_wave2[6]).contains(AGGREGATE_MARKER));
    assert_eq!(live_wave2[8], raw_history[8], "t4 stays verbatim");
    assert_eq!(live_wave2[9], raw_history[9], "s4 stays verbatim");
    assert_eq!(live_wave2[10], raw_history[10], "t5 stays verbatim");
    assert_eq!(live_wave2[11], raw_history[11], "s5 stays verbatim");

    // Byte-for-byte parity: fresh raw history projected via `derive_relief_projection`
    // (both next-turn `apply_relief_commit` and `compaction::apply_relief_preview`)
    // must match the swept live request verbatim without mutating persisted state.
    let mut fresh_from_db = raw_history;
    let (_, preview_changed) = derive_relief_projection(Some(plan2.state), &mut fresh_from_db);
    assert!(
        !preview_changed,
        "replaying persisted sweep snapshot on raw DB history must be a stable fixed point"
    );
    assert_eq!(
        fresh_from_db, live_wave2,
        "next-turn commit and compaction preview must match swept live request byte-for-byte"
    );
}

#[test]
fn plan_proactive_sweep_keeps_identical_shell_notice_ordinals_monotonic() {
    let notice = shell_notice("dup", "same-body", 60 * 1024);
    let mut raw = vec![notice.clone(), notice.clone(), notice.clone()];

    // Sweep #1 elides ordinal 0, keeps ordinals 1 and 2.
    let mut live = raw.clone();
    let plan1 = plan_proactive_sweep(None, &live).expect("first sweep");
    apply_patches(&mut live, &plan1.patches);

    // Append a fourth identical notice and run next-turn projection + Sweep #2.
    raw.push(notice);
    let mut live2 = raw.clone();
    let (state_mid, _) = derive_relief_projection(Some(plan1.state), &mut live2);
    let plan2 = plan_proactive_sweep(Some(state_mid), &live2).expect("second sweep");
    assert_eq!(
        plan2.outcome.elided_count, 1,
        "ordinal 1 elided on second sweep"
    );
    apply_patches(&mut live2, &plan2.patches);

    let mut fresh_raw = raw;
    let (_, changed) = derive_relief_projection(Some(plan2.state), &mut fresh_raw);
    assert!(!changed, "duplicate shell ordinals must remain aligned");
    assert_eq!(
        fresh_raw, live2,
        "identical shell notices must replay byte-for-byte after multiple sweeps"
    );
}
