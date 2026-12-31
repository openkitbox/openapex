use crate::review::{ReviewClassification, ReviewReport, ReviewVerdict};

use super::{ScopeError, ScopeGate, ScopeStatus, WriteBlockReason};

fn approved_report() -> ReviewReport {
    ReviewReport {
        verdict: ReviewVerdict::Approved,
        classifications: Vec::new(),
    }
}

fn defect_report() -> ReviewReport {
    ReviewReport {
        verdict: ReviewVerdict::NeedsFix,
        classifications: vec![ReviewClassification::InScopeDefect],
    }
}

fn design_gap_report() -> ReviewReport {
    ReviewReport {
        verdict: ReviewVerdict::NeedsFix,
        classifications: vec![ReviewClassification::DesignGap],
    }
}

#[test]
fn default_gate_is_open() {
    let gate = ScopeGate::new();
    assert_eq!(gate.status(), ScopeStatus::Open);
    assert_eq!(gate.authorize(), Ok(()));
}

#[test]
fn single_review_transitions() {
    let gate = ScopeGate::new();
    gate.record_review_started("rev-1");
    gate.apply_review("rev-1", Some(&approved_report()));
    assert_eq!(
        gate.authorize(),
        Err(ScopeError(WriteBlockReason::ReviewApproved))
    );

    gate.reset_for_user_turn();
    assert_eq!(gate.authorize(), Ok(()));

    gate.record_review_started("rev-2");
    gate.apply_review("rev-2", Some(&design_gap_report()));
    assert_eq!(
        gate.authorize(),
        Err(ScopeError(WriteBlockReason::DesignGap))
    );

    gate.reset_for_user_turn();
    gate.record_review_started("rev-3");
    gate.apply_review(
        "rev-3",
        Some(&ReviewReport {
            verdict: ReviewVerdict::NeedsFix,
            classifications: vec![
                ReviewClassification::OutOfScope,
                ReviewClassification::Unverified,
            ],
        }),
    );
    assert_eq!(
        gate.authorize(),
        Err(ScopeError(WriteBlockReason::ReviewNotActionable))
    );

    gate.reset_for_user_turn();
    gate.record_review_started("rev-4");
    gate.apply_review(
        "rev-4",
        Some(&ReviewReport {
            verdict: ReviewVerdict::Blocked,
            classifications: Vec::new(),
        }),
    );
    assert_eq!(
        gate.authorize(),
        Err(ScopeError(WriteBlockReason::ReviewNotActionable))
    );

    gate.reset_for_user_turn();
    gate.record_review_started("rev-5");
    gate.apply_review(
        "rev-5",
        Some(&ReviewReport {
            verdict: ReviewVerdict::NeedsFix,
            classifications: Vec::new(),
        }),
    );
    assert_eq!(
        gate.authorize(),
        Err(ScopeError(WriteBlockReason::ReviewNotActionable))
    );

    gate.reset_for_user_turn();
    gate.record_review_started("rev-6");
    gate.apply_review("rev-6", None);
    assert_eq!(
        gate.authorize(),
        Err(ScopeError(WriteBlockReason::UnstructuredReview))
    );
}

#[test]
fn in_scope_defect_takes_precedence_over_coexisting_design_gap() {
    let gate = ScopeGate::new();
    gate.record_review_started("rev-mixed");
    gate.apply_review(
        "rev-mixed",
        Some(&ReviewReport {
            verdict: ReviewVerdict::NeedsFix,
            classifications: vec![
                ReviewClassification::InScopeDefect,
                ReviewClassification::DesignGap,
            ],
        }),
    );
    assert_eq!(gate.status(), ScopeStatus::Open);
}

#[test]
fn parallel_reviewers_approved_then_defect_reopens_writes() {
    let gate = ScopeGate::new();
    gate.record_review_started("rev-a");
    gate.record_review_started("rev-b");

    gate.apply_review("rev-a", Some(&approved_report()));
    assert_eq!(
        gate.status(),
        ScopeStatus::Blocked(WriteBlockReason::ReviewApproved)
    );

    gate.apply_review("rev-b", Some(&defect_report()));
    assert_eq!(
        gate.status(),
        ScopeStatus::Open,
        "second reviewer's IN_SCOPE_DEFECT must reopen writes"
    );
}

