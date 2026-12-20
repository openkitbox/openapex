//! The checkpoint instructions and the checks that reject echoes of them.

use ox_llm::chat_completions::wire::{ChatMessage, ChatRequest, UserContent};
use ox_schema::message::{Compaction, Message};

use super::TRUNCATION_MARKER;

pub(super) const COMPACTION_SYSTEM: &str = "You summarize conversations so another agent can resume the work. Summarize only; do not continue the task.";

const FIRST: &str = "You MUST summarize the conversation above into a structured summary that will be given to another agent to resume the work.";
const UPDATE: &str = "Update the existing checkpoint in the conversation above into one consolidated summary.

Newer history always takes precedence over the existing checkpoint. Remove anything it contradicts, supersedes, resolves or makes stale.

Incorporate newer requirements, decisions, progress, and context. Reconcile Work State and Next Move: move completed work out of Active, remove resolved blockers and answered questions, and preserve unresolved or pending work.

Return only the updated Markdown sections. Do not reproduce the `<conversation-checkpoint>`, `<summary>`, or `<recent-context>` wrapper tags from the previous checkpoint.";

const TEMPLATE: &str = r#"Stay within the output budget below. Shorter is fine. Keep the newest Objective, Work State and Next Move; drop older detail and whole trailing sections (Relevant Files, Important Context) first.

Summarize only what the user and the assistant said and did. Leave out instructions and setup the assistant was given rather than told by the user: repository conventions, instruction files such as AGENTS.md, and environment details like the session ID. The next agent receives current versions of all of these separately.

