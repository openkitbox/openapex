//! Privacy types shared by detection, allocation and rewriting.
//!
//! [`Finding`] carries no plaintext and is safe to log or display. Plaintext
//! lives only inside [`Redactions`], which deliberately implements neither
//! `Debug` nor `Serialize`.

use std::collections::{BTreeMap, BTreeSet};

/// Categories the built-in and custom rules can report.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FindingKind {
    CommonSecret,
    Email,
    Phone,
    PaymentCard,
    IpAddress,
    Url,
    Custom(String),
}

impl FindingKind {
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::CommonSecret => "COMMON_SECRET",
            Self::Email => "EMAIL",
            Self::Phone => "PHONE",
            Self::PaymentCard => "PAYMENT_CARD",
            Self::IpAddress => "IP_ADDRESS",
            Self::Url => "URL",
            Self::Custom(name) => name,
        }
    }

    /// Strict config parsing. Unknown spellings are errors, not silent custom
    /// kinds: a typo in `kinds` must never disable detection.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "COMMON_SECRET" | "SECRET" => Some(Self::CommonSecret),
            "EMAIL" => Some(Self::Email),
            "PHONE" => Some(Self::Phone),
            "PAYMENT_CARD" => Some(Self::PaymentCard),
            "IP_ADDRESS" => Some(Self::IpAddress),
            "URL" => Some(Self::Url),
            _ => None,
        }
    }

    #[must_use]
    pub fn default_kinds() -> BTreeSet<Self> {
        [Self::Email, Self::Phone, Self::PaymentCard, Self::IpAddress]
            .into_iter()
            .collect()
    }
}

impl std::fmt::Display for FindingKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A detector output. Never carries the matched text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub start: usize,
    pub end: usize,
    pub kind: FindingKind,
}

/// One string extracted from a protocol body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub value: String,
}

/// What the caller should do after inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Decision {
    #[default]
    Allow,
    Warn,
    Block,
    Redact,
}

impl Decision {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Warn => "warn",
            Self::Block => "block",
            Self::Redact => "redact",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "allow" => Some(Self::Allow),
            "warn" => Some(Self::Warn),
            "block" => Some(Self::Block),
            "redact" => Some(Self::Redact),
            _ => None,
        }
    }
}

/// One stable replacement. `value` is private to this crate; no `Debug`.
pub struct Redaction {
    pub placeholder: String,
    pub kind: FindingKind,
    pub(crate) value: String,
}

/// Placeholder → plaintext mapping, process-local only.
///
/// No `Debug`, no `Serialize`, no iteration: callers restore responses through
/// [`Redactions::restore`] and cannot accidentally log the values.
pub struct Redactions {
    entries: BTreeMap<String, Redaction>,
}

impl Redactions {
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
        }
    }

    pub fn insert(&mut self, redaction: Redaction) {
        self.entries
            .insert(redaction.placeholder.clone(), redaction);
    }

    /// Absorb another inspection's mapping. Used when one logical request is
    /// masked field by field.
    pub fn merge(&mut self, other: Self) {
        self.entries.extend(other.entries);
    }

    /// Split `buffer` into `(safe, retained)` where `retained` is the longest
    /// suffix that could still be the beginning of a placeholder. Streaming
    /// restorers emit `safe` and keep `retained` until the next chunk.
    #[must_use]
    pub fn split_pending<'a>(&self, buffer: &'a str) -> (&'a str, &'a str) {
        let mut keep = 0;
        for placeholder in self.entries.keys() {
            let max = placeholder.len().min(buffer.len());
            for len in (1..=max).rev() {
                if buffer.as_bytes().ends_with(&placeholder.as_bytes()[..len])
                    && buffer.is_char_boundary(buffer.len() - len)
                {
                    keep = keep.max(len);
                    break;
                }
            }
        }
        buffer.split_at(buffer.len() - keep)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Restore placeholders in an upstream response. Longest-first avoids
    /// prefix collisions. Call this only on the response path, never on text
    /// that will be logged or displayed as a preview.
    #[must_use]
    pub fn restore(&self, body: &str) -> String {
        if self.entries.is_empty() {
            return body.to_owned();
        }
        let mut pairs: Vec<(&String, &Redaction)> = self.entries.iter().collect();
        pairs.sort_by_key(|(placeholder, _)| std::cmp::Reverse(placeholder.len()));
        let mut restored = body.to_owned();
        for (placeholder, redaction) in pairs {
            restored = restored.replace(placeholder, &redaction.value);
        }
        restored
    }
}

impl Default for Redactions {
    fn default() -> Self {
        Self::new()
    }
}

/// The outcome of one inspection pass.
pub struct Inspection {
    pub decision: Decision,
    /// Safe, fully rewritten body. Empty when the decision is `Block`: a
    /// blocked request must never expose its plaintext here.
    pub body: String,
    /// Findings contain coordinates only, no plaintext.
    pub findings: Vec<Finding>,
    pub redactions: Redactions,
}

/// How placeholders should look.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlaceholderStyle {
    /// Semantic, reserved-namespace replacements where possible.
    #[default]
    Natural,
    /// Opaque markers such as `<COMMON_SECRET_ab12cd34ef567890>`.
    Token,
}

/// A custom detection rule. `prefix` and `regex` are mutually exclusive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CustomRule {
    Prefix { kind: String, prefix: String },
    Regex { kind: String, regex: String },
}

