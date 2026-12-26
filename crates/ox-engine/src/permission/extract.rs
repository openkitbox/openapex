//! Pure extraction of permission action/resources/save from a tool call.
//! Arguments are borrowed; only the extracted strings are allocated.

use std::path::Path;

use anyhow::{Result, anyhow};
use ox_tools::agent::Mode;
use serde_json::Value;

use super::shell;

/// One tool call's permission surface. `save` empty means the client must not
/// offer "Always" (upstream `save: undefined`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extraction {
    pub action: &'static str,
    pub resources: Vec<String>,
    pub save: Vec<String>,
}

/// Extract a built-in tool call. `None` marks tools that are never gated;
/// unrecognized tools fail closed as `action = "unknown"`, resource `*`, no
/// saved pattern. An MCP tool (`is_mcp`) is identified by its registered name
/// instead of by a naming convention.
#[must_use]
pub fn extract(
    tool: &str,
    input: &Value,
    directory: &Path,
    is_mcp: bool,
    owner_session: Option<&str>,
) -> Option<Extraction> {
    if is_mcp {
        return Some(extract_mcp(tool));
    }
    match tool {
        "shell" => Some(shell_call(input)),
        "write" | "edit" => Some(path_call("edit", input, directory)),
        "patch" => Some(patch_call(input, directory)),
        "read" => Some(path_call("read", input, directory)),
        "glob" | "grep" => Some(field_call("read", input, "pattern", &["*"])),
        "webfetch" => Some(field_call("webfetch", input, "url", &["*"])),
        "subagent" => Some(subagent_call(input)),
        "skill" => Some(skill_call(input)),
        "question" | "todowrite" | "todo" | "capability_search" => None,
        "automation_create" => Some(automation_create_call(input, owner_session)),
        "automation_update" if !input.get("action").is_some() => None,
        "automation_update" => Some(automation_update_call(input, owner_session)),
        "automation_list" | "automation_pause" | "automation_resume" | "automation_delete"
        | "automation" => None,
        _ => Some(fail_closed()),
    }
}

/// MCP tools are registered under their own names; the action is always
/// `mcp` and the tool name is the resource, so rules can target a tool
/// without depending on the server's naming convention.
#[must_use]
pub fn extract_mcp(tool: &str) -> Extraction {
    if tool.trim().is_empty() {
        return fail_closed();
    }
    Extraction {
        action: "mcp",
        resources: vec![tool.to_owned()],
        save: vec!["*".to_owned()],
    }
}

/// Stable exact resource for an automation definition. The resource binds the
/// operation, action kind and target, so a receipt cannot be reused for a
/// different automation mutation.
#[must_use]
pub fn automation_resource(operation: &str, action: &str, target: Option<&str>) -> String {
    let target = target.unwrap_or("none");
    format!("automation/{operation}/{action}/{target}")
}

fn automation_tool_resource(base: &str, tool: &str) -> String {
    format!("{base}/tool/{tool}")
}

pub fn automation_resources(
    operation: &str,
    kind: &str,
    target: Option<&str>,
    code: Option<&str>,
) -> Result<Vec<String>> {
    let base = automation_resource(operation, kind, target);
    let mut resources = vec![base.clone()];
    if kind == "code" {
        let code = code.ok_or_else(|| anyhow!("code action is missing code"))?;
        let scanned = ox_codemode::scan::scan(code).map_err(|error| anyhow!(error))?;
        resources.extend(
            scanned
                .tools
                .iter()
                .map(|tool| automation_tool_resource(&base, tool)),
        );
    }
    Ok(resources)
}

fn automation_create_call(input: &Value, owner_session: Option<&str>) -> Extraction {
    let Some(action) = input.get("action").and_then(Value::as_object) else {
        return fail_closed();
    };
    let Some(kind) = action.get("type").and_then(Value::as_str) else {
        return fail_closed();
    };
    if !matches!(kind, "prompt" | "code" | "shell") {
        return fail_closed();
    }
    let target = action
        .get("to")
        .and_then(Value::as_object)
        .and_then(|target| {
            target
                .get("session")
                .or_else(|| target.get("subagent"))
                .and_then(Value::as_str)
        })
        .or(owner_session);
    let resources = match automation_resources(
        "create",
        kind,
        target,
        action.get("code").and_then(Value::as_str),
    ) {
        Ok(resources) => resources,
        Err(_) => return fail_closed(),
    };
    Extraction {
        action: "automation_create",
        save: resources.clone(),
        resources,
    }
}

