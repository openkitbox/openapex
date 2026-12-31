//! Wire schema, fail-closed input parsing, and target session validation for `subagent`.

use ox_db::Db;
use ox_schema::support::ModelRef;
use ox_schema::wire::ToolDef;
use serde_json::Value;

use crate::agent::{Agent, Mode};
use crate::contract::ToolOutput;
use crate::{fail, invalid_arguments, object_param, param};

/// Safety fuse for the ancestor walk: a `parent_id` chain that does not
/// terminate within this many hops is corrupt (a cycle) and fails closed.
const MAX_DEPTH_WALK: usize = 32;

/// Validated target of a `subagent` invocation.
pub(super) enum Target {
    Resume(String),
    New,
}

pub(super) fn subagent_definition() -> ToolDef {
    ToolDef::function(
        "subagent",
        "Spawn a child session, delegate a prompt to it, and wait for its final reply. The child has its own context window and transcript; only its final message returns to this conversation. The output includes a sessionID you can pass back later to continue that specific conversation with the subagent. New child sessions start with fresh context, so include all relevant context and instructions when you don't pass a sessionID.\n\n\
             Subagents always run in the background: the call returns immediately with a sessionID, and you receive a <subagent> message when it goes idle, including after later work. Do not sleep, poll, or proactively check on its progress.\n\n\
             Several subagent calls in one turn run in parallel, up to a server-wide limit of active subagents. Passing the sessionID of a subagent that is still running joins its current run. Set agent=\"explore\" for exploration or review that must not change anything; the child then cannot run shell or edit files. Set agent=\"designer\" for product, interaction or visual design direction and review (read-only, no implementation code).\n\n\
             When to use: an isolated research or exploration burst whose intermediate steps would flood this context (read a broad area, then summarize), an independent subtask that needs the full toolkit but not this conversation's history, or a design-direction review that needs an independent design lens.\n\
             When NOT to use: a question a single read or grep answers (do it directly), work that needs the parent's context, or several rounds of back-and-forth — the child gets one prompt and answers once.",
        object_param(
            vec![
                (
                    "prompt",
                    param(
                        "string",
                        "Complete, self-contained instructions for the child.",
                    ),
                ),
                (
                    "description",
                    param(
                        "string",
                        "Short label for this delegation, shown in the transcript.",
                    ),
                ),
                (
                    "sessionID",
                    param(
                        "string",
                        "Continue a specific previous subagent conversation by passing its sessionID. Calls without a sessionID start a new conversation.",
                    ),
                ),
                (
                    "agent",
                    param(
                        "string",
                        "The type of specialized agent to use for this task. If the user asks for a subagent by a name that is not one of the available subagents, they most likely mean a model: pick a suitable agent and pass the name through the model parameter instead.",
                    ),
                ),
                (
                    "model",
                    param(
                        "string",
                        "NEVER set this unless the user explicitly asks for a particular model or variant. It must be a chat model; image and decision models cannot run subagents. The value is written as `providerID/modelID`, or `providerID/modelID#variant` to include a variant. Do not guess the ID: look the model up with the models tool first.",
                    ),
                ),
            ],
            &["agent", "prompt", "description"],
        ),
    )
}

pub(super) fn required(input: &Value, key: &str) -> Result<String, ToolOutput> {
    match input.get(key) {
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(text.clone()),
        Some(Value::String(_)) | None => Err(invalid_arguments(
            "subagent",
            &[(key, format!("Missing string field `{key}`"))],
            input,
        )),
        Some(other) => Err(invalid_arguments(
            "subagent",
            &[(key, format!("Expected a string, got {other}"))],
            input,
        )),
    }
}

pub(super) fn optional_session_id(input: &Value) -> Result<Option<String>, ToolOutput> {
    match input.get("sessionID") {
        Some(Value::String(id)) if !id.trim().is_empty() => Ok(Some(id.clone())),
        Some(Value::String(_)) | None => Ok(None),
        Some(other) => Err(invalid_arguments(
            "subagent",
            &[("sessionID", format!("Expected a string, got {other}"))],
            input,
        )),
    }
}

fn available_subagents() -> String {
    let ids: Vec<&str> = crate::agent::all()
        .iter()
        .filter(|agent| agent.mode == Mode::Subagent)
        .map(|agent| agent.id)
        .collect();
    ids.join(", ")
}

/// Resolve and validate the requested subagent role, failing closed on any
/// missing, blank, non-string, unknown, primary, or legacy `read_only` input.
pub(super) fn requested_agent(input: &Value) -> Result<&'static Agent, ToolOutput> {
    if input.get("read_only").is_some() {
        return Err(invalid_arguments(
            "subagent",
            &[(
                "read_only",
                "`read_only` was removed; pass `agent: \"explore\"` for a read-only subagent"
                    .to_owned(),
            )],
            input,
        ));
    }
    let given = match input.get("agent") {
        Some(Value::String(id)) if !id.trim().is_empty() => id.trim(),
        Some(Value::String(_) | Value::Null) | None => {
            return Err(invalid_arguments(
                "subagent",
                &[("agent", "Missing string field `agent`".to_owned())],
                input,
            ));
        }
        Some(other) => {
            return Err(invalid_arguments(
                "subagent",
                &[("agent", format!("Expected a string, got {other}"))],
                input,
            ));
        }
    };
    match crate::agent::get_ignore_ascii_case(given) {
        Some(agent) if agent.mode == Mode::Subagent => Ok(agent),
        Some(_) => {
            let available = available_subagents();
            Err(invalid_arguments(
                "subagent",
                &[(
                    "agent",
                    format!("Agent `{given}` cannot run as a subagent; available: {available}"),
                )],
                input,
            ))
        }
        None => {
            let available = available_subagents();
            Err(invalid_arguments(
                "subagent",
                &[(
                    "agent",
                    format!("Unknown agent `{given}`; available: {available}"),
                )],
                input,
            ))
        }
    }
}

