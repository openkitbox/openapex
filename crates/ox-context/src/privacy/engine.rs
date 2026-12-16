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
