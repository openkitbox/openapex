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
use ox_acp_client::schema::{
    AgentCapabilities, AudioContent, BlobResourceContents, ContentBlock, EmbeddedResource,
    EmbeddedResourceResource, HttpHeader, ImageContent, McpServer, McpServerHttp,
    PromptCapabilities, SessionUpdate, StopReason, TextContent, TextResourceContents,
};
use ox_acp_client::{
    AcpConnection, AcpError, DiscoveredConfig, PromptTurnResponse, TurnLease,
    discover_from_session_options,
};
use ox_schema::event::SessionEventData;
use ox_schema::id;
use ox_schema::message::Message;
use ox_schema::support::{FinishReason, ModelRef, MoneyUsd, Record, SessionError, TokenUsage};
use tokio_util::sync::CancellationToken;

use self::permissions::ActiveAcpTurn;
use self::store::AcpSessionBinding;
use self::translate::AcpTranslator;
use super::drain::{DrainCtx, TurnOutcome};

/// Metadata marker on ox-emitted ACP notices so [`build_prompt_blocks`] never
/// forwards internal notices back to the external ACP agent.
pub(crate) const ACP_NOTICE_METADATA_KEY: &str = "acpNotice";

/// Upper bound to wait for `session/prompt` to settle after sending `session/cancel`.
const ACP_CANCEL_SETTLE_TIMEOUT: Duration = Duration::from_secs(5);

/// Bounded async window to drain trailing `session/update` notifications after
/// `PromptResponse` arrives.
const ACP_TAIL_DRAIN_WINDOW: Duration = Duration::from_millis(50);

/// Bounded wait after a cold `session/resume` or `session/load` for a trailing
/// `AvailableCommandsUpdate` notification before concluding `/compact` is unsupported.
const ACP_COLD_REATTACH_COMMANDS_WAIT: Duration = Duration::from_millis(100);
const ACP_COLD_REATTACH_COMMANDS_POLL: Duration = Duration::from_millis(10);

struct AcpTurnTarget<'a> {
    agent_id: &'a str,
    model: &'a ModelRef,
    provider: &'a str,
    acp_cfg: &'a ox_llm::config::AcpProviderConfig,
    target_model: &'a str,
}

enum PromptLoopOutcome {
    Completed(Result<PromptTurnResponse, AcpError>),
    CancelledBeforePrompt,
    CancelTimedOut,
}

struct PromptDriveResult {
    outcome: PromptLoopOutcome,
    received_any_update: bool,
}

enum PromptUpdateSink<'a> {
    Turn {
        ctx: &'a DrainCtx,
        conn: &'a AcpConnection,
        provider: &'a str,
        binding: &'a mut AcpSessionBinding,
        active_model: &'a str,
        translator: &'a mut AcpTranslator,
    },
    Compact {
        ctx: &'a DrainCtx,
        conn: &'a AcpConnection,
        provider: &'a str,
        binding: &'a mut AcpSessionBinding,
        active_model: &'a str,
        translator: &'a mut AcpTranslator,
        summary_text: &'a mut String,
    },
}

impl PromptUpdateSink<'_> {
    fn conn(&self) -> &AcpConnection {
        match self {
            Self::Turn { conn, .. } | Self::Compact { conn, .. } => conn,
        }
    }

    fn provider(&self) -> &str {
        match self {
            Self::Turn { provider, .. } | Self::Compact { provider, .. } => provider,
        }
    }

    fn session_id(&self) -> &str {
        match self {
            Self::Turn { ctx, .. } | Self::Compact { ctx, .. } => &ctx.session_id,
        }
    }

    fn remote_session_id(&self) -> &str {
        match self {
            Self::Turn { binding, .. } | Self::Compact { binding, .. } => {
                &binding.remote_session_id
            }
        }
    }

    async fn handle(&mut self, update: SessionUpdate) -> Result<()> {
        match self {
            Self::Turn {
                ctx,
                conn,
                provider,
                binding,
                active_model,
                translator,
            } => {
                publish_translated(
                    ctx,
                    conn,
                    provider,
                    binding,
                    active_model,
                    translator.on_update(update),
                )
                .await
            }
            Self::Compact {
                ctx,
                conn,
                provider,
                binding,
                active_model,
                translator,
                summary_text,
            } => {
                match update {
                    SessionUpdate::AgentMessageChunk(chunk) => {
                        if let ContentBlock::Text(text) = chunk.content
                            && !text.text.is_empty()
                        {
                            summary_text.push_str(&text.text);
                            ctx.bus
                                .publish(SessionEventData::CompactionDelta {
                                    session_id: ctx.session_id.clone(),
                                    text: text.text,
                                })
                                .await?;
                        }
                    }
                    update @ (SessionUpdate::UsageUpdate(_)
                    | SessionUpdate::ConfigOptionUpdate(_)
                    | SessionUpdate::CurrentModeUpdate(_)
                    | SessionUpdate::AvailableCommandsUpdate(_)) => {
                        let translated = translator.on_update(update);
                        apply_translated_metadata(
                            ctx,
                            conn,
                            provider,
                            binding,
                            active_model,
                            &translated,
                        );
                    }
                    _ => {}
                }
                Ok(())
            }
        }
    }
}

struct AttachedSession {
    binding: AcpSessionBinding,
    discovered: Option<DiscoveredConfig>,
}