/// A validated `providerID/modelID[#variant]` reference from the subagent wire.
pub(super) fn parse_model_ref(raw: &str) -> Result<ModelRef, String> {
    let (base, variant) = match raw.split_once('#') {
        Some((base, variant))
            if !base.is_empty() && !variant.is_empty() && !variant.contains('#') =>
        {
            (base, Some(variant.to_owned()))
        }
        Some(_) => {
            return Err(
                "Model must use `providerID/modelID#variant` with non-empty parts".to_owned(),
            );
        }
        None => (raw, None),
    };
    let mut parts = base.split('/');
    let provider_id = parts.next().unwrap_or_default();
    let id = parts.next().unwrap_or_default();
    if provider_id.is_empty() || id.is_empty() || parts.next().is_some() {
        return Err("Model must use `providerID/modelID` with exactly one `/`".to_owned());
    }
    Ok(ModelRef {
        id: id.to_owned(),
        provider_id: provider_id.to_owned(),
        variant,
    })
}

pub(super) fn requested_model(input: &Value) -> Result<Option<ModelRef>, ToolOutput> {
    let Some(value) = input.get("model") else {
        return Ok(None);
    };
    let Value::String(raw) = value else {
        return Err(invalid_arguments(
            "subagent",
            &[("model", format!("Expected a string, got {value}"))],
            input,
        ));
    };
    if raw.trim().is_empty() {
        return Err(invalid_arguments(
            "subagent",
            &[("model", "Missing string field `model`".to_owned())],
            input,
        ));
    }
    parse_model_ref(raw)
        .map(Some)
        .map_err(|message| invalid_arguments("subagent", &[("model", message)], input))
}

pub(super) async fn nesting_depth(db: &Db, session_id: &str) -> Result<usize, String> {
    let conn = db.acquire().await.map_err(|error| error.to_string())?;
    let mut stmt = conn
        .prepare("SELECT parent_id FROM session_v2 WHERE id = ?1")
        .await
        .map_err(|error| error.to_string())?;
    let mut current = session_id.to_owned();
    let mut depth = 0usize;
    while depth < MAX_DEPTH_WALK {
        let Some(row) = ox_db::optional(&mut stmt, (current.clone(),))
            .await
            .map_err(|error| error.to_string())?
        else {
            break;
        };
        let Some(parent) = row
            .get::<Option<String>>(0)
            .map_err(|error| error.to_string())?
        else {
            break;
        };
        depth += 1;
        current = parent;
    }
    if depth >= MAX_DEPTH_WALK {
        return Err(format!(
            "session parent chain does not terminate within {MAX_DEPTH_WALK} hops (corrupt cycle?)"
        ));
    }
    Ok(depth)
}

pub(super) async fn resolve_target(
    db: &Db,
    parent_session_id: &str,
    resume_id: Option<String>,
) -> Result<Target, ToolOutput> {
    let Some(id) = resume_id else {
        return match parent_exists(db, parent_session_id).await {
            Ok(true) => Ok(Target::New),
            Ok(false) => Err(fail(format!("Unknown parent session: {parent_session_id}"))),
            Err(error) => Err(fail(format!("Unable to load parent session: {error}"))),
        };
    };
    match load_session_parent(db, &id).await {
        Ok(None) => Err(fail(format!("Subagent session not found: {id}"))),
        Ok(Some(parent)) if parent.as_deref() != Some(parent_session_id) => Err(fail(format!(
            "Session {id} is not a child of the current session"
        ))),
        Ok(Some(_)) => Ok(Target::Resume(id)),
        Err(error) => Err(fail(format!("Unable to load subagent session: {error}"))),
    }
}

pub(super) async fn parent_exists(db: &Db, session_id: &str) -> Result<bool, String> {
    Ok(load_session_parent(db, session_id).await?.is_some())
}

async fn load_session_parent(db: &Db, session_id: &str) -> Result<Option<Option<String>>, String> {
    let conn = db.acquire().await.map_err(|error| error.to_string())?;
    let mut stmt = conn
        .prepare("SELECT parent_id FROM session_v2 WHERE id = ?1")
        .await
        .map_err(|error| error.to_string())?;
    let Some(row) = ox_db::optional(&mut stmt, (session_id,))
        .await
        .map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    let parent_id = row
        .get::<Option<String>>(0)
        .map_err(|error| error.to_string())?;
    Ok(Some(parent_id))
}

pub(super) async fn load_session_agent(
    db: &Db,
    session_id: &str,
) -> Result<Option<String>, String> {
    let conn = db.acquire().await.map_err(|error| error.to_string())?;
    let mut stmt = conn
        .prepare("SELECT agent FROM session_v2 WHERE id = ?1")
        .await
        .map_err(|error| error.to_string())?;
    let Some(row) = ox_db::optional(&mut stmt, (session_id,))
        .await
        .map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    row.get::<Option<String>>(0)
        .map_err(|error| error.to_string())
}
