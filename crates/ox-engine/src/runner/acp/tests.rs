use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use base64::Engine as _;
use ox_acp_client::schema::{
    AgentCapabilities, AvailableCommand, AvailableCommandsUpdate, ContentBlock, ContentChunk, Cost,
    CurrentModeUpdate, EmbeddedResourceResource, ForkSessionResponse, LoadSessionResponse,
    McpCapabilities, McpServer, NewSessionResponse, PromptCapabilities, ResumeSessionResponse,
    SessionCapabilities, SessionConfigOption, SessionConfigOptionCategory,
    SessionConfigSelectOption, SessionForkCapabilities, SessionId, SessionMode, SessionModeId,
    SessionModeState, SessionNotification, SessionResumeCapabilities, SessionUpdate,
    SetSessionConfigOptionResponse, TextContent, ToolCall, ToolCallId, ToolCallStatus,
    ToolCallUpdate, ToolCallUpdateFields, ToolKind, UsageUpdate,
};
use ox_acp_client::{AcpConnection, AcpHub};
use ox_core::config::{Config, McpLocalConfig, McpRemoteConfig, McpServerConfig};
use ox_core::event_bus::EventBus;
use ox_db::Db;
use ox_llm::chat_completions::router::EndpointRouter;
use ox_llm::config::{
    AcpInstructionMode, AcpPermissionMode, AcpProviderConfig, AcpTimeoutConfig, CandidateConfig,
    ModelRouteConfig, Protocol, ProviderConfig,
};
use ox_llm::model_catalog::ModelCatalog;
use ox_schema::event::SessionEventData;
use ox_schema::inbox::{Delivery, Item, SyntheticPayload, UserPayload};
use ox_schema::message::{AssistantContent, CompactionReason, Message, ToolState};
use ox_schema::support::{
    FileAttachment, FileSource, FinishReason, Finite, ForkBoundary, LocationRef, ModelRef, Prompt,
};
use ox_tools::agent;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::store::{self, AcpSessionBinding};
use super::translate::AcpTranslator;
use super::{
    AcpCompactPlan, AcpTurnTarget, attachment_to_block, build_forwarded_mcp_servers,
    build_prompt_blocks, ensure_remote_session, prepare_compact_on_connection,
    run_turn_on_connection, sync_session_options,
};
use crate::runner::compaction::{BudgetFold, run_visible_acp_plan};
use crate::runner::drain::{DrainCtx, TurnOutcome};
use crate::runner::{
    AcpPermissionBridge, Chat, InstructionRootCache, Live, Runner, RunnerParts, ServiceSet,
    ToolRegistry,
};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "ox-acp-test-{prefix}-{}-{}",
            std::process::id(),
            ox_schema::id::id("tmp")
        ));
        std::fs::create_dir_all(&path).expect("create test temp dir");
        let canonical = path.canonicalize().unwrap_or(path);
        Self { path: canonical }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn acp_provider_cfg(request_timeout_ms: u64) -> AcpProviderConfig {
    AcpProviderConfig {
        command: vec!["/bin/true".to_owned()],
        environment: BTreeMap::new(),
        cwd: None,
        process_mode: ox_llm::config::AcpProcessMode::Shared,
        permission_mode: AcpPermissionMode::AutoAllow,
        inject_instructions: AcpInstructionMode::None,
        system_prompt: None,
        instruction_files: Vec::new(),
        timeout: AcpTimeoutConfig {
            startup: 5_000,
            request: request_timeout_ms,
        },
        probe_models: false,
        forward_mcp: false,
        models: Vec::new(),
    }
}

async fn make_drain_ctx(
    dir: &Path,
    session_id: &str,
    provider: &str,
    acp_cfg: AcpProviderConfig,
) -> Result<DrainCtx> {
    let db = Db::open_in_memory().await?;
    let bus = EventBus::new(db.clone());
    bus.publish(SessionEventData::SessionCreated {
        session_id: session_id.to_owned(),
        project_id: "proj-1".to_owned(),
        location: LocationRef {
            directory: dir.display().to_string(),
            workspace_id: None,
        },
        subpath: None,
        parent_id: None,
        slug: session_id.to_owned(),
        title: None,
        agent: Some("apex".to_owned()),
        model: None,
        metadata: None,
        permissions: None,
        version: "1".to_owned(),
    })
    .await?;

    let mut config = Config::default();
    config.magic_context.enabled = false;
    config.magic_context.dreamer_enabled = false;
    config
        .llm
        .acp_providers
        .insert(provider.to_owned(), acp_cfg);
    let config = Arc::new(config);
    let chat: Arc<dyn Chat> = Arc::new(EndpointRouter::from_config(&config.llm)?);
    let model_catalog = ModelCatalog::new(&config.llm);
    let mcp = Arc::new(ox_mcp::Hub::empty());
    let acp_permissions = Arc::new(AcpPermissionBridge::new());
    let acp = Arc::new(AcpHub::new(
        dir.to_path_buf(),
        config.llm.acp_providers.clone(),
        None,
    ));
    let tools = Arc::new(ToolRegistry::new());
    let live = Arc::new(Live::new(ServiceSet {
        config: Arc::clone(&config),
        chat: Arc::clone(&chat),
        model_catalog: Arc::clone(&model_catalog),
        mcp: Arc::clone(&mcp),
        acp: Arc::clone(&acp),
        tools: Arc::clone(&tools),
        embedder: None,
    }));
    let stop = CancellationToken::new();
    let permissions = Arc::new(crate::permission::PermissionService::new(
        db.clone(),
        bus.clone(),
        stop,
    ));

    Ok(DrainCtx {
        session_id: session_id.to_owned(),
        agent: agent::get("apex").expect("apex builtin agent"),
        directory: dir.to_path_buf(),
        home: dir.to_path_buf(),
        config,
        db,
        bus,
        chat,
        tools,
        model_catalog,
        mcp,
        acp,
        acp_permissions,
        live,
        generation: 0,
        instruction_baselines: Default::default(),
        historian_ladder: Default::default(),
        checkpoint_failures: Default::default(),
        calibrations: Default::default(),
        cache_ledger: Default::default(),
        permissions,
        unattended: None,
        instruction_root: InstructionRootCache::default(),
        fold_in_flight: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        fold_done: Arc::new(Notify::new()),
        relief: Arc::new(crate::runner::output_budget::ReliefActive::new()),
        tasks: crate::runner::tasks::Tasks::default(),
        snapshots: None,
    })
}

async fn push_user_message(ctx: &DrainCtx, inbox_id: &str, text: &str) -> Result<i64> {
    ctx.bus
        .publish(SessionEventData::InboxEnqueued {
            session_id: ctx.session_id.clone(),
            inbox_id: inbox_id.to_owned(),
            item: Item::User {
                payload: UserPayload {
                    prompt: Prompt {
                        text: text.to_owned(),
                        files: None,
                        agents: None,
                        skills: None,
                    },
                    metadata: None,
                },
                delivery: Delivery::Queue,
            },
        })
        .await?;
    ctx.bus
        .publish(SessionEventData::InboxDelivered {
            session_id: ctx.session_id.clone(),
            inbox_id: inbox_id.to_owned(),
        })
        .await?;
    let rows = crate::runner::step::rows_after_with_seq(&ctx.db, &ctx.session_id, 0).await?;
    let newest = rows.iter().map(|(seq, _)| *seq).max().unwrap_or(0);
    Ok(newest)
}

fn config_options_for(
    current_model: &str,
    current_effort: &str,
    efforts: &[&str],
) -> Vec<SessionConfigOption> {
    let model_opt = SessionConfigOption::select(
        "model",
        "Model",
        current_model.to_owned(),
        vec![
            SessionConfigSelectOption::new("gemini-4-neon", "Gemini 4 Neon"),
            SessionConfigSelectOption::new("claude-opus-5-5", "Claude Opus 5.5"),
        ],
    )
    .category(SessionConfigOptionCategory::Model);

    let effort_items: Vec<SessionConfigSelectOption> = efforts
        .iter()
        .map(|val| SessionConfigSelectOption::new((*val).to_owned(), (*val).to_owned()))
        .collect();
    let effort_opt = SessionConfigOption::select(
        "thought_level",
        "Thought Level",
        current_effort.to_owned(),
        effort_items,
    )
    .category(SessionConfigOptionCategory::ThoughtLevel);

    vec![model_opt, effort_opt]
}

fn mode_state(current: &str) -> SessionModeState {
    SessionModeState::new(
        SessionModeId::new(current),
        vec![
            SessionMode::new(SessionModeId::new("auto"), "Auto"),
            SessionMode::new(SessionModeId::new("plan"), "Plan"),
        ],
    )
}

/// Spawn a newline-framed JSON-RPC 2.0 mock ACP server over `tokio::io::duplex`
/// and return a connected [`AcpConnection`].
async fn connect_mock_rpc<F, Fut>(
    provider: &str,
    capabilities: AgentCapabilities,
    handler: F,
) -> Result<AcpConnection>
where
    F: Fn(String, Option<Value>, Value, tokio::sync::mpsc::UnboundedSender<Value>) -> Fut
        + Send
        + Sync
        + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let (client_write, server_read) = tokio::io::duplex(65_536);
    let (server_write, client_read) = tokio::io::duplex(65_536);

    let handler = Arc::new(handler);
    tokio::spawn(async move {
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
        let writer_task = tokio::spawn(async move {
            let mut writer = server_write;
            while let Some(msg) = out_rx.recv().await {
                if msg.get("__close_transport").is_some() {
                    let _ = writer.shutdown().await;
                    return;
                }
                let Ok(mut line) = serde_json::to_string(&msg) else {
                    continue;
                };
                line.push('\n');
                if writer.write_all(line.as_bytes()).await.is_err() {
                    return;
                }
                let _ = writer.flush().await;
            }
        });

        let mut lines = BufReader::new(server_read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if line.trim().is_empty() {
                continue;
            }
            let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let method = frame
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let id = frame.get("id").cloned();
            let params = frame.get("params").cloned().unwrap_or(Value::Null);

            if method == "initialize" {
                let _ = out_tx.send(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": 1,
                        "agentCapabilities": capabilities,
                        "agentInfo": { "name": "mock-acp", "version": "0.1.0" }
                    }
                }));
                continue;
            }

            let h = Arc::clone(&handler);
            let tx = out_tx.clone();
            tokio::spawn(async move {
                h(method, id, params, tx).await;
            });
        }
        drop(out_tx);
        let _ = writer_task.await;
    });

    let conn = AcpConnection::connect(
        provider.to_owned(),
        client_write,
        client_read,
        AcpPermissionMode::AutoAllow,
        None,
        Duration::from_secs(5),
    )
    .await?;
    Ok(conn)
}

fn jsonrpc_ok(id: Option<Value>, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn jsonrpc_err(id: Option<Value>, code: i32, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

fn jsonrpc_update(session_id: &str, update: SessionUpdate) -> Value {
    let notif = SessionNotification::new(SessionId::new(session_id), update);
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": notif,
    })
}

#[tokio::test]
async fn translator_events_project_cleanly_through_ox_projector() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let bus = EventBus::new(db.clone());
    let session_id = "ses-acp-proj";
    let msg_id = "msg-acp-1";

    bus.publish(SessionEventData::SessionCreated {
        session_id: session_id.to_owned(),
        project_id: "proj-1".to_owned(),
        location: LocationRef {
            directory: "/tmp".to_owned(),
            workspace_id: None,
        },
        subpath: None,
        parent_id: None,
        slug: "acp-proj".to_owned(),
        title: None,
        agent: Some("apex".to_owned()),
        model: None,
        metadata: None,
        permissions: None,
        version: "1".to_owned(),
    })
    .await?;

    bus.publish(SessionEventData::StepStarted {
        session_id: session_id.to_owned(),
        assistant_message_id: msg_id.to_owned(),
        agent: "apex".to_owned(),
        model: ModelRef {
            id: "default".to_owned(),
            provider_id: "agy".to_owned(),
            variant: None,
        },
        snapshot: None,
        started: 1_000,
    })
    .await?;

    let mut translator = AcpTranslator::new(session_id.to_owned(), msg_id.to_owned());

    // Stream reasoning -> text -> one-shot completed tool -> text.
    let updates = vec![
        SessionUpdate::AgentThoughtChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(
            "checking file",
        )))),
        SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(
            "Let me read that. ",
        )))),
        SessionUpdate::ToolCall(
            ToolCall::new(ToolCallId::new("call-1"), "Read Cargo.toml")
                .kind(ToolKind::Read)
                .status(ToolCallStatus::Completed)
                .raw_output(serde_json::json!("package = \"ox\"")),
        ),
        SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
            ToolCallId::new("call-2"),
            ToolCallUpdateFields::new()
                .title("Run check")
                .kind(ToolKind::Execute)
                .status(ToolCallStatus::InProgress),
        )),
        SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(
            "All done.",
        )))),
    ];

    for update in updates {
        let translated = translator.on_update(update);
        for event in translated.events {
            bus.publish(event).await?;
        }
    }
    for event in translator.finish_ok() {
        bus.publish(event).await?;
    }

    let mut meta = serde_json::Map::new();
    meta.insert(
        "antigravity".to_owned(),
        serde_json::json!({
            "turnUsage": {
                "inputTokens": 120,
                "outputTokens": 45,
                "reasoningTokens": 12,
                "cachedTokens": 30
            }
        }),
    );
    let (tokens, cost) = translator.final_usage_and_cost(Some(&meta), None);
    assert_eq!(tokens.input, 120);
    assert_eq!(tokens.output, 45);
    assert_eq!(tokens.reasoning, 12);
    assert_eq!(tokens.cache.read, 30);

    bus.publish(SessionEventData::StepStreamed {
        session_id: session_id.to_owned(),
        assistant_message_id: msg_id.to_owned(),
    })
    .await?;
    bus.publish(SessionEventData::StepEnded {
        session_id: session_id.to_owned(),
        assistant_message_id: msg_id.to_owned(),
        finish: FinishReason::Stop,
        raw_finish: Some("end_turn".to_owned()),
        provider_state: None,
        cost,
        tokens,
        snapshot: None,
        files: None,
    })
    .await?;

    let recent = crate::runner::step::recent_turns(&db, session_id, 5).await?;
    let Some(Message::Assistant(assistant)) = recent.first() else {
        anyhow::bail!("expected projected assistant message");
    };
    let content = &assistant.content;

    let has_reasoning = content.iter().any(
        |part| matches!(part, AssistantContent::Reasoning { text, .. } if text == "checking file"),
    );
    let has_completed_call1 = content.iter().any(|part| {
        matches!(
            part,
            AssistantContent::Tool { id, name, state, .. }
                if id == "call-1"
                    && name == "acp:read"
                    && matches!(state.as_ref(), ToolState::Completed { .. })
        )
    });
    let has_settled_call2 = content.iter().any(|part| {
        matches!(
            part,
            AssistantContent::Tool { id, state, .. }
                if id == "call-2" && matches!(state.as_ref(), ToolState::Completed { .. })
        )
    });
    let text_count = content
        .iter()
        .filter(|part| matches!(part, AssistantContent::Text { .. }))
        .count();

    assert!(has_reasoning, "reasoning block projected");
    assert!(has_completed_call1, "one-shot completed tool projected");
    assert!(
        has_settled_call2,
        "running orphan tool settled on finish_ok"
    );
    assert_eq!(text_count, 2, "two separate text runs across tool boundary");
    Ok(())
}

#[tokio::test]
async fn acp_session_binding_roundtrips_and_cascades_on_delete() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let conn = db.acquire_write().await?;
    conn.execute(
        "INSERT INTO session_v2 (id, project_id, slug, directory, version, time_created, time_updated)
         VALUES ('ses-bind', 'proj-1', 'bind', '/tmp', '1', 1, 1)",
        (),
    )
    .await?;
    drop(conn);

    let binding = AcpSessionBinding {
        session_id: "ses-bind".to_owned(),
        provider: "agy".to_owned(),
        remote_session_id: "remote-xyz".to_owned(),
        cwd: "/tmp".to_owned(),
        remote_model: Some("gemini-2.5-pro".to_owned()),
        remote_mode: Some("auto".to_owned()),
        capabilities_json: Some("{}".to_owned()),
        last_synced_seq: 3,
    };
    store::upsert(&db, &binding).await?;
    let loaded = store::load(&db, "ses-bind").await?.expect("binding exists");
    assert_eq!(loaded, binding);

    store::update_after_turn(&db, "ses-bind", 7, Some("gemini-2.5-flash"), None).await?;
    let updated = store::load(&db, "ses-bind").await?.expect("binding exists");
    assert_eq!(updated.last_synced_seq, 7);
    assert_eq!(updated.remote_model.as_deref(), Some("gemini-2.5-flash"));
    assert_eq!(updated.remote_mode.as_deref(), Some("auto"));

    let conn = db.acquire_write().await?;
    conn.execute("DELETE FROM session_v2 WHERE id = 'ses-bind'", ())
        .await?;
    drop(conn);
    assert!(store::load(&db, "ses-bind").await?.is_none());
    Ok(())
}