/// Prepared remote ACP session ready to execute a `/compact` prompt.
pub(crate) struct PreparedAcpCompact {
    _turn_lease: Option<TurnLease>,
    conn: AcpConnection,
    provider: String,
    target_model: String,
    binding: AcpSessionBinding,
    session_discovered: Option<DiscoveredConfig>,
    req_timeout: Duration,
}

/// Result of checking whether an ACP session can execute remote `/compact`.
pub(crate) enum AcpCompactPlan {
    Ready(Box<PreparedAcpCompact>),
    Unsupported,
}

/// Summary and usage returned by a successful remote ACP `/compact` prompt.
pub(crate) struct AcpCompactResult {
    pub summary: String,
    pub tokens: TokenUsage,
    pub cost: MoneyUsd,
}

struct DetachOnDrop<'a> {
    conn: &'a AcpConnection,
    remote_session_id: &'a str,
    prompt_polled: &'a std::sync::atomic::AtomicBool,
    cancel_on_drop: bool,
    armed: bool,
}

impl DetachOnDrop<'_> {
    fn disarm(&mut self) {
        self.cancel_on_drop = false;
        self.armed = false;
    }
}

impl Drop for DetachOnDrop<'_> {
    fn drop(&mut self) {
        if self.armed {
            if self.cancel_on_drop
                && self
                    .prompt_polled
                    .load(std::sync::atomic::Ordering::Acquire)
            {
                let _ = self.conn.cancel(self.remote_session_id.to_owned());
            }
            self.conn.mark_session_detached(self.remote_session_id);
        }
    }
}

/// Resolve the underlying `(acp_provider, target_model)` when `model` routes
/// to a configured `protocol = "acp"` provider.
pub(crate) fn resolve_acp_target_for_config(
    llm: &ox_llm::config::LlmConfig,
    model: &ModelRef,
) -> Option<(String, String)> {
    let routes = ox_llm::config::Routes::new(llm);
    match routes.resolve(Some(&model.provider_id), &model.id) {
        ox_llm::config::Targets::Explicit(candidates) => candidates
            .first()
            .filter(|candidate| llm.is_acp_provider(&candidate.provider))
            .map(|candidate| (candidate.provider.clone(), candidate.model.clone())),
        ox_llm::config::Targets::Endpoint {
            provider,
            model: wire_model,
        } => llm
            .is_acp_provider(provider)
            .then(|| (provider.to_owned(), wire_model.to_owned())),
        ox_llm::config::Targets::NoRoute => llm
            .is_acp_provider(&model.provider_id)
            .then(|| (model.provider_id.clone(), model.id.clone())),
    }
}

/// Resolve the underlying `(acp_provider, target_model)` for a drain context.
pub(crate) fn resolve_acp_target(ctx: &DrainCtx, model: &ModelRef) -> Option<(String, String)> {
    resolve_acp_target_for_config(&ctx.config.llm, model)
}

/// Map enabled remote HTTP MCP servers from `mcp_cfg` to ACP `McpServer::Http`
/// entries when both provider config and agent capabilities permit forwarding.
fn build_forwarded_mcp_servers(
    acp_cfg: &ox_llm::config::AcpProviderConfig,
    caps: &AgentCapabilities,
    mcp_cfg: &ox_core::config::McpConfig,
) -> Vec<McpServer> {
    if !acp_cfg.forward_mcp || !caps.mcp_capabilities.http {
        return Vec::new();
    }
    mcp_cfg
        .servers
        .iter()
        .filter_map(|(name, server)| match server {
            ox_core::config::McpServerConfig::Remote(remote) if !remote.disabled => {
                let headers: Vec<HttpHeader> = remote
                    .headers
                    .iter()
                    .flatten()
                    .map(|(k, v)| HttpHeader::new(k.clone(), v.clone()))
                    .collect();
                Some(McpServer::Http(
                    McpServerHttp::new(name.clone(), remote.url.clone()).headers(headers),
                ))
            }
            _ => None,
        })
        .collect()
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
    let _turn_lease = ctx.acp.acquire_turn_lease();
    let conn = match ctx.acp.connect(provider, &ctx.session_id).await {
        Ok(conn) => conn,
        Err(error) => {
            tracing::warn!(
                provider,
                session = %ctx.session_id,
                error = %error,
                "ACP provider connection failed"
            );
            return Ok(TurnOutcome::Failed(SessionError {
                kind: "provider".to_owned(),
                message: format!("ACP provider `{provider}` connection failed: {error}"),
                status: None,
                response: None,
            }));
        }
    };

    run_turn_on_connection(
        ctx,
        &conn,
        token,
        AcpTurnTarget {
            agent_id,
            model,
            provider,
            acp_cfg: &acp_cfg,
            target_model,
        },
        ACP_CANCEL_SETTLE_TIMEOUT,
    )
    .await
}

