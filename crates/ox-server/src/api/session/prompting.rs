use anyhow::Result;
use salvo::prelude::*;
use serde::Deserialize;
use std::path::Path;

use ox_schema::id;
use ox_schema::inbox::{Delivery, Item, UserPayload};
use ox_schema::support::SkillAttachment;

use super::inbox::{AdmitError, AdmitKind, ReconcileError, info_id, reconcile_or_admit};
use super::response::{
    conflict_error, invalid_request, invalid_request_field, parse_body, session_not_found,
    skill_not_found, unknown_error,
};
use super::session_row::load_session;
use crate::api::{attachment, state};

enum PromptPrepareError {
    SkillNotFound(String),
    InvalidFiles(String),
    Other(anyhow::Error),
}

// ---------------------------------------------------------------------------
// session.prompt — POST /api/session/{sessionID}/prompt
// ---------------------------------------------------------------------------

/// Request body of `session.prompt` (OpenAPI `PromptInput`): the prompt
/// fields plus admission controls. `delivery` defaults to `steer` upstream.
#[derive(Default, Deserialize)]
struct PromptBody {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    files: Option<Vec<ox_schema::support::FileInput>>,
    #[serde(default)]
    agents: Option<Vec<ox_schema::support::AgentAttachment>>,
    #[serde(default)]
    skills: Option<Vec<ox_schema::support::SkillAttachment>>,
    #[serde(default)]
    metadata: Option<ox_schema::support::Record>,
    #[serde(default)]
    delivery: Option<ox_schema::inbox::Delivery>,
    #[serde(default)]
    resume: Option<bool>,
}

/// Resolve prompt skill attachments against an already-discovered skill set
/// (upstream `SessionPrompt.prepare`): ids become `{id, name, text}` with the
/// `<skill_content>` envelope, the first occurrence of an id carries the body
/// and later duplicates do not (upstream's de-dup), and an unknown id fails
/// the whole request with `SkillNotFoundError`.
///
/// Lookup is by id only — a display name in the `id` slot is an unknown id —
/// and touches no filesystem beyond a per-skill companion scan: discovery is
/// the caller's, one scan per admission answers every id here.
///
/// The returned `Err` id becomes a 404 `SkillNotFoundError`, which therefore
/// means either "no such skill" or "the skill exists but could not be read":
/// discovery skips unreadable roots and files, so both fail closed alike.
fn resolve_skills(
    skills: &[ox_tools::skills::Skill],
    requested: Option<Vec<SkillAttachment>>,
) -> Result<Option<Vec<SkillAttachment>>, String> {
    let Some(requested) = requested else {
        return Ok(None);
    };
    if requested.is_empty() {
        return Ok(None);
    }
    // Resolved id -> display name, in first-occurrence order (upstream's
    // `prepared` map): a repeat emits its name but never the body again.
    let mut prepared: Vec<(String, String)> = Vec::with_capacity(requested.len());
    let mut resolved: Vec<SkillAttachment> = Vec::with_capacity(requested.len());
    for attachment in requested {
        let id = attachment.id;
        let mention = attachment.mention;
        if let Some((_, name)) = prepared.iter().find(|(known, _)| *known == id) {
            resolved.push(SkillAttachment {
                id,
                name: Some(name.clone()),
                text: None,
                mention,
            });
            continue;
        }
        let Some(skill) =
            ox_tools::skills::prepare_from(skills, &id, &ox_core::config::user_home())
        else {
            return Err(id);
        };
        prepared.push((skill.id.clone(), skill.name.clone()));
        resolved.push(SkillAttachment {
            id: skill.id,
            name: Some(skill.name),
            text: Some(skill.text),
            mention,
        });
    }
    Ok(Some(resolved))
}