#[test]
fn external_prompt_shares_ox_workflow_and_agents_md() -> Result<()> {
    let base = std::env::temp_dir().join(format!(
        "ox-acp-prompt-test-{}-{}",
        std::process::id(),
        ox_schema::id::now_millis()
    ));
    let project_dir = base.join("project");
    let home_dir = base.join("home");
    std::fs::create_dir_all(&project_dir)?;
    std::fs::create_dir_all(&home_dir)?;
    std::fs::write(
        project_dir.join("AGENTS.md"),
        "Project rule: keep main clean.",
    )?;
    std::fs::write(home_dir.join("AGENTS.md"), "Global rule: be concise.")?;

    let apex = agent::get("apex").expect("apex builtin agent");
    let rendered =
        crate::prompt::assemble_external_system_prompt(crate::prompt::ExternalPromptParams {
            agent: apex,
            directory: Path::new(&project_dir),
            home: Path::new(&home_dir),
            project_root: Some(Path::new(&project_dir)),
            mode: AcpInstructionMode::OxWorkflow,
            extra_prompt: Some("Extra custom habit."),
            extra_files: &[],
        })?
        .expect("non-empty prompt");

    assert!(rendered.contains(".ox/plans/YYYY-MM-DD-<topic>.md"));
    assert!(rendered.contains("# Engineering standards"));
    assert!(rendered.contains("# External ACP Runtime"));
    assert!(rendered.contains("Project rule: keep main clean."));
    assert!(rendered.contains("Global rule: be concise."));
    assert!(rendered.contains("Extra custom habit."));

    let none_rendered =
        crate::prompt::assemble_external_system_prompt(crate::prompt::ExternalPromptParams {
            agent: apex,
            directory: Path::new(&project_dir),
            home: Path::new(&home_dir),
            project_root: Some(Path::new(&project_dir)),
            mode: AcpInstructionMode::None,
            extra_prompt: None,
            extra_files: &[],
        })?;
    assert!(none_rendered.is_none());
    let _ = std::fs::remove_dir_all(&base);
    Ok(())
}

#[test]
fn usage_update_records_final_usage_and_cost_without_emitting_usage_event() {
    let mut translator = AcpTranslator::new("ses-acp-usage".to_owned(), "msg-acp-usage".to_owned());

    let translated = translator.on_update(SessionUpdate::UsageUpdate(
        UsageUpdate::new(4_200, 128_000).cost(Cost::new(0.125, "USD")),
    ));

    assert!(
        translated.events.is_empty(),
        "ACP UsageUpdate must not emit session.usage.updated directly"
    );

    let (tokens, cost) = translator.final_usage_and_cost(None, None);
    assert_eq!(tokens.input, 4_200);
    assert_eq!(tokens.output, 0);
    assert_eq!(tokens.reasoning, 0);
    assert_eq!(tokens.cache.read, 0);
    assert_eq!(tokens.cache.write, 0);
    assert_eq!(cost, Finite::Float(0.125));
}

#[test]
fn final_usage_and_cost_merges_raw_usage_and_meta_turn_usage() {
    let translator = AcpTranslator::new("ses-usage".to_owned(), "msg-usage".to_owned());

    let raw_usage = json!({
        "inputTokens": 300,
        "outputTokens": 75,
        "thoughtTokens": 25,
        "cachedReadTokens": 110,
        "cachedWriteTokens": 18
    });
    let (tokens, _) = translator.final_usage_and_cost(None, Some(&raw_usage));
    assert_eq!(tokens.input, 300);
    assert_eq!(tokens.output, 75);
    assert_eq!(tokens.reasoning, 25);
    assert_eq!(tokens.reasoning_reported, Some(true));
    assert_eq!(tokens.cache.read, 110);
    assert_eq!(tokens.cache.write, 18);

    // When both raw_usage and _meta.antigravity.turnUsage are present,
    // turnUsage overrides overlapping fields while preserving raw-only fields.
    let mut meta = serde_json::Map::new();
    meta.insert(
        "antigravity".to_owned(),
        json!({
            "turnUsage": {
                "output_tokens": 88,
                "cached_read_tokens": 140
            }
        }),
    );
    let (merged, _) = translator.final_usage_and_cost(Some(&meta), Some(&raw_usage));
    assert_eq!(merged.input, 300);
    assert_eq!(merged.output, 88);
    assert_eq!(merged.reasoning, 25);
    assert_eq!(merged.reasoning_reported, Some(true));
    assert_eq!(merged.cache.read, 140);
    assert_eq!(merged.cache.write, 18);
}

#[tokio::test]
async fn attached_fast_path_skips_resume_and_fresh_connection_resyncs_model() -> Result<()> {
    let tmp = TempDir::new("fast-path");
    let acp_cfg = acp_provider_cfg(5_000);
    let ctx = make_drain_ctx(tmp.path(), "ses-fast-path", "agy", acp_cfg.clone()).await?;

    let mut session_caps = SessionCapabilities::new();
    session_caps.resume = Some(SessionResumeCapabilities::new());
    let caps = AgentCapabilities::new()
        .load_session(true)
        .session_capabilities(session_caps);

    let methods_conn1: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let log1 = Arc::clone(&methods_conn1);
    let conn1 = connect_mock_rpc("agy", caps.clone(), move |method, id, params, tx| {
        let log = Arc::clone(&log1);
        async move {
            log.lock().expect("lock methods").push(method.clone());
            match method.as_str() {
                "session/new" => {
                    let resp = NewSessionResponse::new(SessionId::new("remote-1"))
                        .config_options(config_options_for(
                            "gemini-4-neon",
                            "high",
                            &["low", "medium", "high"],
                        ))
                        .modes(mode_state("auto"));
                    let _ = tx.send(jsonrpc_ok(
                        id,
                        serde_json::to_value(resp).expect("serialize new_session"),
                    ));
                }
                "session/set_config_option" => {
                    let value = params
                        .get("value")
                        .and_then(Value::as_str)
                        .unwrap_or("claude-opus-5-5");
                    let resp = SetSessionConfigOptionResponse::new(config_options_for(
                        value,
                        "medium",
                        &["low", "medium", "high"],
                    ));
                    let _ = tx.send(jsonrpc_ok(
                        id,
                        serde_json::to_value(resp).expect("serialize set_config_option"),
                    ));
                }
                "session/prompt" => {
                    let _ = tx.send(jsonrpc_update(
                        "remote-1",
                        SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                            TextContent::new("ok"),
                        ))),
                    ));
                    let _ = tx.send(jsonrpc_ok(id, json!({ "stopReason": "end_turn" })));
                }
                _ => {
                    let _ = tx.send(jsonrpc_err(id, -32601, "unexpected method"));
                }
            }
        }
    })
    .await?;

    let model = ModelRef {
        id: "claude-opus-5-5".to_owned(),
        provider_id: "agy".to_owned(),
        variant: None,
    };
    let token = CancellationToken::new();

    // Turn 1: creates remote-1, syncs model to claude-opus-5-5.
    let seq1 = push_user_message(&ctx, "in-1", "turn one").await?;
    let outcome1 = run_turn_on_connection(
        &ctx,
        &conn1,
        &token,
        AcpTurnTarget {
            agent_id: "apex",
            model: &model,
            provider: "agy",
            acp_cfg: &acp_cfg,
            target_model: "claude-opus-5-5",
        },
        Duration::from_secs(5),
    )
    .await?;
    assert!(matches!(outcome1, TurnOutcome::Ended));
    assert!(conn1.is_session_attached("remote-1"));
    let binding1 = store::load(&ctx.db, &ctx.session_id)
        .await?
        .expect("binding after turn 1");
    assert_eq!(binding1.last_synced_seq, seq1);
    assert_eq!(binding1.remote_model.as_deref(), Some("claude-opus-5-5"));

    // Turn 2 on the same live connection: attached fast path skips session/resume,
    // session/load, and redundant set_config_option.
    let seq2 = push_user_message(&ctx, "in-2", "turn two").await?;
    let outcome2 = run_turn_on_connection(
        &ctx,
        &conn1,
        &token,
        AcpTurnTarget {
            agent_id: "apex",
            model: &model,
            provider: "agy",
            acp_cfg: &acp_cfg,
            target_model: "claude-opus-5-5",
        },
        Duration::from_secs(5),
    )
    .await?;
    assert!(matches!(outcome2, TurnOutcome::Ended));
    let recorded1 = methods_conn1.lock().expect("lock methods").clone();
    assert_eq!(
        recorded1,
        vec![
            "session/new",
            "session/set_config_option",
            "session/prompt",
            "session/prompt",
        ],
        "Turn 2 on live connection must skip session/resume and redundant option sync"
    );
    let binding2 = store::load(&ctx.db, &ctx.session_id)
        .await?
        .expect("binding after turn 2");
    assert_eq!(binding2.last_synced_seq, seq2);

    // Turn 3 on a fresh connection (simulating subprocess restart):
    // remote resets model to default `gemini-4-neon` and mode to `plan` on resume.
    let methods_conn2: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let log2 = Arc::clone(&methods_conn2);
    let conn2 = connect_mock_rpc("agy", caps, move |method, id, params, tx| {
        let log = Arc::clone(&log2);
        async move {
            log.lock()
                .expect("lock methods")
                .push((method.clone(), params.clone()));
            match method.as_str() {
                "session/resume" => {
                    let resp = ResumeSessionResponse::new()
                        .config_options(config_options_for(
                            "gemini-4-neon",
                            "high",
                            &["low", "medium", "high"],
                        ))
                        .modes(mode_state("plan"));
                    let _ = tx.send(jsonrpc_ok(
                        id,
                        serde_json::to_value(resp).expect("serialize resume"),
                    ));
                }
                "session/set_config_option" => {
                    let value = params
                        .get("value")
                        .and_then(Value::as_str)
                        .unwrap_or("claude-opus-5-5");
                    let resp = SetSessionConfigOptionResponse::new(config_options_for(
                        value,
                        "medium",
                        &["low", "medium", "high"],
                    ));
                    let _ = tx.send(jsonrpc_ok(
                        id,
                        serde_json::to_value(resp).expect("serialize set_config_option"),
                    ));
                }
                "session/prompt" => {
                    let _ = tx.send(jsonrpc_ok(id, json!({ "stopReason": "end_turn" })));
                }
                _ => {
                    let _ = tx.send(jsonrpc_err(id, -32601, "unexpected method"));
                }
            }
        }
    })
    .await?;

    let seq3 = push_user_message(&ctx, "in-3", "turn three").await?;
    let outcome3 = run_turn_on_connection(
        &ctx,
        &conn2,
        &token,
        AcpTurnTarget {
            agent_id: "apex",
            model: &model,
            provider: "agy",
            acp_cfg: &acp_cfg,
            target_model: "claude-opus-5-5",
        },
        Duration::from_secs(5),
    )
    .await?;
    assert!(matches!(outcome3, TurnOutcome::Ended));

    let recorded2 = methods_conn2.lock().expect("lock methods").clone();
    let method_names2: Vec<&str> = recorded2.iter().map(|(m, _)| m.as_str()).collect();
    assert_eq!(
        method_names2,
        vec![
            "session/resume",
            "session/set_config_option",
            "session/prompt",
        ],
        "Fresh connection must resume, detect remote model reset, and re-sync target model"
    );
    assert_eq!(recorded2[1].1.get("configId"), Some(&json!("model")));
    assert_eq!(recorded2[1].1.get("value"), Some(&json!("claude-opus-5-5")));

    let binding3 = store::load(&ctx.db, &ctx.session_id)
        .await?
        .expect("binding after turn 3");
    assert_eq!(binding3.remote_session_id, "remote-1");
    assert_eq!(binding3.last_synced_seq, seq3);
    assert_eq!(binding3.remote_model.as_deref(), Some("claude-opus-5-5"));
    assert_eq!(binding3.remote_mode.as_deref(), Some("plan"));
    Ok(())
}

#[tokio::test]
async fn ensure_remote_session_fails_closed_on_non_not_found_and_falls_back_on_32002() -> Result<()>
{
    let tmp = TempDir::new("fail-closed");
    let acp_cfg = acp_provider_cfg(200);
    let ctx = make_drain_ctx(tmp.path(), "ses-fail-closed", "agy", acp_cfg.clone()).await?;

    let original = AcpSessionBinding {
        session_id: ctx.session_id.clone(),
        provider: "agy".to_owned(),
        remote_session_id: "remote-existing".to_owned(),
        cwd: tmp.path().to_string_lossy().into_owned(),
        remote_model: Some("claude-opus-5-5".to_owned()),
        remote_mode: Some("auto".to_owned()),
        capabilities_json: None,
        last_synced_seq: 5,
    };
    store::upsert(&ctx.db, &original).await?;

    let mut resume_and_load_caps = SessionCapabilities::new();
    resume_and_load_caps.resume = Some(SessionResumeCapabilities::new());
    let caps_both = AgentCapabilities::new()
        .load_session(true)
        .session_capabilities(resume_and_load_caps.clone());

    // Case A: -32603 on both resume and load -> fail closed, DB binding preserved.
    let methods_a: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let log_a = Arc::clone(&methods_a);
    let conn_a = connect_mock_rpc("agy", caps_both.clone(), move |method, id, _params, tx| {
        let log = Arc::clone(&log_a);
        async move {
            log.lock().expect("lock").push(method.clone());
            let _ = tx.send(jsonrpc_err(id, -32603, "transient storage error"));
        }
    })
    .await?;
    let err_a = ensure_remote_session(&ctx, &conn_a, "agy", &acp_cfg, Duration::from_secs(2))
        .await
        .expect_err("-32603 on resume+load must fail closed");
    assert!(err_a.to_string().contains("transient storage error"));
    assert_eq!(
        *methods_a.lock().expect("lock"),
        vec!["session/resume", "session/load"]
    );
    assert_eq!(
        store::load(&ctx.db, &ctx.session_id).await?,
        Some(original.clone())
    );

    // Case B: timeout on resume -> fail closed immediately without trying load or new.
    let methods_b: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let log_b = Arc::clone(&methods_b);
    let conn_b = connect_mock_rpc(
        "agy",
        caps_both.clone(),
        move |method, _id, _params, _tx| {
            let log = Arc::clone(&log_b);
            async move {
                log.lock().expect("lock").push(method);
                // Intentionally never respond so timeout triggers.
            }
        },
    )
    .await?;
    let err_b = ensure_remote_session(&ctx, &conn_b, "agy", &acp_cfg, Duration::from_millis(80))
        .await
        .expect_err("resume timeout must fail closed");
    assert!(err_b.to_string().contains("timed out"));
    assert_eq!(*methods_b.lock().expect("lock"), vec!["session/resume"]);
    assert_eq!(
        store::load(&ctx.db, &ctx.session_id).await?,
        Some(original.clone())
    );

    // Case C: transport close during resume -> fail closed without trying load or new.
    let methods_c: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let log_c = Arc::clone(&methods_c);
    let conn_c = connect_mock_rpc("agy", caps_both.clone(), move |method, _id, _params, tx| {
        let log = Arc::clone(&log_c);
        async move {
            log.lock().expect("lock").push(method);
            let _ = tx.send(json!({ "__close_transport": true }));
        }
    })
    .await?;
    let _err_c = ensure_remote_session(&ctx, &conn_c, "agy", &acp_cfg, Duration::from_secs(2))
        .await
        .expect_err("transport drop during resume must fail closed");
    assert_eq!(*methods_c.lock().expect("lock"), vec!["session/resume"]);
    assert_eq!(
        store::load(&ctx.db, &ctx.session_id).await?,
        Some(original.clone())
    );

    // Case D: resume-only peer (load_session = false) returning -32603 -> fail closed.
    let caps_resume_only = AgentCapabilities::new()
        .load_session(false)
        .session_capabilities(resume_and_load_caps);
    let methods_d: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let log_d = Arc::clone(&methods_d);
    let conn_d = connect_mock_rpc("agy", caps_resume_only, move |method, id, _params, tx| {
        let log = Arc::clone(&log_d);
        async move {
            log.lock().expect("lock").push(method);
            let _ = tx.send(jsonrpc_err(id, -32603, "internal error"));
        }
    })
    .await?;
    let _err_d = ensure_remote_session(&ctx, &conn_d, "agy", &acp_cfg, Duration::from_secs(2))
        .await
        .expect_err("resume-only -32603 must fail closed");
    assert_eq!(*methods_d.lock().expect("lock"), vec!["session/resume"]);
    assert_eq!(
        store::load(&ctx.db, &ctx.session_id).await?,
        Some(original.clone())
    );

    // Case E: resume returns -32603, load returns -32002 -> falls back to new_session and updates DB.
    let methods_e: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let log_e = Arc::clone(&methods_e);
    let conn_e = connect_mock_rpc("agy", caps_both, move |method, id, _params, tx| {
        let log = Arc::clone(&log_e);
        async move {
            log.lock().expect("lock").push(method.clone());
            match method.as_str() {
                "session/resume" => {
                    let _ = tx.send(jsonrpc_err(id, -32603, "retry with session/load"));
                }
                "session/load" => {
                    let _ = tx.send(jsonrpc_err(id, -32002, "session not found"));
                }
                "session/new" => {
                    let resp =
                        NewSessionResponse::new(SessionId::new("remote-fresh")).config_options(
                            config_options_for("gemini-4-neon", "high", &["low", "medium", "high"]),
                        );
                    let _ = tx.send(jsonrpc_ok(
                        id,
                        serde_json::to_value(resp).expect("serialize new_session"),
                    ));
                }
                _ => {
                    let _ = tx.send(jsonrpc_err(id, -32601, "unexpected"));
                }
            }
        }
    })
    .await?;

    let (fresh, _, live_discovered) =
        ensure_remote_session(&ctx, &conn_e, "agy", &acp_cfg, Duration::from_secs(2)).await?;
    assert_eq!(
        *methods_e.lock().expect("lock"),
        vec!["session/resume", "session/load", "session/new"]
    );
    assert_eq!(fresh.remote_session_id, "remote-fresh");
    assert_eq!(fresh.last_synced_seq, 0);
    assert_eq!(
        live_discovered
            .as_ref()
            .and_then(|d| d.current_model.as_deref()),
        Some("gemini-4-neon")
    );
    let persisted = store::load(&ctx.db, &ctx.session_id)
        .await?
        .expect("fresh binding persisted");
    assert_eq!(persisted.remote_session_id, "remote-fresh");
    assert_eq!(persisted.last_synced_seq, 0);
    Ok(())
}

