use ox_context::budget::{Budget, BudgetConfig};
use serde_json::{Value, json};

use super::*;

fn user_row(seq: i64, text: &str) -> (i64, Value) {
    (
        seq,
        json!({
            "id": format!("msg_u_{seq}"),
            "type": "user",
            "time": { "created": seq },
            "text": text,
        }),
    )
}

fn assistant_row(seq: i64, text: &str, finish: &str) -> (i64, Value) {
    (
        seq,
        json!({
            "id": format!("msg_a_{seq}"),
            "type": "assistant",
            "time": { "created": seq, "completed": seq + 1 },
            "finish": finish,
            "content": [{ "type": "text", "text": text }],
        }),
    )
}

fn tool_assistant_row(seq: i64, status: &str, completed: bool) -> (i64, Value) {
    let time = if completed {
        json!({ "created": seq, "completed": seq + 1 })
    } else {
        json!({ "created": seq })
    };
    let state = match status {
        "completed" => json!({
            "status": "completed",
            "input": { "path": "a.rs" },
            "content": [{ "type": "text", "text": "ok" }],
        }),
        _ => json!({
            "status": status,
            "input": { "path": "a.rs" },
        }),
    };
    (
        seq,
        json!({
            "id": format!("msg_t_{seq}"),
            "type": "assistant",
            "time": time,
            "finish": "tool-calls",
            "content": [{
                "type": "tool",
                "id": format!("call_{seq}"),
                "name": "read",
                "time": { "created": seq },
                "state": state,
            }],
        }),
    )
}

fn idle_row(seq: i64) -> (i64, Value) {
    (
        seq,
        json!({
            "id": format!("msg_i_{seq}"),
            "type": "idle",
            "time": { "created": seq },
        }),
    )
}

fn compaction_row(seq: i64) -> (i64, Value) {
    (
        seq,
        json!({
            "id": format!("msg_c_{seq}"),
            "type": "compaction",
            "status": "completed",
            "reason": "idle",
            "summary": "## Objective\n- prior",
            "recent": "",
            "time": { "created": seq },
        }),
    )
}

fn text_cost(row: &Value) -> usize {
    match row["type"].as_str() {
        Some("user") => row["text"].as_str().map_or(0, str::len),
        Some("assistant") => row["content"].as_array().map_or(0, |parts| {
            parts
                .iter()
                .map(|part| part["text"].as_str().map_or(10, str::len))
                .sum()
        }),
        _ => 0,
    }
}

#[test]
fn keeps_two_turns_for_quiet_and_one_turn_for_visible() {
    let rows = vec![
        user_row(1, "turn 1"),
        assistant_row(2, "reply 1", "stop"),
        idle_row(3),
        user_row(4, "turn 2"),
        assistant_row(5, "reply 2", "stop"),
        idle_row(6),
        user_row(7, "turn 3"),
        assistant_row(8, "reply 3", "stop"),
        idle_row(9),
    ];
    let budget = Budget::derive(BudgetConfig::default(), Some(200_000), None);

    assert_eq!(
        plan_prefix_boundary(&rows, 0, policy_for_quiet(&budget, false), &text_cost),
        Some(3),
        "quiet non-overflow fold should keep turns 2 and 3 raw"
    );
    assert_eq!(
        plan_prefix_boundary(&rows, 0, policy_for_visible(&budget), &text_cost),
        Some(6),
        "visible compaction should keep only turn 3 raw"
    );
    assert_eq!(
        plan_prefix_boundary(&rows, 0, policy_for_quiet(&budget, true), &text_cost),
        Some(6),
        "quiet overflow fold should tighten to 1 turn"
    );
}

