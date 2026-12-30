use std::collections::BTreeSet;
use std::time::Duration;

use ox_schema::inbox::SyntheticPayload;
use ox_tools::form::{self, Answer, Field, FormValue, Option_};
use ox_tools::review::{ReviewClassification, ReviewReport, ReviewVerdict};
use ox_tools::scope::ScopeStatus;
use tokio_util::sync::CancellationToken;

use crate::runner::drain::DrainCtx;

const WAIT: Duration = Duration::from_secs(300);
const REJECT: &str = "Reject";
const ENTER_CRITERION: &str = "Enter an explicit acceptance criterion";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReviewGateOutcome {
    NotApplicable,
    Approved,
    Closed,
    Interrupted,
}

pub(crate) async fn consume(
    ctx: &DrainCtx,
    payload: &SyntheticPayload,
    token: &CancellationToken,
) -> ReviewGateOutcome {
    let Some(report) = ReviewReport::parse(&payload.text) else {
        return ReviewGateOutcome::NotApplicable;
    };
    let gate = ctx.tools.scope_gate_for(&ctx.session_id);
    if report.verdict == ReviewVerdict::Approved
        || report.classifications.iter().any(|classification| {
            matches!(
                classification,
                ReviewClassification::InScopeDefect
                    | ReviewClassification::OutOfScope
                    | ReviewClassification::Unverified
            )
        })
    {
        gate.set_status(ScopeStatus::Blocked);
        return ReviewGateOutcome::Closed;
    }
    if !is_design_gap_confirmation(&report) {
        return ReviewGateOutcome::NotApplicable;
    }

    gate.set_status(ScopeStatus::DesignGap);
    let pending = form::shared().create(
        &ctx.session_id,
        &ctx.directory.to_string_lossy(),
        "Review requires confirmation",
        vec![Field::String {
            key: "criterion".to_owned(),
            title: Some("Acceptance criterion".to_owned()),
            description: Some(
                "Approve only by entering the exact acceptance criterion. Any other answer closes this task."
                    .to_owned(),
            ),
            required: Some(true),
            options: Some(vec![
                Option_ {
                    value: REJECT.to_owned(),
                    label: REJECT.to_owned(),
                    description: Some("Close the current task without implementation.".to_owned()),
                },
                Option_ {
                    value: ENTER_CRITERION.to_owned(),
                    label: ENTER_CRITERION.to_owned(),
                    description: Some("Use the custom answer field to enter the criterion.".to_owned()),
                },
            ]),
            custom: Some(true),
        }],
    );
    let form_id = pending.info().id.clone();
    let outcome = tokio::select! {
        outcome = pending.wait(WAIT) => outcome,
        () = token.cancelled() => {
            let _ = form::shared().cancel(
                &ctx.session_id,
                &form_id,
                Some("interrupted".to_owned()),
            );
            gate.set_status(ScopeStatus::Blocked);
            return ReviewGateOutcome::Interrupted;
        }
    };

    let Some(outcome) = outcome else {
        let _ = form::shared().cancel(
            &ctx.session_id,
            &form_id,
            Some("confirmation timed out".to_owned()),
        );
        gate.set_status(ScopeStatus::Blocked);
        return ReviewGateOutcome::Closed;
    };
    let form::Outcome::Answered(answer) = outcome else {
        gate.set_status(ScopeStatus::Blocked);
        return ReviewGateOutcome::Closed;
    };
    let Some(criterion) = approved_criterion(&answer) else {
        gate.set_status(ScopeStatus::Blocked);
        return ReviewGateOutcome::Closed;
    };

    gate.set_status(ScopeStatus::Approved {
        criteria: BTreeSet::from([criterion]),
    });
    ReviewGateOutcome::Approved
}

fn approved_criterion(answer: &Answer) -> Option<String> {
    let criterion = answer.get("criterion").map(FormValue::display)?;
    let criterion = criterion.trim();
    if criterion.is_empty() || criterion == REJECT || criterion == ENTER_CRITERION {
        return None;
    }
    Some(criterion.to_owned())
}

fn is_design_gap_confirmation(report: &ReviewReport) -> bool {
    matches!(
        report.verdict,
        ReviewVerdict::NeedsFix | ReviewVerdict::Blocked
    ) && report
        .classifications
        .contains(&ReviewClassification::DesignGap)
        && !report.classifications.iter().any(|classification| {
            matches!(
                classification,
                ReviewClassification::OutOfScope
                    | ReviewClassification::Unverified
                    | ReviewClassification::InScopeDefect
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_design_gap_enters_confirmation() {
        let report = ReviewReport::parse("NEEDS_FIX\nDESIGN_GAP").expect("report");
        assert!(is_design_gap_confirmation(&report));
    }

    #[test]
    fn out_of_scope_and_unverified_never_enter_confirmation() {
        for text in [
            "NEEDS_FIX\nDESIGN_GAP\nOUT_OF_SCOPE",
            "NEEDS_FIX\nDESIGN_GAP\nUNVERIFIED",
            "NEEDS_FIX\nIN_SCOPE_DEFECT",
        ] {
            let report = ReviewReport::parse(text).expect("report");
            assert!(!is_design_gap_confirmation(&report));
        }
    }

    #[test]
    fn approval_requires_a_custom_criterion() {
        let mut answer = Answer::new();
        answer.insert(
            "criterion".to_owned(),
            FormValue::String(ENTER_CRITERION.to_owned()),
        );
        assert_eq!(approved_criterion(&answer), None);
        answer.insert(
            "criterion".to_owned(),
            FormValue::String("criterion-1".to_owned()),
        );
        assert_eq!(approved_criterion(&answer), Some("criterion-1".to_owned()));
    }
}
