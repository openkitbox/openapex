//! Shell-evidence adjudication for `objective` todo items.
//!
//! An item that claims completion with `kind: "objective"` and a
//! `verified_by` command is only *unverified* until the transcript shows
//! that command settling with exit 0. This module is the pure half of that
//! check: it extracts shell evidence from a completed assistant row and
//! adjudicates one claim against it. No I/O, no database — the caller
//! (`todo_reminder`) supplies rows and reads the verdict.
//!
//! Fail-closed by construction: absent, undecodable, non-zero-exit, and
//! post-dated evidence all adjudicate to "not verified", which keeps the
//! item in the unverified bucket rather than letting a claim pass.

use serde_json::Value;

use ox_schema::message::{AssistantContent, Message, ToolState};

/// One settled `shell` execution observed in the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ShellEvidence<'a> {
    /// The command the model sent (`input.command`), borrowed.
    pub command: &'a str,
    /// Exit code from the completed metadata; `None` when the shell settled
    /// without one (background hand-back, signal kill without a code, …).
    pub exit: Option<i64>,
}

/// Whitespace-fold a command for comparison: collapse runs of whitespace to
/// one space and trim the ends (the same normalisation todo identity uses).
fn normalize_command(command: &str) -> String {
    command.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Iterate settled `shell` calls in one decoded assistant row's parts.
///
/// Only `ToolState::Completed` parts count — a running or errored call
/// never proves anything, matching the "evidence must be a settled
/// successful execution" rule. The command comes from `input.command` and
/// the exit code from `metadata.exit` (the one-shot shell result carries
/// `{"status":"completed","exit":<code>}`); a settled call without an
/// `exit` field yields `exit: None` and therefore fails adjudication
/// downstream instead of being silently skipped.
pub(crate) fn shell_evidence<'a>(
    assistant: &'a Message,
) -> impl Iterator<Item = ShellEvidence<'a>> + 'a {
    let Message::Assistant(assistant) = assistant else {
        return ShellEvidenceIter::Empty;
    };
    ShellEvidenceIter::Parts(assistant.content.iter())
}

enum ShellEvidenceIter<'a> {
    Empty,
    Parts(std::slice::Iter<'a, AssistantContent>),
}

impl<'a> Iterator for ShellEvidenceIter<'a> {
    type Item = ShellEvidence<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let Self::Parts(iter) = self else {
            return None;
        };
        loop {
            let part = iter.next()?;
            let AssistantContent::Tool { name, state, .. } = part else {
                continue;
            };
            if name != "shell" {
                continue;
            }
            let ToolState::Completed {
                input, metadata, ..
            } = &**state
            else {
                continue;
            };
            let Some(command) = input.get("command").and_then(Value::as_str) else {
                continue;
            };
            let exit = metadata
                .as_ref()
                .and_then(|m| m.get("exit"))
                .and_then(Value::as_i64);
            return Some(ShellEvidence { command, exit });
        }
    }
}

