use ox_schema::inbox::{
    CompactionPayload, Delivery, Item, MovePayload, SyntheticPayload, UserPayload,
};
use ox_schema::support::{LocationRef, Prompt, Record};
use ox_tools::agent::{Mode, REVIEW_AGENT, RUST_EXPERT_AGENT};
use ox_tools::contract::ToolRegistry;
use ox_tools::review::{ReviewClassification, ReviewReport, ReviewVerdict};
use ox_tools::scope::{ScopeStatus, WriteBlockReason};
use serde_json::{Value, json};

use super::observe_with;

const SESSION_ID: &str = "ses-parent";

fn user_item(text: &str) -> Item {
    Item::User {
        payload: UserPayload {
            prompt: Prompt {
                text: text.to_owned(),
                files: None,
                agents: None,
                skills: None,
            },
            metadata: None,
        },
        delivery: Delivery::Queue,
    }
}

fn synthetic_item(text: &str, metadata: Option<Record>) -> Item {
    Item::Synthetic {
        payload: SyntheticPayload {
            text: text.to_owned(),
            description: Some("subagent notice".to_owned()),
            metadata,
        },
        delivery: Delivery::Steer,
    }
}

fn review_metadata(
    agent: &str,
    state: &str,
    child_id: &str,
    report: Option<&ReviewReport>,
) -> Record {
    let mut entries: Vec<(&'static str, Value)> = vec![
        ("source", json!("subagent")),
        ("state", json!(state)),
        ("agent", json!(agent)),
        ("childID", json!(child_id)),
    ];
    if let Some(report) = report {
        report.write_metadata(&mut entries);
    }
    entries
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect()
}

fn report(verdict: ReviewVerdict, classifications: &[ReviewClassification]) -> ReviewReport {
    ReviewReport {
        verdict,
        classifications: classifications.to_vec(),
    }
}

#[test]
fn primary_user_item_resets_blocked_gate_but_subagent_user_item_does_not() {
    let tools = ToolRegistry::new();
    let approved = report(ReviewVerdict::Approved, &[]);
    observe_with(
        &tools,
        SESSION_ID,
        Mode::Primary,
        &synthetic_item(
            "approved",
            Some(review_metadata(
                REVIEW_AGENT,
                "completed",
                "ses-rev-1",
                Some(&approved),
            )),
        ),
    );
    assert_eq!(
        tools.scope_status_for(SESSION_ID),
        ScopeStatus::Blocked(WriteBlockReason::ReviewApproved),
        "completed APPROVED review must block writes"
    );

    // Subagent receiving its own user prompt must never reset the gate.
    observe_with(&tools, SESSION_ID, Mode::Subagent, &user_item("do work"));
    assert_eq!(
        tools.scope_status_for(SESSION_ID),
        ScopeStatus::Blocked(WriteBlockReason::ReviewApproved),
        "Mode::Subagent user item must leave blocked gate untouched"
    );

    // Control items leave the gate untouched too.
    observe_with(
        &tools,
        SESSION_ID,
        Mode::Primary,
        &Item::Compaction {
            payload: CompactionPayload {},
            delivery: Delivery::Steer,
        },
    );
    observe_with(
        &tools,
        SESSION_ID,
        Mode::Primary,
        &Item::Move {
            payload: MovePayload {
                location: LocationRef {
                    directory: "/tmp".to_owned(),
                    workspace_id: None,
                },
                project_id: "prj-test".to_owned(),
                subpath: None,
            },
            delivery: Delivery::Queue,
        },
    );
    assert_eq!(
        tools.scope_status_for(SESSION_ID),
        ScopeStatus::Blocked(WriteBlockReason::ReviewApproved),
        "control items must leave blocked gate untouched"
    );

    // Primary user turn reopens the gate.
    observe_with(
        &tools,
        SESSION_ID,
        Mode::Primary,
        &user_item("start follow-up task"),
    );
    assert_eq!(
        tools.scope_status_for(SESSION_ID),
        ScopeStatus::Open,
        "Mode::Primary user item must reopen gate"
    );
}

