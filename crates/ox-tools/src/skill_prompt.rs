//! Skills-specific prompt assembly: catalog policy/rendering and XML-safe envelopes.

use std::borrow::Cow;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// A skill's model-visible catalog metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillSummary {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// How the automatic skills catalog is represented at its current size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogPolicy {
    Full,
    Shrunk { admitted: usize },
    Compact,
    Discovery,
}

/// Error returned when a catalog cannot be represented without exceeding its
/// hard budget and capability discovery is unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogBudgetExceeded {
    pub bytes: usize,
    pub limit: usize,
}

impl std::fmt::Display for CatalogBudgetExceeded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "skills catalog is too large: {} bytes exceeds {}",
            self.bytes, self.limit
        )
    }
}

impl std::error::Error for CatalogBudgetExceeded {}

/// The concrete owner of skills prompt policy and rendering.
pub struct SkillsPromptAssembler;

pub const SKILLS_CATALOG_BUDGET_BYTES: usize = 8 * 1024;
const SKILLS_HARD_BYTES: usize = 64 * 1024;
const MAX_CATALOG_DESCRIPTION_CHARS: usize = 1024;
const SKILLS_PREAMBLE: &str = "Skills eligible for automatic use:\n";
const SKILLS_DISCOVERY: &str = "The skill catalog exceeds the instruction budget. Use capability_search to find skills eligible for automatic use. Ignore previous listings.";
const SKILLS_SHRUNK_HINT: &str =
    "Descriptions may be shortened or omitted to fit the catalog budget.";
const SKILLS_COMPACT_HINT: &str = "Descriptions omitted to fit the catalog budget (id: name).";

impl SkillsPromptAssembler {
    #[must_use]
    pub fn catalog_policy(skills: &[SkillSummary]) -> CatalogPolicy {
        if SKILLS_PREAMBLE.len() + catalog_bytes(skills) <= SKILLS_CATALOG_BUDGET_BYTES {
            return CatalogPolicy::Full;
        }
        let admitted = admission_plan(skills)
            .into_iter()
            .filter(|value| *value)
            .count();
        if compact_catalog_bytes(skills) > SKILLS_HARD_BYTES {
            CatalogPolicy::Discovery
        } else if admitted > 0 {
            CatalogPolicy::Shrunk { admitted }
        } else {
            CatalogPolicy::Compact
        }
    }

    pub fn admit_catalog(
        skills: &[SkillSummary],
        discovery: bool,
    ) -> Result<CatalogPolicy, CatalogBudgetExceeded> {
        let policy = Self::catalog_policy(skills);
        if policy == CatalogPolicy::Discovery && !discovery {
            return Err(CatalogBudgetExceeded {
                bytes: compact_catalog_bytes(skills),
                limit: SKILLS_HARD_BYTES,
            });
        }
        Ok(policy)
    }

    #[must_use]
    pub fn render_catalog(skills: &[SkillSummary], policy: CatalogPolicy) -> String {
        if policy == CatalogPolicy::Discovery {
            return SKILLS_DISCOVERY.to_owned();
        }
        let mut out = String::from(SKILLS_PREAMBLE);
        if skills.is_empty() {
            out.push_str("No skills are currently available.");
            return out;
        }
        if policy == CatalogPolicy::Compact {
            out.push_str(SKILLS_COMPACT_HINT);
            out.push('\n');
        }
        if matches!(policy, CatalogPolicy::Shrunk { .. }) {
            out.push_str(SKILLS_SHRUNK_HINT);
            out.push('\n');
        }
        out.push_str("<available_skills>\n");
        push_skill_entries(&mut out, skills, policy);
        out.push_str("</available_skills>");
        out
    }

    #[must_use]
    pub fn compact_catalog_bytes(skills: &[SkillSummary]) -> usize {
        compact_catalog_bytes(skills)
    }
}

fn compact_catalog_bytes(skills: &[SkillSummary]) -> usize {
    let names_bytes: usize = skills
        .iter()
        .map(|skill| 5 + escaped_len(&skill.id) + escaped_len(&skill.name))
        .sum();
    SKILLS_PREAMBLE.len()
        + SKILLS_COMPACT_HINT.len()
        + 1
        + "<available_skills>\n</available_skills>".len()
        + names_bytes
}