fn automation_update_call(input: &Value, owner_session: Option<&str>) -> Extraction {
    let Some(action) = input.get("action").and_then(Value::as_object) else {
        return fail_closed();
    };
    let Some(kind) = action.get("type").and_then(Value::as_str) else {
        return fail_closed();
    };
    if !matches!(kind, "prompt" | "code" | "shell") {
        return fail_closed();
    }
    let target = action
        .get("to")
        .and_then(Value::as_object)
        .and_then(|target| {
            target
                .get("session")
                .or_else(|| target.get("subagent"))
                .and_then(Value::as_str)
        })
        .or(owner_session);
    let resources = match automation_resources(
        "update",
        kind,
        target,
        action.get("code").and_then(Value::as_str),
    ) {
        Ok(resources) => resources,
        Err(_) => return fail_closed(),
    };
    Extraction {
        action: "automation_update",
        save: resources.clone(),
        resources,
    }
}

fn fail_closed() -> Extraction {
    Extraction {
        action: "unknown",
        resources: vec!["*".to_owned()],
        save: Vec::new(),
    }
}

fn shell_call(input: &Value) -> Extraction {
    let command = input.get("command").and_then(Value::as_str).unwrap_or("");
    let call = shell::analyze(command);
    Extraction {
        action: "shell",
        resources: call.resources,
        save: call.save,
    }
}

fn field_call(action: &'static str, input: &Value, key: &str, save: &[&str]) -> Extraction {
    match input.get(key).and_then(Value::as_str) {
        Some(value) if !value.trim().is_empty() => Extraction {
            action,
            resources: vec![value.to_owned()],
            save: save.iter().map(|pattern| (*pattern).to_owned()).collect(),
        },
        _ => fail_closed(),
    }
}

fn subagent_call(input: &Value) -> Extraction {
    if input.get("read_only").is_some() {
        return fail_closed();
    }
    let Some(trimmed) = input
        .get("agent")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|agent| !agent.is_empty())
    else {
        return fail_closed();
    };
    let resource = match ox_tools::agent::get_ignore_ascii_case(trimmed) {
        Some(agent) if agent.mode == Mode::Subagent => agent.id.to_owned(),
        _ => trimmed.to_owned(),
    };
    Extraction {
        action: "subagent",
        resources: vec![resource],
        save: vec!["*".to_owned()],
    }
}

fn skill_call(input: &Value) -> Extraction {
    ["id", "name"]
        .into_iter()
        .filter_map(|key| input.get(key).and_then(Value::as_str))
        .find(|id| !id.trim().is_empty())
        .map_or_else(fail_closed, |id| Extraction {
            action: "skill",
            resources: vec![id.to_owned()],
            save: vec![id.to_owned()],
        })
}

fn path_call(action: &'static str, input: &Value, directory: &Path) -> Extraction {
    match input.get("path").and_then(Value::as_str) {
        Some(path) if !path.trim().is_empty() => {
            let resource = resource_of(directory, path);
            let save = match action {
                "edit" => vec![resource.clone()],
                _ => vec!["*".to_owned()],
            };
            Extraction {
                action,
                resources: vec![resource],
                save,
            }
        }
        _ => fail_closed(),
    }
}

fn patch_call(input: &Value, directory: &Path) -> Extraction {
    let Some(text) = input.get("patchText").and_then(Value::as_str) else {
        return fail_closed();
    };
    let mut resources = Vec::new();
    for line in text.lines() {
        for prefix in ["*** Add File: ", "*** Delete File: ", "*** Update File: "] {
            if let Some(path) = line.strip_prefix(prefix) {
                let resource = resource_of(directory, path.trim());
                if !resources.contains(&resource) {
                    resources.push(resource);
                }
            }
        }
    }
    if resources.is_empty() {
        return fail_closed();
    }
    Extraction {
        action: "edit",
        save: resources.clone(),
        resources,
    }
}

/// Lexical slash-form path relative to the session directory. No filesystem
/// access or symlink resolution is involved.
fn resource_of(directory: &Path, path: &str) -> String {
    let candidate = Path::new(path);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        directory.join(candidate)
    };
    ox_tools::resource_of(directory, &joined)
}

#[cfg(test)]
mod tests;
