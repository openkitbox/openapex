//! Orchestration only: detect → resolve action → allocate → rewrite.

use std::borrow::Cow;

use super::PrivacyError;
use super::allocate::Allocator;
use super::detect;
use super::types::{Decision, Finding, FindingKind, Inspection, Policy, Redactions, Segment};

/// Owns the allocator so placeholders stay stable within one engine instance.
pub struct Engine {
    policy: Policy,
    allocator: Allocator,
}

impl Engine {
    pub fn new(policy: Policy, key: [u8; 32]) -> Result<Self, PrivacyError> {
        policy.validate()?;
        Ok(Self {
            allocator: Allocator::new(key, policy.style),
            policy,
        })
    }

    /// Inspect and rewrite segments. Segments are joined with `\n`; protocol
    /// parsing belongs to the caller (e.g. `ox-llm` adapters).
    pub fn inspect(&mut self, segments: Vec<Segment>) -> Result<Inspection, PrivacyError> {
        if !self.policy.enabled {
            return Ok(Inspection {
                decision: Decision::Allow,
                body: join_segments(&segments),
                findings: Vec::new(),
                redactions: Redactions::new(),
            });
        }

        let mut decision = Decision::Allow;
        let mut all_findings = Vec::new();
        let mut redactions = Redactions::new();
        let mut pieces: Vec<Cow<'_, str>> = Vec::with_capacity(segments.len() * 2 + 1);

        for (index, segment) in segments.iter().enumerate() {
            if index > 0 {
                pieces.push(Cow::Borrowed("\n"));
            }
            let findings = merge_overlaps(detect::detect(&self.policy, segment));
            let mut cursor = 0usize;
            let mut rewritten = String::with_capacity(segment.value.len());
            for finding in &findings {
                if finding.end > segment.value.len() {
                    continue;
                }
                let value = &segment.value[finding.start..finding.end];
                let action = self.policy.action_for(&finding.kind);
                match action {
                    Decision::Block => decision = Decision::Block,
                    Decision::Warn | Decision::Redact
                        if !self.policy.is_allowed(value, &finding.kind) =>
                    {
                        // `Warn` never sends plaintext: it reports the finding
                        // and still masks, unlike magpie's warn-and-send.
                        if decision == Decision::Allow {
                            decision = action;
                        }
                        let redaction = self.allocator.redact(value, &finding.kind);
                        rewritten.push_str(&segment.value[cursor..finding.start]);
                        rewritten.push_str(&redaction.placeholder);
                        redactions.insert(redaction);
                        cursor = finding.end;
                    }
                    Decision::Warn | Decision::Redact | Decision::Allow => {}
                }
                all_findings.push(finding.clone());
            }
            rewritten.push_str(&segment.value[cursor..]);
            pieces.push(Cow::Owned(rewritten));
        }

        if decision == Decision::Block {
            // No plaintext leaves the engine on a blocked request.
            return Ok(Inspection {
                decision,
                body: String::new(),
                findings: all_findings,
                redactions: Redactions::new(),
            });
        }

        let mut body = String::with_capacity(pieces.iter().map(|p| p.len()).sum());
        for piece in pieces {
            body.push_str(&piece);
        }
        Ok(Inspection {
            decision,
            body,
            findings: all_findings,
            redactions,
        })
    }
}

/// Union overlapping findings into disjoint spans so a partially overlapping
/// pair cannot leave the tail of a secret unredacted. A merged span containing
/// `COMMON_SECRET` keeps that kind, so allowlisting can never skip it.
fn merge_overlaps(mut findings: Vec<Finding>) -> Vec<Finding> {
    findings.sort_by_key(|f| (f.start, std::cmp::Reverse(f.end)));
    let mut out: Vec<Finding> = Vec::with_capacity(findings.len());
    for finding in findings {
        match out.last_mut() {
            Some(last) if finding.start < last.end => {
                if finding.end > last.end {
                    last.end = finding.end;
                }
                if finding.kind == FindingKind::CommonSecret
                    && last.kind != FindingKind::CommonSecret
                {
                    last.kind = FindingKind::CommonSecret;
                }
            }
            _ => out.push(finding),
        }
    }
    out
}

