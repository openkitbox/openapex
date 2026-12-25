use std::sync::OnceLock;

use regex::Regex;

pub(super) use crate::mctx::memory::directive_shaped_project_rule;

#[cfg(test)]
mod tests;

// ---------------------------------------------------------------------------
// Applied-manifest report
// ---------------------------------------------------------------------------

/// What one applied manifest did, for the report and the log.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ApplyReport {
    pub(super) verified: usize,
    pub(super) skipped: usize,
    pub(super) updated: usize,
    pub(super) merged: usize,
    pub(super) archived: usize,
    pub(super) refused: usize,
}

impl ApplyReport {
    pub(super) fn describe(&self) -> String {
        format!(
            "verified={} skipped={} updated={} merged={} archived={} refused={}",
            self.verified, self.skipped, self.updated, self.merged, self.archived, self.refused
        )
    }
}

/// Keep an id only when it belongs to the batch, rejecting a repeat — the
/// reference's `assertNoDuplicateManifestIds`. Unknown ids are dropped and
/// counted (the reference logs and drops them); a duplicate makes the whole
/// manifest inconsistent, so it is recorded in `error` and the caller turns it
/// into a `parse_failed`.
pub(super) fn keep_batch_id(
    id: &str,
    batch_ids: &[&str],
    known: &mut Vec<String>,
    unknown: &mut usize,
    error: &mut Option<String>,
) -> bool {
    if !batch_ids.contains(&id) {
        *unknown += 1;
        return false;
    }
    if known.iter().any(|seen| seen == id) {
        *error = Some(format!("manifest contains duplicate id {id}"));
        return false;
    }
    known.push(id.to_owned());
    true
}

// ---------------------------------------------------------------------------
// Manifest lexing
// ---------------------------------------------------------------------------

/// The body of `<root>…</root>`, or an error. Ported from
/// `dreamer/manifest-parser.ts::extractCompleteManifestBody`: a missing
/// closing root is truncation and rejects the whole output, so a length-capped
/// response can never apply a prefix of its verdicts. Like the reference, the
/// search is unanchored (prose around a complete manifest is tolerated) and
/// takes the first complete root.
pub(super) fn complete_manifest_body(text: &str, root: &str) -> Result<String, String> {
    let regex = match root {
        "verify" => verify_root_regex(),
        _ => curate_root_regex(),
    };
    regex
        .captures(text)
        .and_then(|captures| captures.get(1))
        .map(|body| body.as_str().to_owned())
        .ok_or_else(|| {
            format!(
                "{root} manifest missing a complete root element \
                 (truncated output, or the wrong task's manifest)"
            )
        })
}

// Regex accessors return a clone so the lazy-DFA cache is dropped after the
// call instead of living on per worker thread (see `historian_validate.rs`).
fn verify_root_regex() -> Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?is)<verify\b[^>]*>(.*?)</verify\s*>").expect("verify root regex")
    })
    .clone()
}

fn curate_root_regex() -> Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?is)<curate\b[^>]*>(.*?)</curate\s*>").expect("curate root regex")
    })
    .clone()
}

/// The `name="value"` attributes of one element's attribute string.
pub(super) fn attr_of(attrs: &str, name: &str) -> Option<String> {
    attr_value(attrs, name).map(str::to_owned)
}

fn attr_value<'a>(mut attrs: &'a str, name: &str) -> Option<&'a str> {
    // Consume each quoted value in full, including single-quoted metadata.
    // Never search inside a value for what looks like another attribute.
    loop {
        let (key, rest) = attrs.split_once('=')?;
        let rest = rest.trim_start();
        let quote = rest.chars().next()?;
        if !matches!(quote, '"' | '\'') {
            return None;
        }
        let (value, tail) = rest.strip_prefix(quote)?.split_once(quote)?;
        if key.trim() == name {
            return (quote == '"').then_some(value);
        }
        if !tail.starts_with(char::is_whitespace) {
            return None;
        }
        attrs = tail;
    }
}

pub(super) fn verified_regex() -> Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?is)<verified\b([^>]*)>").expect("verified element regex"))
        .clone()
}

pub(super) fn update_regex() -> Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?is)<update\b([^>]*?)(?:/>|>(.*?)</update\s*>)")
            .expect("update element regex")
    })
    .clone()
}

/// Both tasks must reject the entire manifest before any write if a model
/// omits its evidence. A nonblank reason does not prove the claim is true.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Archive {
    pub(super) id: String,
    pub(super) reason: String,
}

pub(super) fn parse_archives(body: &str) -> Result<Vec<Archive>, String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE
        .get_or_init(|| {
            // Code evidence can contain `>` inside a quoted attribute (e.g. `->`).
            Regex::new(r#"(?is)<archive\b((?:"[^"<]*"|'[^'<]*'|[^>])*)>"#)
                .expect("archive element regex")
        })
        .clone();
    let mut archives = Vec::new();
    for captures in re.captures_iter(body) {
        let attrs = captures.get(1).map_or("", |m| m.as_str());
        let id = attr_of(attrs, "id").ok_or("manifest <archive> is missing an id")?;
        let reason = attr_value(attrs, "reason")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("manifest <archive> for #{id} needs a nonblank reason"))?;
        archives.push(Archive {
            id,
            reason: reason.to_owned(),
        });
    }
    Ok(archives)
}

pub(super) fn skip_regex() -> Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?is)<skip\b([^>]*)>").expect("skip element regex"))
        .clone()
}

pub(super) fn merge_regex() -> Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?is)<merge\b([^>]*?)(?:/>|>(.*?)</merge\s*>)").expect("merge element regex")
    })
    .clone()
}
