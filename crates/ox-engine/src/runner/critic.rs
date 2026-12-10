//! Independent completion review: assemble a brief from the session, dispatch
//! the read-only review child, and interpret its verdict. This module never
//! decides when a review is due and never touches the turn loop's state.

use std::path::Path;

use anyhow::Result;
use tokio_util::sync::CancellationToken;

use crate::prompt::COMPLETION_REVIEW_CRITERIA;
use crate::runner::drain::DrainCtx;
use ox_tools::agent;
use ox_tools::agent::REVIEW_AGENT;

/// The reviewer's verdict on one natural stop.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CriticOutcome {
    Done,
    NotDone(Vec<String>),
    Unavailable(String),
}

/// Ask the read-only review agent to verify a stop from the workspace itself.
/// Database and brief-assembly failures are errors; a missing reviewer or an
/// unusable verdict is a fail-closed `Unavailable`, never `Done`.
pub(crate) async fn review(
    ctx: &DrainCtx,
    cancel: &CancellationToken,
    rounds: u32,
) -> Result<CriticOutcome> {
    let Some((_, task)) = super::title::first_user_message(&ctx.db, &ctx.session_id).await? else {
        return Ok(CriticOutcome::Unavailable(
            "Session has no user message to review".to_owned(),
        ));
    };
    let latest = super::step::last_assistant_text(&ctx.db, &ctx.session_id).await?;
    let prompt = build_brief(&task, latest.as_deref(), &ctx.directory, rounds);

    let Some(handle) = ctx.tools.subagent_handle.as_deref() else {
        return Ok(CriticOutcome::Unavailable(
            "Subagent runner not attached; no child was started".to_owned(),
        ));
    };
    let Some(reviewer) = agent::get(REVIEW_AGENT) else {
        return Ok(CriticOutcome::Unavailable(format!(
            "Review agent {REVIEW_AGENT} is not registered"
        )));
    };
    Ok(
        match handle
            .run_child(
                &ctx.session_id,
                reviewer,
                "completion review",
                &prompt,
                cancel,
            )
            .await
        {
            Ok(text) => parse_verdict(&text),
            Err(reason) => CriticOutcome::Unavailable(reason),
        },
    )
}

/// The dispatch: the task and the agent's claim are inputs to verify, while
/// the criteria and verdict contract come from the review layer's own rules.
fn build_brief(task: &str, latest: Option<&str>, directory: &Path, rounds: u32) -> String {
    let directory = directory.display();
    let latest = latest.unwrap_or("(no assistant text)");
    format!(
        "You are the independent reviewer of an agent's natural stop. Do not trust the agent's self-report: treat its final text as a claim to verify, not as evidence.\n\
         Inspect the workspace yourself with your read-only tools and run the available checks in {directory}; report the commands you ran and the results you observed.\n\n\
         Task (the session's first user message):\n{task}\n\n\
         Agent's latest text (unverified claim):\n{latest}\n\n\
         Review criteria — judge and answer each one:\n{COMPLETION_REVIEW_CRITERIA}\n\
         Review round: {rounds}\n\n\
         Use the Review verdict contract: open with one line `APPROVED` or `NEEDS_FIX` plus the sha and absolute worktree path you derived yourself, then one evidence line per criterion. \
         For `NEEDS_FIX`, list every required fix as a numbered `N.` must-fix item; anything you could not verify is UNVERIFIED, never approved."
    )
}

/// Interpret only the first non-empty line as the verdict; numbered lines
/// after it are must-fix items. No evidence-shape check drops a finding:
/// precision outranks cost here.
#[must_use]
fn parse_verdict(text: &str) -> CriticOutcome {
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let Some(verdict) = lines.next() else {
        return CriticOutcome::Unavailable("Reviewer returned no verdict".to_owned());
    };
    // Contract verdicts open with an exact token followed by the anchor; a
    // look-alike prefix such as `APPROVED?` is not a verdict.
    let first = verdict.split_whitespace().next();
    if first == Some("APPROVED") {
        return CriticOutcome::Done;
    }
    if first != Some("NEEDS_FIX") {
        return CriticOutcome::Unavailable(format!("Unusable reviewer verdict: {verdict}"));
    }
    let findings: Vec<String> = lines.filter_map(numbered_item).map(str::to_owned).collect();
    CriticOutcome::NotDone(if findings.is_empty() {
        vec![verdict.to_owned()]
    } else {
        findings
    })
}

/// A trimmed line such as `1. Fix src/a.rs:12` is a must-fix item; the whole
/// line is kept so no quoted evidence is lost.
#[must_use]
fn numbered_item(line: &str) -> Option<&str> {
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0
        || line.as_bytes().get(digits) != Some(&b'.')
        || line[digits + 1..].trim().is_empty()
    {
        return None;
    }
    Some(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approved_is_done() {
        let text = "APPROVED 4f3c1 /tmp/work\nLet me inspect the workspace.\nPASS all criteria\n";
        assert_eq!(parse_verdict(text), CriticOutcome::Done);
    }

    #[test]
    fn malformed_verdict_prefix_is_not_approved() {
        let text = "APPROVED? 4f3c1 /tmp/work\nPASS all criteria\n";
        assert!(
            matches!(parse_verdict(text), CriticOutcome::Unavailable(_)),
            "a look-alike prefix must not be accepted as APPROVED"
        );
    }

    #[test]
    fn needs_fix_collects_numbered_items() {
        let text = "NEEDS_FIX 4f3c1 /tmp/work\nFAIL tests\n1. Fix src/a.rs:12\n2. Re-run cargo test\nOptional: nicer names\n";
        assert_eq!(
            parse_verdict(text),
            CriticOutcome::NotDone(vec![
                "1. Fix src/a.rs:12".to_owned(),
                "2. Re-run cargo test".to_owned(),
            ])
        );
    }

    #[test]
    fn needs_fix_without_items_falls_back_to_the_verdict_line() {
        let text = "NEEDS_FIX 4f3c1 /tmp/work\nFAIL no evidence supplied\n";
        assert_eq!(
            parse_verdict(text),
            CriticOutcome::NotDone(vec!["NEEDS_FIX 4f3c1 /tmp/work".to_owned()])
        );
    }

    #[test]
    fn unusable_verdict_never_becomes_done() {
        for text in ["Looks done to me\nAPPROVED", "garbage", ""] {
            assert!(
                matches!(parse_verdict(text), CriticOutcome::Unavailable(_)),
                "unusable first line {text:?} must not be accepted"
            );
        }
    }

    #[test]
    fn brief_carries_task_directory_criteria_and_review_contract() {
        let prompt = build_brief(
            "add rate limiting",
            Some("I added the limiter and tested it"),
            Path::new("/tmp/work"),
            1,
        );
        assert!(prompt.contains("add rate limiting"), "{prompt}");
        assert!(
            prompt.contains("I added the limiter and tested it"),
            "{prompt}"
        );
        assert!(prompt.contains("/tmp/work"), "{prompt}");
        for criterion in COMPLETION_REVIEW_CRITERIA.lines() {
            assert!(prompt.contains(criterion), "missing criterion: {criterion}");
        }
        assert!(
            prompt.contains("Do not trust the agent's self-report"),
            "{prompt}"
        );
        assert!(prompt.contains("read-only"), "{prompt}");
        assert!(prompt.contains("APPROVED"), "{prompt}");
        assert!(prompt.contains("NEEDS_FIX"), "{prompt}");
        assert!(prompt.contains("Review round: 1"), "{prompt}");
    }
}
