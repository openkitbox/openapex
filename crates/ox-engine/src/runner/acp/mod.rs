//! Stateful ACP execution backend for `ox-engine`.
//!
//! When a session selects a model backed by an `[providers.<name>]` entry with
//! `protocol = "acp"`, [`run_turn`] runs the turn through `ox-acp-client::AcpHub`
//! instead of the stateless HTTP `step` loop, reverse-translating streaming
//! `SessionUpdate`s into standard ox [`SessionEventData`] events.

pub mod permissions;
pub(crate) mod store;
pub(crate) mod translate;

#[cfg(test)]
mod tests;

use std::time::Duration;

use anyhow::Result;
use ox_acp_client::schema::{ContentBlock, ImageContent, StopReason, TextContent};
use ox_acp_client::{AcpConnection, discover_from_config_options};
use ox_schema::event::SessionEventData;
use ox_schema::id;
use ox_schema::message::Message;
use ox_schema::support::{FinishReason, ModelRef, SessionError};
use tokio_util::sync::CancellationToken;

use self::permissions::ActiveAcpTurn;
use self::store::AcpSessionBinding;
use self::translate::AcpTranslator;
use super::drain::{DrainCtx, TurnOutcome};

/// Resolve the underlying `(acp_provider, target_model)` when `model` routes
/// to a configured `protocol = "acp"` provider.
pub(crate) fn resolve_acp_target(ctx: &DrainCtx, model: &ModelRef) -> Option<(String, String)> {
    let routes = ox_llm::config::Routes::new(&ctx.config.llm);
    match routes.resolve(Some(&model.provider_id), &model.id) {
        ox_llm::config::Targets::Explicit(candidates) => candidates.iter().find_map(|candidate| {
            ctx.config
                .llm
                .is_acp_provider(&candidate.provider)
                .then(|| (candidate.provider.clone(), candidate.model.clone()))
        }),
        ox_llm::config::Targets::Endpoint {
            provider,
            model: wire_model,
        } => ctx
            .config
            .llm
            .is_acp_provider(provider)
            .then(|| (provider.to_owned(), wire_model.to_owned())),
        ox_llm::config::Targets::NoRoute => ctx
            .config
            .llm
            .is_acp_provider(&model.provider_id)
            .then(|| (model.provider_id.clone(), model.id.clone())),
    }
}

