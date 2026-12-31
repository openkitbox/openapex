use ox_schema::support::Record;
use serde_json::{Value, json};

use super::{ReviewClassification, ReviewReport, ReviewVerdict};

#[test]
fn parse_requires_verdict_on_first_non_empty_line_with_exact_prefix() {
    let report = ReviewReport::parse("\n  \t\n  REVIEW_VERDICT: APPROVED  \n")
        .expect("leading blank lines should be skipped");
    assert_eq!(report.verdict, ReviewVerdict::Approved);
    assert!(report.classifications.is_empty());
    assert!(!report.blocks_implementation());

    let backticked = ReviewReport::parse("`REVIEW_VERDICT: NEEDS_FIX`\n- IN_SCOPE_DEFECT: bug")
        .expect("matching outer backticks should be accepted");
    assert_eq!(backticked.verdict, ReviewVerdict::NeedsFix);
    assert_eq!(
        backticked.classifications,
        vec![ReviewClassification::InScopeDefect]
    );
    assert!(backticked.blocks_implementation());

    let blocked = ReviewReport::parse("REVIEW_VERDICT: BLOCKED: criteria unavailable\n")
        .expect("BLOCKED verdict should parse");
    assert_eq!(blocked.verdict, ReviewVerdict::Blocked);
    assert!(!blocked.blocks_implementation());

    for rejected in [
        "APPROVED",
        "NEEDS_FIX",
        "BLOCKED: criteria unavailable",
        "Summary: all good\nREVIEW_VERDICT: APPROVED",
        "- REVIEW_VERDICT: APPROVED",
        "`REVIEW_VERDICT: APPROVED",
        "REVIEW_VERDICT: APPROVED`",
        "REVIEW_VERDICT: UNKNOWN",
        "REVIEW_VERDICT: BLOCKED",
        "",
        "   \n\t\n",
    ] {
        assert!(
            ReviewReport::parse(rejected).is_none(),
            "unexpectedly parsed invalid verdict input: {rejected:?}"
        );
    }
}

#[test]
fn parse_extracts_realistic_findings_and_ignores_prose_mentions() {
    let raw = "\n\
REVIEW_VERDICT: NEEDS_FIX\n\
\n\
No IN_SCOPE_DEFECT found in the header, and treat OUT_OF_SCOPE as non-blocking.\n\
- No DESIGN_GAP here either.\n\
1. IN_SCOPE_DEFECT: crates/a.rs:10 — missing check\n\
- `DESIGN_GAP`: unspecified timeout policy\n\
**OUT_OF_SCOPE**: consider refactor later\n\
- [UNVERIFIED] clippy not run\n\
2) **IN_SCOPE_DEFECT:** duplicate should dedup\n\
* `OUT_OF_SCOPE` (duplicate should dedup)\n\
IN_SCOPE_DEFECT_EXTRA: must not match\n\
- DESIGN_GAP2: must not match\n\
UNVERIFIED\n\
";
    let report = ReviewReport::parse(raw).expect("valid review report");
    assert_eq!(report.verdict, ReviewVerdict::NeedsFix);
    assert_eq!(
        report.classifications,
        vec![
            ReviewClassification::InScopeDefect,
            ReviewClassification::DesignGap,
            ReviewClassification::OutOfScope,
            ReviewClassification::Unverified,
        ]
    );
    assert!(report.blocks_implementation());
}

#[test]
fn parse_handles_bare_and_wrapped_classification_lines() {
    let raw = "REVIEW_VERDICT: NEEDS_FIX\n\
IN_SCOPE_DEFECT\n\
* **DESIGN_GAP**: missing transition\n\
1. `UNVERIFIED` — no tests run\n\
[OUT_OF_SCOPE]-extra style note\n";
    let report = ReviewReport::parse(raw).expect("valid report");
    assert_eq!(
        report.classifications,
        vec![
            ReviewClassification::InScopeDefect,
            ReviewClassification::DesignGap,
            ReviewClassification::Unverified,
            ReviewClassification::OutOfScope,
        ]
    );
}