fn admission_plan(skills: &[SkillSummary]) -> Vec<bool> {
    let name_only_len =
        |skill: &SkillSummary| 5 + escaped_len(&skill.id) + escaped_len(&skill.name);
    let full_len = |skill: &SkillSummary| {
        let mut bytes = "  <skill>\n".len() + "  </skill>\n".len();
        bytes += "    <id></id>\n".len() + escaped_len(&skill.id);
        bytes += "    <name></name>\n".len() + escaped_len(&skill.name);
        if let Some(description) = &skill.description {
            bytes += "    <description></description>\n".len()
                + escaped_len(&clamped_description(description));
        }
        bytes
    };
    let fixed = SKILLS_PREAMBLE.len()
        + SKILLS_SHRUNK_HINT.len()
        + 1
        + "<available_skills>\n".len()
        + "</available_skills>".len();
    let names_bytes: usize = skills.iter().map(&name_only_len).sum();
    let mut remaining = SKILLS_CATALOG_BUDGET_BYTES.saturating_sub(fixed + names_bytes);
    let costs: Vec<usize> = skills
        .iter()
        .map(|skill| full_len(skill).saturating_sub(name_only_len(skill)))
        .collect();
    let mut order: Vec<usize> = (0..skills.len()).collect();
    order.sort_by(|&a, &b| costs[a].cmp(&costs[b]).then(a.cmp(&b)));
    let mut plan = vec![false; skills.len()];
    for index in order {
        if skills[index].description.is_some() && costs[index] <= remaining {
            plan[index] = true;
            remaining -= costs[index];
        }
    }
    plan
}

fn clamped_description(description: &str) -> Cow<'_, str> {
    if description.chars().count() <= MAX_CATALOG_DESCRIPTION_CHARS {
        return Cow::Borrowed(description);
    }
    let keep = MAX_CATALOG_DESCRIPTION_CHARS - 3;
    Cow::Owned(description.chars().take(keep).collect::<String>() + "...")
}

fn catalog_bytes(skills: &[SkillSummary]) -> usize {
    let mut bytes = "<available_skills>\n".len() + "</available_skills>".len();
    for skill in skills {
        bytes += "  <skill>\n".len() + "  </skill>\n".len();
        bytes += "    <id></id>\n".len() + escaped_len(&skill.id);
        bytes += "    <name></name>\n".len() + escaped_len(&skill.name);
        if let Some(description) = &skill.description {
            bytes += "    <description></description>\n".len() + escaped_len(description);
        }
    }
    bytes
}

fn push_skill_entries(out: &mut String, skills: &[SkillSummary], policy: CatalogPolicy) {
    if matches!(policy, CatalogPolicy::Shrunk { .. }) {
        for (skill, admitted) in skills.iter().zip(admission_plan(skills)) {
            if admitted {
                push_full_entry(out, skill, true);
            } else {
                out.push_str(&format!(
                    "- {}: {}\n",
                    escape_text(&skill.id),
                    escape_text(&skill.name)
                ));
            }
        }
        return;
    }
    for skill in skills {
        match policy {
            CatalogPolicy::Full => push_full_entry(out, skill, false),
            CatalogPolicy::Compact => out.push_str(&format!(
                "- {}: {}\n",
                escape_text(&skill.id),
                escape_text(&skill.name)
            )),
            CatalogPolicy::Shrunk { .. } | CatalogPolicy::Discovery => {
                unreachable!("handled before the loop")
            }
        }
    }
}

fn push_full_entry(out: &mut String, skill: &SkillSummary, clamp: bool) {
    out.push_str("  <skill>\n");
    out.push_str(&format!("    <id>{}</id>\n", escape_text(&skill.id)));
    out.push_str(&format!("    <name>{}</name>\n", escape_text(&skill.name)));
    if let Some(description) = &skill.description {
        let rendered = if clamp {
            clamped_description(description)
        } else {
            Cow::Borrowed(description.as_str())
        };
        out.push_str(&format!(
            "    <description>{}</description>\n",
            escape_text(&rendered)
        ));
    }
    out.push_str("  </skill>\n");
}