#[test]
fn oversized_recent_turns_shrink_whole_turns_from_two_to_one_to_zero() {
    let rows = vec![
        user_row(1, "turn 1"),
        assistant_row(2, "reply 1", "stop"),
        user_row(3, "turn 2"),
        assistant_row(4, &"b".repeat(100), "stop"),
        user_row(5, "turn 3"),
        assistant_row(6, &"c".repeat(100), "stop"),
    ];
    // Turn 3 costs 6 + 100 = 106; Turn 2 + Turn 3 costs 212.
    assert_eq!(
        plan_prefix_boundary(
            &rows,
            0,
            KeepPolicy {
                max_turns: 2,
                max_tokens: 212,
            },
            &text_cost,
        ),
        Some(2),
        "both turns fit within budget"
    );
    assert_eq!(
        plan_prefix_boundary(
            &rows,
            0,
            KeepPolicy {
                max_turns: 2,
                max_tokens: 211,
            },
            &text_cost,
        ),
        Some(4),
        "exceeding 2-turn budget shrinks cleanly to 1 complete turn"
    );
    assert_eq!(
        plan_prefix_boundary(
            &rows,
            0,
            KeepPolicy {
                max_turns: 2,
                max_tokens: 105,
            },
            &text_cost,
        ),
        None,
        "exceeding 1-turn budget shrinks to 0 (full compaction fallback)"
    );
}

#[test]
fn single_turn_session_falls_back_to_full_compaction() {
    let single = vec![user_row(1, "only turn"), assistant_row(2, "answer", "stop")];
    let policy = KeepPolicy {
        max_turns: 1,
        max_tokens: 10_000,
    };
    assert_eq!(
        plan_prefix_boundary(&single, 0, policy, &text_cost),
        None,
        "1-turn session must not produce an empty prefix"
    );

    let after_checkpoint = vec![
        compaction_row(5),
        user_row(6, "only turn since checkpoint"),
        assistant_row(7, "answer", "stop"),
    ];
    assert_eq!(
        plan_prefix_boundary(&after_checkpoint, 5, policy, &text_cost),
        None,
        "leading compaction row is not a user turn or foldable non-compaction prefix"
    );
}

#[test]
fn active_turn_stays_raw_counts_toward_budget_and_never_splits_tool_arc() {
    // Two completed turns (turn 2 includes a multi-step tool arc) plus a pending active turn 3.
    let rows = vec![
        user_row(1, "turn 1"),
        assistant_row(2, "reply 1", "stop"),
        user_row(3, "turn 2"),
        tool_assistant_row(4, "completed", true),
        assistant_row(5, "reply 2 after tool", "stop"),
        user_row(6, &"x".repeat(50)),
    ];
    // Turn 2 cost = 6 + 10 + 18 = 34; active turn 3 cost = 50; combined = 84.
    assert_eq!(
        plan_prefix_boundary(
            &rows,
            0,
            KeepPolicy {
                max_turns: 2,
                max_tokens: 84,
            },
            &text_cost,
        ),
        Some(2),
        "turn 2 (with tool arc) and pending turn 3 stay raw together"
    );
    assert_eq!(
        plan_prefix_boundary(
            &rows,
            0,
            KeepPolicy {
                max_turns: 2,
                max_tokens: 83,
            },
            &text_cost,
        ),
        None,
        "active turn tokens count against max_tokens and shrink keep to 0"
    );

    // Mid-tool-arc active turn (no stop yet) stays entirely in the active suffix.
    let mid_tool = vec![
        user_row(1, "turn 1"),
        assistant_row(2, "reply 1", "stop"),
        user_row(3, "turn 2"),
        assistant_row(4, "reply 2", "stop"),
        user_row(5, "turn 3"),
        tool_assistant_row(6, "running", false),
    ];
    assert_eq!(
        plan_prefix_boundary(
            &mid_tool,
            0,
            KeepPolicy {
                max_turns: 1,
                max_tokens: 1_000,
            },
            &text_cost,
        ),
        Some(2),
        "mid-tool-arc turn 3 is unfinished so keep=1 preserves completed turn 2 plus active turn 3"
    );

    // An unsettled row inside a candidate prefix prevents cutting after it.
    let unsettled_hole = vec![
        user_row(1, "turn 1"),
        assistant_row(2, "reply 1", "stop"),
        user_row(3, "turn 2"),
        tool_assistant_row(4, "running", false),
        assistant_row(5, "reply 2", "stop"),
        user_row(6, "turn 3"),
        assistant_row(7, "reply 3", "stop"),
    ];
    assert_eq!(
        plan_prefix_boundary(
            &unsettled_hole,
            0,
            KeepPolicy {
                max_turns: 2,
                max_tokens: 1_000,
            },
            &text_cost,
        ),
        Some(2),
        "unsettled hole in turn 2 prevents cutting at seq 5 but allows cutting at seq 2"
    );
    assert_eq!(
        plan_prefix_boundary(
            &unsettled_hole,
            0,
            KeepPolicy {
                max_turns: 1,
                max_tokens: 1_000,
            },
            &text_cost,
        ),
        None,
        "keep=1 cannot fold a prefix containing an unsettled row"
    );
}