/// Execute one turn against an external ACP provider.
pub(crate) async fn run_turn(
    ctx: &DrainCtx,
    token: &CancellationToken,
    agent_id: &str,
    model: &ModelRef,
    provider: &str,
    target_model: &str,
) -> Result<TurnOutcome> {
    if token.is_cancelled() {
        return Ok(TurnOutcome::Interrupted);
    }
    let Some(acp_cfg) = ctx.config.llm.acp_provider(provider).cloned() else {
        return Ok(TurnOutcome::Failed(SessionError {
            kind: "unknown".to_owned(),
            message: format!("ACP provider `{provider}` is not configured"),
            status: None,
            response: None,
        }));
    };
    let req_timeout = Duration::from_millis(acp_cfg.timeout.request);
    let conn = match ctx.acp.connect(provider, &ctx.session_id).await {
        Ok(conn) => conn,
        Err(error) => {
            return Ok(TurnOutcome::Failed(SessionError {
                kind: "provider".to_owned(),
                message: format!("ACP provider `{provider}` connection failed: {error}"),
                status: None,
                response: None,
            }));
        }
    };

    let (mut binding, first_turn_instructions) =
        match ensure_remote_session(ctx, &conn, provider, &acp_cfg, req_timeout).await {
            Ok(res) => res,
            Err(error) => {
                return Ok(TurnOutcome::Failed(SessionError {
                    kind: "provider".to_owned(),
                    message: format!("ACP session setup failed for `{provider}`: {error}"),
                    status: None,
                    response: None,
                }));
            }
        };

    sync_session_options(
        ctx,
        &conn,
        &mut binding,
        target_model,
        model.variant.as_deref(),
        req_timeout,
    )
    .await;

    let (mut prompt_blocks, newest_seq) = build_prompt_blocks(ctx, binding.last_synced_seq).await?;
    if prompt_blocks.is_empty() {
        return Ok(TurnOutcome::Ended);
    }
    if let Some(instructions) = first_turn_instructions
        && binding.last_synced_seq == 0
    {
        prompt_blocks.insert(
            0,
            ContentBlock::Text(TextContent::new(format!(
                "<ox_instructions>\n{instructions}\n</ox_instructions>"
            ))),
        );
    }

    let assistant_message_id = id::id("msg");
    let snapshot_start = match ctx.snapshots.as_ref() {
        Some(store) => store.capture_option(&ctx.directory).await,
        None => None,
    };

    let _perm_guard = ctx.acp_permissions.register(
        binding.remote_session_id.clone(),
        ActiveAcpTurn {
            session_id: ctx.session_id.clone(),
            assistant_message_id: assistant_message_id.clone(),
            directory: ctx.directory.clone(),
            config: std::sync::Arc::clone(&ctx.config),
            agent: ctx.agent,
            unattended: ctx.unattended.clone(),
            cancellation: token.clone(),
        },
    );

    ctx.bus
        .publish(SessionEventData::StepStarted {
            session_id: ctx.session_id.clone(),
            assistant_message_id: assistant_message_id.clone(),
            agent: agent_id.to_owned(),
            model: model.clone(),
            snapshot: snapshot_start.clone(),
            started: id::now_millis(),
        })
        .await?;

    let mut sub = conn.subscribe(&binding.remote_session_id);
    let mut translator = AcpTranslator::new(ctx.session_id.clone(), assistant_message_id.clone());

    let prompt_fut = conn.prompt(binding.remote_session_id.clone(), prompt_blocks);
    tokio::pin!(prompt_fut);

    let mut cancelled_sent = false;
    let prompt_result = loop {
        tokio::select! {
            biased;
            () = token.cancelled(), if !cancelled_sent => {
                cancelled_sent = true;
                if let Err(error) = conn.cancel(binding.remote_session_id.clone()) {
                    tracing::warn!(
                        provider,
                        session = %ctx.session_id,
                        error = %error,
                        "failed to send ACP session/cancel"
                    );
                }
            }
            result = &mut prompt_fut => {
                break result;
            }
            maybe_update = sub.recv() => {
                match maybe_update {
                    Some(update) => {
                        publish_translated(ctx, provider, translator.on_update(update)).await?;
                    }
                    None => {
                        // Subscription closed (peer disconnected); let prompt_fut resolve.
                        break prompt_fut.await;
                    }
                }
            }
        }
    };

    // Drain any notifications that were already queued before PromptResponse arrived.
    while let Ok(Some(update)) = tokio::time::timeout(Duration::from_millis(10), sub.recv()).await {
        publish_translated(ctx, provider, translator.on_update(update)).await?;
    }
    drop(sub);

    let (end_snapshot, end_files) = match (ctx.snapshots.as_ref(), snapshot_start.as_ref()) {
        (Some(store), Some(start)) => {
            let end = store.capture_option(&ctx.directory).await;
            let files = match &end {
                Some(end_tree) => store.files(start, end_tree).await.ok(),
                None => None,
            };
            (end, files)
        }
        _ => (None, None),
    };

    match prompt_result {
        Ok(response) if response.stop_reason == StopReason::Cancelled || token.is_cancelled() => {
            let err = SessionError {
                kind: "aborted".to_owned(),
                message: "Step interrupted".to_owned(),
                status: None,
                response: None,
            };
            for event in translator.finish_failed(&err) {
                ctx.bus.publish(event).await?;
            }
            ctx.bus
                .publish(SessionEventData::StepFailed {
                    session_id: ctx.session_id.clone(),
                    assistant_message_id,
                    error: err,
                    finish: None,
                    raw_finish: Some("cancelled".to_owned()),
                    provider_state: None,
                    cost: None,
                    tokens: None,
                    snapshot: end_snapshot,
                    files: end_files,
                })
                .await?;
            Ok(TurnOutcome::Interrupted)
        }
        Ok(response) => {
            for event in translator.finish_ok() {
                ctx.bus.publish(event).await?;
            }
            ctx.bus
                .publish(SessionEventData::StepStreamed {
                    session_id: ctx.session_id.clone(),
                    assistant_message_id: assistant_message_id.clone(),
                })
                .await?;
            let (tokens, cost) = translator.final_usage_and_cost(response.meta.as_ref());
            let (finish, raw_finish) = map_stop_reason(response.stop_reason);
            ctx.bus
                .publish(SessionEventData::StepEnded {
                    session_id: ctx.session_id.clone(),
                    assistant_message_id,
                    finish,
                    raw_finish: Some(raw_finish.to_owned()),
                    provider_state: None,
                    cost,
                    tokens,
                    snapshot: end_snapshot,
                    files: end_files,
                })
                .await?;
            if let Err(error) = store::update_after_turn(
                &ctx.db,
                &ctx.session_id,
                newest_seq,
                binding.remote_model.as_deref(),
                binding.remote_mode.as_deref(),
            )
            .await
            {
                tracing::warn!(
                    session = %ctx.session_id,
                    error = %error,
                    "failed to update acp_session sync watermark"
                );
            }
            Ok(TurnOutcome::Ended)
        }
        Err(error) => {
            let err = SessionError {
                kind: "provider".to_owned(),
                message: format!("ACP prompt failed for `{provider}`: {error}"),
                status: None,
                response: None,
            };
            for event in translator.finish_failed(&err) {
                ctx.bus.publish(event).await?;
            }
            ctx.bus
                .publish(SessionEventData::StepFailed {
                    session_id: ctx.session_id.clone(),
                    assistant_message_id,
                    error: err.clone(),
                    finish: None,
                    raw_finish: Some("error".to_owned()),
                    provider_state: None,
                    cost: None,
                    tokens: None,
                    snapshot: end_snapshot,
                    files: end_files,
                })
                .await?;
            Ok(TurnOutcome::Failed(err))
        }
    }
}