#[tokio::test]
async fn ensure_remote_session_load_updates_model_and_mode() -> Result<()> {
    let tmp = TempDir::new("load-refresh");
    let acp_cfg = acp_provider_cfg(2_000);
    let ctx = make_drain_ctx(tmp.path(), "ses-load-refresh", "agy", acp_cfg.clone()).await?;

    let original = AcpSessionBinding {
        session_id: ctx.session_id.clone(),
        provider: "agy".to_owned(),
        remote_session_id: "remote-load-1".to_owned(),
        cwd: tmp.path().to_string_lossy().into_owned(),
        remote_model: Some("claude-opus-5-5".to_owned()),
        remote_mode: Some("auto".to_owned()),
        capabilities_json: None,
        last_synced_seq: 4,
    };
    store::upsert(&ctx.db, &original).await?;

    let caps = AgentCapabilities::new().load_session(true);
    let conn = connect_mock_rpc("agy", caps, move |method, id, _params, tx| async move {
        if method == "session/load" {
            let resp = LoadSessionResponse::new()
                .config_options(config_options_for(
                    "gemini-4-neon",
                    "medium",
                    &["low", "medium", "high"],
                ))
                .modes(mode_state("plan"));
            let _ = tx.send(jsonrpc_ok(
                id,
                serde_json::to_value(resp).expect("serialize load"),
            ));
        } else {
            let _ = tx.send(jsonrpc_err(id, -32601, "unexpected"));
        }
    })
    .await?;

    let (reattached, fallback, discovered) =
        ensure_remote_session(&ctx, &conn, "agy", &acp_cfg, Duration::from_secs(2)).await?;
    assert!(fallback.is_none());
    assert_eq!(reattached.remote_session_id, "remote-load-1");
    assert_eq!(reattached.remote_model.as_deref(), Some("gemini-4-neon"));
    assert_eq!(reattached.remote_mode.as_deref(), Some("plan"));
    assert_eq!(
        discovered
            .as_ref()
            .and_then(|d| d.current_effort.as_deref()),
        Some("medium")
    );
    Ok(())
}

