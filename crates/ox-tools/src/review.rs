//! Structured review results. Review text is evidence, never write authority.

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ReviewVerdict {
    Approved,
    NeedsFix,
    Blocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ReviewClassification {
    InScopeDefect,
    DesignGap,
    OutOfScope,
    Unverified,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewReport {
    pub verdict: ReviewVerdict,
    pub classifications: Vec<ReviewClassification>,
}

impl ReviewReport {
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let verdict = text.lines().map(str::trim).find_map(parse_verdict)?;
        let classifications = text.lines().filter_map(parse_classification).fold(
            Vec::new(),
            |mut found, classification| {
                if !found.contains(&classification) {
                    found.push(classification);
                }
                found
            },
        );
        Some(Self {
            verdict,
            classifications,
        })
    }

    #[must_use]
    pub fn blocks_implementation(&self) -> bool {
        matches!(
            self.verdict,
            ReviewVerdict::NeedsFix | ReviewVerdict::Blocked
        ) && self
            .classifications
            .iter()
            .any(|classification| *classification == ReviewClassification::InScopeDefect)
    }
}

fn parse_verdict(line: &str) -> Option<ReviewVerdict> {
    let normalized = line
        .strip_prefix("REVIEW_VERDICT:")
        .map(str::trim)
        .unwrap_or(line);
    match normalized {
        "APPROVED" => Some(ReviewVerdict::Approved),
        "NEEDS_FIX" => Some(ReviewVerdict::NeedsFix),
        "BLOCKED: criteria unavailable" => Some(ReviewVerdict::Blocked),
        _ => None,
    }
}

fn parse_classification(line: &str) -> Option<ReviewClassification> {
    let normalized = line.strip_prefix('-').map(str::trim).unwrap_or(line);
    match normalized {
        "IN_SCOPE_DEFECT" | "`IN_SCOPE_DEFECT`" => Some(ReviewClassification::InScopeDefect),
        "DESIGN_GAP" | "`DESIGN_GAP`" => Some(ReviewClassification::DesignGap),
        "OUT_OF_SCOPE" | "`OUT_OF_SCOPE`" => Some(ReviewClassification::OutOfScope),
        "UNVERIFIED" | "`UNVERIFIED`" => Some(ReviewClassification::Unverified),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_verdict_and_findings_without_authorizing_writes() {
        let report = ReviewReport::parse(
            "REVIEW_VERDICT: NEEDS_FIX\nIN_SCOPE_DEFECT\nOUT_OF_SCOPE\nUNVERIFIED",
        )
        .expect("structured verdict");
        assert_eq!(report.verdict, ReviewVerdict::NeedsFix);
        assert_eq!(report.classifications.len(), 3);
        assert!(report.blocks_implementation());
    }

    #[test]
    fn non_blocking_findings_do_not_become_implementation_authority() {
        for text in [
            "APPROVED\nOUT_OF_SCOPE",
            "NEEDS_FIX\nDESIGN_GAP",
            "NEEDS_FIX\nUNVERIFIED",
        ] {
            let report = ReviewReport::parse(text).expect("structured verdict");
            assert!(!report.blocks_implementation());
        }
    }

    #[test]
    fn missing_verdict_is_unstructured() {
        assert!(ReviewReport::parse("IN_SCOPE_DEFECT").is_none());
    }
}