#[test]
fn blocks_implementation_requires_non_approved_verdict_and_in_scope_defect() {
    let approved_with_defect = ReviewReport {
        verdict: ReviewVerdict::Approved,
        classifications: vec![ReviewClassification::InScopeDefect],
    };
    assert!(
        !approved_with_defect.blocks_implementation(),
        "Approved verdict never blocks implementation"
    );

    let needs_fix_design_gap = ReviewReport {
        verdict: ReviewVerdict::NeedsFix,
        classifications: vec![ReviewClassification::DesignGap],
    };
    assert!(!needs_fix_design_gap.blocks_implementation());

    let needs_fix_out_of_scope = ReviewReport {
        verdict: ReviewVerdict::NeedsFix,
        classifications: vec![
            ReviewClassification::OutOfScope,
            ReviewClassification::Unverified,
        ],
    };
    assert!(!needs_fix_out_of_scope.blocks_implementation());

    let blocked_with_defect = ReviewReport {
        verdict: ReviewVerdict::Blocked,
        classifications: vec![ReviewClassification::InScopeDefect],
    };
    assert!(blocked_with_defect.blocks_implementation());
}

#[test]
fn metadata_roundtrip_and_fail_closed_decoding() {
    let report = ReviewReport {
        verdict: ReviewVerdict::NeedsFix,
        classifications: vec![
            ReviewClassification::InScopeDefect,
            ReviewClassification::DesignGap,
        ],
    };
    let mut entries: Vec<(&'static str, Value)> = Vec::new();
    report.write_metadata(&mut entries);
    assert_eq!(
        entries,
        vec![
            ("reviewVerdict", json!("NEEDS_FIX")),
            (
                "reviewClassifications",
                json!(["IN_SCOPE_DEFECT", "DESIGN_GAP"])
            ),
            ("blocksImplementation", json!(true)),
        ]
    );
    let record: Record = entries
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect();
    assert_eq!(ReviewReport::from_metadata(&record), Some(report));

    // Duplicates in metadata are deduplicated preserving order.
    let mut dedup_record = Record::new();
    dedup_record.insert("reviewVerdict".to_owned(), json!("APPROVED"));
    dedup_record.insert(
        "reviewClassifications".to_owned(),
        json!(["OUT_OF_SCOPE", "UNVERIFIED", "OUT_OF_SCOPE"]),
    );
    assert_eq!(
        ReviewReport::from_metadata(&dedup_record),
        Some(ReviewReport {
            verdict: ReviewVerdict::Approved,
            classifications: vec![
                ReviewClassification::OutOfScope,
                ReviewClassification::Unverified,
            ],
        })
    );

    // Missing reviewClassifications defaults to empty.
    let mut verdict_only = Record::new();
    verdict_only.insert("reviewVerdict".to_owned(), json!("APPROVED"));
    assert_eq!(
        ReviewReport::from_metadata(&verdict_only),
        Some(ReviewReport {
            verdict: ReviewVerdict::Approved,
            classifications: Vec::new(),
        })
    );

    // Missing or invalid reviewVerdict fails closed.
    assert!(ReviewReport::from_metadata(&Record::new()).is_none());
    let mut bad_verdict = Record::new();
    bad_verdict.insert("reviewVerdict".to_owned(), json!("BOGUS"));
    assert!(ReviewReport::from_metadata(&bad_verdict).is_none());

    // Invalid reviewClassifications type or element fails closed.
    let mut bad_classifications_type = Record::new();
    bad_classifications_type.insert("reviewVerdict".to_owned(), json!("APPROVED"));
    bad_classifications_type.insert("reviewClassifications".to_owned(), json!("IN_SCOPE_DEFECT"));
    assert!(ReviewReport::from_metadata(&bad_classifications_type).is_none());

    let mut bad_classifications_elem = Record::new();
    bad_classifications_elem.insert("reviewVerdict".to_owned(), json!("NEEDS_FIX"));
    bad_classifications_elem.insert(
        "reviewClassifications".to_owned(),
        json!(["IN_SCOPE_DEFECT", "NOT_A_TAG"]),
    );
    assert!(ReviewReport::from_metadata(&bad_classifications_elem).is_none());
}