#[tokio::test]
async fn sync_session_options_uses_post_switch_config_and_skips_unsupported_variant() -> Result<()>
{
    let tmp = TempDir::new("sync-opts");
    let acp_cfg = acp_provider_cfg(2_000);
    let ctx = make_drain_ctx(tmp.path(), "ses-sync-opts", "agy", acp_cfg).await?;

    let calls: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let calls_srv = Arc::clone(&calls);
    let conn = connect_mock_rpc(
        "agy",
        AgentCapabilities::new(),
        move |method, id, params, tx| {
            let calls = Arc::clone(&calls_srv);
            async move {
                match method.as_str() {
                    "session/new" => {
                        let resp = NewSessionResponse::new(SessionId::new("remote-sync"))
                            .config_options(config_options_for(
                                "gemini-4-neon",
                                "xhigh",
                                &["low", "medium", "high", "xhigh"],
                            ));
                        let _ = tx.send(jsonrpc_ok(
                            id,
                            serde_json::to_value(resp).expect("serialize new_session"),
                        ));
                    }
                    "session/set_config_option" => {
                        let cid = params
                            .get("configId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let val = params
                            .get("value")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        calls.lock().expect("lock").push((cid.clone(), val.clone()));
                        // Switching to claude-opus-5-5 drops `xhigh` from thought_level
                        // and defaults effort to `medium`.
                        let opts = if cid == "model" {
                            config_options_for(&val, "medium", &["low", "medium", "high"])
                        } else {
                            config_options_for("claude-opus-5-5", &val, &["low", "medium", "high"])
                        };
                        let resp = SetSessionConfigOptionResponse::new(opts);
                        let _ = tx.send(jsonrpc_ok(
                            id,
                            serde_json::to_value(resp).expect("serialize set_config_option"),
                        ));
                    }
                    _ => {
                        let _ = tx.send(jsonrpc_err(id, -32601, "unexpected"));
                    }
                }
            }
        },
    )
    .await?;

    let _ = conn
        .new_session(
            tmp.path().to_path_buf(),
            None,
            Vec::new(),
            Duration::from_secs(2),
        )
        .await?;
    let pre_switch = conn.attached_session_config("remote-sync");

    let mut binding = AcpSessionBinding {
        session_id: ctx.session_id.clone(),
        provider: "agy".to_owned(),
        remote_session_id: "remote-sync".to_owned(),
        cwd: tmp.path().to_string_lossy().into_owned(),
        remote_model: Some("gemini-4-neon".to_owned()),
        remote_mode: None,
        capabilities_json: None,
        last_synced_seq: 0,
    };

    // Switch model to claude-opus-5-5 with variant `xhigh`: post-switch config does NOT
    // support `xhigh`, so only the model RPC is sent and `thought_level` is skipped.
    sync_session_options(
        &ctx,
        &conn,
        &mut binding,
        pre_switch,
        "claude-opus-5-5",
        Some("xhigh"),
        Duration::from_secs(2),
    )
    .await;
    assert_eq!(binding.remote_model.as_deref(), Some("claude-opus-5-5"));
    assert_eq!(
        *calls.lock().expect("lock"),
        vec![("model".to_owned(), "claude-opus-5-5".to_owned())],
        "unsupported post-switch variant `xhigh` must be skipped"
    );

    // Variant `medium` already matches `current_effort` on the attached session -> skip redundant RPC.
    sync_session_options(
        &ctx,
        &conn,
        &mut binding,
        conn.attached_session_config("remote-sync"),
        "claude-opus-5-5",
        Some("medium"),
        Duration::from_secs(2),
    )
    .await;
    assert_eq!(
        calls.lock().expect("lock").len(),
        1,
        "matching current_effort must skip redundant RPC"
    );

    // Variant `high` is supported and differs from `medium` -> send RPC.
    sync_session_options(
        &ctx,
        &conn,
        &mut binding,
        conn.attached_session_config("remote-sync"),
        "claude-opus-5-5",
        Some("high"),
        Duration::from_secs(2),
    )
    .await;
    assert_eq!(
        *calls.lock().expect("lock"),
        vec![
            ("model".to_owned(), "claude-opus-5-5".to_owned()),
            ("thought_level".to_owned(), "high".to_owned()),
        ],
        "supported non-matching variant `high` must be applied"
    );
    Ok(())
}

#[tokio::test]
async fn sync_session_options_empty_response_clears_stale_effort_and_tracks_updates() -> Result<()>
{
    let tmp = TempDir::new("sync-opts-empty");
    let acp_cfg = acp_provider_cfg(2_000);
    let ctx = make_drain_ctx(tmp.path(), "ses-sync-empty", "agy", acp_cfg).await?;

    let calls: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let calls_srv = Arc::clone(&calls);
    let conn = connect_mock_rpc(
        "agy",
        AgentCapabilities::new(),
        move |method, id, params, tx| {
            let calls = Arc::clone(&calls_srv);
            async move {
                match method.as_str() {
                    "session/new" => {
                        let resp = NewSessionResponse::new(SessionId::new("remote-empty-opts"))
                            .config_options(config_options_for(
                                "gemini-4-neon",
                                "medium",
                                &["low", "medium", "high"],
                            ));
                        let _ = tx.send(jsonrpc_ok(
                            id,
                            serde_json::to_value(resp).expect("serialize new_session"),
                        ));
                    }
                    "session/set_config_option" => {
                        let cid = params
                            .get("configId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let val = params
                            .get("value")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        calls.lock().expect("lock").push((cid, val));
                        // Return empty configOptions on both model and effort switches.
                        let resp = SetSessionConfigOptionResponse::new(Vec::new());
                        let _ = tx.send(jsonrpc_ok(
                            id,
                            serde_json::to_value(resp).expect("serialize empty set_config_option"),
                        ));
                    }
                    _ => {
                        let _ = tx.send(jsonrpc_err(id, -32601, "unexpected"));
                    }
                }
            }
        },
    )
    .await?;

    let _ = conn
        .new_session(
            tmp.path().to_path_buf(),
            None,
            Vec::new(),
            Duration::from_secs(2),
        )
        .await?;
    let initial = conn
        .attached_session_config("remote-empty-opts")
        .expect("session config recorded");
    ctx.acp.record_discovered("agy", initial.clone());

    let mut binding = AcpSessionBinding {
        session_id: ctx.session_id.clone(),
        provider: "agy".to_owned(),
        remote_session_id: "remote-empty-opts".to_owned(),
        cwd: tmp.path().to_string_lossy().into_owned(),
        remote_model: Some("gemini-4-neon".to_owned()),
        remote_mode: None,
        capabilities_json: None,
        last_synced_seq: 0,
    };

    // 1. Model switch returns empty configOptions: stale `current_effort` ("medium") and
    //    `effort_values` must be cleared so requesting `medium` on the new model is STILL sent.
    sync_session_options(
        &ctx,
        &conn,
        &mut binding,
        Some(initial),
        "claude-opus-5-5",
        Some("medium"),
        Duration::from_secs(2),
    )
    .await;

    assert_eq!(binding.remote_model.as_deref(), Some("claude-opus-5-5"));
    assert_eq!(
        *calls.lock().expect("lock"),
        vec![
            ("model".to_owned(), "claude-opus-5-5".to_owned()),
            ("thought_level".to_owned(), "medium".to_owned()),
        ],
        "empty model response must clear stale current_effort so effort is re-applied"
    );
    assert!(
        ctx.acp
            .discovered_config("agy")
            .and_then(|d| d.effort_option_id)
            .is_some(),
        "empty configOptions response must not clobber hub cached discovered config"
    );

    // 2. Effort switch above recorded `current_effort = Some("medium")` on the session config:
    //    repeating `medium` skips redundant RPC, while switching to `high` IS sent.
    sync_session_options(
        &ctx,
        &conn,
        &mut binding,
        conn.attached_session_config("remote-empty-opts"),
        "claude-opus-5-5",
        Some("medium"),
        Duration::from_secs(2),
    )
    .await;
    assert_eq!(
        calls.lock().expect("lock").len(),
        2,
        "recorded current_effort from empty effort response must skip redundant RPC"
    );

    sync_session_options(
        &ctx,
        &conn,
        &mut binding,
        conn.attached_session_config("remote-empty-opts"),
        "claude-opus-5-5",
        Some("high"),
        Duration::from_secs(2),
    )
    .await;
    assert_eq!(
        *calls.lock().expect("lock"),
        vec![
            ("model".to_owned(), "claude-opus-5-5".to_owned()),
            ("thought_level".to_owned(), "medium".to_owned()),
            ("thought_level".to_owned(), "high".to_owned()),
        ],
        "switching back to a different effort must not be dropped"
    );
    Ok(())
}

#[tokio::test]
async fn per_session_config_isolated_across_shared_connection_and_probe_overwrite() -> Result<()> {
    let tmp = TempDir::new("per-session-iso");
    let acp_cfg = acp_provider_cfg(5_000);
    let ctx_a = make_drain_ctx(tmp.path(), "ses-iso-a", "agy", acp_cfg.clone()).await?;
    let mut ctx_b = ctx_a.clone();
    ctx_b.session_id = "ses-iso-b".to_owned();
    ctx_b
        .bus
        .publish(SessionEventData::SessionCreated {
            session_id: "ses-iso-b".to_owned(),
            project_id: "proj-1".to_owned(),
            location: LocationRef {
                directory: tmp.path().display().to_string(),
                workspace_id: None,
            },
            subpath: None,
            parent_id: None,
            slug: "ses-iso-b".to_owned(),
            title: None,
            agent: Some("apex".to_owned()),
            model: None,
            metadata: None,
            permissions: None,
            version: "1".to_owned(),
        })
        .await?;

    let next_remote = Arc::new(AtomicUsize::new(0));
    let option_calls: Arc<Mutex<Vec<(String, String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let next_remote_srv = Arc::clone(&next_remote);
    let option_calls_srv = Arc::clone(&option_calls);

    let conn = connect_mock_rpc(
        "agy",
        AgentCapabilities::new(),
        move |method, id, params, tx| {
            let next_remote = Arc::clone(&next_remote_srv);
            let option_calls = Arc::clone(&option_calls_srv);
            async move {
                match method.as_str() {
                    "session/new" => {
                        let idx = next_remote.fetch_add(1, Ordering::AcqRel);
                        let remote_id = if idx == 0 { "remote-a" } else { "remote-b" };
                        let opts = if idx == 0 {
                            config_options_for(
                                "gemini-4-neon",
                                "low",
                                &["low", "medium", "high", "xhigh"],
                            )
                        } else {
                            config_options_for(
                                "claude-opus-5-5",
                                "high",
                                &["low", "medium", "high"],
                            )
                        };
                        let resp =
                            NewSessionResponse::new(SessionId::new(remote_id)).config_options(opts);
                        let _ = tx.send(jsonrpc_ok(
                            id,
                            serde_json::to_value(resp).expect("serialize new_session"),
                        ));
                    }
                    "session/set_config_option" => {
                        let sid = params
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let cid = params
                            .get("configId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let val = params
                            .get("value")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        option_calls.lock().expect("lock").push((
                            sid.clone(),
                            cid.clone(),
                            val.clone(),
                        ));
                        let opts = if sid == "remote-a" {
                            config_options_for(
                                "gemini-4-neon",
                                &val,
                                &["low", "medium", "high", "xhigh"],
                            )
                        } else {
                            config_options_for("claude-opus-5-5", &val, &["low", "medium", "high"])
                        };
                        let resp = SetSessionConfigOptionResponse::new(opts);
                        let _ = tx.send(jsonrpc_ok(
                            id,
                            serde_json::to_value(resp).expect("serialize set_config_option"),
                        ));
                    }
                    "session/prompt" => {
                        let _ = tx.send(jsonrpc_ok(id, json!({ "stopReason": "end_turn" })));
                    }
                    _ => {
                        let _ = tx.send(jsonrpc_err(id, -32601, "unexpected"));
                    }
                }
            }
        },
    )
    .await?;

    let token = CancellationToken::new();

    // Turn 1 for Session A: starts on gemini-4-neon / effort=low.
    let _ = push_user_message(&ctx_a, "in-a-1", "a1").await?;
    let model_a_low = ModelRef {
        id: "gemini-4-neon".to_owned(),
        provider_id: "agy".to_owned(),
        variant: Some("low".to_owned()),
    };
    let res = run_turn_on_connection(
        &ctx_a,
        &conn,
        &token,
        AcpTurnTarget {
            agent_id: "apex",
            model: &model_a_low,
            provider: "agy",
            acp_cfg: &acp_cfg,
            target_model: "gemini-4-neon",
        },
        Duration::from_secs(5),
    )
    .await?;
    assert!(matches!(res, TurnOutcome::Ended));

    // Turn 1 for Session B on same connection: claude-opus-5-5 / effort=high (no xhigh).
    // This overwrites provider-wide `ctx.acp.discovered_config("agy")`!
    let _ = push_user_message(&ctx_b, "in-b-1", "b1").await?;
    let model_b_high = ModelRef {
        id: "claude-opus-5-5".to_owned(),
        provider_id: "agy".to_owned(),
        variant: Some("high".to_owned()),
    };
    let res = run_turn_on_connection(
        &ctx_b,
        &conn,
        &token,
        AcpTurnTarget {
            agent_id: "apex",
            model: &model_b_high,
            provider: "agy",
            acp_cfg: &acp_cfg,
            target_model: "claude-opus-5-5",
        },
        Duration::from_secs(5),
    )
    .await?;
    assert!(matches!(res, TurnOutcome::Ended));

    // Also simulate a catalog probe overwriting provider-level discovered config with claude / high.
    ctx_a.acp.record_discovered(
        "agy",
        ox_acp_client::discover_from_config_options(
            "agy",
            &config_options_for("claude-opus-5-5", "high", &["low", "medium", "high"]),
        ),
    );

    // Turn 2 for Session A (attached fast path): switching low -> high MUST NOT be skipped
    // despite hub-level cache claiming current_effort = high!
    let _ = push_user_message(&ctx_a, "in-a-2", "a2").await?;
    let model_a_high = ModelRef {
        id: "gemini-4-neon".to_owned(),
        provider_id: "agy".to_owned(),
        variant: Some("high".to_owned()),
    };
    let res = run_turn_on_connection(
        &ctx_a,
        &conn,
        &token,
        AcpTurnTarget {
            agent_id: "apex",
            model: &model_a_high,
            provider: "agy",
            acp_cfg: &acp_cfg,
            target_model: "gemini-4-neon",
        },
        Duration::from_secs(5),
    )
    .await?;
    assert!(matches!(res, TurnOutcome::Ended));

    // Turn 3 for Session A (attached fast path): switching high -> xhigh on gemini-4-neon MUST
    // NOT be falsely rejected despite hub-level cache / Session B lacking `xhigh`!
    let _ = push_user_message(&ctx_a, "in-a-3", "a3").await?;
    let model_a_xhigh = ModelRef {
        id: "gemini-4-neon".to_owned(),
        provider_id: "agy".to_owned(),
        variant: Some("xhigh".to_owned()),
    };
    let res = run_turn_on_connection(
        &ctx_a,
        &conn,
        &token,
        AcpTurnTarget {
            agent_id: "apex",
            model: &model_a_xhigh,
            provider: "agy",
            acp_cfg: &acp_cfg,
            target_model: "gemini-4-neon",
        },
        Duration::from_secs(5),
    )
    .await?;
    assert!(matches!(res, TurnOutcome::Ended));

    assert_eq!(
        *option_calls.lock().expect("lock"),
        vec![
            (
                "remote-a".to_owned(),
                "thought_level".to_owned(),
                "high".to_owned(),
            ),
            (
                "remote-a".to_owned(),
                "thought_level".to_owned(),
                "xhigh".to_owned(),
            ),
        ],
        "Session A must use its own per-session config for both low->high and high->xhigh"
    );
    Ok(())
}

#[tokio::test]
async fn dropping_in_flight_turn_detaches_session_and_sends_best_effort_cancel() -> Result<()> {
    let tmp = TempDir::new("drop-in-flight");
    let acp_cfg = acp_provider_cfg(5_000);
    let ctx = make_drain_ctx(tmp.path(), "ses-drop-turn", "agy", acp_cfg.clone()).await?;
    let _seq = push_user_message(&ctx, "in-drop-1", "start and drop").await?;

    let prompt_seen = Arc::new(Notify::new());
    let cancel_seen = Arc::new(Notify::new());
    let prompt_seen_srv = Arc::clone(&prompt_seen);
    let cancel_seen_srv = Arc::clone(&cancel_seen);

    let conn = connect_mock_rpc(
        "agy",
        AgentCapabilities::new(),
        move |method, id, _params, tx| {
            let prompt_seen = Arc::clone(&prompt_seen_srv);
            let cancel_seen = Arc::clone(&cancel_seen_srv);
            async move {
                match method.as_str() {
                    "session/new" => {
                        let resp = NewSessionResponse::new(SessionId::new("remote-drop"));
                        let _ = tx.send(jsonrpc_ok(
                            id,
                            serde_json::to_value(resp).expect("serialize new_session"),
                        ));
                    }
                    "session/prompt" => {
                        prompt_seen.notify_one();
                        // Hold prompt open until caller drops its future.
                    }
                    "session/cancel" => {
                        cancel_seen.notify_one();
                    }
                    _ => {
                        let _ = tx.send(jsonrpc_err(id, -32601, "unexpected"));
                    }
                }
            }
        },
    )
    .await?;

    let model = ModelRef {
        id: "default".to_owned(),
        provider_id: "agy".to_owned(),
        variant: None,
    };
    let token = CancellationToken::new();

    let task_ctx = ctx.clone();
    let task_conn = conn.clone();
    let task_token = token.clone();
    let task_cfg = acp_cfg.clone();
    let task = tokio::spawn(async move {
        let _ = run_turn_on_connection(
            &task_ctx,
            &task_conn,
            &task_token,
            AcpTurnTarget {
                agent_id: "apex",
                model: &model,
                provider: "agy",
                acp_cfg: &task_cfg,
                target_model: "default",
            },
            Duration::from_secs(5),
        )
        .await;
    });

    tokio::time::timeout(Duration::from_secs(2), prompt_seen.notified())
        .await
        .expect("session/prompt must reach mock server");
    assert!(conn.is_session_attached("remote-drop"));

    // Abort/drop the in-flight turn future externally (without cancelling token).
    task.abort();
    let _ = task.await;

    assert!(
        !conn.is_session_attached("remote-drop"),
        "dropping run_turn_on_connection mid-flight must detach remote session"
    );
    tokio::time::timeout(Duration::from_secs(2), cancel_seen.notified())
        .await
        .expect("dropping in-flight prompt turn must send best-effort session/cancel");
    Ok(())
}

#[tokio::test]
async fn pre_prompt_cancellation_skips_prompt_and_cancel_and_returns_immediately() -> Result<()> {
    let tmp = TempDir::new("pre-prompt-cancel");
    let acp_cfg = acp_provider_cfg(5_000);
    let ctx = make_drain_ctx(tmp.path(), "ses-pre-cancel", "agy", acp_cfg.clone()).await?;
    let _seq = push_user_message(&ctx, "in-pre-cancel", "do not send").await?;

    let token = CancellationToken::new();
    let cancel_during_setup = token.clone();
    let methods: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let methods_srv = Arc::clone(&methods);

    let conn = connect_mock_rpc(
        "agy",
        AgentCapabilities::new(),
        move |method, id, _params, tx| {
            let methods = Arc::clone(&methods_srv);
            let cancel_token = cancel_during_setup.clone();
            async move {
                methods.lock().expect("lock").push(method.clone());
                if method == "session/new" {
                    // Simulate cancellation arriving while awaiting ensure_remote_session.
                    cancel_token.cancel();
                    let resp = NewSessionResponse::new(SessionId::new("remote-pre-cancel"));
                    let _ = tx.send(jsonrpc_ok(
                        id,
                        serde_json::to_value(resp).expect("serialize new_session"),
                    ));
                } else {
                    let _ = tx.send(jsonrpc_err(id, -32601, "unexpected method"));
                }
            }
        },
    )
    .await?;

    let model = ModelRef {
        id: "default".to_owned(),
        provider_id: "agy".to_owned(),
        variant: None,
    };

    // Pass a long cancel_settle_timeout (5s) and assert completion well below 1s.
    let outcome = tokio::time::timeout(
        Duration::from_secs(1),
        run_turn_on_connection(
            &ctx,
            &conn,
            &token,
            AcpTurnTarget {
                agent_id: "apex",
                model: &model,
                provider: "agy",
                acp_cfg: &acp_cfg,
                target_model: "default",
            },
            Duration::from_secs(5),
        ),
    )
    .await
    .expect("pre-prompt cancellation must return immediately without waiting for cancel settle")?;

    assert!(matches!(outcome, TurnOutcome::Interrupted));
    assert!(
        !conn.is_session_attached("remote-pre-cancel"),
        "pre-prompt cancellation must detach remote session"
    );
    let recorded = methods.lock().expect("lock").clone();
    assert_eq!(
        recorded,
        vec!["session/new"],
        "neither session/cancel nor session/prompt may be sent after pre-prompt cancellation"
    );
    let binding = store::load(&ctx.db, &ctx.session_id)
        .await?
        .expect("binding exists");
    assert_eq!(
        binding.last_synced_seq, 0,
        "pre-prompt cancellation must not advance last_synced_seq"
    );
    let recent = crate::runner::step::recent_turns(&ctx.db, &ctx.session_id, 5).await?;
    assert!(
        !recent.iter().any(|m| matches!(m, Message::Assistant(_))),
        "pre-prompt cancellation before StepStarted must not project an assistant message"
    );
    Ok(())
}

#[tokio::test]
async fn cancel_settle_timeout_interrupts_promptly_and_detaches_session() -> Result<()> {
    let tmp = TempDir::new("cancel-timeout");
    let acp_cfg = acp_provider_cfg(5_000);
    let ctx = make_drain_ctx(tmp.path(), "ses-cancel-timeout", "agy", acp_cfg.clone()).await?;

    let prompt_seen = Arc::new(Notify::new());
    let cancel_count = Arc::new(AtomicUsize::new(0));
    let send_update_before_hang = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let prompt_seen_srv = Arc::clone(&prompt_seen);
    let cancel_count_srv = Arc::clone(&cancel_count);
    let send_update_srv = Arc::clone(&send_update_before_hang);

    let mut session_caps = SessionCapabilities::new();
    session_caps.resume = Some(SessionResumeCapabilities::new());
    let caps = AgentCapabilities::new()
        .load_session(true)
        .session_capabilities(session_caps);

    let conn = connect_mock_rpc("agy", caps, move |method, id, _params, tx| {
        let prompt_seen = Arc::clone(&prompt_seen_srv);
        let cancel_count = Arc::clone(&cancel_count_srv);
        let send_update = Arc::clone(&send_update_srv);
        async move {
            match method.as_str() {
                "session/new" => {
                    let resp = NewSessionResponse::new(SessionId::new("remote-hang"));
                    let _ = tx.send(jsonrpc_ok(
                        id,
                        serde_json::to_value(resp).expect("serialize new_session"),
                    ));
                }
                "session/resume" => {
                    let resp = ResumeSessionResponse::new();
                    let _ = tx.send(jsonrpc_ok(
                        id,
                        serde_json::to_value(resp).expect("serialize resume"),
                    ));
                }
                "session/prompt" => {
                    if send_update.load(Ordering::Acquire) {
                        let _ = tx.send(jsonrpc_update(
                            "remote-hang",
                            SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                ContentBlock::Text(TextContent::new("partial")),
                            )),
                        ));
                    }
                    prompt_seen.notify_one();
                    // Deliberately never respond to session/prompt even after cancel.
                }
                "session/cancel" => {
                    cancel_count.fetch_add(1, Ordering::AcqRel);
                }
                _ => {
                    let _ = tx.send(jsonrpc_err(id, -32601, "unexpected"));
                }
            }
        }
    })
    .await?;

    let model = ModelRef {
        id: "default".to_owned(),
        provider_id: "agy".to_owned(),
        variant: None,
    };

    // Case 1: Zero updates before cancel timeout -> Interrupted, detached, watermark stays 0.
    let seq1 = push_user_message(&ctx, "in-hang-1", "hang please").await?;
    let token1 = CancellationToken::new();
    let cancel_trigger1 = token1.clone();
    let seen1 = Arc::clone(&prompt_seen);
    tokio::spawn(async move {
        seen1.notified().await;
        cancel_trigger1.cancel();
    });

    let outcome1 = tokio::time::timeout(
        Duration::from_secs(2),
        run_turn_on_connection(
            &ctx,
            &conn,
            &token1,
            AcpTurnTarget {
                agent_id: "apex",
                model: &model,
                provider: "agy",
                acp_cfg: &acp_cfg,
                target_model: "default",
            },
            Duration::from_millis(60),
        ),
    )
    .await
    .expect("cancel settle timeout must prevent hanging")?;

    assert!(matches!(outcome1, TurnOutcome::Interrupted));
    assert!(
        !conn.is_session_attached("remote-hang"),
        "cancel settle timeout must detach remote session"
    );
    assert!(cancel_count.load(Ordering::Acquire) >= 1);
    let binding1 = store::load(&ctx.db, &ctx.session_id)
        .await?
        .expect("binding exists");
    assert_eq!(
        binding1.last_synced_seq, 0,
        "zero-update cancel timeout must not advance last_synced_seq"
    );

    // Case 2: Update received before cancel timeout -> Interrupted, detached, watermark advances!
    send_update_before_hang.store(true, Ordering::Release);
    let token2 = CancellationToken::new();
    let cancel_trigger2 = token2.clone();
    let seen2 = Arc::clone(&prompt_seen);
    tokio::spawn(async move {
        seen2.notified().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel_trigger2.cancel();
    });

    let outcome2 = tokio::time::timeout(
        Duration::from_secs(2),
        run_turn_on_connection(
            &ctx,
            &conn,
            &token2,
            AcpTurnTarget {
                agent_id: "apex",
                model: &model,
                provider: "agy",
                acp_cfg: &acp_cfg,
                target_model: "default",
            },
            Duration::from_millis(60),
        ),
    )
    .await
    .expect("cancel settle timeout must prevent hanging")?;

    assert!(matches!(outcome2, TurnOutcome::Interrupted));
    assert!(!conn.is_session_attached("remote-hang"));
    let binding2 = store::load(&ctx.db, &ctx.session_id)
        .await?
        .expect("binding exists");
    assert!(
        binding2.last_synced_seq >= seq1,
        "cancel timeout after receiving an update must advance last_synced_seq past seq1 ({seq1}), got {}",
        binding2.last_synced_seq
    );
    let (remaining_blocks, _) =
        build_prompt_blocks(&ctx, binding2.last_synced_seq, &PromptCapabilities::new()).await?;
    assert!(
        remaining_blocks.is_empty(),
        "already-accepted prompt must not be resent after advancing watermark"
    );
    Ok(())
}

#[tokio::test]
async fn watermark_advances_on_cancelled_and_midstream_error_but_not_zero_update_error()
-> Result<()> {
    let tmp = TempDir::new("watermark");
    let acp_cfg = acp_provider_cfg(5_000);
    let ctx = make_drain_ctx(tmp.path(), "ses-watermark", "agy", acp_cfg.clone()).await?;

    // Mode: 0 = Cancelled response, 1 = immediate error (zero updates), 2 = update then error.
    let prompt_mode = Arc::new(AtomicUsize::new(0));
    let prompt_mode_srv = Arc::clone(&prompt_mode);

    let mut session_caps = SessionCapabilities::new();
    session_caps.resume = Some(SessionResumeCapabilities::new());
    let caps = AgentCapabilities::new()
        .load_session(true)
        .session_capabilities(session_caps);

    let conn = connect_mock_rpc("agy", caps, move |method, id, _params, tx| {
        let mode = Arc::clone(&prompt_mode_srv);
        async move {
            match method.as_str() {
                "session/new" => {
                    let resp = NewSessionResponse::new(SessionId::new("remote-wm"));
                    let _ = tx.send(jsonrpc_ok(
                        id,
                        serde_json::to_value(resp).expect("serialize new_session"),
                    ));
                }
                "session/resume" => {
                    let resp = ResumeSessionResponse::new();
                    let _ = tx.send(jsonrpc_ok(
                        id,
                        serde_json::to_value(resp).expect("serialize resume"),
                    ));
                }
                "session/prompt" => match mode.load(Ordering::Acquire) {
                    0 => {
                        let _ = tx.send(jsonrpc_ok(id, json!({ "stopReason": "cancelled" })));
                    }
                    1 => {
                        let _ = tx.send(jsonrpc_err(id, -32603, "zero-update boom"));
                    }
                    _ => {
                        let _ = tx.send(jsonrpc_update(
                            "remote-wm",
                            SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                ContentBlock::Text(TextContent::new("partial before error")),
                            )),
                        ));
                        // Brief pause so the client processes the update before error arrives.
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        let _ = tx.send(jsonrpc_err(id, -32603, "mid-stream boom"));
                    }
                },
                _ => {
                    let _ = tx.send(jsonrpc_err(id, -32601, "unexpected"));
                }
            }
        }
    })
    .await?;

    let model = ModelRef {
        id: "default".to_owned(),
        provider_id: "agy".to_owned(),
        variant: None,
    };
    let token = CancellationToken::new();

    // 1. StopReason::Cancelled -> Interrupted, watermark advances, session stays attached.
    let seq1 = push_user_message(&ctx, "in-wm-1", "first").await?;
    let outcome1 = run_turn_on_connection(
        &ctx,
        &conn,
        &token,
        AcpTurnTarget {
            agent_id: "apex",
            model: &model,
            provider: "agy",
            acp_cfg: &acp_cfg,
            target_model: "default",
        },
        Duration::from_secs(5),
    )
    .await?;
    assert!(matches!(outcome1, TurnOutcome::Interrupted));
    assert!(conn.is_session_attached("remote-wm"));
    let b1 = store::load(&ctx.db, &ctx.session_id)
        .await?
        .expect("binding exists");
    assert_eq!(
        b1.last_synced_seq, seq1,
        "StopReason::Cancelled must advance last_synced_seq"
    );

    // 2. Zero-update prompt error -> Failed, detached, watermark unchanged!
    let seq2 = push_user_message(&ctx, "in-wm-2", "second").await?;
    assert!(seq2 > seq1);
    prompt_mode.store(1, Ordering::Release);
    let outcome2 = run_turn_on_connection(
        &ctx,
        &conn,
        &token,
        AcpTurnTarget {
            agent_id: "apex",
            model: &model,
            provider: "agy",
            acp_cfg: &acp_cfg,
            target_model: "default",
        },
        Duration::from_secs(5),
    )
    .await?;
    assert!(matches!(outcome2, TurnOutcome::Failed(_)));
    assert!(
        !conn.is_session_attached("remote-wm"),
        "prompt error must detach session"
    );
    let b2 = store::load(&ctx.db, &ctx.session_id)
        .await?
        .expect("binding exists");
    assert_eq!(
        b2.last_synced_seq, seq1,
        "zero-update prompt error must leave last_synced_seq unchanged"
    );
    let (retry_blocks, _) =
        build_prompt_blocks(&ctx, b2.last_synced_seq, &PromptCapabilities::new()).await?;
    assert_eq!(
        retry_blocks.len(),
        1,
        "zero-update failure must leave the unsent user prompt available for retry"
    );

    // 3. Mid-stream error after an update -> Failed, detached, watermark advances past seq2!
    prompt_mode.store(2, Ordering::Release);
    let outcome3 = run_turn_on_connection(
        &ctx,
        &conn,
        &token,
        AcpTurnTarget {
            agent_id: "apex",
            model: &model,
            provider: "agy",
            acp_cfg: &acp_cfg,
            target_model: "default",
        },
        Duration::from_secs(5),
    )
    .await?;
    assert!(matches!(outcome3, TurnOutcome::Failed(_)));
    assert!(!conn.is_session_attached("remote-wm"));
    let b3 = store::load(&ctx.db, &ctx.session_id)
        .await?
        .expect("binding exists");
    assert!(
        b3.last_synced_seq >= seq2,
        "mid-stream error after receiving update must advance last_synced_seq past seq2 ({seq2}), got {}",
        b3.last_synced_seq
    );
    let (remaining_blocks, _) =
        build_prompt_blocks(&ctx, b3.last_synced_seq, &PromptCapabilities::new()).await?;
    assert!(
        remaining_blocks.is_empty(),
        "mid-stream error watermark advance must prevent resending seq2"
    );
    Ok(())
}