/// Whether `evidence` proves the `verified_by` claim: some settled run of
/// the claimed command, whitespace-normalised, exited 0.
///
/// Time ordering is the caller's job: it passes only evidence from rows at
/// or before the row that marked the item completed, so a run that happens
/// *after* the claim cannot retroactively verify it.
#[must_use]
pub(crate) fn is_verified<'a>(
    verified_by: &str,
    evidence: impl Iterator<Item = ShellEvidence<'a>>,
) -> bool {
    let needle = normalize_command(verified_by);
    if needle.is_empty() {
        return false;
    }
    evidence
        .into_iter()
        .any(|run| run.exit == Some(0) && normalize_command(run.command) == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// One assistant row carrying the given completed shell calls.
    fn row(calls: &[(&str, Option<i64>)]) -> Message {
        let mut content = Vec::new();
        for (index, (command, exit)) in calls.iter().enumerate() {
            let mut metadata = json!({ "status": "completed", "shellID": "sh_1" });
            if let Some(code) = exit {
                metadata["exit"] = json!(code);
            }
            content.push(json!({
                "type": "tool",
                "id": format!("call_{index}"),
                "name": "shell",
                "state": {
                    "status": "completed",
                    "input": { "command": command },
                    "content": [{ "type": "text", "text": "ok" }],
                    "metadata": metadata,
                },
                "time": { "created": 0, "completed": 1 },
            }));
        }
        let value = json!({ "content": content, "time": { "created": 0 }, "agent": "test", "model": { "providerID": "test", "id": "test-model" } });
        Message::from_row_data("", "assistant", value).expect("assistant row decodes")
    }

    #[test]
    fn matching_zero_exit_verifies() {
        let message = row(&[("cargo test -p ox-engine", Some(0))]);
        assert!(
            is_verified("cargo test -p ox-engine", shell_evidence(&message)),
            "the claimed command ran and exited 0"
        );
    }

    #[test]
    fn whitespace_differences_still_verify() {
        let message = row(&[("cargo   test\t-p  ox-engine", Some(0))]);
        assert!(
            is_verified(" cargo test -p ox-engine ", shell_evidence(&message)),
            "normalisation collapses spacing on both sides"
        );
    }

    #[test]
    fn nonzero_exit_does_not_verify() {
        let message = row(&[("cargo test -p ox-engine", Some(101))]);
        assert!(
            !is_verified("cargo test -p ox-engine", shell_evidence(&message)),
            "a failing run proves the opposite of the claim"
        );
    }

    #[test]
    fn missing_exit_does_not_verify() {
        let message = row(&[("cargo test -p ox-engine", None)]);
        assert!(
            !is_verified("cargo test -p ox-engine", shell_evidence(&message)),
            "settled without an exit code is not a successful run"
        );
    }

    #[test]
    fn different_command_does_not_verify() {
        let message = row(&[("cargo build", Some(0))]);
        assert!(
            !is_verified("cargo test -p ox-engine", shell_evidence(&message)),
            "some other successful command is not this item's evidence"
        );
    }

    #[test]
    fn no_evidence_does_not_verify() {
        let message = row(&[]);
        assert!(
            !is_verified("cargo test -p ox-engine", shell_evidence(&message)),
            "the model's word alone is not evidence"
        );
    }

    #[test]
    fn empty_claim_never_verifies() {
        let message = row(&[("", Some(0))]);
        assert!(
            !is_verified("", shell_evidence(&message)),
            "an empty verified_by claims nothing and proves nothing"
        );
    }

    #[test]
    fn non_shell_and_unsettled_parts_are_ignored() {
        let value = json!({
            "time": { "created": 0 }, "agent": "test",
            "model": { "providerID": "test", "id": "test-model" },
                "content": [
                {
                    "type": "tool", "id": "c1", "name": "read",
                    "state": {
                        "status": "completed",
                        "input": { "command": "cargo test" },
                        "content": [{ "type": "text", "text": "x" }],
                        "metadata": { "exit": 0 },
                    },
                    "time": { "created": 0, "completed": 1 },
                },
                {
                    "type": "tool", "id": "c2", "name": "shell",
                    "state": {
                        "status": "running",
                        "input": { "command": "cargo test" },
                        "metadata": {},
                    },
                    "time": { "created": 2 },
                },
            ]
        });
        let message =
            Message::from_row_data("", "assistant", value).expect("assistant row decodes");
        assert!(
            !is_verified("cargo test", shell_evidence(&message)),
            "only settled shell calls count as evidence"
        );
    }

    #[test]
    fn one_matching_run_among_many_verifies() {
        let message = row(&[
            ("cargo build", Some(0)),
            ("cargo test -p ox-tools", Some(1)),
            ("cargo test -p ox-engine", Some(0)),
        ]);
        assert!(
            is_verified("cargo test -p ox-engine", shell_evidence(&message)),
            "the successful run of the claimed command is the evidence"
        );
    }
}