#[test]
fn min_exclusive_seq_prevents_non_advancing_boundary() {
    let rows = vec![
        user_row(1, "turn 1"),
        assistant_row(2, "reply 1", "stop"),
        user_row(3, "turn 2"),
        assistant_row(4, "reply 2", "stop"),
        user_row(5, "turn 3"),
        assistant_row(6, "reply 3", "stop"),
    ];
    let policy = KeepPolicy {
        max_turns: 2,
        max_tokens: 10_000,
    };
    assert_eq!(
        plan_prefix_boundary(&rows, 2, policy, &text_cost),
        Some(4),
        "keep=2 would land at seq 2 <= min_exclusive_seq(2), so shrink to keep=1 at seq 4"
    );
    assert_eq!(
        plan_prefix_boundary(&rows, 4, policy, &text_cost),
        None,
        "when even keep=1 cannot advance past min_exclusive_seq(4), fall back to full compaction"
    );
}

#[test]
fn ignores_blank_user_and_recognizes_attachment_only_user() {
    let rows = vec![
        user_row(1, "turn 1"),
        assistant_row(2, "reply 1", "stop"),
        user_row(3, "   "),
        (
            4,
            json!({
                "id": "msg_u_4",
                "type": "user",
                "time": { "created": 4 },
                "text": "",
                "files": [{ "name": "shot.png", "mime": "image/png", "data": "AAAA" }],
            }),
        ),
        assistant_row(5, "reply 2", "stop"),
    ];
    assert_eq!(
        plan_prefix_boundary(
            &rows,
            0,
            KeepPolicy {
                max_turns: 1,
                max_tokens: 10_000,
            },
            &text_cost,
        ),
        Some(3),
        "attachment-only user at seq 4 starts turn 2 while blank user at seq 3 stays in prefix"
    );
}

#[test]
fn policy_factories_match_known_tiny_and_unknown_windows() {
    let known = Budget::derive(BudgetConfig::default(), Some(200_000), None);
    // target = round(200_000 * 0.28) = 56_000; target/2 = 28_000 < window/4 = 50_000
    assert_eq!(
        policy_for_quiet(&known, false),
        KeepPolicy {
            max_turns: 2,
            max_tokens: 28_000,
        }
    );
    assert_eq!(
        policy_for_quiet(&known, true),
        KeepPolicy {
            max_turns: 1,
            max_tokens: 56_000 / 3,
        }
    );
    assert_eq!(
        policy_for_visible(&known),
        KeepPolicy {
            max_turns: 1,
            max_tokens: 28_000,
        }
    );

    let tiny = Budget::derive(BudgetConfig::default(), Some(4), None);
    assert_eq!(policy_for_quiet(&tiny, false).max_tokens, 1);
    assert_eq!(policy_for_quiet(&tiny, true).max_tokens, 1);
    assert_eq!(policy_for_visible(&tiny).max_tokens, 1);

    let unknown = Budget::derive(BudgetConfig::default(), None, None);
    assert_eq!(
        policy_for_quiet(&unknown, false),
        KeepPolicy {
            max_turns: 2,
            max_tokens: super::super::RECENT_KEEP_TOKENS,
        }
    );
    assert_eq!(
        policy_for_quiet(&unknown, true),
        KeepPolicy {
            max_turns: 1,
            max_tokens: super::super::RECENT_KEEP_TOKENS / 2,
        }
    );
    assert_eq!(
        policy_for_visible(&unknown),
        KeepPolicy {
            max_turns: 1,
            max_tokens: super::super::RECENT_KEEP_TOKENS,
        }
    );
}

