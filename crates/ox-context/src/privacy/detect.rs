//! Detection only. Produces coordinates and never returns plaintext text.

use std::sync::LazyLock;

use regex::Regex;

use super::types::{CustomRule, Finding, FindingKind, Policy, Segment};

/// The six secret patterns shared with `redact.rs`. Single source of truth so
/// persistent scrubbing and outbound masking cannot drift apart.
pub(crate) const SECRET_PATTERNS: [&str; 6] = [
    r"(?i:(?-u:\b)Bearer)[ \t]+[A-Za-z0-9._~+/-]{16,}=*",
    r"(?-u:\b)sk-[A-Za-z0-9_-]{20,}",
    r"(?-u:\b)AKIA[0-9A-Z]{16}(?-u:\b)",
    r"(?-u:\b)gh[pousr]_[A-Za-z0-9]{20,}",
    r"(?-u:\b)xox[baprs]-[A-Za-z0-9-]{10,}",
    // Stop at CJK punctuation and cap the value: `[^\s"']{8,}` would swallow
    // `，密钥` when a secret is glued to Chinese text. 512 bounds runaway.
    r#"(?i)(?-u:\b)(api[_-]?key|token|secret|password)(?-u:\b)(\s*[:=]\s*)(["']?)[^\s"'，。；：、！？（）【】《》「」]{8,512}"#,
];

static SECRET_REGEXES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    SECRET_PATTERNS
        .iter()
        .map(|p| Regex::new(p).expect("literal regex is known valid"))
        .collect()
});

fn personal_rules() -> &'static [(Regex, FindingKind)] {
    static RULES: LazyLock<Vec<(Regex, FindingKind)>> = LazyLock::new(|| {
        vec![
            (
                Regex::new(r"(?i)[A-Z0-9._%+\-]+@[A-Z0-9.\-]+\.[A-Z]{2,}(?-u:\b)")
                    .expect("literal regex is known valid"),
                FindingKind::Email,
            ),
            (
                Regex::new(r"(?:\+?\d{1,3}[ .-]?)?(?:\(\d{2,4}\)|\d{2,4})[ .-]?\d{3,4}[ .-]?\d{4}")
                    .expect("literal regex is known valid"),
                FindingKind::Phone,
            ),
            (
                Regex::new(r"(?:\d[ -]?){13,19}").expect("literal regex is known valid"),
                FindingKind::PaymentCard,
            ),
            (
                Regex::new(r"(?:(?:25[0-5]|2[0-4]\d|1?\d?\d)\.){3}(?:25[0-5]|2[0-4]\d|1?\d?\d)")
                    .expect("literal regex is known valid"),
                FindingKind::IpAddress,
            ),
            (
                Regex::new(r#"https?://[^\s"'<>),;]+"#).expect("literal regex is known valid"),
                FindingKind::Url,
            ),
        ]
    });
    &RULES
}

/// Credential-bearing URLs are secrets, not ordinary URLs. Kept separate
/// from the generic `Url` rule so ordinary links stay usable by default.
fn credential_url_regex() -> &'static Regex {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"https?://[^\s'"<>),;]+"#).expect("literal regex is known valid")
    });
    &RE
}

/// Exact query-parameter token check: `keyword=` is harmless, `api_key=` is
/// not. Splits on non-alphanumerics so `x-amz-signature` and `access_token`
/// are recognised without substring false positives.
fn secret_query_key(name: &str) -> bool {
    let lowered = name.to_ascii_lowercase();
    lowered
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .any(|part| {
            matches!(
                part,
                "key"
                    | "token"
                    | "secret"
                    | "password"
                    | "passwd"
                    | "auth"
                    | "signature"
                    | "sig"
                    | "session"
                    | "apikey"
            )
        })
}

fn credential_bearing_url(url: &str) -> bool {
    let authority = url.split("://").nth(1).unwrap_or(url);
    if authority
        .split(['?', '#'])
        .next()
        .unwrap_or(authority)
        .contains('@')
    {
        return true;
    }
    let Some((_, query)) = url.split_once('?') else {
        return false;
    };
    query.split(['&', '#']).any(|pair| {
        let name = pair.split('=').next().unwrap_or("");
        secret_query_key(name)
    })
}

