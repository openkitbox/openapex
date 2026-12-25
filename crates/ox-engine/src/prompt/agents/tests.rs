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
            1,
            "{id}: shared engineering rules must be assembled once",
        );
        for rule in [
            "Single producer (highest priority)",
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
            assert_eq!(text.matches(rule).count(), 1, "{id}: {rule}");
        }
        for obsolete in ["all seven Engineering standards", "501-800", "801-1000"] {
            assert!(!text.contains(obsolete), "{id} still contains: {obsolete}");
        }
        for (heading, expected) in [
            ("# Development workflow", id == "apex"),
            (
                "# Review scope",
                matches!(id, "apex" | "review" | "rust-expert"),
            ),
            ("Self-check your diff", agent.system == SystemLayer::Default),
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
        if id == "apex" {
            assert!(
                text.len() < 14_513,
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
    for id in ["apex", "review", "rust-expert"] {
        let text = prompt::system_static(&[], agent::get(id).unwrap());
        for rule in [
            "current approved design",
            "in-scope defects",
            "original reviewer rechecks only original findings and direct effects",
            "affected callers and necessary regression tests",
            "Formatting alone needs only automated checks",
            "Reassess dual review only if fixes materially change",
            "two consecutive failed fixes for one finding",
            "stop automatic retries",
            "Apex for root-cause analysis",
            "Never switch reviewers or approve unresolved blockers",
            "only exception is a proven P0",
            "Report it separately with location, impact",
            "confirmed single-producer conflicts",
            "P0 basis; block approval",
            "No added design, unrelated refactors or optional suggestions",
        ] {
            assert!(text.contains(rule), "{id} missing {rule}");
        }
        assert!(!text.contains("even when no criterion mentions"), "{id}");
    }
}

#[test]
fn reviewers_inspect_the_requested_revision_without_running_builds() {
    for id in ["review", "rust-expert"] {
        let text = prompt::system_static(&[], agent::get(id).unwrap());
        for rule in [
            "read-only",
            "Stay within your assigned lens",
            "no writes, commits, worktrees, delegation, builds, tests or artifacts",
            "commit or range",
            "reviewed SHA(s) and current HEAD separately",
            "implementer's verification",
            "never claim",
            "UNVERIFIED",
            "insufficient evidence blocks approval: return `NEEDS_FIX`",
            "implementer to verify",
        ] {
            assert!(text.contains(rule), "{id} missing {rule}");
        }
        assert!(!text.contains("cargo test"), "{id} must not build");
    }
}