async fn publish_translated(
    ctx: &DrainCtx,
    provider: &str,
    translated: translate::TranslatedUpdate,
) -> Result<()> {
    if let Some(options) = translated.config_options {
        let discovered = discover_from_config_options(provider, &options);
        if !discovered.models.is_empty() {
            ctx.model_catalog
                .update_provider_entries(provider, discovered.models.clone());
        }
        ctx.acp.record_discovered(provider, discovered);
    }
    for event in translated.events {
        ctx.bus.publish(event).await?;
    }
    Ok(())
}

async fn ensure_remote_session(
    ctx: &DrainCtx,
    conn: &AcpConnection,
    provider: &str,
    acp_cfg: &ox_llm::config::AcpProviderConfig,
    timeout: Duration,
) -> Result<(AcpSessionBinding, Option<String>)> {
    let cwd_str = ctx.directory.to_string_lossy().into_owned();
    if let Some(existing) = store::load(&ctx.db, &ctx.session_id).await?
        && existing.provider == provider
        && existing.cwd == cwd_str
    {
        // Try to reattach cleanly if the subprocess restarted or hasn't loaded
        // this session yet. `session/resume` avoids replaying history; fallback
        // to `session/load` (notifications are dropped because no subscriber is
        // registered yet).
        let caps = conn.capabilities();
        let reattached = if caps.session_capabilities.resume.is_some() {
            match conn
                .resume_session(
                    existing.remote_session_id.clone(),
                    ctx.directory.clone(),
                    timeout,
                )
                .await
            {
                Ok(resp) => {
                    if let Some(options) = resp.config_options.as_deref() {
                        record_catalog_options(ctx, provider, options);
                    }
                    true
                }
                Err(error) => {
                    tracing::debug!(
                        provider,
                        remote_session_id = %existing.remote_session_id,
                        error = %error,
                        "ACP session/resume failed; trying load or new session"
                    );
                    false
                }
            }
        } else {
            false
        };
        if reattached {
            return Ok((existing, None));
        }
        if caps.load_session {
            match conn
                .load_session(
                    existing.remote_session_id.clone(),
                    ctx.directory.clone(),
                    timeout,
                )
                .await
            {
                Ok(resp) => {
                    if let Some(options) = resp.config_options.as_deref() {
                        record_catalog_options(ctx, provider, options);
                    }
                    return Ok((existing, None));
                }
                Err(error) => {
                    tracing::warn!(
                        provider,
                        remote_session_id = %existing.remote_session_id,
                        error = %error,
                        "ACP session/load failed; creating a fresh remote session"
                    );
                }
            }
        }
    }

    let shared_prompt = build_shared_system_prompt(ctx, acp_cfg).await?;
    let (session_system_prompt, fallback_first_turn) = if conn.supports_system_prompt_append() {
        (shared_prompt, None)
    } else {
        (None, shared_prompt)
    };

    let response = conn
        .new_session(ctx.directory.clone(), session_system_prompt, timeout)
        .await?;
    let mut remote_model = None;
    if let Some(options) = response.config_options.as_deref() {
        let discovered = record_catalog_options(ctx, provider, options);
        remote_model = discovered.current_model;
    }
    let remote_mode = response
        .modes
        .as_ref()
        .map(|modes| modes.current_mode_id.0.to_string());
    let capabilities_json = serde_json::to_string(conn.capabilities()).ok();
    let binding = AcpSessionBinding {
        session_id: ctx.session_id.clone(),
        provider: provider.to_owned(),
        remote_session_id: response.session_id.0.to_string(),
        cwd: cwd_str,
        remote_model,
        remote_mode,
        capabilities_json,
        last_synced_seq: 0,
    };
    store::upsert(&ctx.db, &binding).await?;
    Ok((binding, fallback_first_turn))
}