#[test]
fn mid_turn_steer_and_consecutive_user_prompts_stay_inside_one_turn() {
    let policy = KeepPolicy {
        max_turns: 1,
        max_tokens: 10_000,
    };

    // Mid-turn steer inside a tool-call arc must not open a second turn.
    let steered_tool_arc = vec![
        user_row(1, "turn 1"),
        assistant_row(2, "reply 1", "stop"),
        user_row(3, "turn 2 start"),
        tool_assistant_row(4, "completed", true),
        user_row(5, "turn 2 mid-turn steer"),
        assistant_row(6, "reply 2 final", "stop"),
    ];
    assert_eq!(
        plan_prefix_boundary(&steered_tool_arc, 0, policy, &text_cost),
        Some(2),
        "mid-turn steer inside tool-call arc must keep all of turn 2 intact after seq 2"
    );

    // Consecutive user prompts in a 1-turn session count as a single turn -> None.
    let single_turn_multi_user = vec![
        user_row(1, "prompt part a"),
        user_row(2, "prompt part b"),
        assistant_row(3, "single reply", "stop"),
    ];
    assert_eq!(
        plan_prefix_boundary(&single_turn_multi_user, 0, policy, &text_cost),
        None,
        "consecutive user prompts in a 1-turn session must not split into two turns"
    );

    // Consecutive user prompts opening turn 2 stay together in turn 2.
    let two_turns_consecutive_users = vec![
        user_row(1, "turn 1"),
        assistant_row(2, "reply 1", "stop"),
        user_row(3, "turn 2a"),
        user_row(4, "turn 2b"),
        assistant_row(5, "reply 2", "stop"),
    ];
    assert_eq!(
        plan_prefix_boundary(&two_turns_consecutive_users, 0, policy, &text_cost),
        Some(2),
        "consecutive user prompts starting turn 2 must both stay raw past seq 2"
    );
}

#[test]
fn live_tool_output_cost_bills_at_live_cap_and_shrinks_oversized_tool_turn() {
    let large_payload = "t".repeat(32 * 1024);
    let big_tool_turn = (
        4,
        json!({
            "id": "msg_big_tool",
            "type": "assistant",
            "time": { "created": 4, "completed": 5 },
            "finish": "tool-calls",
            "content": [
                {
                    "type": "tool",
                    "id": "call_1",
                    "name": "read",
                    "time": { "created": 4 },
                    "state": {
                        "status": "completed",
                        "input": { "path": "a.txt" },
                        "content": [{ "type": "text", "text": large_payload }],
                    }
                },
                {
                    "type": "tool",
                    "id": "call_2",
                    "name": "read",
                    "time": { "created": 4 },
                    "state": {
                        "status": "completed",
                        "input": { "path": "b.txt" },
                        "content": [{ "type": "text", "text": large_payload }],
                    }
                }
            ]
        }),
    );
    let rows = vec![
        user_row(1, "turn 1"),
        assistant_row(2, "reply 1", "stop"),
        user_row(3, "turn 2"),
        big_tool_turn,
        assistant_row(5, "done reading", "stop"),
    ];

    // Two 32 KiB tool outputs cost ~64 KiB (~16k tokens at 4 bytes/token) live,
    // which exceeds a 10k-token keep budget even though 4 KiB summary capping
    // would have undercounted them at ~2k tokens.
    let policy = KeepPolicy {
        max_turns: 1,
        max_tokens: 10_000,
    };
    let fold_cost = |row: &Value| ox_context::tokens::heuristic(&super::super::fold_row_text(row));
    let live_cost = |row: &Value| ox_context::tokens::heuristic(&super::super::live_row_text(row));

    assert_eq!(
        plan_prefix_boundary(&rows, 0, policy, &fold_cost),
        Some(2),
        "summary-capped fold_row_text undercounts two 32 KiB tool outputs"
    );
    assert_eq!(
        plan_prefix_boundary(&rows, 0, policy, &live_cost),
        None,
        "live_row_text bills at 32 KiB live cap and shrinks oversized tool turn to 0"
    );
}
