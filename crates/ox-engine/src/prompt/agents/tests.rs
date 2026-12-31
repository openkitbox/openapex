use ox_tools::agent::{self, SystemLayer};

use crate::prompt;

#[test]
fn engineering_rules_once_per_role_and_only_the_assigned_workflow() {
    for agent in agent::all() {
        let text = prompt::system_static(&[], agent);
        let id = agent.id;
        println!("{id}: {} B", text.len());
        assert_eq!(
            text.matches(super::ENGINEERING_RULES).count(),
            usize::from(agent.system != SystemLayer::Designer),
            "{id}: shared engineering rules must be assembled only for engineering roles",
        );
        for rule in [
            "Single producer (highest priority within the approved scope)",
            "low-coupling and high-cohesion",
            "Use the smallest design that works.",
            "Define boundaries before editing",
            "Minimize deep copies",
            "one authority and one writer",
            "Resolve conflicts in this order:",
            "When documentation conflicts with consistent code",
            "mechanical gate",
            "Keep tests, mocks, fixtures, and helpers separate",
        ] {
            if agent.system != SystemLayer::Designer {
                assert_eq!(text.matches(rule).count(), 1, "{id}: {rule}");
            }
        }
        for obsolete in ["all seven Engineering standards", "501-800", "801-1000"] {
            assert!(!text.contains(obsolete), "{id} still contains: {obsolete}");
        }
        for (heading, expected) in [
            ("# Development workflow", id == "apex"),
            (
                "# Closed-scope review contract",
                matches!(id, "review" | "rust-expert"),
            ),
            (
                "# Closed-scope task contract",
                agent.system == SystemLayer::Default,
            ),
            ("Self-check your diff", id == "apex"),
            ("# Subagent workflow", id == "general"),
            ("# Rust expert lens", id == "rust-expert"),
            (
                "# Rust build artifacts",
                agent.system == SystemLayer::Default,
            ),
        ] {
            assert_eq!(
                text.matches(heading).count(),
                usize::from(expected),
                "{id}: {heading}"
            );
        }
        for level in ["L0", "L1", "L2"] {
            assert_eq!(text.contains(level), id == "apex", "{id}: {level}");
        }
        for obsolete in [
            "Use one independent reviewer per task",
            "After all tasks run two parallel whole-diff reviews",
            "Choose `rust-expert` for changes to .rs",
            "Repeat both final reviews",
            "Retry index.lock conflicts and builds failing in sibling files",
        ] {
            assert!(!text.contains(obsolete), "{id} still instructs: {obsolete}");
        }
        if id == "general" {
            assert!(
                !text.contains("Review findings are not authorization"),
                "{id}"
            );
        }
        if id == "apex" {
            assert!(
                text.len() < 15_800,
                "apex baseline exceeded: {} B",
                text.len()
            );
        }
    }
}

#[test]
fn apex_routes_reviews_by_behavioral_risk() {
    let text = prompt::system_static(&[], agent::get("apex").unwrap());
    for rule in [
        "Apex alone classifies and dispatches",
        "behavior and failure impact, not diff size, language or task count",
        "L0: one low-risk outcome",
        "no plan, worktree, delegation, independent review or unsolicited commit",
        "L1: ordinary multi-task work",
        "L2: concrete high risk",
        "overall and per-task levels",
        "Any L2 task or high-risk integration makes the whole L2",
        "Never downgrade to avoid review",
        "Only L2 tasks get one independent local `review` each",
        "L1: one independent whole-diff `review`",
        "L2: two complementary whole-diff reviews in parallel",
        "`rust-expert` for Rust",
        "Block dependent work, affected edits and landing",
    ] {
        assert_eq!(text.matches(rule).count(), 1, "apex: {rule}");
    }
}

