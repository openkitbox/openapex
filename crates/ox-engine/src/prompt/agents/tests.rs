use ox_tools::agent::{self, SystemLayer};

use crate::prompt;

#[test]
fn engineering_rules_once_per_role_and_only_the_assigned_workflow() {
    for agent in agent::all() {
        let text = prompt::system_static(&[], agent);
        let id = agent.id;
        println!("{id}: {} B", text.len());
        for rule in [
            "Single producer (highest priority)",
            "low-coupling and high-cohesion",
            "smallest design",
            "Define module boundaries",
            "Minimize deep copies",
            "One responsibility per file",
            "501-800",
            "801-1000",
            "above 1000",
            "Keep tests, mocks, fixtures and test helpers in separate files",
        ] {
            assert_eq!(text.matches(rule).count(), 1, "{id}: {rule}");
        }
        for (heading, expected) in [
            ("# Development workflow", id == "apex"),
            ("# Subagent workflow", id == "general"),
            ("# Rust expert lens", id == "rust-expert"),
            (
                "# Rust build artifacts",
                agent.system == SystemLayer::Default,
            ),
        ] {
            assert_eq!(text.contains(heading), expected, "{id}: {heading}");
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
fn review_scope_applies_to_dispatch_and_both_reviewers() {
    for id in ["apex", "review", "rust-expert"] {
        let text = prompt::system_static(&[], agent::get(id).unwrap());
        for rule in [
            "current approved design",
            "in-scope defects",
            "original findings and direct effects",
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
