//! Session generate — ported from upstream
//! `packages/core/src/session/generate.ts` (`SessionGenerate.generate`):
//! "Generates text from current Session context without mutating the Session."
//!
//! This is the server half of the TUI's `/btw` side question
//! (`feature-plugins/prompt/btw.tsx` → `client.session.generate`). It is a
//! one-shot sibling of a step: the request carries the context layers a normal
//! step sends (system[0] static, system[1] keyed instructions, the
//! magic-context head, the wire tail, any pending append-only context update,
//! then the caller's prompt as the final user message). The answer is not persisted as a
//! transcript message; its usage is
//! recorded in the session totals. No tool loop runs (upstream notes that a tool
//! call "would surface as an empty answer"). Deliberate safety deviation:
//! tool calls and incomplete completions return an error rather than an empty
//! or truncated answer.
//!
//! Instruction decisions share the live path's pure preview: frozen initial
//! bytes plus any currently needed delta, without publishing or applying it.
//! A persisted baseline is loaded so system[1] and the budget's frozen byte
//! count match the session's live prefix; there is no KV write or event, though
//! `load_for_read` may populate the in-process baseline map. Equality is defined
//! only for the same sources/history/head snapshot; the caller's final prompt
//! and live automatic recall intentionally differ.

use std::sync::Arc;

use anyhow::Result;

use ox_llm::chat_completions::wire::{ChatMessage, ChatRequest};
use ox_schema::support::{Finite, MoneyUsd, TokenUsage};

use super::Inner;

use super::context_updates;
use super::drain::DrainCtx;
use super::instructions;
use super::step::usage;
use super::step::usage::RequestKind;
use super::wire_prefix::WireLayout;

/// The owned result of one transient session generation request.
#[derive(Debug, PartialEq)]
pub struct GenerateResult {
    pub text: String,
    pub tokens: TokenUsage,
    pub cost: MoneyUsd,
}