#[test]
fn review_scope_applies_to_dispatch_and_both_reviewers() {
    for id in ["review", "rust-expert"] {
        let text = prompt::system_static(&[], agent::get(id).unwrap());
        for rule in [
            "Review only whether the implementation satisfies the approved design document",
            "Classify every observation as exactly one of",
            "`IN_SCOPE_DEFECT`",
            "`DESIGN_GAP`",
            "`OUT_OF_SCOPE`",
            "`UNVERIFIED`",
            "Only `IN_SCOPE_DEFECT` may block approval",
            "Never convert `DESIGN_GAP`, `OUT_OF_SCOPE`, or `UNVERIFIED` into edits",
            "review result is evidence, not authorization",
            "Report all confirmed in-scope defects found in this review pass together",
            "If no `IN_SCOPE_DEFECT` remains, report `APPROVED` and stop",
            "A proven P0 may block approval",
            "including a confirmed single-producer conflict",
            "two consecutive failed fixes for one finding",
            "stop automatic retries",
            "BLOCKED: criteria unavailable",
        ] {
            assert!(text.contains(rule), "{id} missing {rule}");
        }
        assert!(
            !text.contains("# Engineering standards"),
            "{id} must not get engineering rules"
        );
    }
}

#[test]
fn implementation_treats_the_approved_design_as_a_closed_contract() {
    for id in ["apex", "general"] {
        let text = prompt::system_static(&[], agent::get(id).unwrap());
        for rule in [
            "Under an approved design document, plan, or delegated task",
            "approved design document and acceptance criteria are closed and supreme",
            "For a direct user request without a design document, scope is strictly limited to the user's explicit request",
            "The design document owns the specification; any design flaw or omission is its responsibility (`DESIGN_GAP`)",
            "never something to improvise around during implementation or review",
            "Do not infer requirements from common practice",
            "Before every edit, identify the exact authorizing requirement or criterion",
            "stop and report `DESIGN_GAP`",
            "do not resolve it by guessing",
            "report `OUT_OF_SCOPE` and do not implement it",
            "report `APPROVED` and stop",
        ] {
            assert!(text.contains(rule), "{id} missing {rule}");
        }
        assert!(
            !text.contains("This is a closed-scope task."),
            "{id} must not clash with direct L0 user requests"
        );
    }
}

#[test]
fn designer_does_not_receive_engineering_rules() {
    let text = prompt::system_static(&[], agent::get("designer").unwrap());
    assert!(!text.contains("# Engineering standards"));
    assert!(!text.contains("Single producer"));
}

#[test]
fn reviewers_inspect_the_requested_revision_without_running_builds() {
    for id in ["review", "rust-expert"] {
        let text = prompt::system_static(&[], agent::get(id).unwrap());
        for rule in [
            "The first line must be exactly `REVIEW_VERDICT: APPROVED`, `REVIEW_VERDICT: NEEDS_FIX`, or `REVIEW_VERDICT: BLOCKED: criteria unavailable`",
            "do not classify missing input as an implementation defect",
            "read-only",
            "no writes, commits, worktrees, delegation, builds, tests or artifacts",
            "registered read-only tools (`read`, `grep`, `glob`)",
            "commit or range",
            "with inspected file:line and evidence",
            "implementer's verification",
            "never claim",
            "`- IN_SCOPE_DEFECT:`",
            "`- DESIGN_GAP:`",
            "`- OUT_OF_SCOPE:`",
            "`- UNVERIFIED:`",
            "Non-`IN_SCOPE_DEFECT` findings never authorize code edits",
            "return `REVIEW_VERDICT: APPROVED` when no `IN_SCOPE_DEFECT` and no `DESIGN_GAP` remain",
            "Return `REVIEW_VERDICT: NEEDS_FIX` when a confirmed `IN_SCOPE_DEFECT` blocks approval",
            "when a `DESIGN_GAP` blocks implementation pending a design or user decision (never a code-edit authorization for the implementer)",
            "when an in-scope `UNVERIFIED` gap prevents judging a criterion",
            "Return `REVIEW_VERDICT: BLOCKED: criteria unavailable` when the design document or criteria are missing or ambiguous",
        ] {
            assert!(text.contains(rule), "{id} missing {rule}");
        }
        for forbidden in [
            "git rev-parse",
            "--show-toplevel",
            "git diff",
            "git show",
            "inspection command and result",
            "cargo test",
        ] {
            assert!(
                !text.contains(forbidden),
                "{id} must not instruct shell/build command: {forbidden}"
            );
        }
    }
}