#[tokio::test]
async fn tail_drain_captures_late_chunk_and_raw_usage_flows_to_step_ended() -> Result<()> {
    let tmp = TempDir::new("tail-drain");
    let acp_cfg = acp_provider_cfg(5_000);
    let ctx = make_drain_ctx(tmp.path(), "ses-tail-drain", "agy", acp_cfg.clone()).await?;

    let conn = connect_mock_rpc(
        "agy",
        AgentCapabilities::new(),
        move |method, id, _params, tx| async move {
            match method.as_str() {
                "session/new" => {
                    let resp = NewSessionResponse::new(SessionId::new("remote-tail"));
                    let _ = tx.send(jsonrpc_ok(
                        id,
                        serde_json::to_value(resp).expect("serialize new_session"),
                    ));
                }
                "session/prompt" => {
                    let _ = tx.send(jsonrpc_update(
                        "remote-tail",
                        SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                            TextContent::new("hello "),
                        ))),
                    ));
                    // Send PromptResponse with top-level usage, followed immediately by a
                    // trailing chunk arriving right after the response frame.
                    let _ = tx.send(jsonrpc_ok(
                        id,
                        json!({
                            "stopReason": "end_turn",
                            "usage": {
                                "inputTokens": 200,
                                "outputTokens": 50,
                                "thoughtTokens": 15,
                                "cachedReadTokens": 90,
                                "cachedWriteTokens": 12
                            }
                        }),
                    ));
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    let _ = tx.send(jsonrpc_update(
                        "remote-tail",
                        SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                            TextContent::new("world"),
                        ))),
                    ));
                }
                _ => {
                    let _ = tx.send(jsonrpc_err(id, -32601, "unexpected"));
                }
            }
        },
    )
    .await?;

    let _seq = push_user_message(&ctx, "in-tail-1", "say hi").await?;
    let model = ModelRef {
        id: "default".to_owned(),
        provider_id: "agy".to_owned(),
        variant: None,
    };
    let token = CancellationToken::new();

    let outcome = run_turn_on_connection(
        &ctx,
        &conn,
        &token,
        AcpTurnTarget {
            agent_id: "apex",
            model: &model,
            provider: "agy",
            acp_cfg: &acp_cfg,
            target_model: "default",
        },
        Duration::from_secs(5),
    )
    .await?;
    assert!(matches!(outcome, TurnOutcome::Ended));

    let recent = crate::runner::step::recent_turns(&ctx.db, &ctx.session_id, 5).await?;
    let Some(Message::Assistant(assistant)) =
        recent.iter().find(|m| matches!(m, Message::Assistant(_)))
    else {
        anyhow::bail!("expected projected assistant message");
    };
    let combined_text: String = assistant
        .content
        .iter()
        .filter_map(|part| match part {
            AssistantContent::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        combined_text, "hello world",
        "tail drain must capture late chunk arriving right after PromptResponse"
    );
    let tokens = assistant.tokens.expect("step tokens recorded");
    assert_eq!(tokens.input, 200);
    assert_eq!(tokens.output, 50);
    assert_eq!(tokens.reasoning, 15);
    assert_eq!(tokens.reasoning_reported, Some(true));
    assert_eq!(tokens.cache.read, 90);
    assert_eq!(tokens.cache.write, 12);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn runner_forget_session_releases_per_session_acp_processes() -> Result<()> {
    fn pid_exists(pid: u32) -> bool {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn read_pid(path: &Path) -> u32 {
        std::fs::read_to_string(path)
            .expect("read pid file")
            .trim()
            .parse::<u32>()
            .expect("parse pid")
    }

    fn fake_per_session_cfg(pid_file: &Path) -> AcpProviderConfig {
        let init_result = json!({
            "protocolVersion": 1,
            "agentCapabilities": {},
            "agentInfo": { "name": "fake-per-session", "version": "0.1.0" }
        })
        .to_string();
        let script = r#"
printf '%s\n' "$$" > "$PID_FILE.tmp" && mv "$PID_FILE.tmp" "$PID_FILE"
IFS= read -r line
id=$(printf '%s' "$line" | sed -nE 's/.*"id"[[:space:]]*:[[:space:]]*("[^"]*"|[0-9]+).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$INIT_RESULT"
exec /bin/sleep 60
"#;
        serde_json::from_value(json!({
            "command": ["/bin/sh", "-c", script],
            "process_mode": "per_session",
            "environment": {
                "PID_FILE": pid_file.display().to_string(),
                "INIT_RESULT": init_result,
            },
            "timeout": {
                "startup": 5000,
                "request": 5000,
            }
        }))
        .expect("deserialize per_session AcpProviderConfig")
    }

    let tmp = TempDir::new("forget-per-session");
    let pid_target_file = tmp.path().join("target.pid");
    let pid_keep_file = tmp.path().join("keep.pid");

    let mut acp_providers = BTreeMap::new();
    acp_providers.insert(
        "agent-target".to_owned(),
        fake_per_session_cfg(&pid_target_file),
    );
    acp_providers.insert(
        "agent-keep".to_owned(),
        fake_per_session_cfg(&pid_keep_file),
    );

    let mut config = Config::default();
    config.magic_context.enabled = false;
    config.magic_context.dreamer_enabled = false;
    config.llm.acp_providers = acp_providers.clone();
    let config = Arc::new(config);

    let db = Db::open_in_memory().await?;
    let bus = EventBus::new(db.clone());
    let chat: Arc<dyn Chat> = Arc::new(EndpointRouter::from_config(&config.llm)?);
    let model_catalog = ModelCatalog::new(&config.llm);
    let acp_permissions = Arc::new(AcpPermissionBridge::new());
    let acp = Arc::new(AcpHub::new(tmp.path().to_path_buf(), acp_providers, None));

    let runner = Runner::from_parts(RunnerParts {
        config,
        directory: tmp.path().to_path_buf(),
        db,
        bus,
        chat,
        tools: Arc::new(ToolRegistry::new()),
        model_catalog,
        mcp: Arc::new(ox_mcp::Hub::empty()),
        acp: Arc::clone(&acp),
        acp_permissions,
        embedder: None,
        home: tmp.path().to_path_buf(),
    });

    let conn_target = acp.connect("agent-target", "ses-forget-target").await?;
    let conn_keep = acp.connect("agent-keep", "ses-forget-keep").await?;
    let pid_target = read_pid(&pid_target_file);
    let pid_keep = read_pid(&pid_keep_file);
    assert!(
        pid_exists(pid_target),
        "target per_session child must be alive"
    );
    assert!(
        pid_exists(pid_keep),
        "unrelated per_session child must be alive"
    );

    drop(conn_target);
    runner.forget_session("ses-forget-target");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while pid_exists(pid_target) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        !pid_exists(pid_target),
        "Runner::forget_session must reap target per_session child pid {pid_target}"
    );
    assert!(
        pid_exists(pid_keep),
        "Runner::forget_session must not kill unrelated session child pid {pid_keep}"
    );
    assert!(conn_keep.is_alive());

    drop(conn_keep);
    tokio::time::timeout(Duration::from_secs(5), acp.shutdown())
        .await
        .expect("hub shutdown");
    assert!(!pid_exists(pid_keep));
    Ok(())
}

fn agy_usage_update(used: u64, size: u64, turn_usage: Value) -> SessionUpdate {
    let mut meta = serde_json::Map::new();
    meta.insert("antigravity".to_owned(), json!({ "turnUsage": turn_usage }));
    SessionUpdate::UsageUpdate(UsageUpdate::new(used, size).meta(meta))
}

fn agy_all_models_config_options(
    current_model: &str,
    effort: Option<(&str, &[&str])>,
) -> Vec<SessionConfigOption> {
    let model_opt = SessionConfigOption::select(
        "model",
        "Model",
        current_model.to_owned(),
        vec![
            SessionConfigSelectOption::new("gemini-4-neon", "Gemini 4 Neon"),
            SessionConfigSelectOption::new("claude-opus-5-5", "Claude Opus 5.5"),
            SessionConfigSelectOption::new("gemini-pro-orchestrator", "Gemini Pro Orchestrator"),
        ],
    )
    .category(SessionConfigOptionCategory::Model);

    let mut out = vec![model_opt];
    if let Some((current_effort, efforts)) = effort {
        let effort_items: Vec<SessionConfigSelectOption> = efforts
            .iter()
            .map(|val| SessionConfigSelectOption::new((*val).to_owned(), (*val).to_owned()))
            .collect();
        out.push(
            SessionConfigOption::select(
                "thought_level",
                "Thought Level",
                current_effort.to_owned(),
                effort_items,
            )
            .category(SessionConfigOptionCategory::ThoughtLevel),
        );
    }
    out
}

fn agy_available_models_json() -> Value {
    json!({
        "availableModels": [
            { "modelId": "gemini-4-neon-low" },
            { "modelId": "gemini-4-neon-medium" },
            { "modelId": "gemini-4-neon-high" },
            { "modelId": "gemini-4-neon-xhigh" },
            { "modelId": "claude-opus-5-5-low" },
            { "modelId": "claude-opus-5-5-medium" },
            { "modelId": "claude-opus-5-5-high" },
            { "modelId": "gemini-pro-orchestrator" }
        ]
    })
}

#[test]
fn translator_multi_step_agy_turn_usage_delta_produces_last_step_context() {
    let mut translator = AcpTranslator::new("ses-agy-delta".to_owned(), "msg-agy-delta".to_owned());

    // Exact observed agy 1.6.6 3-step turn: 16046 -> 32181 -> 48362 cumulative.
    let u1 = translator.on_update(agy_usage_update(
        16_046,
        1_048_576,
        json!({
            "inputTokens": 15_927,
            "outputTokens": 119,
            "cachedReadTokens": 0,
            "cachedWriteTokens": 0,
            "thoughtTokens": 78,
            "totalTokens": 16_046
        }),
    ));
    assert_eq!(u1.context_window, Some(1_048_576));

    let u2 = translator.on_update(agy_usage_update(
        16_135,
        1_048_576,
        json!({
            "inputTokens": 18_299,
            "outputTokens": 173,
            "cachedReadTokens": 13_709,
            "cachedWriteTokens": 0,
            "thoughtTokens": 91,
            "totalTokens": 32_181
        }),
    ));
    assert_eq!(u2.context_window, Some(1_048_576));

    let u3 = translator.on_update(agy_usage_update(
        16_181,
        1_048_576,
        json!({
            "inputTokens": 20_435,
            "outputTokens": 184,
            "cachedReadTokens": 27_743,
            "cachedWriteTokens": 0,
            "thoughtTokens": 100,
            "totalTokens": 48_362
        }),
    ));
    assert_eq!(u3.context_window, Some(1_048_576));

    // Top-level PromptResponse.usage reports the 3-step cumulative sum (48362),
    // which MUST NOT overwrite the last-step context (16181).
    let raw_usage = json!({
        "inputTokens": 20_435,
        "outputTokens": 184,
        "cachedReadTokens": 27_743,
        "cachedWriteTokens": 0,
        "thoughtTokens": 100,
        "totalTokens": 48_362
    });
    let (tokens, _) = translator.final_usage_and_cost(None, Some(&raw_usage));
    assert_eq!(tokens.input, 2_136);
    assert_eq!(tokens.output, 2);
    assert_eq!(tokens.reasoning, 9);
    assert_eq!(tokens.reasoning_reported, Some(true));
    assert_eq!(tokens.cache.read, 14_034);
    assert_eq!(tokens.cache.write, 0);
    let total =
        tokens.input + tokens.output + tokens.reasoning + tokens.cache.read + tokens.cache.write;
    assert_eq!(
        total, 16_181,
        "final token total must equal last step context (16181), not cumulative 48362"
    );
}

#[test]
fn translator_thought_tokens_deduplication_handles_inclusive_and_exclusive_output() {
    // Inclusive: outputTokens (119) already contains thoughtTokens (78), total == 15927 + 119 == 16046.
    let mut inclusive = AcpTranslator::new("ses-inc".to_owned(), "msg-inc".to_owned());
    let _ = inclusive.on_update(agy_usage_update(
        16_046,
        1_048_576,
        json!({
            "inputTokens": 15_927,
            "outputTokens": 119,
            "thoughtTokens": 78,
            "totalTokens": 16_046
        }),
    ));
    let (inc_tokens, _) = inclusive.final_usage_and_cost(None, None);
    assert_eq!(inc_tokens.output, 41);
    assert_eq!(inc_tokens.reasoning, 78);
    assert_eq!(
        inc_tokens.output + inc_tokens.reasoning,
        119,
        "inclusive outputTokens must be deduplicated so output + reasoning == outputTokens"
    );

    // Exclusive: outputTokens (41) excludes thoughtTokens (78), total == 15927 + 41 + 78 == 16046.
    let mut exclusive = AcpTranslator::new("ses-exc".to_owned(), "msg-exc".to_owned());
    let _ = exclusive.on_update(agy_usage_update(
        16_046,
        1_048_576,
        json!({
            "inputTokens": 15_927,
            "outputTokens": 41,
            "thoughtTokens": 78,
            "totalTokens": 16_046
        }),
    ));
    let (exc_tokens, _) = exclusive.final_usage_and_cost(None, None);
    assert_eq!(exc_tokens.output, 41);
    assert_eq!(exc_tokens.reasoning, 78);
    assert_eq!(
        exc_tokens.input + exc_tokens.output + exc_tokens.reasoning,
        16_046
    );
}

#[test]
fn translator_usage_edge_cases_placeholder_reset_upper_bound_and_generic_agent() {
    // 1. used == 0 placeholder frame does not overwrite valid prior usage,
    //    and non-monotonic counter reset (after compaction) resets baseline cleanly.
    let mut t1 = AcpTranslator::new("ses-edge-1".to_owned(), "msg-edge-1".to_owned());
    let _ = t1.on_update(agy_usage_update(
        10_000,
        1_000_000,
        json!({
            "inputTokens": 9_900,
            "outputTokens": 100,
            "thoughtTokens": 20,
            "totalTokens": 10_000
        }),
    ));
    // Placeholder zero frame with no turnUsage must not wipe last_step_usage.
    let zero_out = t1.on_update(SessionUpdate::UsageUpdate(UsageUpdate::new(0, 1_000_000)));
    assert_eq!(zero_out.context_window, Some(1_000_000));
    let (after_zero, _) = t1.final_usage_and_cost(None, None);
    assert_eq!(after_zero.input, 9_900);
    assert_eq!(after_zero.output, 80);
    assert_eq!(after_zero.reasoning, 20);

    // Counter reset (post-compaction smaller totals) uses the new snapshot as baseline.
    let _ = t1.on_update(agy_usage_update(
        2_500,
        1_000_000,
        json!({
            "inputTokens": 2_400,
            "outputTokens": 100,
            "thoughtTokens": 10,
            "totalTokens": 2_500
        }),
    ));
    let (after_reset, _) = t1.final_usage_and_cost(None, None);
    assert_eq!(after_reset.input, 2_400);
    assert_eq!(after_reset.output, 90);
    assert_eq!(after_reset.reasoning, 10);

    // 2. delta > used upper-bound fail-closed guard falls back to context-only `used`.
    let mut t2 = AcpTranslator::new("ses-edge-2".to_owned(), "msg-edge-2".to_owned());
    let _ = t2.on_update(agy_usage_update(
        5_000,
        1_000_000,
        json!({
            "inputTokens": 12_000,
            "outputTokens": 500,
            "totalTokens": 12_500
        }),
    ));
    let (bounded, _) = t2.final_usage_and_cost(None, None);
    assert_eq!(bounded.input, 5_000);
    assert_eq!(bounded.output, 0);
    assert_eq!(bounded.reasoning, 0);

    // 3. Generic ACP agent (no turnUsage in UsageUpdate):
    //    - cumulative PromptResponse.usage (sum > used) fails closed to `used`.
    let mut t3 = AcpTranslator::new("ses-edge-3".to_owned(), "msg-edge-3".to_owned());
    let _ = t3.on_update(SessionUpdate::UsageUpdate(UsageUpdate::new(4_000, 200_000)));
    let cumulative_raw = json!({
        "inputTokens": 10_000,
        "outputTokens": 300,
        "cachedReadTokens": 2_000
    });
    let (generic_cum, _) = t3.final_usage_and_cost(None, Some(&cumulative_raw));
    assert_eq!(generic_cum.input, 4_000);
    assert_eq!(generic_cum.output, 0);

    //    - single-step PromptResponse.usage (sum <= used) preserves detailed breakdown.
    let single_step_raw = json!({
        "inputTokens": 2_500,
        "outputTokens": 100,
        "cachedReadTokens": 1_400
    });
    let (generic_single, _) = t3.final_usage_and_cost(None, Some(&single_step_raw));
    assert_eq!(generic_single.input, 2_500);
    assert_eq!(generic_single.output, 100);
    assert_eq!(generic_single.cache.read, 1_400);
}

#[tokio::test]
async fn usage_update_context_window_updates_catalog_and_broadcasts_model_updated_only_on_change()
-> Result<()> {
    let tmp = TempDir::new("ctx-window");
    let acp_cfg = acp_provider_cfg(5_000);
    let ctx = make_drain_ctx(tmp.path(), "ses-ctx-window", "agy", acp_cfg.clone()).await?;
    let mut bus_rx = ctx.bus.subscribe();

    let conn = connect_mock_rpc(
        "agy",
        AgentCapabilities::new(),
        move |method, id, _params, tx| async move {
            match method.as_str() {
                "session/new" => {
                    let mut resp = serde_json::to_value(
                        NewSessionResponse::new(SessionId::new("remote-win")).config_options(
                            agy_all_models_config_options(
                                "gemini-4-neon",
                                Some(("high", &["low", "medium", "high", "xhigh"])),
                            ),
                        ),
                    )
                    .expect("serialize new_session");
                    resp["models"] = agy_available_models_json();
                    let _ = tx.send(jsonrpc_ok(id, resp));
                }
                "session/prompt" => {
                    // Emit 3 steps with the exact same window (1_048_576).
                    let _ = tx.send(jsonrpc_update(
                        "remote-win",
                        agy_usage_update(
                            16_046,
                            1_048_576,
                            json!({
                                "inputTokens": 15_927,
                                "outputTokens": 119,
                                "cachedReadTokens": 0,
                                "cachedWriteTokens": 0,
                                "thoughtTokens": 78,
                                "totalTokens": 16_046
                            }),
                        ),
                    ));
                    let _ = tx.send(jsonrpc_update(
                        "remote-win",
                        agy_usage_update(
                            16_135,
                            1_048_576,
                            json!({
                                "inputTokens": 18_299,
                                "outputTokens": 173,
                                "cachedReadTokens": 13_709,
                                "cachedWriteTokens": 0,
                                "thoughtTokens": 91,
                                "totalTokens": 32_181
                            }),
                        ),
                    ));
                    let _ = tx.send(jsonrpc_update(
                        "remote-win",
                        agy_usage_update(
                            16_181,
                            1_048_576,
                            json!({
                                "inputTokens": 20_435,
                                "outputTokens": 184,
                                "cachedReadTokens": 27_743,
                                "cachedWriteTokens": 0,
                                "thoughtTokens": 100,
                                "totalTokens": 48_362
                            }),
                        ),
                    ));
                    let _ = tx.send(jsonrpc_update(
                        "remote-win",
                        SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                            TextContent::new("done"),
                        ))),
                    ));
                    let _ = tx.send(jsonrpc_ok(
                        id,
                        json!({
                            "stopReason": "end_turn",
                            "usage": {
                                "inputTokens": 20_435,
                                "outputTokens": 184,
                                "cachedReadTokens": 27_743,
                                "cachedWriteTokens": 0,
                                "thoughtTokens": 100,
                                "totalTokens": 48_362
                            }
                        }),
                    ));
                }
                _ => {
                    let _ = tx.send(jsonrpc_err(id, -32601, "unexpected"));
                }
            }
        },
    )
    .await?;

    let _ = push_user_message(&ctx, "in-win-1", "run tools").await?;
    let model = ModelRef {
        id: "gemini-4-neon".to_owned(),
        provider_id: "agy".to_owned(),
        variant: None,
    };
    let token = CancellationToken::new();
    let outcome = run_turn_on_connection(
        &ctx,
        &conn,
        &token,
        AcpTurnTarget {
            agent_id: "apex",
            model: &model,
            provider: "agy",
            acp_cfg: &acp_cfg,
            target_model: "gemini-4-neon",
        },
        Duration::from_secs(5),
    )
    .await?;
    assert!(matches!(outcome, TurnOutcome::Ended));

    assert_eq!(
        ctx.model_catalog.window_of_for("agy", "gemini-4-neon"),
        Some(1_048_576),
        "UsageUpdate.size must populate ModelCatalog window_of_for"
    );

    let mut model_updated_count = 0usize;
    while let Ok(env) = bus_rx.try_recv() {
        if env.kind == "model.updated" {
            model_updated_count += 1;
            assert_eq!(
                env.location.as_ref().map(|loc| loc.directory.as_str()),
                Some(tmp.path().to_string_lossy().as_ref())
            );
        }
    }
    assert_eq!(
        model_updated_count, 1,
        "model.updated must broadcast exactly once across 3 steps with identical size"
    );

    let recent = crate::runner::step::recent_turns(&ctx.db, &ctx.session_id, 5).await?;
    let Some(Message::Assistant(assistant)) =
        recent.iter().find(|m| matches!(m, Message::Assistant(_)))
    else {
        anyhow::bail!("expected projected assistant message");
    };
    let tokens = assistant.tokens.expect("assistant tokens recorded");
    assert_eq!(tokens.input, 2_136);
    assert_eq!(tokens.output, 2);
    assert_eq!(tokens.reasoning, 9);
    assert_eq!(tokens.cache.read, 14_034);
    assert_eq!(
        tokens.input + tokens.output + tokens.reasoning + tokens.cache.read + tokens.cache.write,
        16_181
    );
    Ok(())
}