/// Framework-agnostic runtime policy. Knows nothing about TOML or networking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    pub enabled: bool,
    pub redact_personal: bool,
    pub kinds: BTreeSet<FindingKind>,
    pub actions: BTreeMap<FindingKind, Decision>,
    pub words: Vec<String>,
    pub allow: Vec<String>,
    pub rules: Vec<CustomRule>,
    pub style: PlaceholderStyle,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            enabled: true,
            redact_personal: true,
            kinds: FindingKind::default_kinds(),
            actions: BTreeMap::new(),
            words: Vec::new(),
            allow: Vec::new(),
            rules: Vec::new(),
            style: PlaceholderStyle::Natural,
        }
    }
}

impl Policy {
    /// Resolve the action for one finding. Secrets always redact by default;
    /// user actions may downgrade personal kinds to warn or block them.
    #[must_use]
    pub fn action_for(&self, kind: &FindingKind) -> Decision {
        if *kind == FindingKind::CommonSecret {
            return Decision::Redact;
        }
        self.actions.get(kind).copied().unwrap_or(Decision::Redact)
    }

    /// Whether a value is explicitly permitted. Secrets are never permitted.
    /// `*` entries match suffixes, but only on the host for Email/Url.
    #[must_use]
    pub fn is_allowed(&self, value: &str, kind: &FindingKind) -> bool {
        if *kind == FindingKind::CommonSecret {
            return false;
        }
        let lowered = value.to_ascii_lowercase();
        let host = if matches!(kind, FindingKind::Email | FindingKind::Url) {
            Some(host_of(&lowered))
        } else {
            None
        };
        self.allow.iter().any(|entry| {
            let entry = entry.trim().to_ascii_lowercase();
            if entry.is_empty() {
                return false;
            }
            match host.as_deref() {
                Some(host) if !entry.contains('@') && !entry.contains('/') => {
                    let suffix = entry.trim_start_matches('*').trim_start_matches('.');
                    !suffix.is_empty() && (host == suffix || host.ends_with(&format!(".{suffix}")))
                }
                _ => {
                    if let Some(suffix) = entry.strip_prefix('*') {
                        lowered.ends_with(suffix)
                    } else {
                        lowered == entry
                    }
                }
            }
        })
    }

    /// Validate all policy fields in one place. Both config loading and engine
    /// construction call this, so bad policy never loads silently.
    pub fn validate(&self) -> Result<(), crate::privacy::PrivacyError> {
        let invalid = |message: &str| {
            Err(crate::privacy::PrivacyError::InvalidPolicy(
                message.to_owned(),
            ))
        };
        if self.rules.len() > 32 {
            return invalid("at most 32 custom rules are allowed");
        }
        if self.allow.len() > 200 {
            return invalid("at most 200 allow entries are allowed");
        }
        if self.words.len() > 200 {
            return invalid("at most 200 words are allowed");
        }
        if self.words.iter().any(String::is_empty) {
            return invalid("words must not be empty");
        }
        if self.allow.iter().any(String::is_empty) {
            return invalid("allow entries must not be empty");
        }
        for rule in &self.rules {
            match rule {
                CustomRule::Prefix { kind, prefix } => {
                    if !(3..=64).contains(&prefix.len()) {
                        return invalid("custom rule prefix must be 3..=64 bytes");
                    }
                    if !valid_kind_name(kind) {
                        return invalid("custom rule kind must be 1..=24 uppercase characters");
                    }
                }
                CustomRule::Regex { kind, regex } => {
                    if regex.is_empty() || regex.len() > 300 {
                        return invalid("custom regex must be 1..=300 bytes");
                    }
                    if !valid_kind_name(kind) {
                        return invalid("custom rule kind must be 1..=24 uppercase characters");
                    }
                    let re = regex::Regex::new(regex).map_err(|e| {
                        crate::privacy::PrivacyError::InvalidPolicy(format!(
                            "invalid custom regex: {e}"
                        ))
                    })?;
                    if re.is_match("") {
                        return invalid("custom regex must not match the empty string");
                    }
                }
            }
        }
        Ok(())
    }
}

fn valid_kind_name(kind: &str) -> bool {
    !kind.is_empty()
        && kind.len() <= 24
        && kind
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

fn host_of(value: &str) -> String {
    let without_scheme = value
        .strip_prefix("https://")
        .or_else(|| value.strip_prefix("http://"))
        .unwrap_or(value);
    let authority = without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(without_scheme);
    let host = authority.rsplit('@').next().unwrap_or(authority);
    host.split(':').next().unwrap_or(host).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redactions() -> Redactions {
        let mut map = Redactions::new();
        map.insert(Redaction {
            placeholder: "<COMMON_SECRET_abc123>".to_owned(),
            kind: FindingKind::CommonSecret,
            value: "sk-real-secret".to_owned(),
        });
        map
    }

    #[test]
    fn split_pending_holds_a_partial_placeholder() {
        let map = redactions();
        let (safe, kept) = map.split_pending("hello <COMMON_SEC");
        assert_eq!(safe, "hello ");
        assert_eq!(kept, "<COMMON_SEC");
    }

    #[test]
    fn split_pending_releases_complete_text() {
        let map = redactions();
        let (safe, kept) = map.split_pending("hello <COMMON_SECRET_abc123> tail");
        assert_eq!(safe, "hello <COMMON_SECRET_abc123> tail");
        assert_eq!(kept, "");
    }

    #[test]
    fn merge_combines_mappings() {
        let mut map = redactions();
        let mut other = Redactions::new();
        other.insert(Redaction {
            placeholder: "<EMAIL_def456>".to_owned(),
            kind: FindingKind::Email,
            value: "a@b.com".to_owned(),
        });
        map.merge(other);
        assert_eq!(map.restore("<EMAIL_def456>"), "a@b.com");
    }
}
