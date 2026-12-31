//! Live end-to-end verification against a locally installed `agy acp --stdio`.
//!
//! Ignored by default so offline CI never requires `agy` or Google auth.
//! Run manually with:
//! `cargo test -p ox-server --test acp_live_agy -- --ignored --nocapture`

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Context as _, Result};
use ox_core::config::Config;
use ox_llm::config::{
    AcpInstructionMode, AcpPermissionMode, AcpProcessMode, AcpProviderConfig, AcpTimeoutConfig,
    EndpointLimits, Protocol, ProviderConfig,
};
use ox_llm::model_catalog::ModelEntry;
use ox_schema::event::SessionEventData;
use ox_schema::inbox::{Delivery, Item, UserPayload};
use ox_schema::message::{AssistantContent, AssistantMessage, Message};
use ox_schema::support::{LocationRef, ModelRef, Prompt, TokenUsage};

#[tokio::test]
#[ignore = "requires local `agy` binary with active credentials and network access"]
async fn live_agy_acp_discovery_prompt_and_multi_turn_memory() -> Result<()> {
    let base = std::env::temp_dir().join(format!(
        "ox-live-agy-{}-{}",
        std::process::id(),
        ox_schema::id::now_millis()
    ));
    std::fs::create_dir_all(&base)?;

    let mut config = Config {
        db_path: base.join("ox.db"),
        ..Config::default()
    };
    config.llm.providers.insert(
        "agy".to_owned(),
        ProviderConfig {
            base_url: String::new(),
            api_key: None,
            protocol: Some(Protocol::Acp),
            limits: EndpointLimits::default(),
        },
    );
    config.llm.acp_providers.insert(
        "agy".to_owned(),
        AcpProviderConfig {
            command: vec![
                "agy".to_owned(),
                "acp".to_owned(),
                "--stdio".to_owned(),
                "--dangerously-skip-permissions".to_owned(),
            ],
            cwd: None,
            environment: BTreeMap::new(),
            process_mode: AcpProcessMode::Shared,
            permission_mode: AcpPermissionMode::AutoAllow,
            probe_models: true,
            forward_mcp: false,
            inject_instructions: AcpInstructionMode::OxWorkflow,
            system_prompt: None,
            instruction_files: Vec::new(),
            timeout: AcpTimeoutConfig::default(),
            models: Vec::new(),
        },
    );
    config.llm.validate()?;

    let state = ox_server::build_state(config).await?;
    let catalog = state.services().model_catalog.clone();
    catalog
        .refresh()
        .await
        .context("refresh model catalog via agy acp")?;
    let entries = catalog.cached();
    assert_agy_catalog_entries(&entries, "initial discovery");

    let chosen_model = entries
        .iter()
        .find(|entry| entry.provider == "agy" && entry.id == "gemini-4-neon")
        .or_else(|| {
            entries.iter().find(|entry| {
                entry.provider == "agy"
                    && entry.id.starts_with("gemini-")
                    && !entry.id.contains("orchestrator")
            })
        })
        .or_else(|| {
            entries
                .iter()
                .find(|entry| entry.provider == "agy" && entry.id.starts_with("gemini-"))
        })
        .or_else(|| entries.iter().find(|entry| entry.provider == "agy"))
        .map(|entry| ModelRef {
            id: entry.id.clone(),
            provider_id: entry.provider.clone(),
            variant: None,
        })
        .expect("agy model");
    println!(
        "Selected model: {}/{}",
        chosen_model.provider_id, chosen_model.id
    );

    let session_id = ox_schema::id::id("ses");
    state
        .bus
        .publish(SessionEventData::SessionCreated {
            session_id: session_id.clone(),
            project_id: "proj-live-agy".to_owned(),
            location: LocationRef {
                directory: state.directory.to_string_lossy().into_owned(),
                workspace_id: None,
            },
            subpath: None,
            parent_id: None,
            slug: "live-agy".to_owned(),
            title: None,
            agent: Some("apex".to_owned()),
            model: Some(chosen_model.clone()),
            metadata: None,
            permissions: None,
            version: "1".to_owned(),
        })
        .await?;

    // Turn 1: two sequential shell commands followed by a marker token so
    // agy performs multiple internal LLM steps in one turn.
    let msg_1 = send_prompt_and_wait(
        &state,
        &session_id,
        "Run two sequential shell commands: first run `echo live_step1`, wait for its output, \
         then run `echo live_step2`. After both commands finish, reply with: OX_ACP_LIVE_OK",
        Duration::from_secs(120),
    )
    .await
    .context("turn 1 failed")?;
    let reply_1 = assistant_text(&msg_1);
    let tool_calls_1 = msg_1
        .content
        .iter()
        .filter(|part| matches!(part, AssistantContent::Tool { .. }))
        .count();
    let tokens_1 = msg_1
        .tokens
        .as_ref()
        .context("turn 1 assistant message missing token usage")?;
    let turn1_total = token_total(tokens_1);
    println!(
        "Turn 1 reply: {reply_1} (tool_calls={tool_calls_1}, tokens={tokens_1:?}, total={turn1_total})"
    );
    assert!(
        reply_1.contains("OX_ACP_LIVE_OK"),
        "expected Turn 1 reply to contain OX_ACP_LIVE_OK, got: {reply_1}"
    );
    assert!(
        tool_calls_1 >= 2,
        "expected Turn 1 to execute at least 2 tool calls for multi-step context check, got tool_calls={tool_calls_1}, reply={reply_1}"
    );
    assert!(
        turn1_total > 0,
        "expected Turn 1 total tokens > 0, got: {tokens_1:?}"
    );

    let window = catalog
        .window_of_for("agy", &chosen_model.id)
        .context("expected learned context window in ModelCatalog after Turn 1")?;
    println!(
        "Learned context window for agy/{}: {window}",
        chosen_model.id
    );
    assert!(
        window >= 200_000,
        "expected learned context window >= 200_000 for {}, got {window}",
        chosen_model.id
    );
    assert!(
        turn1_total < i64::from(window),
        "expected Turn 1 total tokens ({turn1_total}) < context window ({window})"
    );

    // Live session configOptions updates must preserve per-model catalog metadata.
    assert_agy_catalog_entries(&catalog.cached(), "after turn 1");

    // Verify `acp_session` binding persisted in ox-db.
    let remote_1 = load_remote_session_id(&state.db, &session_id)
        .await?
        .expect("acp_session row persisted");
    println!("Bound remote ACP session: {remote_1}");

    // Turn 2: confirm multi-turn memory over the same remote session and
    // verify single-step context accounting against Turn 1's multi-step turn.
    let msg_2 = send_prompt_and_wait(
        &state,
        &session_id,
        "Do not call any tools. What exact token did you just reply with?",
        Duration::from_secs(90),
    )
    .await
    .context("turn 2 failed")?;
    let reply_2 = assistant_text(&msg_2);
    let tokens_2 = msg_2
        .tokens
        .as_ref()
        .context("turn 2 assistant message missing token usage")?;
    let turn2_total = token_total(tokens_2);
    println!("Turn 2 reply: {reply_2} (tokens={tokens_2:?}, total={turn2_total})");
    assert!(
        reply_2.contains("OX_ACP_LIVE_OK"),
        "expected Turn 2 reply to remember OX_ACP_LIVE_OK, got: {reply_2}"
    );
    assert!(
        turn2_total > 0 && turn2_total < i64::from(window),
        "expected 0 < Turn 2 total tokens ({turn2_total}) < window ({window})"
    );
    assert!(
        turn1_total < turn2_total * 2,
        "expected Turn 1 single-step context ({turn1_total}) < 2x Turn 2 single-step context ({turn2_total})"
    );
    let remote_2 = load_remote_session_id(&state.db, &session_id)
        .await?
        .expect("acp_session row still persisted");
    assert_eq!(remote_1, remote_2, "same remote ACP session reused");

    // Turn 3: switch model on the live session and confirm the same remote
    // session is reused, conversational memory survives, per-model catalog
    // options are preserved, and the previously learned context window remains
    // intact.
    let switched_model = entries
        .iter()
        .find(|entry| {
            entry.provider == "agy"
                && entry.id == "gemini-pro-orchestrator"
                && entry.id != chosen_model.id
        })
        .or_else(|| {
            entries.iter().find(|entry| {
                entry.provider == "agy"
                    && entry.id == "claude-opus-5-5"
                    && entry.id != chosen_model.id
            })
        })
        .or_else(|| {
            entries
                .iter()
                .find(|entry| entry.provider == "agy" && entry.id != chosen_model.id)
        })
        .map(|entry| ModelRef {
            id: entry.id.clone(),
            provider_id: entry.provider.clone(),
            variant: None,
        })
        .context("expected a second distinct agy model to verify live model switch")?;
    println!(
        "Switching session model: {}/{} -> {}/{}",
        chosen_model.provider_id, chosen_model.id, switched_model.provider_id, switched_model.id
    );
    state
        .bus
        .publish(SessionEventData::SessionModelSelected {
            session_id: session_id.clone(),
            model: switched_model.clone(),
            previous: Some(chosen_model.clone()),
        })
        .await?;

    let msg_3 = send_prompt_and_wait(
        &state,
        &session_id,
        "Do not call any tools. Reply with the exact token from earlier in this conversation.",
        Duration::from_secs(90),
    )
    .await
    .context("turn 3 (after model switch) failed")?;
    let reply_3 = assistant_text(&msg_3);
    let remote_3 = load_remote_session_id(&state.db, &session_id)
        .await?
        .expect("acp_session row persisted after model switch");
    println!(
        "Turn 3 reply (model={}/{}): {reply_3} (remote={remote_3})",
        msg_3.model.provider_id, msg_3.model.id
    );
    assert_eq!(
        msg_3.model.id, switched_model.id,
        "expected Turn 3 assistant message to record switched model"
    );
    assert_eq!(
        remote_3, remote_1,
        "expected model switch to reuse the same remote ACP session"
    );
    assert!(
        reply_3.contains("OX_ACP_LIVE_OK"),
        "expected Turn 3 reply after model switch to remember OX_ACP_LIVE_OK, got: {reply_3}"
    );
    assert_agy_catalog_entries(&catalog.cached(), "after model switch");
    assert_eq!(
        catalog.window_of_for("agy", &chosen_model.id),
        Some(window),
        "expected previously learned context window for {} to be preserved after switching to {}",
        chosen_model.id,
        switched_model.id
    );

    // Fork at session head and confirm remote `session/fork` creates a
    // distinct remote session ID while preserving conversational memory.
    let forked_session_id = ox_server::api::session::fork_session(&state, &session_id, None, None)
        .await
        .context("fork live agy session")?;
    println!("Forked ox session: {forked_session_id} (from {session_id})");

    let msg_fork = send_prompt_and_wait(
        &state,
        &forked_session_id,
        "Do not call any tools. What exact token did you previously reply with?",
        Duration::from_secs(90),
    )
    .await
    .context("forked turn failed")?;
    let reply_fork = assistant_text(&msg_fork);
    let fork_remote = load_remote_session_id(&state.db, &forked_session_id)
        .await?
        .expect("forked acp_session row persisted");
    println!("Forked reply: {reply_fork} (remote={fork_remote})");
    assert_ne!(
        fork_remote, remote_1,
        "expected forked session to obtain a distinct remote ACP session ID via session/fork"
    );
    assert!(
        reply_fork.contains("OX_ACP_LIVE_OK"),
        "expected forked session reply to remember OX_ACP_LIVE_OK, got: {reply_fork}"
    );

    state.services().acp.shutdown().await;
    let _ = std::fs::remove_dir_all(&base);
    Ok(())
}