#[tokio::test]
async fn switching_to_model_without_thought_level_preserves_other_models_reasoning_and_context()
-> Result<()> {
    let tmp = TempDir::new("preserve-catalog");
    let acp_cfg = acp_provider_cfg(5_000);
    let ctx = make_drain_ctx(tmp.path(), "ses-preserve-cat", "agy", acp_cfg.clone()).await?;

    let conn = connect_mock_rpc(
        "agy",
        AgentCapabilities::new(),
        move |method, id, params, tx| async move {
            match method.as_str() {
                "session/new" => {
                    let mut resp = serde_json::to_value(
                        NewSessionResponse::new(SessionId::new("remote-cat")).config_options(
                            agy_all_models_config_options(
                                "gemini-4-neon",
                                Some(("high", &["low", "medium", "high", "xhigh"])),
                            ),
                        ),
                    )
                    .expect("serialize new_session");
                    resp["models"] = agy_available_models_json();
                    let _ = tx.send(jsonrpc_ok(id, resp));
                }
                "session/set_config_option" => {
                    let value = params
                        .get("value")
                        .and_then(Value::as_str)
                        .unwrap_or("gemini-pro-orchestrator");
                    // Orchestrator has NO thought_level config option.
                    let opts = agy_all_models_config_options(value, None);
                    let resp = SetSessionConfigOptionResponse::new(opts);
                    let _ = tx.send(jsonrpc_ok(
                        id,
                        serde_json::to_value(resp).expect("serialize set_config_option"),
                    ));
                }
                "session/prompt" => {
                    let _ = tx.send(jsonrpc_update(
                        "remote-cat",
                        agy_usage_update(
                            8_000,
                            1_048_576,
                            json!({
                                "inputTokens": 7_900,
                                "outputTokens": 100,
                                "totalTokens": 8_000
                            }),
                        ),
                    ));
                    let _ = tx.send(jsonrpc_ok(id, json!({ "stopReason": "end_turn" })));
                }
                _ => {
                    let _ = tx.send(jsonrpc_err(id, -32601, "unexpected"));
                }
            }
        },
    )
    .await?;

    let token = CancellationToken::new();

    // Turn 1 on gemini-4-neon learns per-model reasoning levels and context window 1_048_576.
    let _ = push_user_message(&ctx, "in-cat-1", "first").await?;
    let neon_model = ModelRef {
        id: "gemini-4-neon".to_owned(),
        provider_id: "agy".to_owned(),
        variant: None,
    };
    let res1 = run_turn_on_connection(
        &ctx,
        &conn,
        &token,
        AcpTurnTarget {
            agent_id: "apex",
            model: &neon_model,
            provider: "agy",
            acp_cfg: &acp_cfg,
            target_model: "gemini-4-neon",
        },
        Duration::from_secs(5),
    )
    .await?;
    assert!(matches!(res1, TurnOutcome::Ended));
    assert_eq!(
        ctx.model_catalog.window_of_for("agy", "gemini-4-neon"),
        Some(1_048_576)
    );

    // Turn 2 switches to gemini-pro-orchestrator (no thought_level option).
    let _ = push_user_message(&ctx, "in-cat-2", "second").await?;
    let orch_model = ModelRef {
        id: "gemini-pro-orchestrator".to_owned(),
        provider_id: "agy".to_owned(),
        variant: None,
    };
    let res2 = run_turn_on_connection(
        &ctx,
        &conn,
        &token,
        AcpTurnTarget {
            agent_id: "apex",
            model: &orch_model,
            provider: "agy",
            acp_cfg: &acp_cfg,
            target_model: "gemini-pro-orchestrator",
        },
        Duration::from_secs(5),
    )
    .await?;
    assert!(matches!(res2, TurnOutcome::Ended));

    let cached = ctx.model_catalog.cached();
    let neon = cached
        .iter()
        .find(|m| m.provider == "agy" && m.id == "gemini-4-neon")
        .expect("gemini-4-neon in catalog");
    let claude = cached
        .iter()
        .find(|m| m.provider == "agy" && m.id == "claude-opus-5-5")
        .expect("claude-opus-5-5 in catalog");
    let orch = cached
        .iter()
        .find(|m| m.provider == "agy" && m.id == "gemini-pro-orchestrator")
        .expect("gemini-pro-orchestrator in catalog");

    let neon_efforts: Vec<&str> = neon
        .supported_reasoning_levels
        .iter()
        .map(|l| l.effort.as_str())
        .collect();
    let claude_efforts: Vec<&str> = claude
        .supported_reasoning_levels
        .iter()
        .map(|l| l.effort.as_str())
        .collect();
    assert_eq!(neon_efforts, vec!["low", "medium", "high", "xhigh"]);
    assert_eq!(claude_efforts, vec!["low", "medium", "high"]);
    assert!(orch.supported_reasoning_levels.is_empty());
    assert_eq!(
        neon.context,
        Some(1_048_576),
        "learned context window on gemini-4-neon must survive switching models"
    );
    Ok(())
}

#[tokio::test]
async fn current_mode_update_syncs_binding_and_persists_to_acp_session() -> Result<()> {
    let tmp = TempDir::new("mode-update");
    let acp_cfg = acp_provider_cfg(5_000);
    let ctx = make_drain_ctx(tmp.path(), "ses-mode-upd", "agy", acp_cfg.clone()).await?;

    let conn = connect_mock_rpc(
        "agy",
        AgentCapabilities::new(),
        move |method, id, _params, tx| async move {
            match method.as_str() {
                "session/new" => {
                    let resp = NewSessionResponse::new(SessionId::new("remote-mode"))
                        .modes(mode_state("auto"));
                    let _ = tx.send(jsonrpc_ok(
                        id,
                        serde_json::to_value(resp).expect("serialize new_session"),
                    ));
                }
                "session/prompt" => {
                    let _ = tx.send(jsonrpc_update(
                        "remote-mode",
                        SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new(
                            SessionModeId::new("plan"),
                        )),
                    ));
                    let _ = tx.send(jsonrpc_update(
                        "remote-mode",
                        SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                            TextContent::new("switched to plan"),
                        ))),
                    ));
                    let _ = tx.send(jsonrpc_ok(id, json!({ "stopReason": "end_turn" })));
                }
                _ => {
                    let _ = tx.send(jsonrpc_err(id, -32601, "unexpected"));
                }
            }
        },
    )
    .await?;

    let _ = push_user_message(&ctx, "in-mode-1", "enter plan mode").await?;
    let model = ModelRef {
        id: "default".to_owned(),
        provider_id: "agy".to_owned(),
        variant: None,
    };
    let token = CancellationToken::new();
    let outcome = run_turn_on_connection(
        &ctx,
        &conn,
        &token,
        AcpTurnTarget {
            agent_id: "apex",
            model: &model,
            provider: "agy",
            acp_cfg: &acp_cfg,
            target_model: "default",
        },
        Duration::from_secs(5),
    )
    .await?;
    assert!(matches!(outcome, TurnOutcome::Ended));

    let binding = store::load(&ctx.db, &ctx.session_id)
        .await?
        .expect("acp_session binding exists");
    assert_eq!(binding.remote_mode.as_deref(), Some("plan"));
    assert_eq!(
        conn.attached_session_mode("remote-mode").as_deref(),
        Some("plan")
    );
    Ok(())
}

#[tokio::test]
async fn forward_mcp_maps_enabled_remote_http_servers_and_respects_gates() -> Result<()> {
    let mut mcp_cfg = ox_core::config::McpConfig::default();
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".to_owned(), "Bearer tok".to_owned());
    mcp_cfg.servers.insert(
        "remote_ok".to_owned(),
        McpServerConfig::Remote(McpRemoteConfig {
            url: "https://mcp.example.com/rpc".to_owned(),
            headers: Some(headers),
            disabled: false,
            protocol: ox_core::config::McpProtocol::Auto,
            timeout: ox_core::config::McpTimeout::default(),
        }),
    );
    mcp_cfg.servers.insert(
        "remote_disabled".to_owned(),
        McpServerConfig::Remote(McpRemoteConfig {
            url: "https://disabled.example.com/rpc".to_owned(),
            headers: None,
            disabled: true,
            protocol: ox_core::config::McpProtocol::Auto,
            timeout: ox_core::config::McpTimeout::default(),
        }),
    );
    mcp_cfg.servers.insert(
        "local_stdio".to_owned(),
        McpServerConfig::Local(McpLocalConfig {
            command: vec!["/bin/echo".to_owned()],
            cwd: None,
            environment: None,
            disabled: false,
            protocol: ox_core::config::McpProtocol::Auto,
            timeout: ox_core::config::McpTimeout::default(),
        }),
    );

    let caps_http = AgentCapabilities::new().mcp_capabilities(McpCapabilities::new().http(true));
    let caps_no_http =
        AgentCapabilities::new().mcp_capabilities(McpCapabilities::new().http(false));

    let mut cfg_enabled = acp_provider_cfg(5_000);
    cfg_enabled.forward_mcp = true;
    let mut cfg_disabled = acp_provider_cfg(5_000);
    cfg_disabled.forward_mcp = false;

    // Gate 1: forward_mcp = false -> empty
    assert!(build_forwarded_mcp_servers(&cfg_disabled, &caps_http, &mcp_cfg).is_empty());
    // Gate 2: mcpCapabilities.http = false -> empty
    assert!(build_forwarded_mcp_servers(&cfg_enabled, &caps_no_http, &mcp_cfg).is_empty());
    // Gate 3: both enabled -> only enabled Remote HTTP server with headers
    let forwarded = build_forwarded_mcp_servers(&cfg_enabled, &caps_http, &mcp_cfg);
    assert_eq!(forwarded.len(), 1);
    let McpServer::Http(http) = &forwarded[0] else {
        anyhow::bail!("expected McpServer::Http");
    };
    assert_eq!(http.name, "remote_ok");
    assert_eq!(http.url, "https://mcp.example.com/rpc");
    assert_eq!(http.headers.len(), 1);
    assert_eq!(http.headers[0].name, "Authorization");
    assert_eq!(http.headers[0].value, "Bearer tok");

    // End-to-end check on `new_session` wire params via ensure_remote_session.
    let tmp = TempDir::new("forward-mcp");
    let mut ctx = make_drain_ctx(tmp.path(), "ses-fwd-mcp", "agy", cfg_enabled.clone()).await?;
    let mut new_config = (*ctx.config).clone();
    new_config.mcp = mcp_cfg;
    ctx.config = Arc::new(new_config);

    let seen_mcp: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let seen_srv = Arc::clone(&seen_mcp);
    let conn = connect_mock_rpc("agy", caps_http, move |method, id, params, tx| {
        let seen = Arc::clone(&seen_srv);
        async move {
            if method == "session/new" {
                *seen.lock().expect("lock") = params.get("mcpServers").cloned();
                let resp = NewSessionResponse::new(SessionId::new("remote-mcp"));
                let _ = tx.send(jsonrpc_ok(
                    id,
                    serde_json::to_value(resp).expect("serialize new_session"),
                ));
            } else {
                let _ = tx.send(jsonrpc_err(id, -32601, "unexpected"));
            }
        }
    })
    .await?;

    let _ = ensure_remote_session(&ctx, &conn, "agy", &cfg_enabled, Duration::from_secs(2)).await?;
    let wire_mcp = seen_mcp
        .lock()
        .expect("lock")
        .clone()
        .expect("mcpServers field sent on session/new");
    let items = wire_mcp.as_array().expect("mcpServers array");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["type"], "http");
    assert_eq!(items[0]["name"], "remote_ok");
    assert_eq!(items[0]["url"], "https://mcp.example.com/rpc");
    assert_eq!(items[0]["headers"][0]["name"], "Authorization");
    assert_eq!(items[0]["headers"][0]["value"], "Bearer tok");
    Ok(())
}