fn join_segments(segments: &[Segment]) -> String {
    let capacity =
        segments.iter().map(|s| s.value.len()).sum::<usize>() + segments.len().saturating_sub(1);
    let mut body = String::with_capacity(capacity);
    for (index, segment) in segments.iter().enumerate() {
        if index > 0 {
            body.push('\n');
        }
        body.push_str(&segment.value);
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::privacy::types::{CustomRule, FindingKind, PlaceholderStyle};

    fn segment(value: &str) -> Segment {
        Segment {
            value: value.to_owned(),
        }
    }

    #[test]
    fn redacts_and_restores() {
        let mut engine = Engine::new(Policy::default(), [1u8; 32]).unwrap();
        let result = engine
            .inspect(vec![segment(
                "email alice@example.com and sk-abcdefghijklmnopqrst",
            )])
            .unwrap();
        assert_eq!(result.decision, Decision::Redact);
        assert!(!result.body.contains("alice@example.com"));
        assert!(!result.body.contains("sk-abcdefghijklmnopqrst"));
        let restored = result.redactions.restore(&result.body);
        assert!(restored.contains("alice@example.com"));
        assert!(restored.contains("sk-abcdefghijklmnopqrst"));
    }

    #[test]
    fn overlapping_findings_do_not_panic_and_redact_once() {
        let mut engine = Engine::new(Policy::default(), [9u8; 32]).unwrap();
        let result = engine
            .inspect(vec![segment("token=sk-abcdefghijklmnopqrst")])
            .unwrap();
        assert!(!result.body.contains("sk-abcdefghijklmnopqrst"));
        assert_eq!(result.body.matches("REDACTED").count(), 0);
    }

    #[test]
    fn partially_overlapping_findings_merge_and_hide_the_tail() {
        let policy = Policy {
            rules: vec![
                CustomRule::Regex {
                    kind: "AAA".to_owned(),
                    regex: r"ABC\d{4}".to_owned(),
                },
                CustomRule::Regex {
                    kind: "BBB".to_owned(),
                    regex: r"\d{4}DEF".to_owned(),
                },
            ],
            ..Default::default()
        };
        let mut engine = Engine::new(policy, [11u8; 32]).unwrap();
        let result = engine.inspect(vec![segment("ABC1234DEF")]).unwrap();
        assert!(!result.body.contains("ABC"));
        assert!(!result.body.contains("DEF"));
        assert!(!result.body.contains("1234"));
    }

    #[test]
    fn allow_entry_skips_personal_but_never_secret() {
        let policy = Policy {
            allow: vec!["example.com".to_owned()],
            ..Default::default()
        };
        let mut engine = Engine::new(policy, [2u8; 32]).unwrap();
        let result = engine
            .inspect(vec![segment(
                "alice@example.com key=sk-abcdefghijklmnopqrst",
            )])
            .unwrap();
        assert!(result.body.contains("alice@example.com"));
        assert!(!result.body.contains("sk-abcdefghijklmnopqrst"));
    }

    #[test]
    fn secret_detection_cannot_be_disabled_by_kinds_typo() {
        let mut policy = Policy::default();
        policy.kinds.clear();
        let mut engine = Engine::new(policy, [8u8; 32]).unwrap();
        let result = engine
            .inspect(vec![segment("sk-abcdefghijklmnopqrst")])
            .unwrap();
        assert!(!result.body.contains("sk-abcdefghijklmnopqrst"));
    }

    #[test]
    fn custom_regex_can_be_validated_and_applied() {
        let policy = Policy {
            rules: vec![CustomRule::Regex {
                kind: "TICKET".to_owned(),
                regex: r"TKT-\d{6}".to_owned(),
            }],
            ..Default::default()
        };
        let mut engine = Engine::new(policy, [3u8; 32]).unwrap();
        let result = engine.inspect(vec![segment("ticket TKT-123456")]).unwrap();
        assert!(!result.body.contains("TKT-123456"));
        assert!(
            result
                .findings
                .iter()
                .any(|f| f.kind == FindingKind::Custom("TICKET".to_owned()))
        );
    }

    #[test]
    fn rejects_regex_matching_empty_string() {
        let policy = Policy {
            rules: vec![CustomRule::Regex {
                kind: "BAD".to_owned(),
                regex: "a*".to_owned(),
            }],
            ..Default::default()
        };
        assert!(Engine::new(policy, [4u8; 32]).is_err());
    }

    #[test]
    fn disabled_policy_passes_through() {
        let policy = Policy {
            enabled: false,
            ..Default::default()
        };
        let mut engine = Engine::new(policy, [5u8; 32]).unwrap();
        let result = engine
            .inspect(vec![segment("sk-abcdefghijklmnopqrst")])
            .unwrap();
        assert_eq!(result.decision, Decision::Allow);
        assert_eq!(result.body, "sk-abcdefghijklmnopqrst");
    }

    #[test]
    fn blocked_request_never_exposes_plaintext() {
        let mut policy = Policy::default();
        policy.actions.insert(FindingKind::Email, Decision::Block);
        let mut engine = Engine::new(policy, [10u8; 32]).unwrap();
        let result = engine.inspect(vec![segment("alice@example.com")]).unwrap();
        assert_eq!(result.decision, Decision::Block);
        assert!(result.body.is_empty());
        assert!(result.redactions.is_empty());
    }

    #[test]
    fn token_style_is_supported() {
        let policy = Policy {
            style: PlaceholderStyle::Token,
            ..Default::default()
        };
        let mut engine = Engine::new(policy, [6u8; 32]).unwrap();
        let result = engine.inspect(vec![segment("alice@example.com")]).unwrap();
        assert!(result.body.starts_with("<EMAIL_"));
    }
}

#[cfg(test)]
mod warn_tests {
    use super::*;
    use crate::privacy::types::{FindingKind, Policy};

    #[test]
    fn warn_reports_but_still_masks() {
        let mut policy = Policy::default();
        policy.actions.insert(FindingKind::Email, Decision::Warn);
        let mut engine = Engine::new(policy, [12u8; 32]).unwrap();
        let result = engine
            .inspect(vec![Segment {
                value: "alice@example.com".to_owned(),
            }])
            .unwrap();
        assert_eq!(result.decision, Decision::Warn);
        assert!(!result.body.contains("alice@example.com"));
        assert!(result.body.contains("redacted-"));
    }
}

#[cfg(test)]
mod credential_url_tests {
    use super::*;

    #[test]
    fn credential_url_is_a_secret_but_plain_url_is_not() {
        let mut engine = Engine::new(Policy::default(), [13u8; 32]).unwrap();
        let secret = engine
            .inspect(vec![Segment {
                value: "open https://example.com/cb?token=abcdefghijklmnop now".to_owned(),
            }])
            .unwrap();
        assert!(!secret.body.contains("token=abcdefghijklmnop"));
        assert!(secret.body.contains("<COMMON_SECRET_"));

        let mut engine = Engine::new(Policy::default(), [14u8; 32]).unwrap();
        let plain = engine
            .inspect(vec![Segment {
                value: "open https://example.com/docs now".to_owned(),
            }])
            .unwrap();
        assert_eq!(plain.body, "open https://example.com/docs now");
    }
}