/// Check whether `ctx.session_id` has an existing remote ACP binding whose
/// agent advertises the `compact` slash command, reattaching if needed without
/// creating a fresh empty remote session.
pub(crate) async fn prepare_compact(
    ctx: &DrainCtx,
    session_model: &ModelRef,
    token: &CancellationToken,
) -> std::result::Result<AcpCompactPlan, SessionError> {
    if token.is_cancelled() {
        return Err(compaction_interrupted());
    }
    let Some((provider, target_model)) = resolve_acp_target(ctx, session_model) else {
        return Ok(AcpCompactPlan::Unsupported);
    };
    let Some(acp_cfg) = ctx.config.llm.acp_provider(&provider).cloned() else {
        return Ok(AcpCompactPlan::Unsupported);
    };
    let cwd_str = ctx.directory.to_string_lossy().into_owned();
    let existing = store::load(&ctx.db, &ctx.session_id)
        .await
        .map_err(|error| {
            compaction_error(format!("failed to load ACP session binding: {error}"))
        })?;
    let Some(existing) = existing.filter(|b| b.provider == provider && b.cwd == cwd_str) else {
        return Ok(AcpCompactPlan::Unsupported);
    };
    let turn_lease = ctx.acp.acquire_turn_lease();
    let conn = ctx
        .acp
        .connect(&provider, &ctx.session_id)
        .await
        .map_err(|error| {
            compaction_error(format!(
                "ACP provider `{provider}` connection failed: {error}"
            ))
        })?;
    prepare_compact_on_connection(
        ctx,
        conn,
        Some(turn_lease),
        target_model,
        &acp_cfg,
        existing,
        token,
    )
    .await
}

async fn prepare_compact_on_connection(
    ctx: &DrainCtx,
    conn: AcpConnection,
    turn_lease: Option<TurnLease>,
    target_model: String,
    acp_cfg: &ox_llm::config::AcpProviderConfig,
    existing: AcpSessionBinding,
    token: &CancellationToken,
) -> std::result::Result<AcpCompactPlan, SessionError> {
    let provider = existing.provider.clone();
    let req_timeout = Duration::from_millis(acp_cfg.timeout.request);
    let forwarded_mcp = build_forwarded_mcp_servers(acp_cfg, conn.capabilities(), &ctx.config.mcp);
    let was_already_attached = conn.is_session_attached(&existing.remote_session_id);
    let (binding, session_discovered) = match reattach_existing_session(
        ctx,
        &conn,
        &provider,
        existing,
        &forwarded_mcp,
        req_timeout,
    )
    .await
    {
        Ok(Some(attached)) => (attached.binding, attached.discovered),
        Ok(None) => return Ok(AcpCompactPlan::Unsupported),
        Err(error) => {
            return Err(compaction_error(format!(
                "ACP session reattach failed for `{provider}`: {error}"
            )));
        }
    };

    if !was_already_attached
        && conn
            .attached_session_commands(&binding.remote_session_id)
            .is_empty()
    {
        let deadline = tokio::time::Instant::now() + ACP_COLD_REATTACH_COMMANDS_WAIT;
        while conn.is_alive()
            && conn
                .attached_session_commands(&binding.remote_session_id)
                .is_empty()
            && tokio::time::Instant::now() < deadline
        {
            tokio::select! {
                biased;
                () = token.cancelled() => return Err(compaction_interrupted()),
                () = tokio::time::sleep(ACP_COLD_REATTACH_COMMANDS_POLL) => {}
            }
        }
    }

    let supports_compact = conn
        .attached_session_commands(&binding.remote_session_id)
        .iter()
        .any(|cmd| cmd.eq_ignore_ascii_case("compact"));
    if !supports_compact {
        return Ok(AcpCompactPlan::Unsupported);
    }

    Ok(AcpCompactPlan::Ready(Box::new(PreparedAcpCompact {
        _turn_lease: turn_lease,
        conn,
        provider,
        target_model,
        binding,
        session_discovered,
        req_timeout,
    })))
}

/// Execute `/compact` on an already-prepared remote ACP session.
pub(crate) async fn execute_compact(
    ctx: &DrainCtx,
    prepared: PreparedAcpCompact,
    session_model: &ModelRef,
    token: &CancellationToken,
) -> std::result::Result<AcpCompactResult, SessionError> {
    execute_compact_with_timeout(
        ctx,
        prepared,
        session_model,
        token,
        ACP_CANCEL_SETTLE_TIMEOUT,
    )
    .await
}

async fn execute_compact_with_timeout(
    ctx: &DrainCtx,
    mut prepared: PreparedAcpCompact,
    session_model: &ModelRef,
    token: &CancellationToken,
    cancel_settle_timeout: Duration,
) -> std::result::Result<AcpCompactResult, SessionError> {
    if token.is_cancelled() {
        prepared
            .conn
            .mark_session_detached(&prepared.binding.remote_session_id);
        return Err(compaction_interrupted());
    }

    sync_session_options(
        ctx,
        &prepared.conn,
        &mut prepared.binding,
        prepared.session_discovered.take(),
        &prepared.target_model,
        session_model.variant.as_deref(),
        prepared.req_timeout,
    )
    .await;

    let mut translator = AcpTranslator::new(ctx.session_id.clone(), id::id("cmp"));
    let mut summary_text = String::new();
    let prompt_blocks = vec![ContentBlock::Text(TextContent::new("/compact"))];

    let drive = drive_prompt_session(
        prompt_blocks,
        token,
        cancel_settle_timeout,
        PromptUpdateSink::Compact {
            ctx,
            conn: &prepared.conn,
            provider: &prepared.provider,
            binding: &mut prepared.binding,
            active_model: &prepared.target_model,
            translator: &mut translator,
            summary_text: &mut summary_text,
        },
    )
    .await
    .map_err(|error| compaction_error(format!("ACP compaction failed: {error}")))?;

    match drive.outcome {
        PromptLoopOutcome::Completed(Ok(turn_resp))
            if turn_resp.response.stop_reason == StopReason::Cancelled || token.is_cancelled() =>
        {
            Err(compaction_interrupted())
        }
        PromptLoopOutcome::Completed(Ok(turn_resp)) => {
            let (tokens, cost) = translator.final_usage_and_cost(
                turn_resp.response.meta.as_ref(),
                turn_resp.raw_usage.as_ref(),
            );
            persist_turn_watermark(ctx, &prepared.binding, prepared.binding.last_synced_seq).await;
            let trimmed = summary_text.trim();
            let summary = if trimmed.is_empty() {
                "Compacted by external ACP agent.".to_owned()
            } else {
                trimmed.to_owned()
            };
            Ok(AcpCompactResult {
                summary,
                tokens,
                cost,
            })
        }
        PromptLoopOutcome::CancelledBeforePrompt | PromptLoopOutcome::CancelTimedOut => {
            Err(compaction_interrupted())
        }
        PromptLoopOutcome::Completed(Err(error)) => Err(compaction_error(format!(
            "ACP compaction failed for `{}`: {error}",
            prepared.provider
        ))),
    }
}