#[test]
fn review_and_rust_expert_completed_verdicts_map_to_expected_scope_statuses() {
    for agent in [REVIEW_AGENT, RUST_EXPERT_AGENT] {
        let cases: &[(&str, Option<ReviewReport>, ScopeStatus)] = &[
            (
                "approved",
                Some(report(ReviewVerdict::Approved, &[])),
                ScopeStatus::Blocked(WriteBlockReason::ReviewApproved),
            ),
            (
                "in_scope_defect",
                Some(report(
                    ReviewVerdict::NeedsFix,
                    &[ReviewClassification::InScopeDefect],
                )),
                ScopeStatus::Open,
            ),
            (
                "design_gap",
                Some(report(
                    ReviewVerdict::NeedsFix,
                    &[ReviewClassification::DesignGap],
                )),
                ScopeStatus::Blocked(WriteBlockReason::DesignGap),
            ),
            (
                "out_of_scope_only",
                Some(report(
                    ReviewVerdict::NeedsFix,
                    &[ReviewClassification::OutOfScope],
                )),
                ScopeStatus::Blocked(WriteBlockReason::ReviewNotActionable),
            ),
            (
                "unverified_only",
                Some(report(
                    ReviewVerdict::NeedsFix,
                    &[ReviewClassification::Unverified],
                )),
                ScopeStatus::Blocked(WriteBlockReason::ReviewNotActionable),
            ),
            (
                "blocked_criteria_unavailable",
                Some(report(ReviewVerdict::Blocked, &[])),
                ScopeStatus::Blocked(WriteBlockReason::ReviewNotActionable),
            ),
            (
                "missing_verdict",
                None,
                ScopeStatus::Blocked(WriteBlockReason::UnstructuredReview),
            ),
        ];

        for (label, parsed, expected) in cases {
            let tools = ToolRegistry::new();
            let meta = review_metadata(agent, "completed", "ses-child", parsed.as_ref());
            // Put conflicting text in payload.text to prove observe_with never re-parses text.
            let misleading_text = "REVIEW_VERDICT: APPROVED\n- IN_SCOPE_DEFECT: should be ignored";
            observe_with(
                &tools,
                SESSION_ID,
                Mode::Primary,
                &synthetic_item(misleading_text, Some(meta)),
            );
            assert_eq!(
                tools.scope_status_for(SESSION_ID),
                *expected,
                "agent={agent} case={label} produced unexpected status"
            );
        }
    }
}

#[test]
fn malformed_review_verdict_metadata_fails_closed_as_unstructured_review() {
    let tools = ToolRegistry::new();
    let mut meta = review_metadata(REVIEW_AGENT, "completed", "ses-rev-bad", None);
    meta.insert("reviewVerdict".to_owned(), json!("MAYBE"));
    observe_with(
        &tools,
        SESSION_ID,
        Mode::Primary,
        &synthetic_item("REVIEW_VERDICT: APPROVED", Some(meta)),
    );
    assert_eq!(
        tools.scope_status_for(SESSION_ID),
        ScopeStatus::Blocked(WriteBlockReason::UnstructuredReview),
        "malformed reviewVerdict must fail closed without re-parsing payload.text"
    );
}

#[test]
fn non_review_non_subagent_incomplete_and_missing_child_id_are_ignored() {
    let approved = report(ReviewVerdict::Approved, &[]);
    let ignored_cases: Vec<(&str, Option<Record>)> = vec![
        ("no_metadata", None),
        (
            "general_agent",
            Some(review_metadata(
                "general",
                "completed",
                "ses-gen",
                Some(&approved),
            )),
        ),
        (
            "explore_agent",
            Some(review_metadata(
                "explore",
                "completed",
                "ses-exp",
                Some(&approved),
            )),
        ),
        (
            "designer_agent",
            Some(review_metadata(
                "designer",
                "completed",
                "ses-des",
                Some(&approved),
            )),
        ),
        (
            "failed_review",
            Some(review_metadata(
                REVIEW_AGENT,
                "failed",
                "ses-rev-fail",
                Some(&approved),
            )),
        ),
        (
            "cancelled_review",
            Some(review_metadata(
                RUST_EXPERT_AGENT,
                "cancelled",
                "ses-rev-cancel",
                Some(&approved),
            )),
        ),
        (
            "blank_child_id",
            Some(review_metadata(
                REVIEW_AGENT,
                "completed",
                "   ",
                Some(&approved),
            )),
        ),
        ("non_subagent_source", {
            let mut meta = review_metadata(REVIEW_AGENT, "completed", "ses-rev", Some(&approved));
            meta.insert("source".to_owned(), json!("shell"));
            Some(meta)
        }),
    ];

    for (label, meta) in ignored_cases {
        let tools = ToolRegistry::new();
        observe_with(
            &tools,
            SESSION_ID,
            Mode::Primary,
            &synthetic_item("REVIEW_VERDICT: APPROVED", meta.clone()),
        );
        assert_eq!(
            tools.scope_status_for(SESSION_ID),
            ScopeStatus::Open,
            "ignored case {label} must not mutate an Open gate"
        );

        // Also ensure ignored notices never alter an already-blocked gate.
        let gap = report(ReviewVerdict::NeedsFix, &[ReviewClassification::DesignGap]);
        observe_with(
            &tools,
            SESSION_ID,
            Mode::Primary,
            &synthetic_item(
                "gap",
                Some(review_metadata(
                    REVIEW_AGENT,
                    "completed",
                    "ses-gap",
                    Some(&gap),
                )),
            ),
        );
        observe_with(
            &tools,
            SESSION_ID,
            Mode::Primary,
            &synthetic_item("REVIEW_VERDICT: NEEDS_FIX\n- IN_SCOPE_DEFECT: x", meta),
        );
        assert_eq!(
            tools.scope_status_for(SESSION_ID),
            ScopeStatus::Blocked(WriteBlockReason::DesignGap),
            "ignored case {label} must not alter an already-blocked gate"
        );
    }
}

