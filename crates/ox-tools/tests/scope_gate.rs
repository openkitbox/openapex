//! End-to-end integration tests for [`ox_tools::scope`] with the real
//! `write`, `edit`, and `patch` tools.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ox_tools::contract::{Tool, ToolContext, ToolRegistry};
use ox_tools::edit::EditTool;
use ox_tools::patch::PatchTool;
use ox_tools::review::{ReviewClassification, ReviewReport, ReviewVerdict};
use ox_tools::scope::{ScopeStatus, WriteBlockReason};
use ox_tools::write::WriteTool;
use serde_json::json;
use tokio_util::sync::CancellationToken;

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ox-tools-scope-gate-{label}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create tempdir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn tool_ctx(registry: &Arc<ToolRegistry>, dir: &Path, session_id: &str) -> ToolContext {
    ToolContext {
        session_id: session_id.to_owned(),
        directory: dir.to_path_buf(),
        assistant_message_id: "msg-1".to_owned(),
        call_id: "call-1".to_owned(),
        cancellation: CancellationToken::new(),
        registry: Arc::clone(registry),
    }
}

fn approved_report() -> ReviewReport {
    ReviewReport {
        verdict: ReviewVerdict::Approved,
        classifications: Vec::new(),
    }
}

fn design_gap_report() -> ReviewReport {
    ReviewReport {
        verdict: ReviewVerdict::NeedsFix,
        classifications: vec![ReviewClassification::DesignGap],
    }
}

fn defect_report() -> ReviewReport {
    ReviewReport {
        verdict: ReviewVerdict::NeedsFix,
        classifications: vec![ReviewClassification::InScopeDefect],
    }
}

#[tokio::test]
async fn default_open_session_runs_write_edit_and_patch_without_criterion() {
    let dir = TempDir::new("default-open");
    let registry = Arc::new(ToolRegistry::with_builtins());

    // Schemas must not expose or require `criterion`.
    for tool_name in ["write", "edit", "patch"] {
        let tool = registry
            .get(tool_name)
            .unwrap_or_else(|| panic!("builtin `{tool_name}` must be registered"));
        let params = tool.definition().function.parameters;
        assert!(
            params["properties"].get("criterion").is_none(),
            "`{tool_name}` schema must not include `criterion`"
        );
        let required = params["required"]
            .as_array()
            .expect("tool schema has required array");
        assert!(
            !required.iter().any(|field| field == "criterion"),
            "`{tool_name}` must not require `criterion`"
        );
    }

    let write_out = WriteTool
        .execute(
            tool_ctx(&registry, dir.path(), "ses-open"),
            json!({ "path": "note.txt", "content": "hello\n" }),
        )
        .await;
    assert!(write_out.error.is_none(), "write failed: {write_out:?}");

    let edit_out = EditTool
        .execute(
            tool_ctx(&registry, dir.path(), "ses-open"),
            json!({ "path": "note.txt", "oldString": "hello", "newString": "world" }),
        )
        .await;
    assert!(edit_out.error.is_none(), "edit failed: {edit_out:?}");

    let patch_text = "\
*** Begin Patch
*** Update File: note.txt
@@
-world
+patched
*** End Patch";
    let patch_out = PatchTool
        .execute(
            tool_ctx(&registry, dir.path(), "ses-open"),
            json!({ "patchText": patch_text }),
        )
        .await;
    assert!(patch_out.error.is_none(), "patch failed: {patch_out:?}");

    let final_text = fs::read_to_string(dir.path().join("note.txt")).expect("read patched file");
    assert_eq!(final_text, "patched\n");
}

#[tokio::test]
async fn blocked_parent_denies_write_edit_and_patch_on_both_parent_and_child() {
    let dir = TempDir::new("parent-child-block");
    let registry = Arc::new(ToolRegistry::with_builtins());
    let parent = "ses-parent";
    let child = "ses-child";
    registry.jobs.record_session_parent(child, Some(parent));

    let seed = WriteTool
        .execute(
            tool_ctx(&registry, dir.path(), parent),
            json!({ "path": "target.txt", "content": "original\n" }),
        )
        .await;
    assert!(seed.error.is_none(), "seed write failed: {seed:?}");

    for (review_id, report, expected_reason) in [
        ("rev-gap", design_gap_report(), WriteBlockReason::DesignGap),
        (
            "rev-approved",
            approved_report(),
            WriteBlockReason::ReviewApproved,
        ),
    ] {
        registry.record_review_started(parent, review_id);
        registry.apply_review_outcome(parent, review_id, Some(&report));
        assert_eq!(
            registry.scope_status_for(parent),
            ScopeStatus::Blocked(expected_reason)
        );

        for session in [parent, child] {
            let write_out = WriteTool
                .execute(
                    tool_ctx(&registry, dir.path(), session),
                    json!({ "path": "blocked.txt", "content": "nope\n" }),
                )
                .await;
            assert!(
                write_out
                    .error
                    .as_deref()
                    .is_some_and(|msg| msg.contains("Write denied by ScopeGate")),
                "expected write denial for `{session}` under {expected_reason:?}, got {write_out:?}"
            );

            let edit_out = EditTool
                .execute(
                    tool_ctx(&registry, dir.path(), session),
                    json!({ "path": "target.txt", "oldString": "original", "newString": "mutated" }),
                )
                .await;
            assert!(
                edit_out
                    .error
                    .as_deref()
                    .is_some_and(|msg| msg.contains("Write denied by ScopeGate")),
                "expected edit denial for `{session}` under {expected_reason:?}, got {edit_out:?}"
            );

            let patch_text = "\
*** Begin Patch
*** Update File: target.txt
@@
-original
+mutated
*** End Patch";
            let patch_out = PatchTool
                .execute(
                    tool_ctx(&registry, dir.path(), session),
                    json!({ "patchText": patch_text }),
                )
                .await;
            assert!(
                patch_out
                    .error
                    .as_deref()
                    .is_some_and(|msg| msg.contains("Write denied by ScopeGate")),
                "expected patch denial for `{session}` under {expected_reason:?}, got {patch_out:?}"
            );
        }

        assert!(
            !dir.path().join("blocked.txt").exists(),
            "denied write must not create file"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("target.txt")).expect("read target.txt"),
            "original\n",
            "denied edit/patch must leave file untouched"
        );

        registry.reset_scope_gate(parent);
    }
}