async fn build_shared_system_prompt(
    ctx: &DrainCtx,
    acp_cfg: &ox_llm::config::AcpProviderConfig,
) -> Result<Option<String>> {
    let agent = ctx.agent;
    let directory = ctx.directory.clone();
    let home = ctx.home.clone();
    let anchor = ctx.instruction_root.clone();
    let mode = acp_cfg.inject_instructions;
    let extra_prompt = acp_cfg.system_prompt.clone();
    let extra_files = acp_cfg.instruction_files.clone();
    tokio::task::spawn_blocking(move || {
        let (canonical_dir, project_root) = anchor.get_or_compute(&directory);
        crate::prompt::assemble_external_system_prompt(crate::prompt::ExternalPromptParams {
            agent,
            directory: &canonical_dir,
            home: &home,
            project_root: project_root.as_deref(),
            mode,
            extra_prompt: extra_prompt.as_deref(),
            extra_files: &extra_files,
        })
    })
    .await
    .map_err(|error| anyhow::anyhow!("external prompt assembly task failed: {error}"))?
    .map_err(Into::into)
}

fn record_catalog_options(
    ctx: &DrainCtx,
    provider: &str,
    options: &[ox_acp_client::schema::SessionConfigOption],
) -> ox_acp_client::DiscoveredConfig {
    let discovered = discover_from_config_options(provider, options);
    if !discovered.models.is_empty() {
        ctx.model_catalog
            .update_provider_entries(provider, discovered.models.clone());
    }
    ctx.acp.record_discovered(provider, discovered.clone());
    discovered
}