fn compaction_interrupted() -> SessionError {
    SessionError {
        kind: "compaction.interrupted".to_owned(),
        message: "Compaction was interrupted".to_owned(),
        status: None,
        response: None,
    }
}

fn compaction_error(message: String) -> SessionError {
    SessionError {
        kind: "compaction.failed".to_owned(),
        message,
        status: None,
        response: None,
    }
}

async fn drive_prompt_session(
    prompt_blocks: Vec<ContentBlock>,
    token: &CancellationToken,
    cancel_settle_timeout: Duration,
    mut sink: PromptUpdateSink<'_>,
) -> Result<PromptDriveResult> {
    let conn = sink.conn().clone();
    let provider = sink.provider().to_owned();
    let session_id = sink.session_id().to_owned();
    let remote_session_id = sink.remote_session_id().to_owned();

    let mut sub = conn.subscribe(&remote_session_id);
    let prompt_polled = std::sync::atomic::AtomicBool::new(false);
    let mut detach_guard = DetachOnDrop {
        conn: &conn,
        remote_session_id: &remote_session_id,
        prompt_polled: &prompt_polled,
        cancel_on_drop: true,
        armed: true,
    };

    let mut received_any_update = false;
    let mut sub_closed = false;
    let outcome = {
        use std::future::Future as _;
        let prompt_fut = conn.prompt(remote_session_id.clone(), prompt_blocks);
        tokio::pin!(prompt_fut);
        let cancel_deadline = tokio::time::sleep(cancel_settle_timeout);
        tokio::pin!(cancel_deadline);
        let mut cancelled_sent = false;

        loop {
            tokio::select! {
                biased;
                () = token.cancelled(), if !cancelled_sent => {
                    if !prompt_polled.load(std::sync::atomic::Ordering::Acquire) {
                        detach_guard.cancel_on_drop = false;
                        break PromptLoopOutcome::CancelledBeforePrompt;
                    }
                    cancelled_sent = true;
                    detach_guard.cancel_on_drop = false;
                    cancel_deadline
                        .as_mut()
                        .reset(tokio::time::Instant::now() + cancel_settle_timeout);
                    if let Err(error) = conn.cancel(remote_session_id.clone()) {
                        tracing::warn!(
                            provider = %provider,
                            session = %session_id,
                            error = %error,
                            "failed to send ACP session/cancel"
                        );
                    }
                }
                () = &mut cancel_deadline, if cancelled_sent => {
                    tracing::warn!(
                        provider = %provider,
                        session = %session_id,
                        remote_session_id = %remote_session_id,
                        timeout_ms = cancel_settle_timeout.as_millis(),
                        "ACP session/cancel settle timed out; detaching remote session"
                    );
                    break PromptLoopOutcome::CancelTimedOut;
                }
                result = std::future::poll_fn(|cx| {
                    prompt_polled.store(true, std::sync::atomic::Ordering::Release);
                    prompt_fut.as_mut().poll(cx)
                }) => {
                    detach_guard.cancel_on_drop = false;
                    break PromptLoopOutcome::Completed(result);
                }
                maybe_update = sub.recv(), if !sub_closed => {
                    match maybe_update {
                        Some(update) => {
                            received_any_update = true;
                            sink.handle(update).await?;
                        }
                        None => {
                            sub_closed = true;
                        }
                    }
                }
            }
        }
    };

    // Drain any notifications already queued before PromptResponse arrived.
    while let Some(update) = sub.try_recv() {
        received_any_update = true;
        sink.handle(update).await?;
    }
    if matches!(outcome, PromptLoopOutcome::Completed(Ok(_))) && !sub_closed {
        tokio::task::yield_now().await;
        while let Ok(Some(update)) = tokio::time::timeout(ACP_TAIL_DRAIN_WINDOW, sub.recv()).await {
            received_any_update = true;
            sink.handle(update).await?;
        }
    }
    if matches!(outcome, PromptLoopOutcome::Completed(Ok(_))) {
        detach_guard.disarm();
    }
    drop(detach_guard);
    drop(sub);

    Ok(PromptDriveResult {
        outcome,
        received_any_update,
    })
}

