//! `capability_search`: find a skill or a registered tool by describing what
//! is needed.
//!
//! fx's tool of the same name searches installed skills and MCP tools; ox
//! indexes both — skills from the discovery roots, tools read live from the
//! registry the call runs in ([`crate::contract::ToolContext::registry`]), so
//! MCP and CBM tools are covered exactly as advertised. Matching is a simple
//! scored token overlap over id/name/description — the catalog is small
//! enough that no index is warranted.

#[cfg(test)]
mod tests;

use serde_json::Value;

use crate::contract::{Tool, ToolContext, ToolOutput};
use ox_schema::wire::ToolDef;

use super::{object_param, ok_text, param};

/// The most results a search returns — the tool's output goes straight into
/// the context, so it stays short.
const MAX_RESULTS: usize = 8;

pub struct CapabilitySearchTool;

impl Tool for CapabilitySearchTool {
    fn name(&self) -> &str {
        "capability_search"
    }

    fn guidance(&self) -> Option<&'static str> {
        Some(
            "Use capability_search when a task might match an installed skill but its id or exact description is unknown.",
        )
    }

    fn definition(&self) -> ToolDef {
        ToolDef::function(
            "capability_search",
            "Find skills eligible for automatic use or registered tools for a described capability. Optimizes for \
             recall: returns the best matches with their ids, names, and descriptions, so the \
             next step is a `skill` call for a skill or a direct call for a tool.\n\n\
             When to use: a task might match an installed skill or a registered tool but its id \
             or exact description is unknown.\n\
             When NOT to use: the skill's id is already known (call `skill` directly), or the \
             capability is plain file work the basic tools cover.",
            object_param(
                vec![
                    (
                        "query",
                        param(
                            "string",
                            "What the capability should do, in natural language or keywords.",
                        ),
                    ),
                    (
                        "max_results",
                        param("integer", "Cap on returned matches (default 8)."),
                    ),
                ],
                &["query"],
            ),
        )
    }

    fn execute(
        &self,
        ctx: ToolContext,
        input: Value,
    ) -> std::pin::Pin<Box<dyn Future<Output = ToolOutput> + Send + '_>> {
        Box::pin(async move { run(&ctx, &input) })
    }
}

fn run(ctx: &ToolContext, input: &Value) -> ToolOutput {
    let Some(query) = input
        .get("query")
        .and_then(Value::as_str)
        .filter(|query| !query.trim().is_empty())
    else {
        return super::invalid_arguments(
            "capability_search",
            &[("query", "Missing string field `query`".to_owned())],
            input,
        );
    };
    let limit = input
        .get("max_results")
        .and_then(Value::as_u64)
        .map(|n| n.clamp(1, 50) as usize)
        .unwrap_or(MAX_RESULTS);

    let tokens: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|token| token.len() >= 3)
        .collect();

    let skills = super::skills::list(&ctx.directory);
    let tools = ctx.registry.catalog();
    struct Match<'a> {
        kind: &'static str,
        id: &'a str,
        name: Option<&'a str>,
        description: &'a str,
        score: usize,
    }

    let skill_matches = skills.iter().map(|skill| {
        let description = skill.description.as_deref().unwrap_or_default();
        Match {
            kind: "skill",
            id: &skill.id,
            name: Some(&skill.name),
            description,
            score: score(&skill.id, Some(&skill.name), description, &tokens),
        }
    });
    let tool_matches = tools.iter().map(|(name, description)| Match {
        kind: "tool",
        id: name,
        name: None,
        description,
        score: score(name, None, description, &tokens),
    });
    let mut matches: Vec<_> = skill_matches
        .chain(tool_matches)
        .filter(|matched| matched.score > 0)
        .collect();

    if matches.is_empty() {
        return ok_text(format!(
            "No skills or tools matched `{query}`.{}",
            if skills.is_empty() {
                " No skills are listed for automatic use.".to_owned()
            } else {
                format!(
                    " Available skills: {}.",
                    skills
                        .iter()
                        .map(|skill| skill.id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        ));
    }

    matches.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.kind.cmp(b.kind))
            .then_with(|| a.id.cmp(b.id))
    });

    use std::fmt::Write;
    let mut text = format!("Capabilities matching `{query}`:");
    matches.truncate(limit);
    for matched in matches {
        write!(text, "\n- {}: {}", matched.kind, matched.id).expect("writing to a String");
        if let Some(name) = matched.name {
            write!(text, " ({name})").expect("writing to a String");
        }
        write!(text, " [score {}] — {}", matched.score, matched.description)
            .expect("writing to a String");
    }
    text.truncate(text.trim_end().len());
    ok_text(text)
}

/// A candidate's relevance to the query: exact-id hits dominate, then
/// name/description token overlap. Tools have no separate display name
/// (`None`): the registry key scores as both id and name.
fn score(id: &str, name: Option<&str>, description: &str, tokens: &[String]) -> usize {
    let id = id.to_lowercase();
    let name = name.map(str::to_lowercase);
    let name = name.as_deref().unwrap_or(&id);
    let description = description.to_lowercase();
    let mut score = 0;
    for token in tokens {
        if id == *token {
            score += 10;
        } else if id.contains(token) {
            score += 4;
        }
        if name.contains(token) {
            score += 3;
        }
        if description.contains(token) {
            score += 1;
        }
    }
    score
}