You MUST use this format for your response (you may omit sections that aren't applicable). Do not include the <template> tags in your response.
<template>
## Objective
- [one or two brief sentences describing what the user is trying to accomplish]

## Requirements
- [constraints, preferences, requirements, and scope boundaries stated by the user, or "(none)"]

## Decisions
- [decisions already made and why, or "(none)"]

## Work State
Break the objective into smaller goals and report which are completed, which are being worked on, and which are blocked.
### Completed
- [goals that have been completed; otherwise "(none)"]

### Active
- [goals currently being worked on; otherwise "(none)"]

### Blocked
- [anything blocking progress, and why; otherwise "(none)"]

## Next Move
1. [ordered list of next actions, or "(none)"]

## Relevant Files
List the files and directories, other than the current working directory, that another agent would need to open to continue this work. Include at most 15, most important first. Do not list every file that was read or changed. Include paths outside the current working directory when relevant. If none, write "(none)".
- `[file or directory path]`: [brief reason it matters]

## Important Context
- [facts the next agent cannot continue without and cannot easily find on its own; or "(none)"]
</template>

Rules:
- Keep each section concise. Use terse, single-line bullets, not prose paragraphs or nested lists.
- Prefer short references over detailed restatement. It is fine to leave out information the next agent can recover from the code or the files listed above.
- Preserve exact file paths, symbols, commands, error strings, URLs, and identifiers.
- Preserve every `[attachment ref=...]` placeholder verbatim; do not drop, shorten, or invent these references.
- Carry forward only user questions or requests that remain unanswered or require further action. Do not repeat ones that newer history has answered or resolved. Preserve exact wording when carrying one forward.
- Preserve consequential workflow state, including whether changes are uncommitted, committed, pushed, under review, or merged.
- Do not mention the summary process or that context was compacted.

Do not continue the task or call tools.

Return only the structured summary in the requested format. Do not include a preamble, explanation, or other commentary."#;

fn instruction(has_checkpoint: bool) -> String {
    let intro = if has_checkpoint { UPDATE } else { FIRST };
    format!("{intro}\n\n{TEMPLATE}")
}

pub(super) fn for_transcript(transcript: &[ChatMessage]) -> String {
    instruction(transcript.iter().any(|message| {
        matches!(message, ChatMessage::User { content }
            if content.as_str().starts_with("<conversation-checkpoint>"))
    }))
}

/// The prefix builder renders the latest completed checkpoint, if any.
pub(super) fn for_rows(rows: &[Message]) -> String {
    instruction(rows.iter().rev().any(|message| {
        matches!(message, Message::Compaction(message) if matches!(message.compaction, Compaction::Completed(_)))
    }))
}

const BUDGET: &str = "Output budget: at most ";
const UNIT: &str = " tokens.";

fn budget_echo(body: &str) -> bool {
    body.strip_prefix(BUDGET)
        .and_then(|text| text.strip_suffix(UNIT))
        .is_some_and(|number| number.parse::<u64>().is_ok())
}

/// Only the final, engine-authored user message is mutable. Remove its previous
/// target before a retry, including when the nudge becomes the new last turn.
fn instruction_tail(request: &mut ChatRequest) -> anyhow::Result<&mut String> {
    let Some(ChatMessage::User {
        content: UserContent::Text(text),
    }) = request.messages.last_mut()
    else {
        anyhow::bail!("missing summary instruction");
    };
    if let Some((base, tail)) = text.rsplit_once("\n\n")
        && budget_echo(tail)
    {
        text.truncate(base.len());
    }
    Ok(text)
}

pub(super) fn set_target(request: &mut ChatRequest, tokens: u64) -> anyhow::Result<()> {
    use std::fmt::Write as _;
    write!(instruction_tail(request)?, "\n\n{BUDGET}{tokens}{UNIT}")?;
    Ok(())
}

/// Upstream `NUDGE` (compaction.ts): the one re-ask sent when the reply
/// skips the summary template.
const NUDGE: &str = "The previous response did not fill in the required summary template. Do not call tools. Return the summary as text using the exact section headings from the template.";

pub(super) fn append_nudge(request: &mut ChatRequest) -> anyhow::Result<()> {
    instruction_tail(request)?;
    request.messages.push(ChatMessage::user(NUDGE));
    Ok(())
}

/// One real template section, not a list of headings or a clamp marker.
pub(super) fn filled(summary: &str) -> bool {
    let mut section = false;
    for line in summary.lines().map(str::trim) {
        if line.starts_with("##") || line.starts_with("# ") {
            section = TEMPLATE.lines().any(|heading| heading == line);
        } else if section && summary_content(line) {
            return true;
        }
    }
    false
}

fn summary_wrapper(tag: &str) -> bool {
    let name = tag.trim_matches('/').trim();
    [
        "template",
        "summary",
        "conversation-checkpoint",
        "recent-context",
    ]
    .iter()
    .any(|known| name.eq_ignore_ascii_case(known))
}

/// Peel only edge decorations for validation. Each step shortens the borrowed
/// slice; a dot inside a version or decimal is not a list delimiter.
fn summary_body(mut body: &str) -> &str {
    while let Some((rest, tag)) = body.strip_suffix('>').and_then(|s| s.rsplit_once('<'))
        && summary_wrapper(tag)
    {
        body = rest.trim_end();
    }
    loop {
        if let Some((tag, rest)) = body.strip_prefix('<').and_then(|s| s.split_once('>'))
            && summary_wrapper(tag)
        {
            body = rest.trim_start();
            continue;
        }
        let suffix = body.trim_start_matches(|c: char| c.is_ascii_digit());
        let item = if suffix.len() < body.len() {
            suffix.strip_prefix(['.', ')'])
        } else {
            body.strip_prefix(['-', '*', '+'])
        };
        if let Some(rest) = item
            && (rest.is_empty()
                || rest.starts_with(char::is_whitespace)
                || rest.starts_with(['<', '[', '(']))
        {
            body = rest.trim_start();
        } else {
            return body;
        }
    }
}

fn summary_content(line: &str) -> bool {
    let body = summary_body(line);
    if body == TRUNCATION_MARKER.trim()
        || body.starts_with("```")
        || body.starts_with("~~~")
        || !body.chars().any(char::is_alphanumeric)
    {
        return false;
    }
    let bare = body.trim_matches(['(', ')', '[', ']', '*', ' ']);
    if ["none", "n/a", "empty", "无", "暂无", "placeholder"]
        .iter()
        .any(|word| bare.eq_ignore_ascii_case(word))
    {
        return false;
    }
    !budget_echo(body)
        && ![FIRST, UPDATE, TEMPLATE, NUDGE, COMPACTION_SYSTEM]
            .iter()
            .any(|prompt| {
                prompt.lines().any(|hint| {
                    hint == line || hint == body || hint.strip_prefix("- ") == Some(body)
                })
            })
}

#[cfg(test)]
mod tests;