#[test]
fn parallel_l2_reviewers_converge_across_orderings_and_post_write_rereview() {
    let approved = report(ReviewVerdict::Approved, &[]);
    let defect = report(
        ReviewVerdict::NeedsFix,
        &[ReviewClassification::InScopeDefect],
    );

    // Order A: APPROVED arrives before IN_SCOPE_DEFECT.
    let tools_a = ToolRegistry::new();
    tools_a.record_review_started(SESSION_ID, "rev-1");
    tools_a.record_review_started(SESSION_ID, "rev-2");
    observe_with(
        &tools_a,
        SESSION_ID,
        Mode::Primary,
        &synthetic_item(
            "approved",
            Some(review_metadata(
                REVIEW_AGENT,
                "completed",
                "rev-1",
                Some(&approved),
            )),
        ),
    );
    assert_eq!(
        tools_a.scope_status_for(SESSION_ID),
        ScopeStatus::Blocked(WriteBlockReason::ReviewApproved),
    );
    observe_with(
        &tools_a,
        SESSION_ID,
        Mode::Primary,
        &synthetic_item(
            "defect",
            Some(review_metadata(
                RUST_EXPERT_AGENT,
                "completed",
                "rev-2",
                Some(&defect),
            )),
        ),
    );
    assert_eq!(
        tools_a.scope_status_for(SESSION_ID),
        ScopeStatus::Open,
        "subsequent IN_SCOPE_DEFECT from parallel reviewer must reopen writes"
    );

    // Order B: IN_SCOPE_DEFECT arrives before APPROVED from the same batch,
    // then a fix write + fresh post-write re-review APPROVED closes the gate.
    let tools_b = ToolRegistry::new();
    tools_b.record_review_started(SESSION_ID, "rev-1");
    tools_b.record_review_started(SESSION_ID, "rev-2");
    observe_with(
        &tools_b,
        SESSION_ID,
        Mode::Primary,
        &synthetic_item(
            "defect",
            Some(review_metadata(
                REVIEW_AGENT,
                "completed",
                "rev-1",
                Some(&defect),
            )),
        ),
    );
    observe_with(
        &tools_b,
        SESSION_ID,
        Mode::Primary,
        &synthetic_item(
            "approved",
            Some(review_metadata(
                RUST_EXPERT_AGENT,
                "completed",
                "rev-2",
                Some(&approved),
            )),
        ),
    );
    assert_eq!(
        tools_b.scope_status_for(SESSION_ID),
        ScopeStatus::Open,
        "same-generation APPROVED must not lock writes while rev-1 defect is unresolved"
    );

    // Fix write advances write_generation; fresh re-review starts after it.
    tools_b.record_scope_write(SESSION_ID);
    tools_b.record_review_started(SESSION_ID, "rev-3");
    observe_with(
        &tools_b,
        SESSION_ID,
        Mode::Primary,
        &synthetic_item(
            "re-review approved",
            Some(review_metadata(
                REVIEW_AGENT,
                "completed",
                "rev-3",
                Some(&approved),
            )),
        ),
    );
    assert_eq!(
        tools_b.scope_status_for(SESSION_ID),
        ScopeStatus::Blocked(WriteBlockReason::ReviewApproved),
        "post-write APPROVED re-review must clear prior defects and close writes"
    );
}