#[handler] // operation_id: session.prompt
pub(crate) async fn prompt(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(app) = state(depot, res) else {
        return;
    };
    let Some(session_id) = req.param::<String>("sessionID") else {
        invalid_request(res, "Missing sessionID");
        return;
    };
    let Some(body) = parse_body::<PromptBody>(req, res).await else {
        return;
    };
    let Some(text) = body.text else {
        invalid_request(res, "Missing text");
        return;
    };
    let session = match load_session(&app.db, &session_id).await {
        Ok(Some(session)) => session,
        Ok(None) => {
            session_not_found(res, &session_id);
            return;
        }
        Err(error) => {
            unknown_error(res, &error);
            return;
        }
    };
    let message_id = body.id.unwrap_or_else(|| id::id("msg"));
    let delivery = body.delivery.unwrap_or(Delivery::Steer);
    let resume = body.resume;
    let requested_skills = body.skills;
    let requested_files = body.files;
    let requested_agents = body.agents;
    let requested_metadata = body.metadata;
    let session_directory = session.directory;
    let runtime = std::sync::Arc::clone(&app.runtime);

    // First admission only: skills resolve against the session's directory
    // (upstream `SessionPrompt.prepare`, which runs after the inbox reconcile).
    // A replay returns the stored payload without scanning skills or reading
    // attachments.
    let info = match reconcile_or_admit(
        &app.db,
        &app.bus,
        &session_id,
        &message_id,
        AdmitKind::User,
        delivery,
        || async move {
            let discovered = if requested_skills
                .as_ref()
                .is_some_and(|skills| !skills.is_empty())
            {
                ox_tools::skills::discover(Path::new(&session_directory))
            } else {
                Vec::new()
            };
            let skills = resolve_skills(&discovered, requested_skills)
                .map_err(PromptPrepareError::SkillNotFound)?;
            // Upstream materializes `uri` inputs into stored attachments at
            // admission; file reads are blocking, so they run off the reactor.
            let files = match requested_files {
                Some(inputs) if !inputs.is_empty() => {
                    match runtime
                        .own_blocking(move || attachment::materialize(inputs))
                        .await
                    {
                        Ok(Ok(files)) => Some(files),
                        Ok(Err(error)) => {
                            tracing::debug!(label = %error.label, "prompt attachment rejected");
                            return Err(PromptPrepareError::InvalidFiles(error.message));
                        }
                        Err(error) => return Err(PromptPrepareError::Other(error)),
                    }
                }
                _ => None,
            };
            let payload = UserPayload {
                prompt: ox_schema::support::Prompt {
                    text,
                    files,
                    agents: requested_agents,
                    skills,
                },
                metadata: requested_metadata,
            };
            Ok(Item::User { payload, delivery })
        },
    )
    .await
    {
        Ok(outcome) => outcome.into_info(),
        Err(ReconcileError::Admit(AdmitError::Conflict)) => {
            conflict_error(
                res,
                &format!(
                    "Prompt message ID conflicts with an existing durable record: {message_id}"
                ),
                &message_id,
            );
            return;
        }
        Err(ReconcileError::Prepare(PromptPrepareError::SkillNotFound(skill))) => {
            skill_not_found(res, &skill);
            return;
        }
        Err(ReconcileError::Prepare(PromptPrepareError::InvalidFiles(message))) => {
            invalid_request_field(res, &message, "files");
            return;
        }
        Err(
            ReconcileError::Prepare(PromptPrepareError::Other(error))
            | ReconcileError::Admit(AdmitError::Other(error)),
        ) => {
            unknown_error(res, &error);
            return;
        }
    };

    // Upstream wakes the session unless `resume` is explicitly false.
    if resume != Some(false)
        && let Err(error) = app.runner.dispatch(&session_id, info_id(&info)).await
    {
        unknown_error(res, &error);
        return;
    }
    res.render(Json(DataEnvelope { data: &info }));
}

/// `{"data": …}` around a borrowed value, so a prompt response does not copy
/// the payload (attachments can be megabytes) into a `serde_json::Value`.
#[derive(serde::Serialize)]
struct DataEnvelope<'a, T> {
    data: &'a T,
}