#[tokio::test]
async fn session_fork_head_inherits_remote_history_and_mid_history_falls_back_to_new() -> Result<()>
{
    let tmp = TempDir::new("acp-fork");
    let acp_cfg = acp_provider_cfg(5_000);
    let parent_ctx = make_drain_ctx(tmp.path(), "ses-parent", "agy", acp_cfg.clone()).await?;

    // Turn 1 on parent: user + assistant.
    let _user1_seq = push_user_message(&parent_ctx, "in-p-1", "remember alpha").await?;
    let mut session_caps = SessionCapabilities::new();
    session_caps.fork = Some(SessionForkCapabilities::new());
    let caps = AgentCapabilities::new().session_capabilities(session_caps);

    let recorded_calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let calls_srv = Arc::clone(&recorded_calls);
    let conn = connect_mock_rpc("agy", caps, move |method, id, params, tx| {
        let calls = Arc::clone(&calls_srv);
        async move {
            calls
                .lock()
                .expect("lock")
                .push((method.clone(), params.clone()));
            match method.as_str() {
                "session/new" => {
                    let count = calls
                        .lock()
                        .expect("lock")
                        .iter()
                        .filter(|(m, _)| m == "session/new")
                        .count();
                    let resp =
                        NewSessionResponse::new(SessionId::new(format!("remote-new-{count}")));
                    let _ = tx.send(jsonrpc_ok(
                        id,
                        serde_json::to_value(resp).expect("serialize new_session"),
                    ));
                }
                "session/fork" => {
                    let resp = ForkSessionResponse::new(SessionId::new("remote-forked-1"));
                    let _ = tx.send(jsonrpc_ok(
                        id,
                        serde_json::to_value(resp).expect("serialize fork_session"),
                    ));
                }
                "session/prompt" => {
                    let _ = tx.send(jsonrpc_ok(id, json!({ "stopReason": "end_turn" })));
                }
                _ => {
                    let _ = tx.send(jsonrpc_err(id, -32601, "unexpected"));
                }
            }
        }
    })
    .await?;

    let model = ModelRef {
        id: "default".to_owned(),
        provider_id: "agy".to_owned(),
        variant: None,
    };
    let token = CancellationToken::new();
    let res = run_turn_on_connection(
        &parent_ctx,
        &conn,
        &token,
        AcpTurnTarget {
            agent_id: "apex",
            model: &model,
            provider: "agy",
            acp_cfg: &acp_cfg,
            target_model: "default",
        },
        Duration::from_secs(5),
    )
    .await?;
    assert!(matches!(res, TurnOutcome::Ended));

    // Find parent's assistant message id (head of parent).
    let parent_rows =
        crate::runner::step::rows_after_with_seq(&parent_ctx.db, "ses-parent", 0).await?;
    let (head_seq, head_msg_id) = parent_rows
        .iter()
        .rev()
        .find_map(|(seq, val)| Some((*seq, val.get("id")?.as_str()?.to_owned())))
        .expect("parent head message");

    // 1. Fork at head (Through head_msg_id) with production-shaped <fork-notice>
    //    (InboxEnqueued(Item::Synthetic) + InboxDelivered, so the notice projects at seq > head_seq).
    parent_ctx
        .bus
        .publish_fork_with_notice(
            SessionEventData::SessionForked {
                session_id: "ses-child-head".to_owned(),
                parent_id: "ses-parent".to_owned(),
                boundary: ForkBoundary::Through {
                    message_id: head_msg_id.clone(),
                },
                instructions: None,
                instruction_entries: None,
            },
            SessionEventData::InboxEnqueued {
                session_id: "ses-child-head".to_owned(),
                inbox_id: "msg_fork_notice_ses-child-head".to_owned(),
                item: Item::Synthetic {
                    payload: SyntheticPayload {
                        text: "<fork-notice>\nForked at head\n</fork-notice>".to_owned(),
                        description: Some("Fork notice".to_owned()),
                        metadata: None,
                    },
                    delivery: Delivery::Steer,
                },
            },
        )
        .await?;
    parent_ctx
        .bus
        .publish(SessionEventData::InboxDelivered {
            session_id: "ses-child-head".to_owned(),
            inbox_id: "msg_fork_notice_ses-child-head".to_owned(),
        })
        .await?;

    let mut child_head_ctx = parent_ctx.clone();
    child_head_ctx.session_id = "ses-child-head".to_owned();
    let _ = push_user_message(&child_head_ctx, "in-c-1", "what was alpha?").await?;

    let child_res = run_turn_on_connection(
        &child_head_ctx,
        &conn,
        &token,
        AcpTurnTarget {
            agent_id: "apex",
            model: &model,
            provider: "agy",
            acp_cfg: &acp_cfg,
            target_model: "default",
        },
        Duration::from_secs(5),
    )
    .await?;
    assert!(matches!(child_res, TurnOutcome::Ended));

    let child_binding = store::load(&parent_ctx.db, "ses-child-head")
        .await?
        .expect("child binding saved");
    assert_eq!(child_binding.remote_session_id, "remote-forked-1");
    assert!(child_binding.last_synced_seq > head_seq);

    // Inspect the exact prompt blocks sent on the forked child's first turn:
    // MUST contain <fork-notice> and "what was alpha?", and MUST NOT resend "remember alpha"!
    let calls = recorded_calls.lock().expect("lock").clone();
    let fork_call = calls
        .iter()
        .find(|(m, _)| m == "session/fork")
        .expect("session/fork must be invoked for head fork");
    assert_eq!(fork_call.1["sessionId"], "remote-new-1");

    let child_prompt = calls
        .iter()
        .rev()
        .find(|(m, p)| m == "session/prompt" && p["sessionId"] == "remote-forked-1")
        .expect("child session/prompt call");
    let prompt_texts: Vec<&str> = child_prompt.1["prompt"]
        .as_array()
        .expect("prompt blocks")
        .iter()
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect();
    assert!(
        prompt_texts.iter().any(|t| t.contains("<fork-notice>")),
        "child prompt must include <fork-notice>: {prompt_texts:?}"
    );
    assert!(
        prompt_texts.iter().any(|t| t.contains("what was alpha?")),
        "child prompt must include new user turn: {prompt_texts:?}"
    );
    assert!(
        !prompt_texts.iter().any(|t| t.contains("remember alpha")),
        "child prompt must NOT resend copied parent history: {prompt_texts:?}"
    );

    // 2. Now advance parent with Turn 2, then fork at Turn 1's head (mid-history / diverged parent).
    //    Must fail closed and fall back to `session/new`!
    let _ = push_user_message(&parent_ctx, "in-p-2", "parent diverged").await?;
    let _ = run_turn_on_connection(
        &parent_ctx,
        &conn,
        &token,
        AcpTurnTarget {
            agent_id: "apex",
            model: &model,
            provider: "agy",
            acp_cfg: &acp_cfg,
            target_model: "default",
        },
        Duration::from_secs(5),
    )
    .await?;

    parent_ctx
        .bus
        .publish_fork_with_notice(
            SessionEventData::SessionForked {
                session_id: "ses-child-mid".to_owned(),
                parent_id: "ses-parent".to_owned(),
                boundary: ForkBoundary::Through {
                    message_id: head_msg_id,
                },
                instructions: None,
                instruction_entries: None,
            },
            SessionEventData::SessionSynthetic {
                session_id: "ses-child-mid".to_owned(),
                text: "<fork-notice>\nMid fork\n</fork-notice>".to_owned(),
                description: Some("Fork notice".to_owned()),
                metadata: None,
            },
        )
        .await?;

    let mut child_mid_ctx = parent_ctx.clone();
    child_mid_ctx.session_id = "ses-child-mid".to_owned();
    let (mid_binding, _, _) = ensure_remote_session(
        &child_mid_ctx,
        &conn,
        "agy",
        &acp_cfg,
        Duration::from_secs(2),
    )
    .await?;
    assert_eq!(
        mid_binding.remote_session_id, "remote-new-2",
        "mid-history / diverged-parent fork must fall back to session/new"
    );
    assert_eq!(mid_binding.last_synced_seq, 0);
    Ok(())
}

#[tokio::test]
async fn compact_forwards_when_advertised_and_filters_acp_notice_when_unsupported() -> Result<()> {
    let tmp = TempDir::new("acp-compact");
    let acp_cfg = acp_provider_cfg(5_000);

    // Case 1: Agent advertises "compact" -> sends "/compact", emits CompactionStarted +
    // CompactionEnded, and updates context window in ModelCatalog.
    let ctx_ok = make_drain_ctx(tmp.path(), "ses-cmp-ok", "agy", acp_cfg.clone()).await?;
    let mut bus_rx = ctx_ok.bus.subscribe();
    let prompt_texts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let prompt_texts_srv = Arc::clone(&prompt_texts);

    let conn_ok = connect_mock_rpc(
        "agy",
        AgentCapabilities::new(),
        move |method, id, params, tx| {
            let prompts = Arc::clone(&prompt_texts_srv);
            async move {
                match method.as_str() {
                    "session/new" => {
                        let resp = NewSessionResponse::new(SessionId::new("remote-cmp-ok"))
                            .config_options(agy_all_models_config_options(
                                "gemini-4-neon",
                                Some(("high", &["low", "medium", "high", "xhigh"])),
                            ));
                        let _ = tx.send(jsonrpc_ok(
                            id,
                            serde_json::to_value(resp).expect("serialize new_session"),
                        ));
                        // Early out-of-turn available_commands_update right after session/new.
                        let _ = tx.send(jsonrpc_update(
                            "remote-cmp-ok",
                            SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(
                                vec![AvailableCommand::new("compact", "Compact context")],
                            )),
                        ));
                    }
                    "session/prompt" => {
                        if let Some(first) = params["prompt"]
                            .as_array()
                            .and_then(|arr| arr.first())
                            .and_then(|b| b.get("text"))
                            .and_then(Value::as_str)
                        {
                            prompts.lock().expect("lock").push(first.to_owned());
                        }
                        let _ = tx.send(jsonrpc_update(
                            "remote-cmp-ok",
                            SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                ContentBlock::Text(TextContent::new("Context compacted cleanly.")),
                            )),
                        ));
                        let _ = tx.send(jsonrpc_update(
                            "remote-cmp-ok",
                            agy_usage_update(
                                3_200,
                                1_048_576,
                                json!({
                                    "inputTokens": 3_100,
                                    "outputTokens": 100,
                                    "totalTokens": 3_200
                                }),
                            ),
                        ));
                        let _ = tx.send(jsonrpc_ok(id, json!({ "stopReason": "end_turn" })));
                    }
                    _ => {
                        let _ = tx.send(jsonrpc_err(id, -32601, "unexpected"));
                    }
                }
            }
        },
    )
    .await?;

    let (binding_ok, _, _) =
        ensure_remote_session(&ctx_ok, &conn_ok, "agy", &acp_cfg, Duration::from_secs(2)).await?;
    // Poll briefly until the out-of-turn available_commands_update lands on attached state.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while conn_ok
        .attached_session_commands(&binding_ok.remote_session_id)
        .is_empty()
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let model = ModelRef {
        id: "gemini-4-neon".to_owned(),
        provider_id: "agy".to_owned(),
        variant: None,
    };
    let token = CancellationToken::new();
    let plan_ok = prepare_compact_on_connection(
        &ctx_ok,
        conn_ok.clone(),
        None,
        "gemini-4-neon".to_owned(),
        &acp_cfg,
        binding_ok,
        &token,
    )
    .await;
    assert!(matches!(plan_ok, Ok(AcpCompactPlan::Ready(_))));

    let fold_res = run_visible_acp_plan(
        &ctx_ok,
        &token,
        CompactionReason::Manual,
        None,
        &model,
        plan_ok,
    )
    .await
    .map_err(|err| anyhow::anyhow!(err.message))?;
    assert_eq!(fold_res, BudgetFold::Published);
    assert_eq!(*prompt_texts.lock().expect("lock"), vec!["/compact"]);
    assert_eq!(
        ctx_ok.model_catalog.window_of_for("agy", "gemini-4-neon"),
        Some(1_048_576)
    );

    let mut saw_started = false;
    let mut saw_ended = false;
    while let Ok(env) = bus_rx.try_recv() {
        match env.kind.as_str() {
            "session.compaction.started" => saw_started = true,
            "session.compaction.ended" => {
                saw_ended = true;
                assert_eq!(env.data["text"], "Context compacted cleanly.");
            }
            _ => {}
        }
    }
    assert!(saw_started, "CompactionStarted must be published");
    assert!(saw_ended, "CompactionEnded must be published");

    // Case 2: Agent does NOT advertise "compact" -> emits SessionSynthetic with acpNotice: true,
    // and next user turn's build_prompt_blocks MUST skip that notice!
    let ctx_unsup = make_drain_ctx(tmp.path(), "ses-cmp-unsup", "agy", acp_cfg.clone()).await?;
    let conn_unsup = connect_mock_rpc(
        "agy",
        AgentCapabilities::new(),
        move |method, id, _params, tx| async move {
            if method == "session/new" {
                let resp = NewSessionResponse::new(SessionId::new("remote-cmp-unsup"));
                let _ = tx.send(jsonrpc_ok(
                    id,
                    serde_json::to_value(resp).expect("serialize new_session"),
                ));
            } else {
                let _ = tx.send(jsonrpc_err(id, -32601, "unexpected"));
            }
        },
    )
    .await?;

    let (binding_unsup, _, _) = ensure_remote_session(
        &ctx_unsup,
        &conn_unsup,
        "agy",
        &acp_cfg,
        Duration::from_secs(2),
    )
    .await?;
    let plan_unsup = prepare_compact_on_connection(
        &ctx_unsup,
        conn_unsup.clone(),
        None,
        "gemini-4-neon".to_owned(),
        &acp_cfg,
        binding_unsup,
        &token,
    )
    .await;
    assert!(matches!(plan_unsup, Ok(AcpCompactPlan::Unsupported)));

    let unsup_res = run_visible_acp_plan(
        &ctx_unsup,
        &token,
        CompactionReason::Manual,
        None,
        &model,
        plan_unsup,
    )
    .await
    .map_err(|err| anyhow::anyhow!(err.message))?;
    assert_eq!(unsup_res, BudgetFold::Skipped);

    let _ = push_user_message(&ctx_unsup, "in-unsup-1", "real user prompt").await?;
    let (blocks, _) = build_prompt_blocks(&ctx_unsup, 0, &PromptCapabilities::new()).await?;
    let texts: Vec<&str> = blocks
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        texts,
        vec!["real user prompt"],
        "acpNotice synthetic row must never be forwarded to the external ACP agent"
    );
    Ok(())
}

#[test]
fn attachment_to_block_maps_image_audio_text_blob_and_capability_fallbacks() {
    let full_caps = PromptCapabilities::new()
        .image(true)
        .audio(true)
        .embedded_context(true);
    let no_caps = PromptCapabilities::new();

    let image_file = FileAttachment {
        data: Arc::from("iVBORw0KGgo="),
        mime: "image/png".to_owned(),
        source: FileSource::Inline,
        name: Some("shot.png".to_owned()),
        description: None,
        mention: None,
    };
    assert!(matches!(
        attachment_to_block(&image_file, &full_caps),
        Some(ContentBlock::Image(img)) if img.mime_type == "image/png" && img.data == "iVBORw0KGgo="
    ));
    assert!(matches!(
        attachment_to_block(&image_file, &no_caps),
        Some(ContentBlock::Text(t)) if t.text.contains("[attached file: shot.png (image/png)]")
    ));

    let audio_file = FileAttachment {
        data: Arc::from("UklGRg=="),
        mime: "audio/wav".to_owned(),
        source: FileSource::Inline,
        name: Some("clip.wav".to_owned()),
        description: None,
        mention: None,
    };
    assert!(matches!(
        attachment_to_block(&audio_file, &full_caps),
        Some(ContentBlock::Audio(aud)) if aud.mime_type == "audio/wav" && aud.data == "UklGRg=="
    ));
    assert!(matches!(
        attachment_to_block(&audio_file, &no_caps),
        Some(ContentBlock::Text(t)) if t.text.contains("[attached file: clip.wav (audio/wav)]")
    ));

    let text_b64 = base64::engine::general_purpose::STANDARD.encode("hello json {\"a\":1}");
    let text_file = FileAttachment {
        data: Arc::from(text_b64),
        mime: "application/json".to_owned(),
        source: FileSource::Uri {
            uri: "file:///tmp/data.json".to_owned(),
        },
        name: Some("data.json".to_owned()),
        description: None,
        mention: None,
    };
    match attachment_to_block(&text_file, &full_caps) {
        Some(ContentBlock::Resource(res)) => match res.resource {
            EmbeddedResourceResource::TextResourceContents(text) => {
                assert_eq!(text.text, "hello json {\"a\":1}");
                assert_eq!(text.uri, "file:///tmp/data.json");
                assert_eq!(text.mime_type.as_deref(), Some("application/json"));
            }
            other => panic!("expected TextResourceContents, got {other:?}"),
        },
        other => panic!("expected ContentBlock::Resource, got {other:?}"),
    }
    assert!(matches!(
        attachment_to_block(&text_file, &no_caps),
        Some(ContentBlock::Text(t))
            if t.text.contains("[attached file: file:///tmp/data.json (application/json)]")
    ));

    let bin_b64 = base64::engine::general_purpose::STANDARD.encode([0x25, 0x50, 0x44, 0x46, 0xff]);
    let bin_file = FileAttachment {
        data: Arc::from(bin_b64.clone()),
        mime: "application/pdf".to_owned(),
        source: FileSource::Inline,
        name: Some("report.pdf".to_owned()),
        description: None,
        mention: None,
    };
    match attachment_to_block(&bin_file, &full_caps) {
        Some(ContentBlock::Resource(res)) => match res.resource {
            EmbeddedResourceResource::BlobResourceContents(blob) => {
                assert_eq!(blob.blob, bin_b64);
                assert_eq!(blob.uri, "file:///report.pdf");
                assert_eq!(blob.mime_type.as_deref(), Some("application/pdf"));
            }
            other => panic!("expected BlobResourceContents, got {other:?}"),
        },
        other => panic!("expected ContentBlock::Resource, got {other:?}"),
    }
    assert!(matches!(
        attachment_to_block(&bin_file, &no_caps),
        Some(ContentBlock::Text(t)) if t.text.contains("[attached file: report.pdf (application/pdf)]")
    ));
}

