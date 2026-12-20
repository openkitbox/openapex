use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol as acp;
use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, CancelNotification, ContentBlock, ContentChunk, Implementation,
    InitializeRequest, InitializeResponse, NewSessionRequest, NewSessionResponse, PermissionOption,
    PermissionOptionKind, PromptRequest, PromptResponse, RequestPermissionOutcome,
    RequestPermissionRequest, RequestPermissionResponse, SelectedPermissionOutcome,
    SessionCapabilities, SessionConfigOption, SessionConfigOptionCategory,
    SessionConfigSelectOption, SessionId, SessionNotification, SessionSystemPromptCapabilities,
    SessionUpdate, StopReason, TextContent, ToolCall, ToolCallId, ToolCallStatus, ToolCallUpdate,
    ToolCallUpdateFields, ToolKind,
};
use anyhow::Result;
use ox_acp_client::{
    AcpConnection, PermissionFuture, PermissionHandler, discover_from_config_options,
};
use ox_llm::config::AcpPermissionMode;
use tokio::sync::Mutex;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

struct MockState {
    received_system_prompt: Mutex<Option<String>>,
    permission_outcome: Mutex<Option<RequestPermissionOutcome>>,
}

struct RecordingBridge;

impl PermissionHandler for RecordingBridge {
    fn handle<'a>(
        &'a self,
        _provider: &'a str,
        request: RequestPermissionRequest,
    ) -> PermissionFuture<'a> {
        Box::pin(async move {
            let allow_always = request
                .options
                .iter()
                .find(|opt| opt.kind == PermissionOptionKind::AllowAlways)
                .map(|opt| opt.option_id.clone())
                .expect("allow_always option");
            RequestPermissionResponse::new(RequestPermissionOutcome::Selected(
                SelectedPermissionOutcome::new(allow_always),
            ))
        })
    }
}

fn spawn_mock_agent(
    server_read: tokio::io::DuplexStream,
    server_write: tokio::io::DuplexStream,
    state: Arc<MockState>,
    send_permission: bool,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let transport = acp::ByteStreams::new(server_write.compat_write(), server_read.compat());
        let state_new = Arc::clone(&state);
        let state_prompt = Arc::clone(&state);

        let _ = acp::Agent
            .v1()
            .name("mock-agent")
            .on_receive_request(
                async move |_req: InitializeRequest,
                            responder: acp::v1::Responder<InitializeResponse>,
                            _cx: acp::v1::ConnectionTo<acp::Client>| {
                    let mut session_caps = SessionCapabilities::new();
                    session_caps.system_prompt = Some(SessionSystemPromptCapabilities::new());
                    let resp = InitializeResponse::new(ProtocolVersion::V1)
                        .agent_info(Implementation::new("mock-agent", "0.1.0"))
                        .agent_capabilities(
                            AgentCapabilities::new()
                                .load_session(true)
                                .session_capabilities(session_caps),
                        );
                    responder.respond(resp)
                },
                acp::on_receive_request!(),
            )
            .on_receive_request(
                move |req: NewSessionRequest,
                      responder: acp::v1::Responder<NewSessionResponse>,
                      _cx: acp::v1::ConnectionTo<acp::Client>| {
                    let state = Arc::clone(&state_new);
                    async move {
                        let prompt_text = req.system_prompt.and_then(|sp| {
                            sp.content.into_iter().find_map(|block| match block {
                                ContentBlock::Text(t) => Some(t.text),
                                _ => None,
                            })
                        });
                        *state.received_system_prompt.lock().await = prompt_text;

                        let model_opt = SessionConfigOption::select(
                            "model",
                            "Model",
                            "mock-pro",
                            vec![
                                SessionConfigSelectOption::new("mock-pro", "Mock Pro"),
                                SessionConfigSelectOption::new("mock-flash", "Mock Flash"),
                            ],
                        )
                        .category(SessionConfigOptionCategory::Model);

                        let effort_opt = SessionConfigOption::select(
                            "effort",
                            "Reasoning Effort",
                            "medium",
                            vec![
                                SessionConfigSelectOption::new("low", "Low"),
                                SessionConfigSelectOption::new("high", "High"),
                            ],
                        )
                        .category(SessionConfigOptionCategory::ThoughtLevel);

                        responder.respond(
                            NewSessionResponse::new(SessionId::new("remote-1"))
                                .config_options(vec![model_opt, effort_opt]),
                        )
                    }
                },
                acp::on_receive_request!(),
            )
            .on_receive_request(
                move |req: PromptRequest,
                      responder: acp::v1::Responder<PromptResponse>,
                      cx: acp::v1::ConnectionTo<acp::Client>| {
                    let state = Arc::clone(&state_prompt);
                    async move {
                        let task_cx = cx.clone();
                        let _ = cx.spawn(async move {
                            let sid = req.session_id.clone();
                            let _ = task_cx.send_notification(SessionNotification::new(
                                sid.clone(),
                                SessionUpdate::AgentThoughtChunk(ContentChunk::new(
                                    ContentBlock::Text(TextContent::new("thinking...")),
                                )),
                            ));
                            let _ = task_cx.send_notification(SessionNotification::new(
                                sid.clone(),
                                SessionUpdate::ToolCall(
                                    ToolCall::new(ToolCallId::new("tc-1"), "Read file")
                                        .kind(ToolKind::Read)
                                        .status(ToolCallStatus::InProgress),
                                ),
                            ));
                            if send_permission {
                                let perm_req = RequestPermissionRequest::new(
                                    sid.clone(),
                                    ToolCallUpdate::new(
                                        ToolCallId::new("tc-1"),
                                        ToolCallUpdateFields::new()
                                            .title("Read file")
                                            .kind(ToolKind::Read),
                                    ),
                                    vec![
                                        PermissionOption::new(
                                            "allow-once",
                                            "Allow Once",
                                            PermissionOptionKind::AllowOnce,
                                        ),
                                        PermissionOption::new(
                                            "allow-always",
                                            "Allow Always",
                                            PermissionOptionKind::AllowAlways,
                                        ),
                                        PermissionOption::new(
                                            "reject-once",
                                            "Reject",
                                            PermissionOptionKind::RejectOnce,
                                        ),
                                    ],
                                );
                                if let Ok(perm_resp) =
                                    task_cx.send_request(perm_req).block_task().await
                                {
                                    *state.permission_outcome.lock().await =
                                        Some(perm_resp.outcome);
                                }
                            }
                            let _ = task_cx.send_notification(SessionNotification::new(
                                sid.clone(),
                                SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                                    ToolCallId::new("tc-1"),
                                    ToolCallUpdateFields::new().status(ToolCallStatus::Completed),
                                )),
                            ));
                            let _ = task_cx.send_notification(SessionNotification::new(
                                sid,
                                SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                    ContentBlock::Text(TextContent::new("hello from mock")),
                                )),
                            ));
                            let _ = responder.respond(PromptResponse::new(StopReason::EndTurn));
                            Ok(())
                        });
                        Ok(())
                    }
                },
                acp::on_receive_request!(),
            )
            .on_receive_notification(
                async move |_cancel: CancelNotification,
                            _cx: acp::v1::ConnectionTo<acp::Client>| { Ok(()) },
                acp::on_receive_notification!(),
            )
            .connect_to(transport)
            .await;
    })
}

