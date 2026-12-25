use std::path::Path;

use anyhow::Result;
use ox_acp_client::schema::{
    ContentBlock, ContentChunk, Cost, SessionUpdate, TextContent, ToolCall, ToolCallId,
    ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, ToolKind, UsageUpdate,
};
use ox_core::event_bus::EventBus;
use ox_db::Db;
use ox_llm::config::AcpInstructionMode;
use ox_schema::event::SessionEventData;
use ox_schema::message::{AssistantContent, Message, ToolState};
use ox_schema::support::{FinishReason, Finite, LocationRef, ModelRef};
use ox_tools::agent;

use super::store::{self, AcpSessionBinding};
use super::translate::AcpTranslator;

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
    let (tokens, cost) = translator.final_usage_and_cost(Some(&meta));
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

    let (tokens, cost) = translator.final_usage_and_cost(None);
    assert_eq!(tokens.input, 4_200);
    assert_eq!(tokens.output, 0);
    assert_eq!(tokens.reasoning, 0);
    assert_eq!(tokens.cache.read, 0);
    assert_eq!(tokens.cache.write, 0);
    assert_eq!(cost, Finite::Float(0.125));
}
