//! `SubagentTool` detached execution, steer routing, and watcher attachment.

use std::sync::Arc;

use ox_schema::event::SessionEventData;
use ox_schema::permission::Rule;
use ox_schema::support::{ModelRef, Record};
use serde_json::{Value, json};
use tokio::sync::OwnedSemaphorePermit;
use tokio_util::sync::CancellationToken;

use crate::agent::Agent;
use crate::contract::{ExecutionAdmission, ToolContext, ToolOutput};
use crate::jobs::JobStatus;
use crate::session_ops::{SwitchError, switch_agent, switch_model};
use crate::{fail, ok_text};

use super::input::{
    Target, nesting_depth, optional_session_id, requested_agent, requested_model, required,
    resolve_target,
};
use super::registry::{ExistingWatcher, InFlightGuard};
use super::watcher::{WatcherContext, WatcherStart, spawn_completion_watcher};
use super::{
    SPAWN_PREFIX, STEER_PREFIX, SlotError, SubagentHandle, SubagentSpawner, SubagentTool,
    acquire_or_queue, check_cancelled, create_child, enqueue_child_prompt, slot_error_message,
};

pub(super) async fn run(tool: &SubagentTool, ctx: &ToolContext, input: &Value) -> ToolOutput {
    match try_run(tool, ctx, input).await {
        Ok(output) | Err(output) => output,
    }
}

async fn try_run(
    tool: &SubagentTool,
    ctx: &ToolContext,
    input: &Value,
) -> Result<ToolOutput, ToolOutput> {
    let unattended = tool.handle.take_unattended(&ctx.call_id);
    let prompt = required(input, "prompt")?;
    let description = required(input, "description")?;
    let resume_id = optional_session_id(input)?;
    let agent = requested_agent(input)?;
    check_cancelled(&ctx.cancellation)?;

    let depth = nesting_depth(&tool.handle.db, &ctx.session_id)
        .await
        .map_err(|error| fail(format!("Unable to inspect session nesting: {error}")))?;
    if depth >= tool.depth_limit {
        return Err(fail(format!(
            "Subagent depth limit reached ({}). Increase the subagent depth limit to allow nested subagents.",
            tool.depth_limit
        )));
    }

    let spawner =
        tool.handle.spawner().cloned().ok_or_else(|| {
            fail("The subagent runner is not attached; the server is mis-configured")
        })?;
    let explicit_model = match requested_model(input)? {
        Some(model) => Some(
            spawner
                .resolve_model(&model)
                .map_err(|msg| fail(format!("Unable to resolve subagent model: {msg}")))?,
        ),
        None => None,
    };

    let target = resolve_target(&tool.handle.db, &ctx.session_id, resume_id).await?;
    check_cancelled(&ctx.cancellation)?;

    let admission = match spawner.try_admit() {
        Ok(admission) if !tool.handle.stop.is_cancelled() => admission,
        _ => return Err(fail("Subagent execution admission is closed")),
    };

    if let Target::Resume(child_id) = target {
        return run_resume(
            tool,
            ctx,
            &spawner,
            admission,
            ResumeCall {
                child_id,
                agent,
                explicit_model,
                description,
                prompt,
                unattended,
            },
        )
        .await;
    }

    let (permit, queued) = acquire_or_queue(&tool.handle.slots, &ctx.cancellation)?;
    check_cancelled(&ctx.cancellation)?;
    let child_id = create_child(
        &tool.handle,
        &ctx.session_id,
        &description,
        agent.id,
        explicit_model,
    )
    .await
    .map_err(fail)?;
    check_cancelled(&ctx.cancellation)?;

    start_watched_round(
        tool,
        ctx,
        &spawner,
        admission,
        WatchedRound {
            child_id,
            agent_id: agent.id,
            description,
            message_id: ox_schema::id::id("msg"),
            prompt_text: (format!("{SPAWN_PREFIX}{prompt}"), unattended),
            permit,
            queued,
            progress_published: false,
        },
    )
    .await
}

struct ResumeCall {
    child_id: String,
    agent: &'static Agent,
    explicit_model: Option<ModelRef>,
    description: String,
    prompt: String,
    unattended: Option<Vec<Rule>>,
}