fn assert_agy_catalog_entries(entries: &[ModelEntry], stage: &str) {
    let agy_entries: Vec<&ModelEntry> = entries
        .iter()
        .filter(|entry| entry.provider == "agy")
        .collect();
    println!("[{stage}] Discovered {} agy ACP models:", agy_entries.len());
    for entry in &agy_entries {
        let levels: Vec<&str> = entry
            .supported_reasoning_levels
            .iter()
            .map(|level| level.effort.as_str())
            .collect();
        println!(
            "  - {} (reasoning={}, levels={levels:?}, input_modalities={:?}, context={:?})",
            entry.id, entry.reasoning, entry.input_modalities, entry.context
        );
    }
    assert!(
        !agy_entries.is_empty(),
        "expected at least one model under provider `agy` ({stage})"
    );

    for entry in &agy_entries {
        for modality in ["text", "image", "audio"] {
            assert!(
                entry.input_modalities.iter().any(|item| item == modality),
                "expected agy/{} input_modalities to include `{modality}` ({stage}), got: {:?}",
                entry.id,
                entry.input_modalities
            );
        }
    }

    if let Some(neon) = agy_entries.iter().find(|entry| entry.id == "gemini-4-neon") {
        assert!(
            neon.supported_reasoning_levels
                .iter()
                .any(|level| level.effort == "xhigh"),
            "expected gemini-4-neon to support `xhigh` ({stage}), got: {:?}",
            neon.supported_reasoning_levels
        );
    }
    if let Some(opus) = agy_entries
        .iter()
        .find(|entry| entry.id == "claude-opus-5-5")
    {
        assert!(
            opus.supported_reasoning_levels
                .iter()
                .any(|level| level.effort == "high"),
            "expected claude-opus-5-5 to support `high` ({stage}), got: {:?}",
            opus.supported_reasoning_levels
        );
        assert!(
            !opus
                .supported_reasoning_levels
                .iter()
                .any(|level| level.effort == "xhigh"),
            "expected claude-opus-5-5 NOT to support `xhigh` ({stage}), got: {:?}",
            opus.supported_reasoning_levels
        );
    }
    if let Some(orchestrator) = agy_entries
        .iter()
        .find(|entry| entry.id == "gemini-pro-orchestrator")
    {
        assert!(
            !orchestrator.reasoning && orchestrator.supported_reasoning_levels.is_empty(),
            "expected gemini-pro-orchestrator to have reasoning=false and no levels ({stage}), got reasoning={}, levels={:?}",
            orchestrator.reasoning,
            orchestrator.supported_reasoning_levels
        );
    }
}

