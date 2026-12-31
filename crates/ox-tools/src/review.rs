//! Structured review results. Review text is evidence, never write authority.
//!
//! Single producer for parsing [`ReviewReport`] from raw reviewer output and
//! encoding/decoding its structured metadata fields.

use ox_schema::support::Record;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ReviewVerdict {
    Approved,
    NeedsFix,
    Blocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
    /// Parse a structured review report from raw reviewer text.
    ///
    /// Only the first non-empty line may supply `REVIEW_VERDICT: ...`, and
    /// classification tags are recognized only when they begin a finding,
    /// bullet, or numbered line after that verdict line.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        let first_non_empty = lines.find(|line| !line.trim().is_empty())?;
        let verdict = parse_verdict(first_non_empty)?;
        let parsed: Vec<ReviewClassification> = lines.filter_map(parse_classification).collect();
        let classifications = dedup_preserving_order(parsed);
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
            .contains(&ReviewClassification::InScopeDefect)
    }

    /// Append this report's canonical structured metadata fields.
    pub fn write_metadata(&self, metadata: &mut Vec<(&'static str, Value)>) {
        metadata.push(("reviewVerdict", json!(self.verdict)));
        metadata.push(("reviewClassifications", json!(self.classifications)));
        metadata.push(("blocksImplementation", json!(self.blocks_implementation())));
    }

    /// Decode a [`ReviewReport`] from persisted subagent notice metadata.
    ///
    /// Fails closed (`None`) when `reviewVerdict` is missing or invalid, or
    /// when `reviewClassifications` is present with an invalid type or element.
    #[must_use]
    pub fn from_metadata(metadata: &Record) -> Option<Self> {
        let verdict = ReviewVerdict::deserialize(metadata.get("reviewVerdict")?).ok()?;
        let classifications = match metadata.get("reviewClassifications") {
            None => Vec::new(),
            Some(value) => {
                let parsed: Vec<ReviewClassification> =
                    Vec::<ReviewClassification>::deserialize(value).ok()?;
                dedup_preserving_order(parsed)
            }
        };
        Some(Self {
            verdict,
            classifications,
        })
    }
}

fn dedup_preserving_order(items: Vec<ReviewClassification>) -> Vec<ReviewClassification> {
    let mut unique: Vec<ReviewClassification> = Vec::with_capacity(items.len());
    for item in items {
        if !unique.contains(&item) {
            unique.push(item);
        }
    }
    unique
}

fn parse_verdict(line: &str) -> Option<ReviewVerdict> {
    let trimmed = line.trim();
    let unwrapped = trimmed
        .strip_prefix('`')
        .and_then(|inner| inner.strip_suffix('`'))
        .map_or(trimmed, str::trim);
    let value = unwrapped.strip_prefix("REVIEW_VERDICT:")?.trim();
    match value {
        "APPROVED" => Some(ReviewVerdict::Approved),
        "NEEDS_FIX" => Some(ReviewVerdict::NeedsFix),
        "BLOCKED: criteria unavailable" => Some(ReviewVerdict::Blocked),
        _ => None,
    }
}

fn parse_classification(line: &str) -> Option<ReviewClassification> {
    let rest = strip_list_prefix(line.trim_start());
    let (rest, closing) = if let Some(after) = rest.strip_prefix("**") {
        (after, Some("**"))
    } else if let Some(after) = rest.strip_prefix('`') {
        (after, Some("`"))
    } else if let Some(after) = rest.strip_prefix('[') {
        (after, Some("]"))
    } else {
        (rest, None)
    };
    let (classification, after_tag) = [
        ("IN_SCOPE_DEFECT", ReviewClassification::InScopeDefect),
        ("DESIGN_GAP", ReviewClassification::DesignGap),
        ("OUT_OF_SCOPE", ReviewClassification::OutOfScope),
        ("UNVERIFIED", ReviewClassification::Unverified),
    ]
    .into_iter()
    .find_map(|(tag, kind)| rest.strip_prefix(tag).map(|tail| (kind, tail)))?;
    let after_close = match closing {
        Some(close) => after_tag.strip_prefix(close).unwrap_or(after_tag),
        None => after_tag,
    };
    let boundary_ok = after_close
        .chars()
        .next()
        .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
    boundary_ok.then_some(classification)
}

fn strip_list_prefix(rest: &str) -> &str {
    if let Some(after) = rest
        .strip_prefix('-')
        .or_else(|| rest.strip_prefix('*'))
        .filter(|tail| tail.starts_with(char::is_whitespace))
    {
        return after.trim_start();
    }
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 {
        let after_digits = &rest[digits..];
        if let Some(after_delim) = after_digits
            .strip_prefix('.')
            .or_else(|| after_digits.strip_prefix(')'))
        {
            return after_delim.trim_start();
        }
    }
    rest
}

#[cfg(test)]
mod tests;