async fn run_resume(
    tool: &SubagentTool,
    ctx: &ToolContext,
    spawner: &Arc<dyn SubagentSpawner>,
    admission: ExecutionAdmission,
    call: ResumeCall,
) -> Result<ToolOutput, ToolOutput> {
    switch_agent(
        &tool.handle.db,
        &tool.handle.bus,
        &call.child_id,
        call.agent.id,
    )
    .await
    .map_err(|error| {
        fail(match error {
            SwitchError::SessionNotFound(id) => format!("Subagent session not found: {id}"),
            other => format!("Unable to select child agent: {other}"),
        })
    })?;
    if let Some(model) = call.explicit_model {
        switch_model(&tool.handle.db, &tool.handle.bus, &call.child_id, model)
            .await
            .map_err(|error| {
                fail(match error {
                    SwitchError::SessionNotFound(id) => {
                        format!("Subagent session not found: {id}")
                    }
                    other => format!("Unable to select child model: {other}"),
                })
            })?;
    }
    check_cancelled(&ctx.cancellation)?;

    let mut progress_published = false;
    if tool
        .handle
        .in_flight
        .existing_for(&ctx.session_id, &call.child_id)
        .is_some()
    {
        publish_progress(&tool.handle, ctx, &call.child_id, &call.description).await;
        progress_published = true;
        check_cancelled(&ctx.cancellation)?;
        if let Some(steer_guard) = tool.handle.in_flight.try_attach_steer(
            &ctx.session_id,
            &call.child_id,
            &call.description,
        ) {
            let message_id = ox_schema::id::id("msg");
            let text = format!("{STEER_PREFIX}{}", call.prompt);
            enqueue_child_prompt(
                &tool.handle,
                &call.child_id,
                &message_id,
                text,
                call.unattended,
            )
            .await
            .map_err(|error| fail(format!("Unable to enqueue child prompt: {error}")))?;
            check_cancelled(&ctx.cancellation)?;
            let Some(mode) = steer_guard.mode_if_live() else {
                return Err(fail(slot_error_message(SlotError::Cancelled)));
            };
            if crate::agent::is_review_agent(call.agent.id) {
                ctx.registry
                    .record_review_started(&ctx.session_id, &call.child_id);
            }
            if matches!(mode, ExistingWatcher::Running) {
                spawner
                    .dispatch(&call.child_id, &message_id)
                    .await
                    .map_err(|error| fail(format!("Unable to start child session: {error}")))?;
            }
            drop(steer_guard);
            drop(admission);
            return Ok(background_output(&call.child_id));
        }
    }

    let active = spawner.is_active(&call.child_id);
    let text = if active {
        format!("{STEER_PREFIX}{}", call.prompt)
    } else {
        call.prompt
    };
    let (permit, queued) = if active {
        (None, false)
    } else {
        acquire_or_queue(&tool.handle.slots, &ctx.cancellation)?
    };
    check_cancelled(&ctx.cancellation)?;

    start_watched_round(
        tool,
        ctx,
        spawner,
        admission,
        WatchedRound {
            child_id: call.child_id,
            agent_id: call.agent.id,
            description: call.description,
            message_id: ox_schema::id::id("msg"),
            prompt_text: (text, call.unattended),
            permit,
            queued,
            progress_published,
        },
    )
    .await
}

struct WatchedRound {
    child_id: String,
    agent_id: &'static str,
    description: String,
    message_id: String,
    prompt_text: (String, Option<Vec<Rule>>),
    permit: Option<OwnedSemaphorePermit>,
    queued: bool,
    progress_published: bool,
}