#[test]
fn parallel_reviewers_defect_then_approved_keeps_writes_open_until_post_write_rereview() {
    let gate = ScopeGate::new();
    gate.record_review_started("rev-a");
    gate.record_review_started("rev-b");

    gate.apply_review("rev-a", Some(&defect_report()));
    assert_eq!(gate.status(), ScopeStatus::Open);

    // Same-generation approval from sibling reviewer must not lock out fixing rev-a.
    gate.apply_review("rev-b", Some(&approved_report()));
    assert_eq!(gate.status(), ScopeStatus::Open);

    // Another sibling reporting non-actionable or unstructured also preserves Open while rev-a is unresolved.
    gate.record_review_started("rev-c");
    gate.apply_review("rev-c", None);
    assert_eq!(gate.status(), ScopeStatus::Open);

    // Implementer writes a fix, advancing write_generation.
    gate.record_write();

    // Fresh post-write review started after the fix converges and locks the gate.
    gate.record_review_started("rev-rereview");
    gate.apply_review("rev-rereview", Some(&approved_report()));
    assert_eq!(
        gate.status(),
        ScopeStatus::Blocked(WriteBlockReason::ReviewApproved)
    );
}

#[test]
fn design_gap_from_sibling_blocks_immediately() {
    let gate = ScopeGate::new();
    gate.record_review_started("rev-a");
    gate.record_review_started("rev-b");

    gate.apply_review("rev-a", Some(&defect_report()));
    assert_eq!(gate.status(), ScopeStatus::Open);

    gate.apply_review("rev-b", Some(&design_gap_report()));
    assert_eq!(
        gate.status(),
        ScopeStatus::Blocked(WriteBlockReason::DesignGap),
        "DESIGN_GAP without IN_SCOPE_DEFECT must block writes immediately"
    );
}

#[test]
fn design_gap_lock_persists_across_subsequent_non_defect_reviews_until_user_reset() {
    let gate = ScopeGate::new();
    gate.record_review_started("rev-defect");
    gate.record_review_started("rev-gap");
    gate.record_review_started("rev-approved-same-gen");
    gate.record_review_started("rev-out-of-scope");
    gate.record_review_started("rev-unstructured");

    // First reviewer opens writes with an in-scope defect; second halts on a design gap.
    gate.apply_review("rev-defect", Some(&defect_report()));
    gate.apply_review("rev-gap", Some(&design_gap_report()));
    assert_eq!(
        gate.status(),
        ScopeStatus::Blocked(WriteBlockReason::DesignGap)
    );

    // Subsequent non-defect reviews while `rev-defect` is still in `unresolved_defects`
    // must never reopen writes or replace the DesignGap block reason.
    gate.apply_review("rev-approved-same-gen", Some(&approved_report()));
    assert_eq!(
        gate.status(),
        ScopeStatus::Blocked(WriteBlockReason::DesignGap),
        "same-generation APPROVED must not unlock DesignGap"
    );

    let out_of_scope = ReviewReport {
        verdict: ReviewVerdict::NeedsFix,
        classifications: vec![ReviewClassification::OutOfScope],
    };
    gate.apply_review("rev-out-of-scope", Some(&out_of_scope));
    assert_eq!(
        gate.status(),
        ScopeStatus::Blocked(WriteBlockReason::DesignGap),
        "OUT_OF_SCOPE must not unlock DesignGap"
    );

    gate.apply_review("rev-unstructured", None);
    assert_eq!(
        gate.status(),
        ScopeStatus::Blocked(WriteBlockReason::DesignGap),
        "unstructured review must not unlock DesignGap"
    );

    // Even a post-write APPROVED review that clears `unresolved_defects` must preserve DesignGap.
    gate.record_write();
    gate.record_review_started("rev-approved-post-write");
    gate.apply_review("rev-approved-post-write", Some(&approved_report()));
    assert_eq!(
        gate.status(),
        ScopeStatus::Blocked(WriteBlockReason::DesignGap),
        "post-write APPROVED clearing unresolved_defects must not overwrite DesignGap"
    );

    // Further non-defect outcomes when `unresolved_defects` is empty also preserve DesignGap.
    gate.record_review_started("rev-out-of-scope-empty");
    gate.apply_review("rev-out-of-scope-empty", Some(&out_of_scope));
    assert_eq!(
        gate.status(),
        ScopeStatus::Blocked(WriteBlockReason::DesignGap)
    );

    gate.record_review_started("rev-unstructured-empty");
    gate.apply_review("rev-unstructured-empty", None);
    assert_eq!(
        gate.status(),
        ScopeStatus::Blocked(WriteBlockReason::DesignGap)
    );

    // Only a user turn reset reopens writes.
    gate.reset_for_user_turn();
    assert_eq!(gate.status(), ScopeStatus::Open);
}