async fn send_prompt_and_wait(
    state: &ox_server::api::AppState,
    session_id: &str,
    text: &str,
    timeout: Duration,
) -> Result<AssistantMessage> {
    let inbox_id = ox_schema::id::id("inb");
    state
        .bus
        .publish(SessionEventData::InboxEnqueued {
            session_id: session_id.to_owned(),
            inbox_id: inbox_id.clone(),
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
    state.runner.dispatch(session_id, &inbox_id).await?;
    tokio::time::timeout(timeout, state.runner.wait_idle(session_id))
        .await
        .with_context(|| format!("turn timed out for session {session_id}"))?;
    latest_assistant_message(&state.db, session_id).await
}

fn assistant_text(assistant: &AssistantMessage) -> String {
    assistant
        .content
        .iter()
        .filter_map(|part| match part {
            AssistantContent::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn token_total(tokens: &TokenUsage) -> i64 {
    tokens.input + tokens.output + tokens.reasoning + tokens.cache.read + tokens.cache.write
}

async fn latest_assistant_message(db: &ox_db::Db, session_id: &str) -> Result<AssistantMessage> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare(
            "SELECT id, type, data FROM session_message
             WHERE session_id = ?1 AND type = 'assistant'
             ORDER BY seq DESC LIMIT 1",
        )
        .await?;
    let row = ox_db::optional(&mut stmt, (session_id,))
        .await?
        .context("no assistant message found")?;
    let id: String = row.get(0)?;
    let kind: String = row.get(1)?;
    let data: String = row.get(2)?;
    let mut value: serde_json::Value = serde_json::from_str(&data)?;
    Message::merge_row_columns(&id, &kind, &mut value);
    let msg: Message = serde_json::from_value(value)?;
    let Message::Assistant(assistant) = msg else {
        anyhow::bail!("expected assistant message");
    };
    Ok(*assistant)
}

async fn load_remote_session_id(db: &ox_db::Db, session_id: &str) -> Result<Option<String>> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare("SELECT remote_session_id FROM acp_session WHERE session_id = ?1")
        .await?;
    let Some(row) = ox_db::optional(&mut stmt, (session_id,)).await? else {
        return Ok(None);
    };
    Ok(Some(row.get(0)?))
}