#[tokio::test]
async fn generate_on_acp_session_fails_fast_without_http_call() -> Result<()> {
    let tmp = TempDir::new("generate-acp");
    let acp_cfg = acp_provider_cfg(5_000);

    let mut config = Config::default();
    config.magic_context.enabled = false;
    config.magic_context.dreamer_enabled = false;
    config.llm.providers.insert(
        "agy".to_owned(),
        ProviderConfig {
            base_url: String::new(),
            api_key: None,
            protocol: Some(Protocol::Acp),
            limits: Default::default(),
        },
    );
    config.llm.acp_providers.insert("agy".to_owned(), acp_cfg);
    config.llm.models.insert(
        "aliased-agy".to_owned(),
        ModelRouteConfig {
            candidates: vec![CandidateConfig {
                provider: "agy".to_owned(),
                model: "gemini-4-neon".to_owned(),
            }],
        },
    );
    let config = Arc::new(config);

    let db = Db::open_in_memory().await?;
    let bus = EventBus::new(db.clone());
    let chat: Arc<dyn Chat> = Arc::new(EndpointRouter::from_config(&config.llm)?);
    let model_catalog = ModelCatalog::new(&config.llm);
    let acp_permissions = Arc::new(AcpPermissionBridge::new());
    let acp = Arc::new(AcpHub::new(
        tmp.path().to_path_buf(),
        config.llm.acp_providers.clone(),
        None,
    ));

    let runner = Runner::from_parts(RunnerParts {
        config,
        directory: tmp.path().to_path_buf(),
        db: db.clone(),
        bus: bus.clone(),
        chat,
        tools: Arc::new(ToolRegistry::new()),
        model_catalog,
        mcp: Arc::new(ox_mcp::Hub::empty()),
        acp,
        acp_permissions,
        embedder: None,
        home: tmp.path().to_path_buf(),
    });

    // Direct ACP provider session.
    bus.publish(SessionEventData::SessionCreated {
        session_id: "ses-gen-direct".to_owned(),
        project_id: "proj-1".to_owned(),
        location: LocationRef {
            directory: tmp.path().display().to_string(),
            workspace_id: None,
        },
        subpath: None,
        parent_id: None,
        slug: "gen-direct".to_owned(),
        title: None,
        agent: Some("apex".to_owned()),
        model: Some(ModelRef {
            id: "gemini-4-neon".to_owned(),
            provider_id: "agy".to_owned(),
            variant: None,
        }),
        metadata: None,
        permissions: None,
        version: "1".to_owned(),
    })
    .await?;

    let err_direct = runner
        .generate("ses-gen-direct", "quick question")
        .await
        .expect_err("generate on direct ACP session must fail fast");
    assert!(
        err_direct
            .to_string()
            .contains("session.generate (/btw) is not supported for external ACP provider `agy`"),
        "unexpected error: {err_direct:#}"
    );

    // Explicitly routed logical model pointing to ACP provider.
    bus.publish(SessionEventData::SessionCreated {
        session_id: "ses-gen-routed".to_owned(),
        project_id: "proj-1".to_owned(),
        location: LocationRef {
            directory: tmp.path().display().to_string(),
            workspace_id: None,
        },
        subpath: None,
        parent_id: None,
        slug: "gen-routed".to_owned(),
        title: None,
        agent: Some("apex".to_owned()),
        model: Some(ModelRef {
            id: "aliased-agy".to_owned(),
            provider_id: "agy".to_owned(),
            variant: None,
        }),
        metadata: None,
        permissions: None,
        version: "1".to_owned(),
    })
    .await?;

    let err_routed = runner
        .generate("ses-gen-routed", "quick question")
        .await
        .expect_err("generate on ACP-routed session must fail fast");
    assert!(
        err_routed
            .to_string()
            .contains("session.generate (/btw) is not supported for external ACP provider `agy`"),
        "unexpected error: {err_routed:#}"
    );
    Ok(())
}

#[tokio::test]
async fn fork_eligibility_fails_closed_on_zero_watermark_unsynced_turn_and_running_assistant()
-> Result<()> {
    let tmp = TempDir::new("fork-fail-closed");
    let acp_cfg = acp_provider_cfg(5_000);
    let cwd_str = tmp.path().to_string_lossy().into_owned();

    let mut session_caps = SessionCapabilities::new();
    session_caps.fork = Some(SessionForkCapabilities::new());
    let caps = AgentCapabilities::new().session_capabilities(session_caps);

    let methods: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let methods_srv = Arc::clone(&methods);
    let next_id = Arc::new(AtomicUsize::new(0));
    let next_id_srv = Arc::clone(&next_id);
    let conn = connect_mock_rpc("agy", caps, move |method, id, _params, tx| {
        let methods = Arc::clone(&methods_srv);
        let next_id = Arc::clone(&next_id_srv);
        async move {
            methods.lock().expect("lock").push(method.clone());
            if method == "session/new" {
                let n = next_id.fetch_add(1, Ordering::AcqRel) + 1;
                let resp = NewSessionResponse::new(SessionId::new(format!("remote-fallback-{n}")));
                let _ = tx.send(jsonrpc_ok(
                    id,
                    serde_json::to_value(resp).expect("serialize new_session"),
                ));
            } else {
                let _ = tx.send(jsonrpc_err(id, -32601, "session/fork must not be called"));
            }
        }
    })
    .await?;

    // Case A: parent has an ACP binding with last_synced_seq == 0 and an unsynced user message.
    let parent_zero = make_drain_ctx(tmp.path(), "ses-p-zero", "agy", acp_cfg.clone()).await?;
    let _ = push_user_message(&parent_zero, "in-zero-1", "unsynced first prompt").await?;
    store::upsert(
        &parent_zero.db,
        &AcpSessionBinding {
            session_id: "ses-p-zero".to_owned(),
            provider: "agy".to_owned(),
            remote_session_id: "remote-empty-parent".to_owned(),
            cwd: cwd_str.clone(),
            remote_model: None,
            remote_mode: None,
            capabilities_json: None,
            last_synced_seq: 0,
        },
    )
    .await?;
    let zero_rows =
        crate::runner::step::rows_after_with_seq(&parent_zero.db, "ses-p-zero", 0).await?;
    let zero_msg_id = zero_rows
        .last()
        .and_then(|(_, val)| val.get("id").and_then(Value::as_str))
        .expect("parent user message")
        .to_owned();
    parent_zero
        .bus
        .publish(SessionEventData::SessionForked {
            session_id: "ses-c-zero".to_owned(),
            parent_id: "ses-p-zero".to_owned(),
            boundary: ForkBoundary::Through {
                message_id: zero_msg_id,
            },
            instructions: None,
            instruction_entries: None,
        })
        .await?;
    assert!(
        store::load_fork_eligible_head(&parent_zero.db, "ses-c-zero", "agy", &cwd_str)
            .await?
            .is_none(),
        "parent with last_synced_seq == 0 must fail closed"
    );
    let mut child_zero = parent_zero.clone();
    child_zero.session_id = "ses-c-zero".to_owned();
    let (b_zero, _, _) =
        ensure_remote_session(&child_zero, &conn, "agy", &acp_cfg, Duration::from_secs(2)).await?;
    assert_eq!(b_zero.remote_session_id, "remote-fallback-1");
    assert_eq!(b_zero.last_synced_seq, 0);

    // Case B: parent synced turn 1 (last_synced_seq == seq1), then has an unsynced user turn
    // in (parent.last_synced_seq, copied_seq] -> must fail closed and fall back to new_session.
    let parent_unsynced =
        make_drain_ctx(tmp.path(), "ses-p-unsynced", "agy", acp_cfg.clone()).await?;
    let seq1 = push_user_message(&parent_unsynced, "in-u-1", "synced turn").await?;
    store::upsert(
        &parent_unsynced.db,
        &AcpSessionBinding {
            session_id: "ses-p-unsynced".to_owned(),
            provider: "agy".to_owned(),
            remote_session_id: "remote-parent-u".to_owned(),
            cwd: cwd_str.clone(),
            remote_model: None,
            remote_mode: None,
            capabilities_json: None,
            last_synced_seq: seq1,
        },
    )
    .await?;
    let _seq2 = push_user_message(&parent_unsynced, "in-u-2", "unsynced turn two").await?;
    let unsynced_rows =
        crate::runner::step::rows_after_with_seq(&parent_unsynced.db, "ses-p-unsynced", 0).await?;
    let unsynced_msg_id = unsynced_rows
        .last()
        .and_then(|(_, val)| val.get("id").and_then(Value::as_str))
        .expect("unsynced user message")
        .to_owned();
    parent_unsynced
        .bus
        .publish(SessionEventData::SessionForked {
            session_id: "ses-c-unsynced".to_owned(),
            parent_id: "ses-p-unsynced".to_owned(),
            boundary: ForkBoundary::Through {
                message_id: unsynced_msg_id,
            },
            instructions: None,
            instruction_entries: None,
        })
        .await?;
    assert!(
        store::load_fork_eligible_head(&parent_unsynced.db, "ses-c-unsynced", "agy", &cwd_str)
            .await?
            .is_none(),
        "unsynced user row in (last_synced_seq, copied_seq] must fail closed"
    );
    let mut child_unsynced = parent_unsynced.clone();
    child_unsynced.session_id = "ses-c-unsynced".to_owned();
    let (b_unsynced, _, _) = ensure_remote_session(
        &child_unsynced,
        &conn,
        "agy",
        &acp_cfg,
        Duration::from_secs(2),
    )
    .await?;
    assert_eq!(b_unsynced.remote_session_id, "remote-fallback-2");
    assert_eq!(b_unsynced.last_synced_seq, 0);

    // Case C: parent has a running (unsettled) assistant row (`time.completed` is null) at head
    // -> must fail closed and fall back to new_session.
    let parent_running =
        make_drain_ctx(tmp.path(), "ses-p-running", "agy", acp_cfg.clone()).await?;
    let run_seq = push_user_message(&parent_running, "in-r-1", "in-flight turn").await?;
    store::upsert(
        &parent_running.db,
        &AcpSessionBinding {
            session_id: "ses-p-running".to_owned(),
            provider: "agy".to_owned(),
            remote_session_id: "remote-parent-r".to_owned(),
            cwd: cwd_str.clone(),
            remote_model: None,
            remote_mode: None,
            capabilities_json: None,
            last_synced_seq: run_seq,
        },
    )
    .await?;
    parent_running
        .bus
        .publish(SessionEventData::StepStarted {
            session_id: "ses-p-running".to_owned(),
            assistant_message_id: "msg-running-head".to_owned(),
            agent: "apex".to_owned(),
            model: ModelRef {
                id: "default".to_owned(),
                provider_id: "agy".to_owned(),
                variant: None,
            },
            snapshot: None,
            started: 1_000,
        })
        .await?;
    parent_running
        .bus
        .publish(SessionEventData::SessionForked {
            session_id: "ses-c-running".to_owned(),
            parent_id: "ses-p-running".to_owned(),
            boundary: ForkBoundary::Through {
                message_id: "msg-running-head".to_owned(),
            },
            instructions: None,
            instruction_entries: None,
        })
        .await?;
    assert!(
        store::load_fork_eligible_head(&parent_running.db, "ses-c-running", "agy", &cwd_str)
            .await?
            .is_none(),
        "running assistant row at head must fail closed"
    );
    let mut child_running = parent_running.clone();
    child_running.session_id = "ses-c-running".to_owned();
    let (b_running, _, _) = ensure_remote_session(
        &child_running,
        &conn,
        "agy",
        &acp_cfg,
        Duration::from_secs(2),
    )
    .await?;
    assert_eq!(b_running.remote_session_id, "remote-fallback-3");
    assert_eq!(b_running.last_synced_seq, 0);

    assert_eq!(
        *methods.lock().expect("lock"),
        vec!["session/new", "session/new", "session/new"],
        "none of the ineligible forks may call session/fork"
    );
    Ok(())
}

#[tokio::test]
async fn prepare_compact_failure_emits_compaction_failed_and_cold_reattach_waits_for_commands()
-> Result<()> {
    let tmp = TempDir::new("compact-err-and-cold");
    let acp_cfg = acp_provider_cfg(5_000);
    let cwd_str = tmp.path().to_string_lossy().into_owned();
    let model = ModelRef {
        id: "gemini-4-neon".to_owned(),
        provider_id: "agy".to_owned(),
        variant: None,
    };
    let token = CancellationToken::new();

    let mut session_caps = SessionCapabilities::new();
    session_caps.resume = Some(SessionResumeCapabilities::new());
    let caps = AgentCapabilities::new().session_capabilities(session_caps);

    // Case 1: prepare_compact_on_connection returns Err (resume returns -32603) ->
    // run_visible_acp_plan MUST publish session.compaction.failed rather than swallowing it.
    let ctx_err = make_drain_ctx(tmp.path(), "ses-cmp-err", "agy", acp_cfg.clone()).await?;
    let mut bus_rx = ctx_err.bus.subscribe();
    let binding_err = AcpSessionBinding {
        session_id: "ses-cmp-err".to_owned(),
        provider: "agy".to_owned(),
        remote_session_id: "remote-cmp-err".to_owned(),
        cwd: cwd_str.clone(),
        remote_model: Some("gemini-4-neon".to_owned()),
        remote_mode: None,
        capabilities_json: None,
        last_synced_seq: 1,
    };
    store::upsert(&ctx_err.db, &binding_err).await?;

    let conn_err = connect_mock_rpc(
        "agy",
        caps.clone(),
        move |method, id, _params, tx| async move {
            if method == "session/resume" {
                let _ = tx.send(jsonrpc_err(id, -32603, "remote storage unavailable"));
            } else {
                let _ = tx.send(jsonrpc_err(id, -32601, "unexpected"));
            }
        },
    )
    .await?;

    let plan_err = prepare_compact_on_connection(
        &ctx_err,
        conn_err,
        None,
        "gemini-4-neon".to_owned(),
        &acp_cfg,
        binding_err,
        &token,
    )
    .await;
    assert!(plan_err.is_err());

    let res_err = run_visible_acp_plan(
        &ctx_err,
        &token,
        CompactionReason::Manual,
        None,
        &model,
        plan_err,
    )
    .await
    .map_err(|err| anyhow::anyhow!(err.message))?;
    assert_eq!(res_err, BudgetFold::Failed);

    let mut saw_failed_msg: Option<String> = None;
    while let Ok(env) = bus_rx.try_recv() {
        if env.kind == "session.compaction.failed" {
            saw_failed_msg = env.data["error"]["message"].as_str().map(str::to_owned);
        }
    }
    let failed_msg = saw_failed_msg.expect("session.compaction.failed must be published");
    assert!(
        failed_msg.contains("remote storage unavailable"),
        "CompactionFailed error must surface prepare failure: {failed_msg}"
    );

    // Case 2: Cold reattach (`session/resume`) where `AvailableCommandsUpdate` arrives
    // shortly after the response frame -> bounded wait observes "compact" and returns Ready.
    let ctx_cold = make_drain_ctx(tmp.path(), "ses-cmp-cold", "agy", acp_cfg.clone()).await?;
    let binding_cold = AcpSessionBinding {
        session_id: "ses-cmp-cold".to_owned(),
        provider: "agy".to_owned(),
        remote_session_id: "remote-cmp-cold".to_owned(),
        cwd: cwd_str,
        remote_model: Some("gemini-4-neon".to_owned()),
        remote_mode: None,
        capabilities_json: None,
        last_synced_seq: 1,
    };
    store::upsert(&ctx_cold.db, &binding_cold).await?;

    let conn_cold = connect_mock_rpc("agy", caps, move |method, id, _params, tx| async move {
        if method == "session/resume" {
            let resp = ResumeSessionResponse::new();
            let _ = tx.send(jsonrpc_ok(
                id,
                serde_json::to_value(resp).expect("serialize resume"),
            ));
            // Trailing AvailableCommandsUpdate arrives 25ms after resume response.
            tokio::time::sleep(Duration::from_millis(25)).await;
            let _ = tx.send(jsonrpc_update(
                "remote-cmp-cold",
                SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(vec![
                    AvailableCommand::new("compact", "Compact context"),
                ])),
            ));
        } else {
            let _ = tx.send(jsonrpc_err(id, -32601, "unexpected"));
        }
    })
    .await?;

    let plan_cold = prepare_compact_on_connection(
        &ctx_cold,
        conn_cold,
        None,
        "gemini-4-neon".to_owned(),
        &acp_cfg,
        binding_cold,
        &token,
    )
    .await;
    assert!(
        matches!(plan_cold, Ok(AcpCompactPlan::Ready(_))),
        "cold reattach must wait briefly for trailing AvailableCommandsUpdate"
    );
    Ok(())
}