async fn run_turn_on_connection(
    ctx: &DrainCtx,
    conn: &AcpConnection,
    token: &CancellationToken,
    target: AcpTurnTarget<'_>,
    cancel_settle_timeout: Duration,
) -> Result<TurnOutcome> {
    let AcpTurnTarget {
        agent_id,
        model,
        provider,
        acp_cfg,
        target_model,
    } = target;
    let req_timeout = Duration::from_millis(acp_cfg.timeout.request);

    let (mut binding, first_turn_instructions, session_discovered) =
        match ensure_remote_session(ctx, conn, provider, acp_cfg, req_timeout).await {
            Ok(res) => res,
            Err(error) => {
                tracing::warn!(
                    provider,
                    session = %ctx.session_id,
                    error = %error,
                    "ACP session setup failed"
                );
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
        conn,
        &mut binding,
        session_discovered,
        target_model,
        model.variant.as_deref(),
        req_timeout,
    )
    .await;

    let (mut prompt_blocks, newest_seq) = build_prompt_blocks(
        ctx,
        binding.last_synced_seq,
        &conn.capabilities().prompt_capabilities,
    )
    .await?;
    if token.is_cancelled() {
        conn.mark_session_detached(&binding.remote_session_id);
        return Ok(TurnOutcome::Interrupted);
    }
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

    if token.is_cancelled() {
        conn.mark_session_detached(&binding.remote_session_id);
        let err = SessionError {
            kind: "aborted".to_owned(),
            message: "Step interrupted".to_owned(),
            status: None,
            response: None,
        };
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
                snapshot: None,
                files: None,
            })
            .await?;
        return Ok(TurnOutcome::Interrupted);
    }

    let mut translator = AcpTranslator::new(ctx.session_id.clone(), assistant_message_id.clone());
    let PromptDriveResult {
        outcome: prompt_outcome,
        received_any_update,
    } = drive_prompt_session(
        prompt_blocks,
        token,
        cancel_settle_timeout,
        PromptUpdateSink::Turn {
            ctx,
            conn,
            provider,
            binding: &mut binding,
            active_model: target_model,
            translator: &mut translator,
        },
    )
    .await?;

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

    match prompt_outcome {
        PromptLoopOutcome::Completed(Ok(turn_resp))
            if turn_resp.response.stop_reason == StopReason::Cancelled || token.is_cancelled() =>
        {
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
            persist_turn_watermark(ctx, &binding, newest_seq).await;
            Ok(TurnOutcome::Interrupted)
        }
        PromptLoopOutcome::Completed(Ok(turn_resp)) => {
            for event in translator.finish_ok() {
                ctx.bus.publish(event).await?;
            }
            ctx.bus
                .publish(SessionEventData::StepStreamed {
                    session_id: ctx.session_id.clone(),
                    assistant_message_id: assistant_message_id.clone(),
                })
                .await?;
            let (tokens, cost) = translator.final_usage_and_cost(
                turn_resp.response.meta.as_ref(),
                turn_resp.raw_usage.as_ref(),
            );
            let (finish, raw_finish) = map_stop_reason(turn_resp.response.stop_reason);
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
            persist_turn_watermark(ctx, &binding, newest_seq).await;
            Ok(TurnOutcome::Ended)
        }
        PromptLoopOutcome::CancelledBeforePrompt => {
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
        PromptLoopOutcome::CancelTimedOut => {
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
            if received_any_update {
                persist_turn_watermark(ctx, &binding, newest_seq).await;
            }
            Ok(TurnOutcome::Interrupted)
        }
        PromptLoopOutcome::Completed(Err(error)) => {
            tracing::warn!(
                provider,
                session = %ctx.session_id,
                remote_session_id = %binding.remote_session_id,
                error = %error,
                "ACP session/prompt failed"
            );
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
            if received_any_update {
                persist_turn_watermark(ctx, &binding, newest_seq).await;
            }
            Ok(TurnOutcome::Failed(err))
        }
    }
}

async fn persist_turn_watermark(ctx: &DrainCtx, binding: &AcpSessionBinding, newest_seq: i64) {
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
}

fn apply_translated_metadata(
    ctx: &DrainCtx,
    conn: &AcpConnection,
    provider: &str,
    binding: &mut AcpSessionBinding,
    active_model: &str,
    translated: &translate::TranslatedUpdate,
) {
    if let Some(options) = translated
        .config_options
        .as_deref()
        .filter(|options| !options.is_empty())
    {
        let discovered = record_catalog_options(
            ctx,
            provider,
            options,
            &[],
            &conn.capabilities().prompt_capabilities,
        );
        if let Some(model) = discovered.current_model.as_ref() {
            binding.remote_model = Some(model.clone());
        }
        if let Some(mode) = discovered.current_mode.as_ref() {
            binding.remote_mode = Some(mode.clone());
        }
        conn.update_session_config(&binding.remote_session_id, discovered);
    }
    if let Some(mode) = translated.current_mode.as_ref() {
        binding.remote_mode = Some(mode.clone());
        conn.update_session_mode(&binding.remote_session_id, mode.clone());
    }
    if let Some(commands) = translated.available_commands.as_ref() {
        conn.update_session_commands(&binding.remote_session_id, commands.clone());
    }
    if let Some(window) = translated.context_window
        && window > 0
    {
        let model_id = binding.remote_model.as_deref().unwrap_or(active_model);
        if ctx
            .model_catalog
            .update_provider_model_context(provider, model_id, window)
        {
            let dir = ctx.directory.to_string_lossy();
            ctx.bus
                .broadcast_ephemeral("model.updated", serde_json::json!({}), Some(dir.as_ref()));
        }
    }
}

async fn publish_translated(
    ctx: &DrainCtx,
    conn: &AcpConnection,
    provider: &str,
    binding: &mut AcpSessionBinding,
    active_model: &str,
    translated: translate::TranslatedUpdate,
) -> Result<()> {
    apply_translated_metadata(ctx, conn, provider, binding, active_model, &translated);
    for event in translated.events {
        ctx.bus.publish(event).await?;
    }
    Ok(())
}