async fn sync_session_options(
    ctx: &DrainCtx,
    conn: &AcpConnection,
    binding: &mut AcpSessionBinding,
    target_model: &str,
    variant: Option<&str>,
    timeout: Duration,
) {
    let discovered = ctx.acp.discovered_config(&binding.provider);
    if target_model != "default" && binding.remote_model.as_deref() != Some(target_model) {
        let option_id = discovered
            .as_ref()
            .and_then(|d| d.model_option_id.clone())
            .unwrap_or_else(|| "model".to_owned());
        match conn
            .set_config_option(
                binding.remote_session_id.clone(),
                option_id,
                target_model.to_owned(),
                timeout,
            )
            .await
        {
            Ok(resp) => {
                record_catalog_options(ctx, &binding.provider, &resp.config_options);
                binding.remote_model = Some(target_model.to_owned());
            }
            Err(error) => {
                tracing::debug!(
                    provider = %binding.provider,
                    model = target_model,
                    error = %error,
                    "ACP model config option update failed; continuing with agent default"
                );
            }
        }
    }

    if let Some(variant) = variant
        .map(str::trim)
        .filter(|v| !v.is_empty() && *v != "default")
        && let Some(effort_id) = discovered.and_then(|d| d.effort_option_id)
        && let Err(error) = conn
            .set_config_option(
                binding.remote_session_id.clone(),
                effort_id,
                variant.to_owned(),
                timeout,
            )
            .await
    {
        tracing::debug!(
            provider = %binding.provider,
            variant,
            error = %error,
            "ACP reasoning effort option update failed"
        );
    }
}

/// Collect newly promoted user/synthetic messages after `after_seq` and convert
/// them into ACP [`ContentBlock`]s.
async fn build_prompt_blocks(ctx: &DrainCtx, after_seq: i64) -> Result<(Vec<ContentBlock>, i64)> {
    let rows = super::step::rows_after_with_seq(&ctx.db, &ctx.session_id, after_seq).await?;
    let mut newest_seq = after_seq;
    let mut blocks: Vec<ContentBlock> = Vec::new();
    for (seq, value) in rows {
        if seq > newest_seq {
            newest_seq = seq;
        }
        let message = super::step::decode_row_owned(value)?;
        match message {
            Message::User { prompt, .. } => {
                let mut text = String::new();
                for skill in prompt.skills.iter().flatten() {
                    if let Some(body) = &skill.text {
                        text.push_str(body);
                    }
                }
                text.push_str(&prompt.text);
                let masked = apply_privacy_text(ctx, &text);
                if !masked.trim().is_empty() {
                    blocks.push(ContentBlock::Text(TextContent::new(masked)));
                }
                for file in prompt.files.iter().flatten() {
                    if let Some(block) = attachment_to_block(file) {
                        blocks.push(block);
                    }
                }
            }
            Message::Synthetic { text, .. } => {
                let masked = apply_privacy_text(ctx, &text);
                if !masked.trim().is_empty() {
                    blocks.push(ContentBlock::Text(TextContent::new(masked)));
                }
            }
            _ => {}
        }
    }
    Ok((blocks, newest_seq))
}

fn apply_privacy_text(ctx: &DrainCtx, text: &str) -> String {
    let Some(privacy) = ctx.config.llm.privacy.as_ref() else {
        return text.to_owned();
    };
    match privacy.mask_text(text) {
        Ok((masked, _)) => masked,
        Err(_) => text.to_owned(),
    }
}

fn attachment_to_block(file: &ox_schema::support::FileAttachment) -> Option<ContentBlock> {
    use ox_schema::support::FileSource;
    if file.mime.starts_with("image/") && !file.data.is_empty() {
        return Some(ContentBlock::Image(ImageContent::new(
            file.data.as_ref().to_owned(),
            file.mime.clone(),
        )));
    }
    let label = match &file.source {
        FileSource::Uri { uri } if !uri.trim().is_empty() => uri.as_str(),
        _ => file.name.as_deref().unwrap_or("file"),
    };
    Some(ContentBlock::Text(TextContent::new(format!(
        "[attached file: {label} ({})]",
        file.mime
    ))))
}

fn map_stop_reason(reason: StopReason) -> (FinishReason, &'static str) {
    match reason {
        StopReason::EndTurn => (FinishReason::Stop, "end_turn"),
        StopReason::MaxTokens => (FinishReason::Length, "max_tokens"),
        StopReason::MaxTurnRequests => (FinishReason::Length, "max_turn_requests"),
        StopReason::Refusal => (FinishReason::ContentFilter, "refusal"),
        StopReason::Cancelled => (FinishReason::Stop, "cancelled"),
        _ => (FinishReason::Unknown, "unknown"),
    }
}