/// Answer `prompt` from the session's current context. Read-only: the session
/// transcript, the persisted instruction baseline and the event log are untouched.
pub(super) async fn run(inner: &Inner, session_id: &str, prompt: &str) -> Result<GenerateResult> {
    let svc = inner.live.current();
    let (agent, model) =
        super::resolve_selection(&inner.db, session_id, &svc.config, &svc.model_catalog).await?;
    if let Some((provider, _)) = super::acp::resolve_acp_target_for_config(&svc.config.llm, &model)
    {
        anyhow::bail!(
            "session.generate (/btw) is not supported for external ACP provider `{provider}`"
        );
    }
    let ctx = DrainCtx {
        tasks: inner.tasks.clone(),
        session_id: session_id.to_owned(),
        agent,
        directory: super::session_directory(&inner.db, session_id, &inner.directory).await,
        home: inner.home.clone(),
        config: Arc::clone(&svc.config),
        db: inner.db.clone(),
        bus: inner.bus.clone(),
        chat: Arc::clone(&svc.chat),
        tools: svc.tools_for(agent),
        model_catalog: Arc::clone(&svc.model_catalog),
        mcp: Arc::clone(&svc.mcp),
        acp: Arc::clone(&svc.acp),
        acp_permissions: Arc::clone(&inner.acp_permissions),
        live: Arc::clone(&inner.live),
        generation: svc.generation,
        instruction_baselines: Arc::clone(&inner.instruction_baselines),
        historian_ladder: Arc::clone(&inner.historian_ladder),
        checkpoint_failures: Arc::clone(&inner.checkpoint_failures),
        calibrations: Arc::clone(&inner.calibrations),
        cache_ledger: Arc::clone(&inner.cache_ledger),
        permissions: Arc::clone(&inner.permissions),
        unattended: None,
        // The session handle's cached git-toplevel anchor (the same slot the
        // busy period's steps use); no live registry entry keeps a fresh,
        // unused cache.
        instruction_root: match inner.sessions.get(session_id) {
            Some(handle) => handle.instruction_root.clone(),
            None => super::InstructionRootCache::default(),
        },
        fold_in_flight: match inner.sessions.get(session_id) {
            Some(handle) => Arc::clone(&handle.fold_in_flight),
            None => Arc::new(std::sync::atomic::AtomicBool::new(false)),
        },
        fold_done: match inner.sessions.get(session_id) {
            Some(handle) => Arc::clone(&handle.fold_done),
            None => Arc::new(tokio::sync::Notify::new()),
        },
        relief: match inner.sessions.get(session_id) {
            Some(handle) => Arc::clone(&handle.relief),
            None => Arc::new(super::output_budget::ReliefActive::new()),
        },
        snapshots: crate::snapshot::store_for(
            &super::session_directory(&inner.db, session_id, &inner.directory).await,
        )
        .await,
    };

    let system_static = ctx.system_static();
    let observed = ctx.observe_sources().await?;
    instructions::load_for_read(&ctx.db, &ctx.instruction_baselines, session_id).await;
    let budget = ctx.budget_for(&model, system_static.len());
    let (head_m0, head_m1, context_snapshot, rows) = ctx.preview_context(budget, &model).await?;

    // Shared admission rejects BudgetExceeded before constructing a preview;
    // unlike transient Unavailable it cannot fall back to prior instructions.
    let preview = {
        let baselines = super::lock(&ctx.instruction_baselines);
        instructions::preview(&observed, &rows, baselines.get(session_id))?
    };
    let head_start = 1 + usize::from(!preview.initial.is_empty());
    let head_len = [head_m0.as_deref(), head_m1.as_deref()]
        .iter()
        .flatten()
        .count();
    let mut messages = super::step::build_chat_messages(
        &system_static,
        &preview.initial,
        &[head_m0.as_deref(), head_m1.as_deref()],
        &rows,
    );
    let update =
        (!preview.deltas.is_empty()).then(|| instructions::render_updates(&preview.deltas));
    let mut layers = super::request_budget::Layers {
        system_static: system_static.len(),
        frozen: preview.initial.len(),
        m0: head_m0.as_ref().map_or(0, String::len),
        m1: head_m1.as_ref().map_or(0, String::len),
        context_snapshot: 0,
        delta: update.as_ref().map_or(0, String::len),
        ..Default::default()
    };
    instructions::insert_update(&mut messages, update);
    // Read-only preview of the append-only context update the live path would
    // deliver next: compute it against the durable baseline, but never publish
    // a row or write `kv`. The caller's prompt stays the final message.
    if let Some(plan) =
        context_updates::preview(&ctx.db, session_id, context_snapshot.as_deref(), &rows).await
    {
        layers.context_snapshot = plan.text.len();
        messages.push(ChatMessage::user(plan.text));
    }
    messages.push(ChatMessage::user(prompt));

    let mut request = ChatRequest::new(model.id.clone(), messages);
    let layout = WireLayout::new(head_start, head_len, None, request.messages.len());
    // A side question still belongs to the session whose context it reads.
    request.set_routing_session_id(session_id);
    request.tools = ctx.tools.definitions_shared();
    request.apply_reasoning_effort(model.variant.as_deref());
    let _bill = super::request_budget::apply(&ctx, &mut request, &model.provider_id, layers)?;
    let diagnostic =
        ctx.cache_ledger
            .observe_wire(session_id, RequestKind::Generate, &request, &layout);
    usage::log_wire_diagnostic(session_id, RequestKind::Generate, &diagnostic);
    let completion = crate::completion::collect_with_deltas(
        &ctx.chat,
        &request,
        Some(&model.provider_id),
        |_| std::future::ready(Ok(())),
    )
    .await?;
    let usage = completion.usage;
    let tokens = crate::runner::step::usage::generated_attempt_tokens(
        &ctx,
        &model.provider_id,
        &model.id,
        &request,
        usage,
    );
    let cost = usage.and_then(|usage| usage.cost).unwrap_or(Finite::Int(0));
    Ok(GenerateResult {
        text: completion.text,
        tokens,
        cost,
    })
}