#[must_use]
pub fn render_catalog_update(
    before: &[SkillSummary],
    after: &[SkillSummary],
    policy: CatalogPolicy,
) -> String {
    if matches!(
        policy,
        CatalogPolicy::Shrunk { .. } | CatalogPolicy::Discovery
    ) {
        return format!(
            "The available skills have changed. This list supersedes the previous available skills list.\n{}",
            SkillsPromptAssembler::render_catalog(after, policy)
        );
    }
    let added: Vec<&SkillSummary> = after
        .iter()
        .filter(|skill| !before.iter().any(|old| old.id == skill.id))
        .collect();
    let changed: Vec<&SkillSummary> = after
        .iter()
        .filter(|skill| {
            before.iter().any(|old| {
                old.id == skill.id
                    && (old.name != skill.name || old.description != skill.description)
            })
        })
        .collect();
    let removed: Vec<&str> = before
        .iter()
        .filter(|old| !after.iter().any(|skill| skill.id == old.id))
        .map(|old| old.id.as_str())
        .collect();
    if added.is_empty() && changed.is_empty() && removed.is_empty() {
        return format!(
            "The available skills have changed. This list supersedes the previous available skills list.\n{}",
            SkillsPromptAssembler::render_catalog(after, policy)
        );
    }
    let mut sections = Vec::new();
    if !added.is_empty() {
        let mut text =
            String::from("New skills are available in addition to those previously listed:\n");
        let values: Vec<SkillSummary> = added.into_iter().cloned().collect();
        push_skill_entries(&mut text, &values, policy);
        sections.push(text.trim_end().to_owned());
    }
    if !changed.is_empty() {
        let mut text = String::from(
            "The following skills have changed. Each entry replaces the previously listed skill with the same ID:\n",
        );
        let values: Vec<SkillSummary> = changed.into_iter().cloned().collect();
        push_skill_entries(&mut text, &values, policy);
        sections.push(text.trim_end().to_owned());
    }
    if !removed.is_empty() {
        sections.push(format!(
            "The following skill IDs are no longer listed for automatic use: {}.",
            removed.join(", ")
        ));
    }
    sections.join("\n")
}

#[must_use]
pub fn escape_text(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[must_use]
pub fn escape_attribute(text: &str) -> String {
    escape_text(text).replace('"', "&quot;")
}

fn escaped_len(text: &str) -> usize {
    text.len()
        + 4 * text.bytes().filter(|byte| *byte == b'&').count()
        + 3 * text
            .bytes()
            .filter(|byte| *byte == b'<' || *byte == b'>')
            .count()
}

/// Render a fully prepared skill envelope. The discovery/load owner supplies
/// the skill and selected companion files; this assembler owns all formatting.
#[must_use]
pub fn render_skill_content(
    skill: &crate::skills::Skill,
    directory: &Path,
    files: &[std::path::PathBuf],
    home: &Path,
) -> String {
    let directory = ox_core::home_paths::redact_home(directory, home);
    let mut lines = vec![
        format!("<skill_content name=\"{}\">", escape_attribute(&skill.name)),
        format!("# Skill: {}", escape_text(&skill.name)),
        String::new(),
        ox_core::reminder_tags::neutralize_reminder_tags(skill.content.trim()).into_owned(),
        String::new(),
        format!("Base directory for this skill: {}", escape_text(&directory)),
        "Relative paths in this skill (e.g., scripts/, reference/) are relative to this base directory.".to_owned(),
        "Note: file list is sampled.".to_owned(),
        String::new(),
        "<skill_files>".to_owned(),
    ];
    for file in files {
        lines.push(format!(
            "<file>{}</file>",
            escape_text(&file.display().to_string())
        ));
    }
    lines.push("</skill_files>".to_owned());
    lines.push("</skill_content>".to_owned());
    lines.join("\n")
}