async fn start_watched_round(
    tool: &SubagentTool,
    ctx: &ToolContext,
    spawner: &Arc<dyn SubagentSpawner>,
    admission: ExecutionAdmission,
    round: WatchedRound,
) -> Result<ToolOutput, ToolOutput> {
    if !round.progress_published {
        publish_progress(&tool.handle, ctx, &round.child_id, &round.description).await;
    }
    check_cancelled(&ctx.cancellation)?;

    let in_flight = tool.handle.in_flight.register(
        &ctx.session_id,
        &round.child_id,
        &round.description,
        round.queued,
    );
    tool.handle
        .jobs
        .record_session_parent(&round.child_id, Some(&ctx.session_id));
    let job_generation = tool.handle.jobs.record_running_at(
        &round.child_id,
        &ctx.session_id,
        "subagent",
        &round.description,
        Some(json!({
            "parentSessionID": ctx.session_id.clone(),
            "childSessionID": round.child_id.clone(),
            "agent": round.agent_id,
            "description": round.description.clone(),
        })),
        Some(ctx.directory.to_string_lossy().into_owned()),
    );
    tool.handle
        .jobs
        .register_cancel_with_mode(&round.child_id, {
            let handle = Arc::clone(&tool.handle);
            let child_id = round.child_id.clone();
            Arc::new(move |quiet| handle.cancel_child(&child_id, quiet))
        });
    abort_if_cancelled(
        &tool.handle,
        &ctx.cancellation,
        &in_flight,
        &round.child_id,
        job_generation.generation,
    )?;

    let (text, unattended) = round.prompt_text;
    if let Err(error) = enqueue_child_prompt(
        &tool.handle,
        &round.child_id,
        &round.message_id,
        text,
        unattended,
    )
    .await
    {
        let msg = format!("Unable to enqueue child prompt: {error}");
        tool.handle.jobs.complete(
            &round.child_id,
            job_generation.generation,
            JobStatus::Error,
            Some(&msg),
        );
        return Err(fail(msg));
    }
    abort_if_cancelled(
        &tool.handle,
        &ctx.cancellation,
        &in_flight,
        &round.child_id,
        job_generation.generation,
    )?;

    if crate::agent::is_review_agent(round.agent_id) {
        ctx.registry
            .record_review_started(&ctx.session_id, &round.child_id);
    }

    if !round.queued
        && let Err(error) = spawner.dispatch(&round.child_id, &round.message_id).await
    {
        let msg = format!("Unable to start child session: {error}");
        tool.handle.jobs.complete(
            &round.child_id,
            job_generation.generation,
            JobStatus::Error,
            Some(&msg),
        );
        return Err(fail(msg));
    }
    if ctx.cancellation.is_cancelled() {
        tool.handle.cancel_child(&round.child_id, true);
    }

    let start = if round.queued {
        WatcherStart::Queued {
            inbox_id: round.message_id,
        }
    } else {
        WatcherStart::Running(round.permit)
    };
    drop(admission);
    spawn_completion_watcher(
        Arc::clone(&tool.handle),
        WatcherContext {
            parent_id: ctx.session_id.clone(),
            child_id: round.child_id.clone(),
            in_flight,
            start,
            generation: job_generation,
        },
    );
    Ok(background_output(&round.child_id))
}

fn abort_if_cancelled(
    handle: &SubagentHandle,
    parent_cancel: &CancellationToken,
    in_flight: &InFlightGuard,
    child_id: &str,
    generation: i64,
) -> Result<(), ToolOutput> {
    if !parent_cancel.is_cancelled() && !in_flight.is_cancelled() {
        return Ok(());
    }
    let quiet = parent_cancel.is_cancelled() || in_flight.is_quiet();
    handle.cancel_child(child_id, quiet);
    handle.jobs.complete_with_quiet(
        child_id,
        generation,
        JobStatus::Cancelled,
        Some("subagent cancelled"),
        quiet,
    );
    Err(fail(slot_error_message(SlotError::Cancelled)))
}

async fn publish_progress(
    handle: &SubagentHandle,
    ctx: &ToolContext,
    child_id: &str,
    description: &str,
) {
    let metadata: Record = [
        ("sessionID".to_owned(), json!(child_id)),
        ("description".to_owned(), json!(description)),
    ]
    .into_iter()
    .collect();
    ctx.registry.live_tool_metadata.record(
        &ctx.assistant_message_id,
        &ctx.call_id,
        metadata.clone(),
    );
    let progress = SessionEventData::ToolProgress {
        session_id: ctx.session_id.clone(),
        assistant_message_id: ctx.assistant_message_id.clone(),
        id: ctx.call_id.clone(),
        metadata,
    };
    if let Err(error) = handle.bus.publish(progress).await {
        tracing::warn!(%error, child = %child_id, "subagent progress failed to publish");
    }
}

fn background_output(child_id: &str) -> ToolOutput {
    ok_text(format!(
        "The subagent is working in the background (sessionID: {child_id}). You will receive a <subagent> message when it goes idle, and again after each later round of work.\nDO NOT sleep, poll, proactively check on its progress, or duplicate this subagent's work.\nWork on non-overlapping tasks, or briefly tell the user what you launched and end your response.\nTo send it follow-ups or change its instructions while it runs, call subagent again with this sessionID."
    ))
    .with_metadata(json!({ "sessionID": child_id, "status": "running" }))
}
