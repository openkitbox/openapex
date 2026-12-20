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
use ox_schema::event::SessionEventData;
use ox_schema::inbox::{Delivery, Item, UserPayload};
use ox_schema::message::{AssistantContent, Message};
use ox_schema::support::{LocationRef, ModelRef, Prompt};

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
    println!(
        "Discovered {} agy ACP models: {:?}",
        entries.len(),
        entries.iter().map(|e| &e.id).collect::<Vec<_>>()
    );
    assert!(
        entries.iter().any(|entry| entry.provider == "agy"),
        "expected at least one model under provider `agy`"
    );

    let chosen_model = entries
        .iter()
        .find(|entry| entry.provider == "agy" && entry.id.starts_with("gemini-"))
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
            model: Some(chosen_model),
            metadata: None,
            permissions: None,
            version: "1".to_owned(),
        })
        .await?;

    // Turn 1: single token echo.
    let inbox_1 = ox_schema::id::id("inb");
    state
        .bus
        .publish(SessionEventData::InboxEnqueued {
            session_id: session_id.clone(),
            inbox_id: inbox_1.clone(),
            item: Item::User {
                payload: UserPayload {
                    prompt: Prompt {
                        text: "Do not call any tools. Reply with exactly: OX_ACP_LIVE_OK"
                            .to_owned(),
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
    state.runner.dispatch(&session_id, &inbox_1).await?;
    tokio::time::timeout(Duration::from_secs(90), state.runner.wait_idle(&session_id))
        .await
        .context("turn 1 timed out")?;

    let reply_1 = latest_assistant_text(&state.db, &session_id).await?;
    println!("Turn 1 reply: {reply_1}");
    assert!(
        reply_1.contains("OX_ACP_LIVE_OK"),
        "expected Turn 1 reply to contain OX_ACP_LIVE_OK, got: {reply_1}"
    );

    // Verify `acp_session` binding persisted in ox-db.
    let remote_1 = load_remote_session_id(&state.db, &session_id)
        .await?
        .expect("acp_session row persisted");
    println!("Bound remote ACP session: {remote_1}");

    // Turn 2: confirm multi-turn memory over the same remote session.
    let inbox_2 = ox_schema::id::id("inb");
    state
        .bus
        .publish(SessionEventData::InboxEnqueued {
            session_id: session_id.clone(),
            inbox_id: inbox_2.clone(),
            item: Item::User {
                payload: UserPayload {
                    prompt: Prompt {
                        text: "Do not call any tools. What exact token did you just reply with?"
                            .to_owned(),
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
    state.runner.dispatch(&session_id, &inbox_2).await?;
    tokio::time::timeout(Duration::from_secs(90), state.runner.wait_idle(&session_id))
        .await
        .context("turn 2 timed out")?;

    let reply_2 = latest_assistant_text(&state.db, &session_id).await?;
    println!("Turn 2 reply: {reply_2}");
    assert!(
        reply_2.contains("OX_ACP_LIVE_OK"),
        "expected Turn 2 reply to remember OX_ACP_LIVE_OK, got: {reply_2}"
    );
    let remote_2 = load_remote_session_id(&state.db, &session_id)
        .await?
        .expect("acp_session row still persisted");
    assert_eq!(remote_1, remote_2, "same remote ACP session reused");

    state.services().acp.shutdown().await;
    let _ = std::fs::remove_dir_all(&base);
    Ok(())
}

async fn latest_assistant_text(db: &ox_db::Db, session_id: &str) -> Result<String> {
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
    let text = assistant
        .content
        .iter()
        .filter_map(|part| match part {
            AssistantContent::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");
    Ok(text)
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