fn resolve_setup_mode(
    conn: &AcpConnection,
    remote_session_id: &str,
    modes: Option<&ox_acp_client::schema::SessionModeState>,
    discovered: Option<&DiscoveredConfig>,
) -> Option<String> {
    conn.attached_session_mode(remote_session_id)
        .or_else(|| {
            modes
                .map(|m| m.current_mode_id.0.trim().to_owned())
                .filter(|mode| !mode.is_empty())
        })
        .or_else(|| discovered.and_then(|d| d.current_mode.clone()))
}

async fn reattach_existing_session(
    ctx: &DrainCtx,
    conn: &AcpConnection,
    provider: &str,
    mut existing: AcpSessionBinding,
    forwarded_mcp: &[McpServer],
    timeout: Duration,
) -> Result<Option<Box<AttachedSession>>> {
    if conn.is_session_attached(&existing.remote_session_id) {
        let session_discovered = conn.attached_session_config(&existing.remote_session_id);
        if let Some(model) = session_discovered
            .as_ref()
            .and_then(|d| d.current_model.as_ref())
        {
            existing.remote_model = Some(model.clone());
        }
        if let Some(mode) = conn
            .attached_session_mode(&existing.remote_session_id)
            .or_else(|| {
                session_discovered
                    .as_ref()
                    .and_then(|d| d.current_mode.clone())
            })
        {
            existing.remote_mode = Some(mode);
        }
        return Ok(Some(Box::new(AttachedSession {
            binding: existing,
            discovered: session_discovered,
        })));
    }

    // Reattach when the subprocess restarted or the session was detached.
    // `session/resume` avoids replaying history; fallback to `session/load`
    // only on live non-transport errors. Fail closed unless the peer
    // explicitly reports `-32002` (`RESOURCE_NOT_FOUND`) or advertises
    // neither `resume` nor `load`.
    let caps = conn.capabilities();
    let supports_resume = caps.session_capabilities.resume.is_some();
    let supports_load = caps.load_session;

    if supports_resume {
        match conn
            .resume_session(
                existing.remote_session_id.clone(),
                ctx.directory.clone(),
                forwarded_mcp.to_vec(),
                timeout,
            )
            .await
        {
            Ok(resp) => {
                let live_discovered = resp
                    .config_options
                    .as_deref()
                    .filter(|options| !options.is_empty())
                    .map(|options| {
                        record_catalog_options(
                            ctx,
                            provider,
                            options,
                            &resp.available_models,
                            &conn.capabilities().prompt_capabilities,
                        )
                    });
                if let Some(model) = live_discovered
                    .as_ref()
                    .and_then(|discovered| discovered.current_model.as_ref())
                {
                    existing.remote_model = Some(model.clone());
                }
                if let Some(mode) = resolve_setup_mode(
                    conn,
                    &existing.remote_session_id,
                    resp.modes.as_ref(),
                    live_discovered.as_ref(),
                ) {
                    existing.remote_mode = Some(mode);
                }
                return Ok(Some(Box::new(AttachedSession {
                    binding: existing,
                    discovered: live_discovered,
                })));
            }
            Err(error) => {
                tracing::warn!(
                    provider,
                    remote_session_id = %existing.remote_session_id,
                    error = %error,
                    "ACP session/resume failed"
                );
                if error.is_transport_or_timeout() || !conn.is_alive() {
                    return Err(error.into());
                }
                if !supports_load {
                    if error.is_session_not_found() {
                        tracing::warn!(
                            provider,
                            remote_session_id = %existing.remote_session_id,
                            "ACP remote session not found on resume; creating a fresh remote session"
                        );
                    } else {
                        return Err(error.into());
                    }
                }
            }
        }
    }

    if supports_load {
        match conn
            .load_session(
                existing.remote_session_id.clone(),
                ctx.directory.clone(),
                forwarded_mcp.to_vec(),
                timeout,
            )
            .await
        {
            Ok(resp) => {
                let live_discovered = resp
                    .config_options
                    .as_deref()
                    .filter(|options| !options.is_empty())
                    .map(|options| {
                        record_catalog_options(
                            ctx,
                            provider,
                            options,
                            &resp.available_models,
                            &conn.capabilities().prompt_capabilities,
                        )
                    });
                if let Some(model) = live_discovered
                    .as_ref()
                    .and_then(|discovered| discovered.current_model.as_ref())
                {
                    existing.remote_model = Some(model.clone());
                }
                if let Some(mode) = resolve_setup_mode(
                    conn,
                    &existing.remote_session_id,
                    resp.modes.as_ref(),
                    live_discovered.as_ref(),
                ) {
                    existing.remote_mode = Some(mode);
                }
                return Ok(Some(Box::new(AttachedSession {
                    binding: existing,
                    discovered: live_discovered,
                })));
            }
            Err(error) => {
                tracing::warn!(
                    provider,
                    remote_session_id = %existing.remote_session_id,
                    error = %error,
                    "ACP session/load failed"
                );
                if error.is_session_not_found() {
                    tracing::warn!(
                        provider,
                        remote_session_id = %existing.remote_session_id,
                        "ACP remote session not found on load; creating a fresh remote session"
                    );
                } else {
                    return Err(error.into());
                }
            }
        }
    }

    Ok(None)
}