/// Detect all findings in one segment. Findings are sorted by `(start,
/// longest-first)` so the engine can skip overlaps safely.
#[must_use]
pub fn detect(policy: &Policy, segment: &Segment) -> Vec<Finding> {
    let mut out = Vec::new();
    // COMMON_SECRET is always active; user `kinds` can only narrow personal
    // categories. This makes a config typo fail closed, not open.
    for re in SECRET_REGEXES.iter() {
        collect(re, segment, FindingKind::CommonSecret, &mut out);
    }
    for matched in credential_url_regex().find_iter(&segment.value) {
        let url = &segment.value[matched.start()..matched.end()];
        if credential_bearing_url(url) {
            push(
                &mut out,
                segment,
                matched.start(),
                matched.end(),
                FindingKind::CommonSecret,
            );
        }
    }
    if policy.redact_personal {
        for (re, kind) in personal_rules() {
            if policy.kinds.contains(kind) {
                collect(re, segment, kind.clone(), &mut out);
                if *kind == FindingKind::PaymentCard {
                    out.retain(|f| {
                        f.kind != FindingKind::PaymentCard
                            || luhn_ok(&segment.value[f.start..f.end])
                    });
                }
            }
        }
    }
    for word in &policy.words {
        for (offset, _) in segment.value.match_indices(word.as_str()) {
            push(
                &mut out,
                segment,
                offset,
                offset + word.len(),
                FindingKind::Custom("WORD".to_owned()),
            );
        }
    }
    for rule in &policy.rules {
        match rule {
            CustomRule::Prefix { kind, prefix } => {
                let pattern = format!(
                    r"{}\p{{Alphabetic}}*\d[A-Za-z0-9_+\-/]{{6,}}",
                    regex::escape(prefix)
                );
                if let Ok(re) = Regex::new(&pattern) {
                    collect(&re, segment, FindingKind::Custom(kind.clone()), &mut out);
                }
            }
            CustomRule::Regex { kind, regex } => {
                if let Ok(re) = Regex::new(regex) {
                    collect(&re, segment, FindingKind::Custom(kind.clone()), &mut out);
                }
            }
        }
    }
    out.sort_by_key(|f| (f.start, std::cmp::Reverse(f.end), f.kind.clone()));
    out.dedup();
    out
}

fn collect(re: &Regex, segment: &Segment, kind: FindingKind, out: &mut Vec<Finding>) {
    for matched in re.find_iter(&segment.value) {
        push(out, segment, matched.start(), matched.end(), kind.clone());
    }
}

fn push(out: &mut Vec<Finding>, segment: &Segment, start: usize, end: usize, kind: FindingKind) {
    if end > start && segment.value.is_char_boundary(start) && segment.value.is_char_boundary(end) {
        out.push(Finding { start, end, kind });
    }
}

fn luhn_ok(value: &str) -> bool {
    let digits: Vec<u32> = value
        .bytes()
        .filter(|b| b.is_ascii_digit())
        .map(|b| u32::from(b - b'0'))
        .collect();
    if !(13..=19).contains(&digits.len()) {
        return false;
    }
    let mut sum = 0u32;
    for (index, digit) in digits.iter().rev().enumerate() {
        let value = if index % 2 == 1 {
            let doubled = digit * 2;
            if doubled > 9 { doubled - 9 } else { doubled }
        } else {
            *digit
        };
        sum += value;
    }
    sum.is_multiple_of(10)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_secret_and_personal_without_returning_text() {
        let segment = Segment {
            value: "key=sk-abcdefghijklmnopqrst alice@example.com".to_owned(),
        };
        let findings = detect(&Policy::default(), &segment);
        assert!(findings.iter().any(|f| f.kind == FindingKind::CommonSecret));
        assert!(findings.iter().any(|f| f.kind == FindingKind::Email));
    }

    #[test]
    fn words_report_every_occurrence() {
        let policy = Policy {
            words: vec!["INTERNAL".to_owned()],
            ..Default::default()
        };
        let segment = Segment {
            value: "INTERNAL one INTERNAL two".to_owned(),
        };
        let findings = detect(&policy, &segment);
        assert_eq!(
            findings
                .iter()
                .filter(|f| f.kind == FindingKind::Custom("WORD".to_owned()))
                .count(),
            2
        );
    }

    #[test]
    fn invalid_card_is_not_reported() {
        let segment = Segment {
            value: "1234567890123456".to_owned(),
        };
        let findings = detect(&Policy::default(), &segment);
        assert!(!findings.iter().any(|f| f.kind == FindingKind::PaymentCard));
    }
}