#[tokio::test]
async fn child_fix_advances_parent_write_generation_for_rereview_convergence() {
    let dir = TempDir::new("child-fix-convergence");
    let registry = Arc::new(ToolRegistry::with_builtins());
    let parent = "ses-parent";
    let child = "ses-worker";
    registry.jobs.record_session_parent(child, Some(parent));

    let seed = WriteTool
        .execute(
            tool_ctx(&registry, dir.path(), parent),
            json!({ "path": "lib.rs", "content": "fn a() {}\n" }),
        )
        .await;
    assert!(seed.error.is_none(), "seed write failed: {seed:?}");

    // First review reports an in-scope defect; writes remain open.
    registry.record_review_started(parent, "rev-1");
    registry.apply_review_outcome(parent, "rev-1", Some(&defect_report()));
    assert_eq!(registry.scope_status_for(parent), ScopeStatus::Open);

    // A failed edit must NOT advance write_generation.
    let failed_edit = EditTool
        .execute(
            tool_ctx(&registry, dir.path(), child),
            json!({ "path": "lib.rs", "oldString": "does-not-exist", "newString": "nope" }),
        )
        .await;
    assert!(failed_edit.error.is_some(), "expected missing-match error");

    registry.record_review_started(parent, "rev-stale");
    registry.apply_review_outcome(parent, "rev-stale", Some(&approved_report()));
    assert_eq!(
        registry.scope_status_for(parent),
        ScopeStatus::Open,
        "failed edit must not advance write_generation to let another reviewer clear rev-1"
    );

    // Child successfully edits the file, advancing parent's write_generation.
    let good_edit = EditTool
        .execute(
            tool_ctx(&registry, dir.path(), child),
            json!({ "path": "lib.rs", "oldString": "fn a() {}", "newString": "fn a() -> u8 { 1 }" }),
        )
        .await;
    assert!(
        good_edit.error.is_none(),
        "child edit failed: {good_edit:?}"
    );

    // Post-edit re-review approval converges and locks both parent and child.
    registry.record_review_started(parent, "rev-2");
    registry.apply_review_outcome(parent, "rev-2", Some(&approved_report()));
    assert_eq!(
        registry.scope_status_for(parent),
        ScopeStatus::Blocked(WriteBlockReason::ReviewApproved)
    );
    let post_lock_edit = EditTool
        .execute(
            tool_ctx(&registry, dir.path(), child),
            json!({ "path": "lib.rs", "oldString": "1", "newString": "2" }),
        )
        .await;
    assert!(
        post_lock_edit
            .error
            .as_deref()
            .is_some_and(|msg| msg.contains("Write denied by ScopeGate")),
        "child must be blocked after parent's post-edit approval: {post_lock_edit:?}"
    );
}

#[tokio::test]
async fn reset_and_forget_unlock_and_clean_scope_gate_state() {
    let dir = TempDir::new("reset-and-forget");
    let registry = Arc::new(ToolRegistry::with_builtins());
    let parent = "ses-parent";
    let child = "ses-child";
    registry.jobs.record_session_parent(child, Some(parent));

    registry.record_review_started(parent, "rev-1");
    registry.apply_review_outcome(parent, "rev-1", Some(&approved_report()));
    assert_eq!(
        registry.scope_status_for(parent),
        ScopeStatus::Blocked(WriteBlockReason::ReviewApproved)
    );

    // `reset_scope_gate` unlocks writes for parent and child.
    registry.reset_scope_gate(parent);
    assert_eq!(registry.scope_status_for(parent), ScopeStatus::Open);
    let after_reset = WriteTool
        .execute(
            tool_ctx(&registry, dir.path(), child),
            json!({ "path": "after-reset.txt", "content": "ok\n" }),
        )
        .await;
    assert!(
        after_reset.error.is_none(),
        "child write should succeed after reset: {after_reset:?}"
    );

    // Lock again, then forget the gate completely.
    registry.record_review_started(parent, "rev-2");
    registry.apply_review_outcome(parent, "rev-2", Some(&design_gap_report()));
    assert_eq!(
        registry.scope_status_for(parent),
        ScopeStatus::Blocked(WriteBlockReason::DesignGap)
    );

    registry.forget_scope_gate(parent);
    assert_eq!(registry.scope_status_for(parent), ScopeStatus::Open);
    let after_forget = WriteTool
        .execute(
            tool_ctx(&registry, dir.path(), parent),
            json!({ "path": "after-forget.txt", "content": "clean\n" }),
        )
        .await;
    assert!(
        after_forget.error.is_none(),
        "parent write should succeed after forget_scope_gate: {after_forget:?}"
    );
}