#[tokio::test]
async fn duplex_client_handshake_prompt_streaming_and_permissions() -> Result<()> {
    let (client_write, server_read) = tokio::io::duplex(65_536);
    let (server_write, client_read) = tokio::io::duplex(65_536);
    let state = Arc::new(MockState {
        received_system_prompt: Mutex::new(None),
        permission_outcome: Mutex::new(None),
    });
    let _agent_task = spawn_mock_agent(server_read, server_write, Arc::clone(&state), true);

    let conn = AcpConnection::connect(
        "mock".to_owned(),
        client_write,
        client_read,
        AcpPermissionMode::Bridge,
        Some(Arc::new(RecordingBridge)),
        Duration::from_secs(5),
    )
    .await?;

    assert!(conn.is_alive());
    assert!(conn.supports_system_prompt_append());

    let new_resp = conn
        .new_session(
            PathBuf::from("/tmp"),
            Some("Follow .ox/plans/ rules".to_owned()),
            Duration::from_secs(5),
        )
        .await?;
    assert_eq!(new_resp.session_id.0.as_ref(), "remote-1");
    assert_eq!(
        state.received_system_prompt.lock().await.as_deref(),
        Some("Follow .ox/plans/ rules")
    );

    let discovered =
        discover_from_config_options("mock", new_resp.config_options.as_deref().unwrap_or(&[]));
    assert_eq!(discovered.model_option_id.as_deref(), Some("model"));
    assert_eq!(discovered.effort_option_id.as_deref(), Some("effort"));
    assert_eq!(discovered.models.len(), 2);
    assert!(discovered.models[0].reasoning);
    assert_eq!(discovered.models[0].supported_reasoning_levels.len(), 2);

    let mut sub = conn.subscribe("remote-1");
    let prompt_resp = conn
        .prompt(
            "remote-1".to_owned(),
            vec![ContentBlock::Text(TextContent::new("ping"))],
        )
        .await?;
    assert_eq!(prompt_resp.stop_reason, StopReason::EndTurn);

    let mut seen_thought = false;
    let mut seen_text = false;
    let mut seen_tool_done = false;
    while let Ok(Some(update)) = tokio::time::timeout(Duration::from_millis(50), sub.recv()).await {
        match update {
            SessionUpdate::AgentThoughtChunk(_) => seen_thought = true,
            SessionUpdate::AgentMessageChunk(_) => seen_text = true,
            SessionUpdate::ToolCallUpdate(u)
                if u.fields.status == Some(ToolCallStatus::Completed) =>
            {
                seen_tool_done = true;
            }
            _ => {}
        }
    }
    assert!(seen_thought);
    assert!(seen_text);
    assert!(seen_tool_done);

    let perm = state.permission_outcome.lock().await.clone();
    assert_eq!(
        perm,
        Some(RequestPermissionOutcome::Selected(
            SelectedPermissionOutcome::new("allow-always")
        ))
    );
    Ok(())
}