#[test]
fn design_gap_lock_persists_across_subsequent_in_scope_defect_until_user_reset() {
    let gate = ScopeGate::new();
    gate.record_review_started("rev-gap");
    gate.record_review_started("rev-defect");

    gate.apply_review("rev-gap", Some(&design_gap_report()));
    assert_eq!(
        gate.status(),
        ScopeStatus::Blocked(WriteBlockReason::DesignGap)
    );

    gate.apply_review("rev-defect", Some(&defect_report()));
    assert_eq!(
        gate.status(),
        ScopeStatus::Blocked(WriteBlockReason::DesignGap),
        "sibling IN_SCOPE_DEFECT arriving after DESIGN_GAP must not reopen writes"
    );
    assert_eq!(
        gate.authorize(),
        Err(ScopeError(WriteBlockReason::DesignGap))
    );

    gate.reset_for_user_turn();
    assert_eq!(gate.status(), ScopeStatus::Open);
    assert_eq!(gate.authorize(), Ok(()));
}

#[test]
fn unknown_child_after_restart_fails_closed_against_clearing_unresolved_defects() {
    let gate = ScopeGate::new();
    gate.record_write();
    gate.record_review_started("rev-live");
    gate.apply_review("rev-live", Some(&defect_report()));
    assert_eq!(gate.status(), ScopeStatus::Open);

    // Unknown child (e.g. backfilled after restart) gets spawn_gen 0 <= defect_generation (1),
    // so it must not falsely clear `rev-live`'s unresolved defect.
    gate.apply_review("rev-backfilled", Some(&approved_report()));
    assert_eq!(gate.status(), ScopeStatus::Open);

    // When there are no unresolved defects, a backfilled approval still locks the gate.
    gate.reset_for_user_turn();
    gate.apply_review("rev-backfilled-2", Some(&approved_report()));
    assert_eq!(
        gate.status(),
        ScopeStatus::Blocked(WriteBlockReason::ReviewApproved)
    );
}

#[test]
fn reset_for_user_turn_preserves_write_generation_and_inflight_reviews() {
    let gate = ScopeGate::new();
    gate.record_write();
    gate.record_review_started("rev-inflight");
    gate.apply_review("rev-earlier", Some(&approved_report()));
    assert_eq!(
        gate.status(),
        ScopeStatus::Blocked(WriteBlockReason::ReviewApproved)
    );

    // User sends a new turn while `rev-inflight` is still running.
    gate.reset_for_user_turn();
    assert_eq!(gate.status(), ScopeStatus::Open);

    // If a pre-reset defect existed at generation 0, `rev-inflight` still remembers spawn_gen 1.
    gate.apply_review("rev-inflight", Some(&approved_report()));
    assert_eq!(
        gate.status(),
        ScopeStatus::Blocked(WriteBlockReason::ReviewApproved)
    );
}

#[test]
fn error_display_messages_are_distinct_and_non_empty() {
    let reasons = [
        WriteBlockReason::ReviewApproved,
        WriteBlockReason::DesignGap,
        WriteBlockReason::ReviewNotActionable,
        WriteBlockReason::UnstructuredReview,
    ];
    let messages: Vec<String> = reasons
        .iter()
        .map(|reason| ScopeError(*reason).to_string())
        .collect();
    for message in &messages {
        assert!(!message.is_empty(), "error message must not be empty");
    }
    for (idx, message) in messages.iter().enumerate() {
        for (other_idx, other) in messages.iter().enumerate() {
            if idx != other_idx {
                assert_ne!(
                    message, other,
                    "each block reason must have a unique message"
                );
            }
        }
    }
}