async fn ensure_remote_session(
    ctx: &DrainCtx,
    conn: &AcpConnection,
    provider: &str,
    acp_cfg: &ox_llm::config::AcpProviderConfig,
    timeout: Duration,
) -> Result<(AcpSessionBinding, Option<String>, Option<DiscoveredConfig>)> {
    let cwd_str = ctx.directory.to_string_lossy().into_owned();
    let forwarded_mcp = build_forwarded_mcp_servers(acp_cfg, conn.capabilities(), &ctx.config.mcp);
    let existing = store::load(&ctx.db, &ctx.session_id).await?;
    let had_existing_binding = existing.is_some();

    if let Some(existing) = existing
        && existing.provider == provider
        && existing.cwd == cwd_str
        && let Some(attached) =
            reattach_existing_session(ctx, conn, provider, existing, &forwarded_mcp, timeout)
                .await?
    {
        return Ok((attached.binding, None, attached.discovered));
    }

    if !had_existing_binding
        && conn.capabilities().session_capabilities.fork.is_some()
        && let Some((parent, copied_seq)) =
            store::load_fork_eligible_head(&ctx.db, &ctx.session_id, provider, &cwd_str).await?
    {
        match conn
            .fork_session(
                parent.remote_session_id.clone(),
                ctx.directory.clone(),
                forwarded_mcp.clone(),
                timeout,
            )
            .await
        {
            Ok(resp) => {
                let live_discovered = resp
                    .config_options
                    .as_deref()
                    .filter(|options| !options.is_empty())
                    .map(|options| {
                        record_catalog_options(
                            ctx,
                            provider,
                            options,
                            &resp.available_models,
                            &conn.capabilities().prompt_capabilities,
                        )
                    });
                let remote_session_id = resp.session_id.0.to_string();
                let remote_model = live_discovered
                    .as_ref()
                    .and_then(|discovered| discovered.current_model.clone());
                let remote_mode = resolve_setup_mode(
                    conn,
                    &remote_session_id,
                    resp.modes.as_ref(),
                    live_discovered.as_ref(),
                );
                let capabilities_json = serde_json::to_string(conn.capabilities()).ok();
                let binding = AcpSessionBinding {
                    session_id: ctx.session_id.clone(),
                    provider: provider.to_owned(),
                    remote_session_id,
                    cwd: cwd_str,
                    remote_model,
                    remote_mode,
                    capabilities_json,
                    last_synced_seq: copied_seq,
                };
                store::upsert(&ctx.db, &binding).await?;
                return Ok((binding, None, live_discovered));
            }
            Err(error) => {
                tracing::warn!(
                    provider,
                    session = %ctx.session_id,
                    parent_remote_session_id = %parent.remote_session_id,
                    error = %error,
                    "ACP session/fork failed; falling back to new_session"
                );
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
        .new_session(
            ctx.directory.clone(),
            session_system_prompt,
            forwarded_mcp,
            timeout,
        )
        .await?;
    let live_discovered = response
        .config_options
        .as_deref()
        .filter(|options| !options.is_empty())
        .map(|options| {
            record_catalog_options(
                ctx,
                provider,
                options,
                &response.available_models,
                &conn.capabilities().prompt_capabilities,
            )
        });
    let remote_session_id = response.session_id.0.to_string();
    let remote_model = live_discovered
        .as_ref()
        .and_then(|discovered| discovered.current_model.clone());
    let remote_mode = resolve_setup_mode(
        conn,
        &remote_session_id,
        response.modes.as_ref(),
        live_discovered.as_ref(),
    );
    let capabilities_json = serde_json::to_string(conn.capabilities()).ok();
    let binding = AcpSessionBinding {
        session_id: ctx.session_id.clone(),
        provider: provider.to_owned(),
        remote_session_id,
        cwd: cwd_str,
        remote_model,
        remote_mode,
        capabilities_json,
        last_synced_seq: 0,
    };
    store::upsert(&ctx.db, &binding).await?;
    Ok((binding, fallback_first_turn, live_discovered))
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
    available_models: &[String],
    prompt_caps: &PromptCapabilities,
) -> DiscoveredConfig {
    let discovered =
        discover_from_session_options(provider, options, available_models, Some(prompt_caps));
    if !discovered.models.is_empty() {
        ctx.model_catalog.merge_provider_options(
            provider,
            discovered.current_model.as_deref(),
            discovered.models.clone(),
            discovered.per_model_reasoning_known,
        );
    }
    let hub_discovered = if !discovered.per_model_reasoning_known {
        let mut merged = discovered.clone();
        if let Some(existing) = ctx.acp.discovered_config(provider) {
            if merged.model_option_id.is_none() {
                merged.model_option_id = existing.model_option_id;
            }
            if merged.effort_option_id.is_none() {
                merged.effort_option_id = existing.effort_option_id;
            }
        }
        merged
    } else {
        discovered.clone()
    };
    ctx.acp.record_discovered(provider, hub_discovered);
    discovered
}

async fn sync_session_options(
    ctx: &DrainCtx,
    conn: &AcpConnection,
    binding: &mut AcpSessionBinding,
    session_discovered: Option<DiscoveredConfig>,
    target_model: &str,
    variant: Option<&str>,
    timeout: Duration,
) {
    let mut session_config = session_discovered;
    let provider_fallback = ctx.acp.discovered_config(&binding.provider);
    if target_model != "default" && binding.remote_model.as_deref() != Some(target_model) {
        let option_id = session_config
            .as_ref()
            .or(provider_fallback.as_ref())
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
                if !resp.config_options.is_empty() {
                    let updated = record_catalog_options(
                        ctx,
                        &binding.provider,
                        &resp.config_options,
                        &[],
                        &conn.capabilities().prompt_capabilities,
                    );
                    if let Some(mode) = updated.current_mode.as_ref() {
                        binding.remote_mode = Some(mode.clone());
                    }
                    session_config = Some(updated);
                } else if let Some(cfg) = session_config.as_mut() {
                    cfg.current_model = Some(target_model.to_owned());
                    cfg.current_effort = None;
                    cfg.effort_values.clear();
                    conn.update_session_config(&binding.remote_session_id, cfg.clone());
                }
                binding.remote_model = Some(target_model.to_owned());
            }
            Err(error) => {
                tracing::warn!(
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
        && let Some(effort_id) = session_config
            .as_ref()
            .or(provider_fallback.as_ref())
            .and_then(|d| d.effort_option_id.as_deref())
            .map(str::to_owned)
    {
        if let Some(discovered) = session_config.as_ref() {
            if !discovered.effort_values.is_empty()
                && !discovered.effort_values.iter().any(|v| v == variant)
            {
                tracing::warn!(
                    provider = %binding.provider,
                    model = target_model,
                    variant,
                    supported = ?discovered.effort_values,
                    "ACP reasoning effort variant is not supported by selected model; skipping"
                );
                return;
            }
            if discovered.current_effort.as_deref() == Some(variant) {
                return;
            }
        }
        match conn
            .set_config_option(
                binding.remote_session_id.clone(),
                effort_id,
                variant.to_owned(),
                timeout,
            )
            .await
        {
            Ok(resp) => {
                if !resp.config_options.is_empty() {
                    let _ = record_catalog_options(
                        ctx,
                        &binding.provider,
                        &resp.config_options,
                        &[],
                        &conn.capabilities().prompt_capabilities,
                    );
                } else if let Some(cfg) = session_config.as_mut() {
                    cfg.current_effort = Some(variant.to_owned());
                    conn.update_session_config(&binding.remote_session_id, cfg.clone());
                }
            }
            Err(error) => {
                tracing::warn!(
                    provider = %binding.provider,
                    model = target_model,
                    variant,
                    error = %error,
                    "ACP reasoning effort option update failed"
                );
            }
        }
    }
}

/// Collect newly promoted user/synthetic messages after `after_seq` and convert
/// them into ACP [`ContentBlock`]s.
async fn build_prompt_blocks(
    ctx: &DrainCtx,
    after_seq: i64,
    prompt_caps: &PromptCapabilities,
) -> Result<(Vec<ContentBlock>, i64)> {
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
                    if let Some(block) = attachment_to_block(file, prompt_caps) {
                        blocks.push(block);
                    }
                }
            }
            Message::Synthetic { text, metadata, .. } => {
                if is_acp_notice(metadata.as_ref()) {
                    continue;
                }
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

fn is_acp_notice(metadata: Option<&Record>) -> bool {
    metadata
        .and_then(|map| map.get(ACP_NOTICE_METADATA_KEY))
        .and_then(serde_json::Value::as_bool)
        == Some(true)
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

fn is_text_mime(mime: &str) -> bool {
    let lower = mime.to_ascii_lowercase();
    lower.starts_with("text/")
        || matches!(
            lower.as_str(),
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/typescript"
                | "application/yaml"
                | "application/x-yaml"
                | "application/toml"
                | "application/sql"
                | "application/xhtml+xml"
        )
        || lower.ends_with("+json")
        || lower.ends_with("+xml")
}

fn attachment_to_block(
    file: &ox_schema::support::FileAttachment,
    prompt_caps: &PromptCapabilities,
) -> Option<ContentBlock> {
    use base64::Engine as _;
    use ox_schema::support::FileSource;

    let mime_base = file
        .mime
        .split(';')
        .next()
        .map(str::trim)
        .unwrap_or(file.mime.as_str());

    if mime_base.starts_with("image/") {
        if prompt_caps.image && !file.data.is_empty() {
            return Some(ContentBlock::Image(ImageContent::new(
                file.data.as_ref().to_owned(),
                file.mime.clone(),
            )));
        }
    } else if mime_base.starts_with("audio/") {
        if prompt_caps.audio && !file.data.is_empty() {
            return Some(ContentBlock::Audio(AudioContent::new(
                file.data.as_ref().to_owned(),
                file.mime.clone(),
            )));
        }
    } else if prompt_caps.embedded_context && !file.data.is_empty() {
        let uri = match &file.source {
            FileSource::Uri { uri } if !uri.trim().is_empty() => uri.clone(),
            _ => format!("file:///{}", file.name.as_deref().unwrap_or("attachment")),
        };
        if is_text_mime(mime_base)
            && let Ok(bytes) =
                base64::engine::general_purpose::STANDARD.decode(file.data.as_bytes())
            && let Ok(text) = String::from_utf8(bytes)
        {
            return Some(ContentBlock::Resource(EmbeddedResource::new(
                EmbeddedResourceResource::TextResourceContents(
                    TextResourceContents::new(text, uri).mime_type(file.mime.clone()),
                ),
            )));
        }
        return Some(ContentBlock::Resource(EmbeddedResource::new(
            EmbeddedResourceResource::BlobResourceContents(
                BlobResourceContents::new(file.data.as_ref().to_owned(), uri)
                    .mime_type(file.mime.clone()),
            ),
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
