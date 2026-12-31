use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use agent_client_protocol as acp;
use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, AvailableCommand, AvailableCommandsUpdate, CancelNotification,
    CloseSessionRequest, CloseSessionResponse, ContentBlock, ContentChunk, CurrentModeUpdate,
    HttpHeader, Implementation, InitializeRequest, InitializeResponse, LoadSessionRequest,
    LoadSessionResponse, McpServer, McpServerHttp, NewSessionRequest, NewSessionResponse,
    PermissionOption, PermissionOptionKind, PromptCapabilities, PromptRequest, PromptResponse,
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    ResumeSessionRequest, ResumeSessionResponse, SelectedPermissionOutcome, SessionCapabilities,
    SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelectOption,
    SessionForkCapabilities, SessionId, SessionMode, SessionModeState, SessionNotification,
    SessionSystemPromptCapabilities, SessionUpdate, SetSessionConfigOptionRequest,
    SetSessionConfigOptionResponse, SetSessionModeRequest, SetSessionModeResponse, StopReason,
    TextContent, ToolCall, ToolCallId, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
    ToolKind,
};
use anyhow::Result;
use ox_acp_client::{
    AcpConnection, AcpError, DiscoveredConfig, PermissionFuture, PermissionHandler,
    PromptTurnResponse, SessionSetupResponse, discover_from_config_options,
    discover_from_session_options,
};
use ox_llm::config::AcpPermissionMode;
use serde_json::json;
use tokio::sync::{Mutex, oneshot};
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
            Vec::new(),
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
    assert_eq!(discovered.current_model.as_deref(), Some("mock-pro"));
    assert_eq!(discovered.effort_option_id.as_deref(), Some("effort"));
    assert_eq!(discovered.current_effort.as_deref(), Some("medium"));
    assert_eq!(discovered.models.len(), 2);
    assert!(discovered.models[0].reasoning);
    assert_eq!(discovered.models[0].supported_reasoning_levels.len(), 2);

    let mut sub = conn.subscribe("remote-1");
    let prompt_resp: PromptTurnResponse = conn
        .prompt(
            "remote-1".to_owned(),
            vec![ContentBlock::Text(TextContent::new("ping"))],
        )
        .await?;
    assert_eq!(prompt_resp.response.stop_reason, StopReason::EndTurn);
    assert!(prompt_resp.raw_usage.is_none());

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

#[tokio::test]
async fn eof_marks_connection_dead_closes_subscription_and_clears_attached() -> Result<()> {
    let (client_write, server_read) = tokio::io::duplex(65_536);
    let (server_write, client_read) = tokio::io::duplex(65_536);
    let (stop_tx, stop_rx) = oneshot::channel::<()>();

    let agent_task = tokio::spawn(async move {
        let transport = acp::ByteStreams::new(server_write.compat_write(), server_read.compat());
        let _ = acp::Agent
            .v1()
            .name("eof-agent")
            .on_receive_request(
                async move |_req: InitializeRequest,
                            responder: acp::v1::Responder<InitializeResponse>,
                            _cx: acp::v1::ConnectionTo<acp::Client>| {
                    responder.respond(InitializeResponse::new(ProtocolVersion::V1))
                },
                acp::on_receive_request!(),
            )
            .on_receive_request(
                async move |_req: NewSessionRequest,
                            responder: acp::v1::Responder<NewSessionResponse>,
                            _cx: acp::v1::ConnectionTo<acp::Client>| {
                    let model_opt = SessionConfigOption::select(
                        "model",
                        "Model",
                        "eof-model",
                        vec![SessionConfigSelectOption::new("eof-model", "EOF Model")],
                    )
                    .category(SessionConfigOptionCategory::Model);
                    responder.respond(
                        NewSessionResponse::new(SessionId::new("eof-session"))
                            .config_options(vec![model_opt]),
                    )
                },
                acp::on_receive_request!(),
            )
            .connect_with(transport, async move |_cx| {
                let _ = stop_rx.await;
                Ok(())
            })
            .await;
    });

    let conn = AcpConnection::connect(
        "eof-mock".to_owned(),
        client_write,
        client_read,
        AcpPermissionMode::AutoAllow,
        None,
        Duration::from_secs(5),
    )
    .await?;

    let new_resp = conn
        .new_session(
            PathBuf::from("/tmp"),
            None,
            Vec::new(),
            Duration::from_secs(5),
        )
        .await?;
    assert_eq!(new_resp.session_id.0.as_ref(), "eof-session");
    assert!(conn.is_alive());
    assert!(conn.is_session_attached("eof-session"));
    assert_eq!(
        conn.attached_session_config("eof-session")
            .and_then(|cfg| cfg.current_model)
            .as_deref(),
        Some("eof-model")
    );

    let mut sub = conn.subscribe("eof-session");

    // Cleanly end the peer so stdout reaches clean EOF.
    let _ = stop_tx.send(());
    agent_task.await?;

    let next_update = tokio::time::timeout(Duration::from_secs(2), sub.recv())
        .await
        .expect("subscription must close promptly on clean EOF");
    assert!(
        next_update.is_none(),
        "subscription channel must close on peer EOF"
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while conn.is_alive() && tokio::time::Instant::now() < deadline {
        tokio::task::yield_now().await;
    }
    assert!(
        !conn.is_alive(),
        "connection must report dead after peer clean EOF"
    );
    assert!(
        !conn.is_session_attached("eof-session"),
        "attached sessions must clear after peer clean EOF"
    );
    assert!(
        conn.attached_session_config("eof-session").is_none(),
        "attached session config must clear after peer clean EOF"
    );

    let mut post_eof_sub = conn.subscribe("remote-1");
    let post_eof_update = tokio::time::timeout(Duration::from_secs(2), post_eof_sub.recv())
        .await
        .expect("post-EOF subscription must close immediately");
    assert!(
        post_eof_update.is_none(),
        "post-EOF subscription must immediately observe closed channel"
    );

    let err = conn
        .prompt(
            "eof-session".to_owned(),
            vec![ContentBlock::Text(TextContent::new("after eof"))],
        )
        .await
        .expect_err("prompt after EOF must fail closed");
    assert!(matches!(err, AcpError::Closed(_)));
    assert!(err.is_transport_or_timeout());
    assert!(!err.is_session_not_found());
    Ok(())
}

#[tokio::test]
async fn old_subscription_drop_preserves_newer_subscription_and_try_recv_drains() -> Result<()> {
    let (client_write, server_read) = tokio::io::duplex(65_536);
    let (server_write, client_read) = tokio::io::duplex(65_536);
    let state = Arc::new(MockState {
        received_system_prompt: Mutex::new(None),
        permission_outcome: Mutex::new(None),
    });
    let _agent_task = spawn_mock_agent(server_read, server_write, state, false);

    let conn = AcpConnection::connect(
        "mock".to_owned(),
        client_write,
        client_read,
        AcpPermissionMode::AutoAllow,
        None,
        Duration::from_secs(5),
    )
    .await?;

    let old_sub = conn.subscribe("remote-1");
    let mut active_sub = conn.subscribe("remote-1");
    // Dropping the superseded subscription must not unregister `active_sub`.
    drop(old_sub);

    let prompt_resp = conn
        .prompt(
            "remote-1".to_owned(),
            vec![ContentBlock::Text(TextContent::new("hello"))],
        )
        .await?;
    assert_eq!(prompt_resp.response.stop_reason, StopReason::EndTurn);

    // Wait briefly for the first notification to land, then drain the rest non-blockingly.
    let first = tokio::time::timeout(Duration::from_secs(2), active_sub.recv())
        .await
        .expect("active subscription must still receive updates after old_sub dropped")
        .expect("active subscription must remain open");
    let mut received = vec![first];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while received.len() < 4 && tokio::time::Instant::now() < deadline {
        if let Some(update) = active_sub.try_recv() {
            received.push(update);
        } else {
            tokio::task::yield_now().await;
        }
    }
    assert_eq!(
        received.len(),
        4,
        "expected all 4 mock updates via active_sub and try_recv"
    );
    assert!(
        active_sub.try_recv().is_none(),
        "try_recv must return None once buffer is drained"
    );
    Ok(())
}

#[tokio::test]
async fn attached_session_tracking_and_structured_error_codes() -> Result<()> {
    let (client_write, server_read) = tokio::io::duplex(65_536);
    let (server_write, client_read) = tokio::io::duplex(65_536);

    let _agent_task = tokio::spawn(async move {
        let transport = acp::ByteStreams::new(server_write.compat_write(), server_read.compat());
        let _ = acp::Agent
            .v1()
            .name("session-state-agent")
            .on_receive_request(
                async move |_req: InitializeRequest,
                            responder: acp::v1::Responder<InitializeResponse>,
                            _cx: acp::v1::ConnectionTo<acp::Client>| {
                    responder.respond(InitializeResponse::new(ProtocolVersion::V1))
                },
                acp::on_receive_request!(),
            )
            .on_receive_request(
                async move |_req: NewSessionRequest,
                            responder: acp::v1::Responder<NewSessionResponse>,
                            _cx: acp::v1::ConnectionTo<acp::Client>| {
                    responder.respond(NewSessionResponse::new(SessionId::new("sess-new")))
                },
                acp::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: ResumeSessionRequest,
                            responder: acp::v1::Responder<ResumeSessionResponse>,
                            _cx: acp::v1::ConnectionTo<acp::Client>| {
                    match req.session_id.0.as_ref() {
                        "sess-resume-ok" => responder.respond(ResumeSessionResponse::new()),
                        "sess-internal" => responder.respond_with_error(acp::Error::new(
                            acp::ErrorCode::INTERNAL_ERROR,
                            "transient read error",
                        )),
                        _ => responder.respond_with_error(acp::Error::new(
                            acp::ErrorCode::RESOURCE_NOT_FOUND,
                            "session not found",
                        )),
                    }
                },
                acp::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: LoadSessionRequest,
                            responder: acp::v1::Responder<LoadSessionResponse>,
                            _cx: acp::v1::ConnectionTo<acp::Client>| {
                    match req.session_id.0.as_ref() {
                        "sess-load-ok" => responder.respond(LoadSessionResponse::new()),
                        _ => responder.respond_with_error(acp::Error::new(
                            acp::ErrorCode::RESOURCE_NOT_FOUND,
                            "session missing on load",
                        )),
                    }
                },
                acp::on_receive_request!(),
            )
            .on_receive_request(
                async move |_req: CloseSessionRequest,
                            responder: acp::v1::Responder<CloseSessionResponse>,
                            _cx: acp::v1::ConnectionTo<acp::Client>| {
                    responder.respond(CloseSessionResponse::new())
                },
                acp::on_receive_request!(),
            )
            .connect_to(transport)
            .await;
    });

    let conn = AcpConnection::connect(
        "state-mock".to_owned(),
        client_write,
        client_read,
        AcpPermissionMode::AutoAllow,
        None,
        Duration::from_secs(5),
    )
    .await?;

    // new_session attaches, close_session detaches.
    let created = conn
        .new_session(
            PathBuf::from("/tmp"),
            None,
            Vec::new(),
            Duration::from_secs(5),
        )
        .await?;
    assert_eq!(created.session_id.0.as_ref(), "sess-new");
    assert!(conn.is_session_attached("sess-new"));
    conn.close_session("sess-new".to_owned(), Duration::from_secs(5))
        .await?;
    assert!(!conn.is_session_attached("sess-new"));

    // resume_session attaches; mark_session_detached removes it locally.
    conn.resume_session(
        "sess-resume-ok".to_owned(),
        PathBuf::from("/tmp"),
        Vec::new(),
        Duration::from_secs(5),
    )
    .await?;
    assert!(conn.is_session_attached("sess-resume-ok"));
    conn.mark_session_detached("sess-resume-ok");
    assert!(!conn.is_session_attached("sess-resume-ok"));

    // load_session attaches on success.
    conn.load_session(
        "sess-load-ok".to_owned(),
        PathBuf::from("/tmp"),
        Vec::new(),
        Duration::from_secs(5),
    )
    .await?;
    assert!(conn.is_session_attached("sess-load-ok"));

    // -32002 RESOURCE_NOT_FOUND classification.
    let missing_err = conn
        .load_session(
            "sess-missing".to_owned(),
            PathBuf::from("/tmp"),
            Vec::new(),
            Duration::from_secs(5),
        )
        .await
        .expect_err("missing session must fail with -32002");
    assert!(matches!(
        missing_err,
        AcpError::Protocol {
            code: Some(-32002),
            ..
        }
    ));
    assert!(missing_err.is_session_not_found());
    assert!(!missing_err.is_transport_or_timeout());
    assert!(!conn.is_session_attached("sess-missing"));

    // -32603 INTERNAL_ERROR must NOT be classified as session_not_found.
    let internal_err = conn
        .resume_session(
            "sess-internal".to_owned(),
            PathBuf::from("/tmp"),
            Vec::new(),
            Duration::from_secs(5),
        )
        .await
        .expect_err("internal error must fail with -32603");
    assert!(matches!(
        internal_err,
        AcpError::Protocol {
            code: Some(-32603),
            ..
        }
    ));
    assert!(!internal_err.is_session_not_found());
    assert!(!internal_err.is_transport_or_timeout());
    assert!(!conn.is_session_attached("sess-internal"));

    // Transport/timeout helper coverage.
    assert!(AcpError::Closed("p".to_owned()).is_transport_or_timeout());
    assert!(
        AcpError::Timeout {
            provider: "p".to_owned(),
            operation: "session/resume",
        }
        .is_transport_or_timeout()
    );
    assert!(
        AcpError::Process {
            provider: "p".to_owned(),
            message: "dead".to_owned(),
        }
        .is_transport_or_timeout()
    );
    Ok(())
}

#[tokio::test]
async fn prompt_captures_top_level_usage_payload() -> Result<()> {
    let (client_write, server_read) = tokio::io::duplex(65_536);
    let (server_write, client_read) = tokio::io::duplex(65_536);

    let _agent_task = tokio::spawn(async move {
        let transport = acp::ByteStreams::new(server_write.compat_write(), server_read.compat());
        let _ = acp::Agent
            .v1()
            .name("usage-agent")
            .on_receive_request(
                async move |_req: InitializeRequest,
                            responder: acp::v1::Responder<InitializeResponse>,
                            _cx: acp::v1::ConnectionTo<acp::Client>| {
                    responder.respond(InitializeResponse::new(ProtocolVersion::V1))
                },
                acp::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: acp::UntypedMessage,
                            responder: acp::v1::Responder<serde_json::Value>,
                            _cx: acp::v1::ConnectionTo<acp::Client>| {
                    if req.method() == "session/prompt" {
                        responder.respond(json!({
                            "stopReason": "end_turn",
                            "usage": {
                                "inputTokens": 120,
                                "outputTokens": 45,
                                "thoughtTokens": 10,
                                "cachedReadTokens": 80,
                                "cachedWriteTokens": 5
                            }
                        }))
                    } else {
                        responder.respond_with_error(acp::Error::method_not_found())
                    }
                },
                acp::on_receive_request!(),
            )
            .connect_to(transport)
            .await;
    });

    let conn = AcpConnection::connect(
        "usage-mock".to_owned(),
        client_write,
        client_read,
        AcpPermissionMode::AutoAllow,
        None,
        Duration::from_secs(5),
    )
    .await?;

    let turn = conn
        .prompt(
            "sess-usage".to_owned(),
            vec![ContentBlock::Text(TextContent::new("hi"))],
        )
        .await?;
    assert_eq!(turn.response.stop_reason, StopReason::EndTurn);
    assert_eq!(
        turn.raw_usage,
        Some(json!({
            "inputTokens": 120,
            "outputTokens": 45,
            "thoughtTokens": 10,
            "cachedReadTokens": 80,
            "cachedWriteTokens": 5
        }))
    );
    Ok(())
}

#[tokio::test]
async fn attached_session_config_tracks_and_isolates_per_session_options() -> Result<()> {
    let (client_write, server_read) = tokio::io::duplex(65_536);
    let (server_write, client_read) = tokio::io::duplex(65_536);
    let next_id = Arc::new(AtomicUsize::new(0));
    let new_session_counter = Arc::clone(&next_id);

    let _agent_task = tokio::spawn(async move {
        let transport = acp::ByteStreams::new(server_write.compat_write(), server_read.compat());
        let _ = acp::Agent
            .v1()
            .name("per-session-config-agent")
            .on_receive_request(
                async move |_req: InitializeRequest,
                            responder: acp::v1::Responder<InitializeResponse>,
                            _cx: acp::v1::ConnectionTo<acp::Client>| {
                    responder.respond(InitializeResponse::new(ProtocolVersion::V1))
                },
                acp::on_receive_request!(),
            )
            .on_receive_request(
                move |_req: NewSessionRequest,
                      responder: acp::v1::Responder<NewSessionResponse>,
                      _cx: acp::v1::ConnectionTo<acp::Client>| {
                    let idx = new_session_counter.fetch_add(1, Ordering::Relaxed);
                    async move {
                        let (sid, model, effort, efforts) = if idx == 0 {
                            ("sess-a", "model-a", "low", vec!["low", "medium"])
                        } else {
                            ("sess-b", "model-b", "high", vec!["low", "high", "xhigh"])
                        };
                        let model_opt = SessionConfigOption::select(
                            "model",
                            "Model",
                            model,
                            vec![
                                SessionConfigSelectOption::new("model-a", "Model A"),
                                SessionConfigSelectOption::new("model-b", "Model B"),
                            ],
                        )
                        .category(SessionConfigOptionCategory::Model);
                        let effort_options: Vec<SessionConfigSelectOption> = efforts
                            .into_iter()
                            .map(|val| SessionConfigSelectOption::new(val, val))
                            .collect();
                        let effort_opt = SessionConfigOption::select(
                            "thought_level",
                            "Effort",
                            effort,
                            effort_options,
                        )
                        .category(SessionConfigOptionCategory::ThoughtLevel);
                        responder.respond(
                            NewSessionResponse::new(SessionId::new(sid))
                                .config_options(vec![model_opt, effort_opt]),
                        )
                    }
                },
                acp::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: SetSessionConfigOptionRequest,
                            responder: acp::v1::Responder<SetSessionConfigOptionResponse>,
                            _cx: acp::v1::ConnectionTo<acp::Client>| {
                    let model_opt = SessionConfigOption::select(
                        "model",
                        "Model",
                        "model-a",
                        vec![SessionConfigSelectOption::new("model-a", "Model A")],
                    )
                    .category(SessionConfigOptionCategory::Model);
                    let effort_opt = SessionConfigOption::select(
                        "thought_level",
                        "Effort",
                        "medium",
                        vec![
                            SessionConfigSelectOption::new("low", "low"),
                            SessionConfigSelectOption::new("medium", "medium"),
                        ],
                    )
                    .category(SessionConfigOptionCategory::ThoughtLevel);
                    assert_eq!(req.session_id.0.as_ref(), "sess-a");
                    responder.respond(SetSessionConfigOptionResponse::new(vec![
                        model_opt, effort_opt,
                    ]))
                },
                acp::on_receive_request!(),
            )
            .on_receive_request(
                async move |_req: CloseSessionRequest,
                            responder: acp::v1::Responder<CloseSessionResponse>,
                            _cx: acp::v1::ConnectionTo<acp::Client>| {
                    responder.respond(CloseSessionResponse::new())
                },
                acp::on_receive_request!(),
            )
            .connect_to(transport)
            .await;
    });

    let conn = AcpConnection::connect(
        "cfg-mock".to_owned(),
        client_write,
        client_read,
        AcpPermissionMode::AutoAllow,
        None,
        Duration::from_secs(5),
    )
    .await?;

    let resp_a = conn
        .new_session(
            PathBuf::from("/tmp"),
            None,
            Vec::new(),
            Duration::from_secs(5),
        )
        .await?;
    let resp_b = conn
        .new_session(
            PathBuf::from("/tmp"),
            None,
            Vec::new(),
            Duration::from_secs(5),
        )
        .await?;
    assert_eq!(resp_a.session_id.0.as_ref(), "sess-a");
    assert_eq!(resp_b.session_id.0.as_ref(), "sess-b");

    // Both sessions have isolated DiscoveredConfig snapshots on the same connection.
    let cfg_a = conn
        .attached_session_config("sess-a")
        .expect("sess-a config recorded on new_session");
    assert_eq!(cfg_a.current_model.as_deref(), Some("model-a"));
    assert_eq!(cfg_a.current_effort.as_deref(), Some("low"));
    assert_eq!(cfg_a.effort_values, vec!["low", "medium"]);

    let cfg_b = conn
        .attached_session_config("sess-b")
        .expect("sess-b config recorded on new_session");
    assert_eq!(cfg_b.current_model.as_deref(), Some("model-b"));
    assert_eq!(cfg_b.current_effort.as_deref(), Some("high"));
    assert_eq!(cfg_b.effort_values, vec!["low", "high", "xhigh"]);

    // set_config_option updates only sess-a without clobbering sess-b.
    conn.set_config_option(
        "sess-a".to_owned(),
        "thought_level".to_owned(),
        "medium".to_owned(),
        Duration::from_secs(5),
    )
    .await?;
    let updated_a = conn
        .attached_session_config("sess-a")
        .expect("sess-a config updated after set_config_option");
    assert_eq!(updated_a.current_effort.as_deref(), Some("medium"));
    let still_b = conn
        .attached_session_config("sess-b")
        .expect("sess-b config must stay isolated");
    assert_eq!(still_b.current_model.as_deref(), Some("model-b"));
    assert_eq!(still_b.current_effort.as_deref(), Some("high"));
    assert_eq!(still_b.effort_values, vec!["low", "high", "xhigh"]);

    // update_session_config on a detached session must not attach it.
    conn.update_session_config("sess-detached", DiscoveredConfig::default());
    assert!(!conn.is_session_attached("sess-detached"));
    assert!(conn.attached_session_config("sess-detached").is_none());

    // mark_session_detached clears sess-a config while preserving sess-b.
    conn.mark_session_detached("sess-a");
    assert!(!conn.is_session_attached("sess-a"));
    assert!(conn.attached_session_config("sess-a").is_none());
    assert!(conn.attached_session_config("sess-b").is_some());

    // close_session clears sess-b config.
    conn.close_session("sess-b".to_owned(), Duration::from_secs(5))
        .await?;
    assert!(!conn.is_session_attached("sess-b"));
    assert!(conn.attached_session_config("sess-b").is_none());
    Ok(())
}

#[test]
fn discover_from_session_options_parses_agy_model_matrix_and_modalities() {
    let model_opt = SessionConfigOption::select(
        "model",
        "Model",
        "gemini-4-neon",
        vec![
            SessionConfigSelectOption::new("gemini-4-neon", "Gemini 4 Neon"),
            SessionConfigSelectOption::new("gemini-helium", "Gemini Helium"),
            SessionConfigSelectOption::new("gemini-4-hydrogen", "Gemini 4 Hydrogen"),
            SessionConfigSelectOption::new("gemini-4-carbon", "Gemini 4 Carbon"),
            SessionConfigSelectOption::new("claude-opus-5-5", "Claude Opus 5.5"),
            SessionConfigSelectOption::new("claude-sonnet-5-5", "Claude Sonnet 5.5"),
            SessionConfigSelectOption::new("gemini-pro-orchestrator", "Gemini Pro Orchestrator"),
            SessionConfigSelectOption::new(
                "gemini-pro-orchestrator-neon",
                "Gemini Pro Orchestrator Neon",
            ),
        ],
    )
    .category(SessionConfigOptionCategory::Model);

    let effort_opt = SessionConfigOption::select(
        "thought_level",
        "Thought Level",
        "high",
        vec![
            SessionConfigSelectOption::new("low", "Low"),
            SessionConfigSelectOption::new("medium", "Medium"),
            SessionConfigSelectOption::new("high", "High"),
            SessionConfigSelectOption::new("xhigh", "Extra High"),
        ],
    )
    .category(SessionConfigOptionCategory::ThoughtLevel);

    let mode_opt = SessionConfigOption::select(
        "mode",
        "Mode",
        "agent",
        vec![
            SessionConfigSelectOption::new("agent", "Agent"),
            SessionConfigSelectOption::new("plan", "Plan"),
        ],
    )
    .category(SessionConfigOptionCategory::Mode);

    let available_models: Vec<String> = [
        // Intentionally out-of-order + duplicate + default to verify canonical sorting & dedup.
        "gemini-4-neon-xhigh",
        "gemini-4-neon-high",
        "gemini-4-neon-default",
        "gemini-4-neon-low",
        "gemini-4-neon-medium",
        "gemini-4-neon-low",
        "gemini-helium-low",
        "gemini-helium-medium",
        "gemini-helium-high",
        "gemini-helium-xhigh",
        "gemini-4-hydrogen-low",
        "gemini-4-hydrogen-medium",
        "gemini-4-hydrogen-high",
        "gemini-4-hydrogen-xhigh",
        "gemini-4-carbon-high",
        "gemini-4-carbon-low",
        "gemini-4-carbon-medium",
        "claude-opus-5-5-medium",
        "claude-opus-5-5-high",
        "claude-opus-5-5-low",
        "claude-sonnet-5-5-low",
        "claude-sonnet-5-5-medium",
        "claude-sonnet-5-5-high",
        "gemini-pro-orchestrator",
        "gemini-pro-orchestrator-neon",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();

    let prompt_caps = PromptCapabilities::new()
        .image(true)
        .audio(true)
        .embedded_context(true);

    let discovered = discover_from_session_options(
        "agy",
        &[model_opt.clone(), effort_opt.clone(), mode_opt.clone()],
        &available_models,
        Some(&prompt_caps),
    );

    assert!(discovered.per_model_reasoning_known);
    assert_eq!(discovered.current_model.as_deref(), Some("gemini-4-neon"));
    assert_eq!(discovered.current_mode.as_deref(), Some("agent"));
    assert_eq!(discovered.current_effort.as_deref(), Some("high"));

    let levels_for = |id: &str| -> Vec<&str> {
        let entry = discovered
            .models
            .iter()
            .find(|m| m.id == id)
            .unwrap_or_else(|| panic!("missing model `{id}`"));
        assert_eq!(
            entry.input_modalities,
            vec!["text".to_owned(), "image".to_owned(), "audio".to_owned()]
        );
        assert_eq!(
            entry.reasoning,
            !entry.supported_reasoning_levels.is_empty()
        );
        entry
            .supported_reasoning_levels
            .iter()
            .map(|lvl| lvl.effort.as_str())
            .collect()
    };

    assert_eq!(
        levels_for("gemini-4-neon"),
        vec!["low", "medium", "high", "xhigh"]
    );
    assert_eq!(
        levels_for("gemini-helium"),
        vec!["low", "medium", "high", "xhigh"]
    );
    assert_eq!(
        levels_for("gemini-4-hydrogen"),
        vec!["low", "medium", "high", "xhigh"]
    );
    assert_eq!(levels_for("gemini-4-carbon"), vec!["low", "medium", "high"]);
    assert_eq!(levels_for("claude-opus-5-5"), vec!["low", "medium", "high"]);
    assert_eq!(
        levels_for("claude-sonnet-5-5"),
        vec!["low", "medium", "high"]
    );
    assert!(
        levels_for("gemini-pro-orchestrator").is_empty(),
        "gemini-pro-orchestrator-neon must NOT be parsed as effort `neon`"
    );
    assert!(levels_for("gemini-pro-orchestrator-neon").is_empty());

    // Partial update (no available_models): only active model receives thought_level;
    // text-only prompt capabilities emit only ["text"].
    let text_only_caps = PromptCapabilities::new();
    let partial = discover_from_session_options(
        "agy",
        &[model_opt.clone(), effort_opt.clone()],
        &[],
        Some(&text_only_caps),
    );
    assert!(!partial.per_model_reasoning_known);
    for entry in &partial.models {
        assert_eq!(entry.input_modalities, vec!["text".to_owned()]);
        if entry.id == "gemini-4-neon" {
            assert!(entry.reasoning);
            assert_eq!(entry.supported_reasoning_levels.len(), 4);
        } else {
            assert!(
                !entry.reasoning && entry.supported_reasoning_levels.is_empty(),
                "partial update must not leak active thought_level to unrelated model `{}`",
                entry.id
            );
        }
    }

    // Active model fallback when available_models has no matching suffix for active model.
    let fallback_available = vec!["gemini-4-carbon-low".to_owned()];
    let fallback =
        discover_from_session_options("agy", &[model_opt, effort_opt], &fallback_available, None);
    assert!(fallback.per_model_reasoning_known);
    let active = fallback
        .models
        .iter()
        .find(|m| m.id == "gemini-4-neon")
        .expect("active model");
    assert_eq!(active.supported_reasoning_levels.len(), 4);
    assert_eq!(
        active.input_modalities,
        vec!["text".to_owned(), "image".to_owned()]
    );
    let carbon = fallback
        .models
        .iter()
        .find(|m| m.id == "gemini-4-carbon")
        .expect("carbon model");
    assert_eq!(carbon.supported_reasoning_levels.len(), 1);
    let opus = fallback
        .models
        .iter()
        .find(|m| m.id == "claude-opus-5-5")
        .expect("opus model");
    assert!(opus.supported_reasoning_levels.is_empty());
}

#[tokio::test]
async fn session_lifecycle_extracts_available_models_forwards_mcp_and_tracks_state() -> Result<()> {
    let (client_write, server_read) = tokio::io::duplex(65_536);
    let (server_write, client_read) = tokio::io::duplex(65_536);

    let recorded_calls: Arc<Mutex<Vec<(String, serde_json::Value)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let agent_calls = Arc::clone(&recorded_calls);

    let _agent_task = tokio::spawn(async move {
        let transport = acp::ByteStreams::new(server_write.compat_write(), server_read.compat());
        let _ = acp::Agent
            .v1()
            .name("lifecycle-agent")
            .on_receive_request(
                async move |_req: InitializeRequest,
                            responder: acp::v1::Responder<InitializeResponse>,
                            _cx: acp::v1::ConnectionTo<acp::Client>| {
                    let session_caps = SessionCapabilities::new().fork(SessionForkCapabilities::new());
                    let prompt_caps = PromptCapabilities::new().image(true).audio(true);
                    let resp = InitializeResponse::new(ProtocolVersion::V1)
                        .agent_capabilities(
                            AgentCapabilities::new()
                                .load_session(true)
                                .prompt_capabilities(prompt_caps)
                                .session_capabilities(session_caps),
                        );
                    responder.respond(resp)
                },
                acp::on_receive_request!(),
            )
            .on_receive_request(
                async move |_req: SetSessionModeRequest,
                            responder: acp::v1::Responder<SetSessionModeResponse>,
                            _cx: acp::v1::ConnectionTo<acp::Client>| {
                    responder.respond(SetSessionModeResponse::new())
                },
                acp::on_receive_request!(),
            )
            .on_receive_request(
                async move |_req: CloseSessionRequest,
                            responder: acp::v1::Responder<CloseSessionResponse>,
                            _cx: acp::v1::ConnectionTo<acp::Client>| {
                    responder.respond(CloseSessionResponse::new())
                },
                acp::on_receive_request!(),
            )
            .on_receive_request(
                move |req: acp::UntypedMessage,
                      responder: acp::v1::Responder<serde_json::Value>,
                      _cx: acp::v1::ConnectionTo<acp::Client>| {
                    let calls = Arc::clone(&agent_calls);
                    async move {
                        let method = req.method().to_owned();
                        let params = req.params().clone();
                        calls.lock().await.push((method.clone(), params));

                        let shared_options = json!([
                            {
                                "id": "model",
                                "name": "Model",
                                "category": "model",
                                "type": "select",
                                "currentValue": "gemini-4-neon",
                                "options": [
                                    { "value": "gemini-4-neon", "name": "Gemini 4 Neon" },
                                    { "value": "claude-opus-5-5", "name": "Claude Opus 5.5" },
                                    { "value": "gemini-pro-orchestrator", "name": "Orchestrator" },
                                    { "value": "gemini-pro-orchestrator-neon", "name": "Orchestrator Neon" }
                                ]
                            },
                            {
                                "id": "thought_level",
                                "name": "Thought Level",
                                "category": "thought_level",
                                "type": "select",
                                "currentValue": "high",
                                "options": [
                                    { "value": "low", "name": "Low" },
                                    { "value": "medium", "name": "Medium" },
                                    { "value": "high", "name": "High" },
                                    { "value": "xhigh", "name": "Extra High" }
                                ]
                            }
                        ]);
                        let shared_models = json!({
                            "availableModels": [
                                { "modelId": "gemini-4-neon-low" },
                                { "modelId": "gemini-4-neon-medium" },
                                { "modelId": "gemini-4-neon-high" },
                                { "modelId": "gemini-4-neon-xhigh" },
                                { "modelId": "claude-opus-5-5-low" },
                                { "modelId": "claude-opus-5-5-medium" },
                                { "modelId": "claude-opus-5-5-high" },
                                { "modelId": "gemini-pro-orchestrator" },
                                { "modelId": "gemini-pro-orchestrator-neon" }
                            ]
                        });

                        match method.as_str() {
                            "session/new" => responder.respond(json!({
                                "sessionId": "sess-1",
                                "modes": {
                                    "currentModeId": "agent",
                                    "availableModes": [
                                        { "id": "agent", "name": "Agent" },
                                        { "id": "plan", "name": "Plan" }
                                    ]
                                },
                                "configOptions": shared_options,
                                "models": shared_models,
                                "_meta": { "source": "new" }
                            })),
                            "session/resume" => responder.respond(json!({
                                "modes": {
                                    "currentModeId": "plan",
                                    "availableModes": [
                                        { "id": "agent", "name": "Agent" },
                                        { "id": "plan", "name": "Plan" }
                                    ]
                                },
                                "configOptions": shared_options,
                                "models": shared_models,
                                "_meta": { "source": "resume" }
                            })),
                            "session/load" => responder.respond(json!({
                                "modes": {
                                    "currentModeId": "agent",
                                    "availableModes": [
                                        { "id": "agent", "name": "Agent" }
                                    ]
                                },
                                "configOptions": shared_options,
                                "models": shared_models,
                                "_meta": { "source": "load" }
                            })),
                            "session/fork" => responder.respond(json!({
                                "sessionId": "sess-1-fork",
                                "modes": {
                                    "currentModeId": "agent",
                                    "availableModes": [
                                        { "id": "agent", "name": "Agent" },
                                        { "id": "plan", "name": "Plan" }
                                    ]
                                },
                                "configOptions": shared_options,
                                "models": shared_models,
                                "_meta": { "source": "fork" }
                            })),
                            _ => responder.respond_with_error(acp::Error::method_not_found()),
                        }
                    }
                },
                acp::on_receive_request!(),
            )
            .connect_to(transport)
            .await;
    });

    let conn = AcpConnection::connect(
        "agy".to_owned(),
        client_write,
        client_read,
        AcpPermissionMode::AutoAllow,
        None,
        Duration::from_secs(5),
    )
    .await?;

    assert!(conn.capabilities().session_capabilities.fork.is_some());

    let mcp_servers = vec![McpServer::Http(
        McpServerHttp::new("docs", "https://mcp.example.test")
            .headers(vec![HttpHeader::new("Authorization", "Bearer secret")]),
    )];

    // 1. new_session
    let created: SessionSetupResponse = conn
        .new_session(
            PathBuf::from("/tmp/work"),
            None,
            mcp_servers.clone(),
            Duration::from_secs(5),
        )
        .await?;
    assert_eq!(created.session_id.0.as_ref(), "sess-1");
    assert_eq!(created.available_models.len(), 9);
    assert_eq!(
        created.modes.as_ref().map(|m| m.current_mode_id.0.as_ref()),
        Some("agent")
    );
    assert_eq!(
        created
            .meta
            .as_ref()
            .and_then(|m| m.get("source"))
            .and_then(serde_json::Value::as_str),
        Some("new")
    );
    assert_eq!(
        conn.attached_session_mode("sess-1").as_deref(),
        Some("agent")
    );
    let created_cfg = conn
        .attached_session_config("sess-1")
        .expect("attached config recorded on new_session");
    assert!(created_cfg.per_model_reasoning_known);
    let opus = created_cfg
        .models
        .iter()
        .find(|m| m.id == "claude-opus-5-5")
        .expect("opus in attached config");
    assert_eq!(opus.supported_reasoning_levels.len(), 3);
    assert_eq!(
        opus.input_modalities,
        vec!["text".to_owned(), "image".to_owned(), "audio".to_owned()]
    );

    // Track commands & mode updates on attached session, and verify detached guard.
    conn.update_session_commands("sess-1", vec!["compact".to_owned(), "clear".to_owned()]);
    assert_eq!(
        conn.attached_session_commands("sess-1"),
        vec!["compact".to_owned(), "clear".to_owned()]
    );
    conn.set_mode(
        "sess-1".to_owned(),
        "plan".to_owned(),
        Duration::from_secs(5),
    )
    .await?;
    assert_eq!(
        conn.attached_session_mode("sess-1").as_deref(),
        Some("plan")
    );
    conn.update_session_mode("sess-1", "agent".to_owned());
    assert_eq!(
        conn.attached_session_mode("sess-1").as_deref(),
        Some("agent")
    );

    conn.update_session_mode("not-attached", "plan".to_owned());
    conn.update_session_commands("not-attached", vec!["compact".to_owned()]);
    assert!(!conn.is_session_attached("not-attached"));
    assert!(conn.attached_session_mode("not-attached").is_none());
    assert!(conn.attached_session_commands("not-attached").is_empty());

    // Detaching clears mode, commands, and config together.
    conn.mark_session_detached("sess-1");
    assert!(!conn.is_session_attached("sess-1"));
    assert!(conn.attached_session_mode("sess-1").is_none());
    assert!(conn.attached_session_commands("sess-1").is_empty());
    assert!(conn.attached_session_config("sess-1").is_none());

    // 2. resume_session preserves requested session_id and captures availableModels + mode.
    let resumed = conn
        .resume_session(
            "sess-1".to_owned(),
            PathBuf::from("/tmp/work"),
            mcp_servers.clone(),
            Duration::from_secs(5),
        )
        .await?;
    assert_eq!(resumed.session_id.0.as_ref(), "sess-1");
    assert_eq!(resumed.available_models.len(), 9);
    assert_eq!(
        conn.attached_session_mode("sess-1").as_deref(),
        Some("plan")
    );

    // 3. load_session preserves requested session_id and captures availableModels + mode.
    let loaded = conn
        .load_session(
            "sess-loaded".to_owned(),
            PathBuf::from("/tmp/work"),
            mcp_servers.clone(),
            Duration::from_secs(5),
        )
        .await?;
    assert_eq!(loaded.session_id.0.as_ref(), "sess-loaded");
    assert_eq!(loaded.available_models.len(), 9);
    assert_eq!(
        conn.attached_session_mode("sess-loaded").as_deref(),
        Some("agent")
    );

    // 4. fork_session returns the newly created forked session_id and attaches it.
    let forked = conn
        .fork_session(
            "sess-1".to_owned(),
            PathBuf::from("/tmp/work"),
            mcp_servers,
            Duration::from_secs(5),
        )
        .await?;
    assert_eq!(forked.session_id.0.as_ref(), "sess-1-fork");
    assert_eq!(forked.available_models.len(), 9);
    assert!(conn.is_session_attached("sess-1-fork"));
    assert_eq!(
        conn.attached_session_mode("sess-1-fork").as_deref(),
        Some("agent")
    );

    // Verify update_session_config syncs current_mode when present.
    let cfg_with_mode = DiscoveredConfig {
        current_mode: Some("plan".to_owned()),
        ..Default::default()
    };
    conn.update_session_config("sess-1-fork", cfg_with_mode);
    assert_eq!(
        conn.attached_session_mode("sess-1-fork").as_deref(),
        Some("plan")
    );

    // close_session removes all attached state.
    conn.update_session_commands("sess-1-fork", vec!["compact".to_owned()]);
    conn.close_session("sess-1-fork".to_owned(), Duration::from_secs(5))
        .await?;
    assert!(!conn.is_session_attached("sess-1-fork"));
    assert!(conn.attached_session_mode("sess-1-fork").is_none());
    assert!(conn.attached_session_commands("sess-1-fork").is_empty());

    // Verify all 4 lifecycle RPCs forwarded mcpServers over the wire.
    let calls = recorded_calls.lock().await;
    let methods: Vec<&str> = calls.iter().map(|(m, _)| m.as_str()).collect();
    assert_eq!(
        methods,
        vec![
            "session/new",
            "session/resume",
            "session/load",
            "session/fork"
        ]
    );
    for (method, params) in calls.iter() {
        let servers = params
            .get("mcpServers")
            .and_then(serde_json::Value::as_array)
            .unwrap_or_else(|| panic!("{method} missing mcpServers array: {params}"));
        assert_eq!(servers.len(), 1, "{method} expected 1 MCP server");
        assert_eq!(servers[0]["type"], "http", "{method} server type");
        assert_eq!(servers[0]["name"], "docs", "{method} server name");
        assert_eq!(
            servers[0]["url"], "https://mcp.example.test",
            "{method} server url"
        );
        assert_eq!(
            servers[0]["headers"][0]["name"], "Authorization",
            "{method} header name"
        );
        assert_eq!(
            servers[0]["headers"][0]["value"], "Bearer secret",
            "{method} header value"
        );
    }
    assert_eq!(calls[3].1["sessionId"], "sess-1");
    Ok(())
}

async fn wait_for(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if predicate() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    predicate()
}

#[tokio::test]
async fn out_of_turn_and_early_notifications_update_attached_state_without_subscriber() -> Result<()>
{
    let (client_write, server_read) = tokio::io::duplex(65_536);
    let (server_write, client_read) = tokio::io::duplex(65_536);
    let (trigger_tx, trigger_rx) =
        tokio::sync::mpsc::unbounded_channel::<(String, SessionUpdate)>();
    let trigger_rx = Arc::new(Mutex::new(Some(trigger_rx)));
    let agent_trigger_rx = Arc::clone(&trigger_rx);

    let _agent_task = tokio::spawn(async move {
        let transport = acp::ByteStreams::new(server_write.compat_write(), server_read.compat());
        let _ = acp::Agent
            .v1()
            .name("early-notif-agent")
            .on_receive_request(
                async move |_req: InitializeRequest,
                            responder: acp::v1::Responder<InitializeResponse>,
                            _cx: acp::v1::ConnectionTo<acp::Client>| {
                    responder.respond(
                        InitializeResponse::new(ProtocolVersion::V1)
                            .agent_capabilities(AgentCapabilities::new().load_session(true)),
                    )
                },
                acp::on_receive_request!(),
            )
            .on_receive_request(
                async move |_req: NewSessionRequest,
                            responder: acp::v1::Responder<NewSessionResponse>,
                            cx: acp::v1::ConnectionTo<acp::Client>| {
                    // Blank modes.current_mode_id must fall back to configOptions mode.
                    let mode_opt = SessionConfigOption::select(
                        "mode",
                        "Mode",
                        "agent",
                        vec![
                            SessionConfigSelectOption::new("agent", "Agent"),
                            SessionConfigSelectOption::new("plan", "Plan"),
                        ],
                    )
                    .category(SessionConfigOptionCategory::Mode);
                    let resp = NewSessionResponse::new(SessionId::new("sess-new-early"))
                        .modes(SessionModeState::new(
                            "   ",
                            vec![SessionMode::new("agent", "Agent")],
                        ))
                        .config_options(vec![mode_opt]);
                    let res = responder.respond(resp);
                    // Emit AvailableCommandsUpdate immediately after session/new response
                    // (before the caller has registered any UpdateSubscription).
                    let _ = cx.send_notification(SessionNotification::new(
                        SessionId::new("sess-new-early"),
                        SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(vec![
                            AvailableCommand::new(" compact ", "Compact context"),
                            AvailableCommand::new("   ", "Blank ignored"),
                            AvailableCommand::new("review", "Review diff"),
                        ])),
                    ));
                    res
                },
                acp::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: LoadSessionRequest,
                            responder: acp::v1::Responder<LoadSessionResponse>,
                            cx: acp::v1::ConnectionTo<acp::Client>| {
                    // Emit AvailableCommandsUpdate and CurrentModeUpdate BEFORE
                    // responding to session/load (classic early-arrival race window).
                    let _ = cx.send_notification(SessionNotification::new(
                        req.session_id.clone(),
                        SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(vec![
                            AvailableCommand::new("compact", "Compact context"),
                            AvailableCommand::new("help", "Help"),
                        ])),
                    ));
                    let _ = cx.send_notification(SessionNotification::new(
                        req.session_id,
                        SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new("plan")),
                    ));
                    responder.respond(LoadSessionResponse::new())
                },
                acp::on_receive_request!(),
            )
            .on_receive_request(
                async move |_req: CloseSessionRequest,
                            responder: acp::v1::Responder<CloseSessionResponse>,
                            _cx: acp::v1::ConnectionTo<acp::Client>| {
                    responder.respond(CloseSessionResponse::new())
                },
                acp::on_receive_request!(),
            )
            .connect_with(transport, async move |cx| {
                let mut rx = agent_trigger_rx
                    .lock()
                    .await
                    .take()
                    .expect("trigger receiver");
                while let Some((sid, update)) = rx.recv().await {
                    let _ =
                        cx.send_notification(SessionNotification::new(SessionId::new(sid), update));
                }
                Ok(())
            })
            .await;
    });

    let conn = AcpConnection::connect(
        "early-mock".to_owned(),
        client_write,
        client_read,
        AcpPermissionMode::AutoAllow,
        None,
        Duration::from_secs(5),
    )
    .await?;

    // 1. session/new: blank modes.current_mode_id falls back to configOptions mode,
    //    and post-response AvailableCommandsUpdate populates commands without a subscriber.
    let created = conn
        .new_session(
            PathBuf::from("/tmp"),
            None,
            Vec::new(),
            Duration::from_secs(5),
        )
        .await?;
    assert_eq!(created.session_id.0.as_ref(), "sess-new-early");
    assert_eq!(
        conn.attached_session_mode("sess-new-early").as_deref(),
        Some("agent")
    );
    assert!(
        wait_for(Duration::from_secs(2), || {
            conn.attached_session_commands("sess-new-early") == vec!["compact", "review"]
        })
        .await,
        "AvailableCommandsUpdate emitted right after session/new must populate attached commands"
    );

    // 2. session/load: notifications emitted BEFORE LoadSessionResponse must be folded
    //    into attached state without an active UpdateSubscription.
    conn.load_session(
        "sess-load-early".to_owned(),
        PathBuf::from("/tmp"),
        Vec::new(),
        Duration::from_secs(5),
    )
    .await?;
    assert_eq!(
        conn.attached_session_commands("sess-load-early"),
        vec!["compact".to_owned(), "help".to_owned()]
    );
    assert_eq!(
        conn.attached_session_mode("sess-load-early").as_deref(),
        Some("plan")
    );

    // 3. Between turns (no active subscriber): CurrentModeUpdate & AvailableCommandsUpdate
    //    update attached state directly.
    trigger_tx
        .send((
            "sess-new-early".to_owned(),
            SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new("plan")),
        ))
        .expect("send mode update");
    trigger_tx
        .send((
            "sess-new-early".to_owned(),
            SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(vec![
                AvailableCommand::new("compact", "Compact"),
            ])),
        ))
        .expect("send commands update");
    assert!(
        wait_for(Duration::from_secs(2), || {
            conn.attached_session_mode("sess-new-early").as_deref() == Some("plan")
                && conn.attached_session_commands("sess-new-early") == vec!["compact"]
        })
        .await,
        "out-of-turn updates must update attached mode and commands without subscriber"
    );
    assert_eq!(
        conn.attached_session_config("sess-new-early")
            .and_then(|cfg| cfg.current_mode)
            .as_deref(),
        Some("plan")
    );

    // 4. Detached & closed sessions must NEVER be implicitly re-attached by notifications.
    conn.mark_session_detached("sess-load-early");
    conn.close_session("sess-new-early".to_owned(), Duration::from_secs(5))
        .await?;

    // Open a live sentinel session to confirm the driver has processed all earlier frames.
    let sentinel = conn
        .load_session(
            "sess-sentinel".to_owned(),
            PathBuf::from("/tmp"),
            Vec::new(),
            Duration::from_secs(5),
        )
        .await?;
    assert_eq!(sentinel.session_id.0.as_ref(), "sess-sentinel");

    trigger_tx
        .send((
            "sess-load-early".to_owned(),
            SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(vec![
                AvailableCommand::new("ghost", "Should be ignored"),
            ])),
        ))
        .expect("send detached commands");
    trigger_tx
        .send((
            "sess-new-early".to_owned(),
            SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new("ghost-mode")),
        ))
        .expect("send closed mode");
    trigger_tx
        .send((
            "sess-sentinel".to_owned(),
            SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new("sentinel-synced")),
        ))
        .expect("send sentinel sync");

    assert!(
        wait_for(Duration::from_secs(2), || {
            conn.attached_session_mode("sess-sentinel").as_deref() == Some("sentinel-synced")
        })
        .await,
        "sentinel update must be processed"
    );
    assert!(!conn.is_session_attached("sess-load-early"));
    assert!(conn.attached_session_commands("sess-load-early").is_empty());
    assert!(conn.attached_session_mode("sess-load-early").is_none());
    assert!(!conn.is_session_attached("sess-new-early"));
    assert!(conn.attached_session_commands("sess-new-early").is_empty());
    assert!(conn.attached_session_mode("sess-new-early").is_none());

    drop(trigger_tx);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn probe_provider_models_forwards_empty_mcp_decodes_models_and_detaches_probe() -> Result<()>
{
    use ox_acp_client::AcpHub;
    use ox_llm::config::AcpProviderConfig;
    use std::collections::BTreeMap;

    let temp_dir = std::env::temp_dir().join(format!(
        "ox-acp-probe-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock after epoch")
            .as_nanos()
    ));
    std::fs::create_dir_all(&temp_dir)?;
    let new_req_file = temp_dir.join("new_session_req.json");

    // Advertise image + audio prompt capabilities, intentionally omit sessionCapabilities.close.
    let init_result = json!({
        "protocolVersion": 1,
        "agentCapabilities": {
            "promptCapabilities": {
                "image": true,
                "audio": true,
                "embeddedContext": true
            },
            "sessionCapabilities": {}
        },
        "agentInfo": { "name": "fake-probe-agy", "version": "1.6.6" }
    })
    .to_string();

    let new_result = json!({
        "sessionId": "probe-sess-1",
        "configOptions": [
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": "gemini-4-neon",
                "options": [
                    { "value": "gemini-4-neon", "name": "Gemini 4 Neon" },
                    { "value": "claude-opus-5-5", "name": "Claude Opus 5.5" },
                    { "value": "gemini-pro-orchestrator", "name": "Orchestrator" },
                    { "value": "gemini-pro-orchestrator-neon", "name": "Orchestrator Neon" }
                ]
            },
            {
                "id": "thought_level",
                "name": "Thought Level",
                "category": "thought_level",
                "type": "select",
                "currentValue": "high",
                "options": [
                    { "value": "low", "name": "Low" },
                    { "value": "medium", "name": "Medium" },
                    { "value": "high", "name": "High" },
                    { "value": "xhigh", "name": "Extra High" }
                ]
            }
        ],
        "models": {
            "availableModels": [
                { "modelId": "gemini-4-neon-xhigh" },
                { "modelId": "gemini-4-neon-low" },
                { "modelId": "gemini-4-neon-medium" },
                { "modelId": "gemini-4-neon-high" },
                { "modelId": "claude-opus-5-5-low" },
                { "modelId": "claude-opus-5-5-medium" },
                { "modelId": "claude-opus-5-5-high" },
                { "modelId": "gemini-pro-orchestrator" },
                { "modelId": "gemini-pro-orchestrator-neon" }
            ]
        }
    })
    .to_string();

    let script = r#"
while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -nE 's/.*"id"[[:space:]]*:[[:space:]]*("[^"]*"|[0-9]+).*/\1/p')
    case "$line" in
        *'"method":"initialize"'*|*'"method": "initialize"'*)
            printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$INIT_RESULT"
            ;;
        *'"method":"session/new"'*|*'"method": "session/new"'*)
            printf '%s\n' "$line" > "$NEW_REQ_FILE"
            printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$NEW_RESULT"
            ;;
        *)
            printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
            ;;
    esac
done
"#;

    let cfg: AcpProviderConfig = serde_json::from_value(json!({
        "command": ["/bin/sh", "-c", script],
        "process_mode": "shared",
        "environment": {
            "INIT_RESULT": init_result,
            "NEW_RESULT": new_result,
            "NEW_REQ_FILE": new_req_file.display().to_string(),
        },
        "timeout": {
            "startup": 5000,
            "request": 5000,
        }
    }))?;

    let mut configs = BTreeMap::new();
    configs.insert("probe-agy".to_owned(), cfg);
    let hub = AcpHub::new(temp_dir.clone(), configs, None);

    let models = hub.probe_provider_models("probe-agy").await?;
    assert_eq!(models.len(), 4);

    let discovered = hub
        .discovered_config("probe-agy")
        .expect("discovered config stored by probe");
    assert!(discovered.per_model_reasoning_known);

    let levels_for = |id: &str| -> Vec<&str> {
        let entry = models
            .iter()
            .find(|m| m.id == id)
            .unwrap_or_else(|| panic!("missing probed model `{id}`"));
        assert_eq!(
            entry.input_modalities,
            vec!["text".to_owned(), "image".to_owned(), "audio".to_owned()]
        );
        entry
            .supported_reasoning_levels
            .iter()
            .map(|lvl| lvl.effort.as_str())
            .collect()
    };
    assert_eq!(
        levels_for("gemini-4-neon"),
        vec!["low", "medium", "high", "xhigh"]
    );
    assert_eq!(levels_for("claude-opus-5-5"), vec!["low", "medium", "high"]);
    assert!(levels_for("gemini-pro-orchestrator").is_empty());
    assert!(levels_for("gemini-pro-orchestrator-neon").is_empty());

    // Verify probe sent empty mcpServers.
    let raw_req = std::fs::read_to_string(&new_req_file)?;
    let parsed_req: serde_json::Value = serde_json::from_str(raw_req.trim())?;
    assert_eq!(parsed_req["params"]["mcpServers"], json!([]));

    // Verify probe session was detached from the shared connection even without sessionCapabilities.close.
    let conn = hub.connect("probe-agy", "any").await?;
    assert!(conn.is_alive());
    assert!(
        !conn.is_session_attached("probe-sess-1"),
        "ephemeral probe session must not remain attached on shared connection"
    );

    drop(conn);
    tokio::time::timeout(Duration::from_secs(5), hub.shutdown())
        .await
        .expect("probe hub shutdown");
    let _ = std::fs::remove_dir_all(&temp_dir);
    Ok(())
}

#[tokio::test]
async fn concurrent_overlapping_setups_preserve_in_flight_early_updates() -> Result<()> {
    let (client_write, server_read) = tokio::io::duplex(65_536);
    let (server_write, client_read) = tokio::io::duplex(65_536);
    let (release_b_tx, release_b_rx) = oneshot::channel::<()>();
    let release_b_rx = Arc::new(Mutex::new(Some(release_b_rx)));

    let _agent_task = tokio::spawn(async move {
        let transport = acp::ByteStreams::new(server_write.compat_write(), server_read.compat());
        let _ = acp::Agent
            .v1()
            .name("concurrent-setup-agent")
            .on_receive_request(
                async move |_req: InitializeRequest,
                            responder: acp::v1::Responder<InitializeResponse>,
                            _cx: acp::v1::ConnectionTo<acp::Client>| {
                    responder.respond(
                        InitializeResponse::new(ProtocolVersion::V1)
                            .agent_capabilities(AgentCapabilities::new().load_session(true)),
                    )
                },
                acp::on_receive_request!(),
            )
            .on_receive_request(
                move |req: LoadSessionRequest,
                      responder: acp::v1::Responder<LoadSessionResponse>,
                      cx: acp::v1::ConnectionTo<acp::Client>| {
                    let release_b_rx = Arc::clone(&release_b_rx);
                    async move {
                        match req.session_id.0.as_ref() {
                            "sess-sync" | "sess-a" => responder.respond(LoadSessionResponse::new()),
                            "sess-b" => {
                                // Emit early updates for sess-b, then a sync marker on sess-sync
                                // so the client knows sess-b's early updates are already stashed.
                                let _ = cx.send_notification(SessionNotification::new(
                                    SessionId::new("sess-b"),
                                    SessionUpdate::AvailableCommandsUpdate(
                                        AvailableCommandsUpdate::new(vec![
                                            AvailableCommand::new("compact", "Compact"),
                                            AvailableCommand::new("b-only", "B command"),
                                        ]),
                                    ),
                                ));
                                let _ = cx.send_notification(SessionNotification::new(
                                    SessionId::new("sess-b"),
                                    SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new(
                                        "plan",
                                    )),
                                ));
                                let _ = cx.send_notification(SessionNotification::new(
                                    SessionId::new("sess-sync"),
                                    SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new(
                                        "b-stashed",
                                    )),
                                ));
                                let rx = release_b_rx.lock().await.take().expect("release_b_rx");
                                let _ = cx.spawn(async move {
                                    let _ = rx.await;
                                    let _ = responder.respond(LoadSessionResponse::new());
                                    Ok(())
                                });
                                Ok(())
                            }
                            _ => responder.respond_with_error(acp::Error::method_not_found()),
                        }
                    }
                },
                acp::on_receive_request!(),
            )
            .connect_to(transport)
            .await;
    });

    let conn = AcpConnection::connect(
        "concurrent-mock".to_owned(),
        client_write,
        client_read,
        AcpPermissionMode::AutoAllow,
        None,
        Duration::from_secs(5),
    )
    .await?;

    // Attach sync sentinel first so we can observe when sess-b's early updates have been processed.
    conn.load_session(
        "sess-sync".to_owned(),
        PathBuf::from("/tmp"),
        Vec::new(),
        Duration::from_secs(5),
    )
    .await?;

    // Start Setup B in the background; it stays in flight while Setup A starts and finishes.
    let conn_b = conn.clone();
    let setup_b = tokio::spawn(async move {
        conn_b
            .load_session(
                "sess-b".to_owned(),
                PathBuf::from("/tmp"),
                Vec::new(),
                Duration::from_secs(5),
            )
            .await
    });

    assert!(
        wait_for(Duration::from_secs(2), || {
            conn.attached_session_mode("sess-sync").as_deref() == Some("b-stashed")
        })
        .await,
        "sess-b early updates must be stashed before Setup A completes"
    );

    // Run Setup A to completion while Setup B is still in flight; dropping Setup A's guard
    // must NOT clear Setup B's stashed early updates.
    conn.load_session(
        "sess-a".to_owned(),
        PathBuf::from("/tmp"),
        Vec::new(),
        Duration::from_secs(5),
    )
    .await?;
    assert!(conn.is_session_attached("sess-a"));

    // Release Setup B and verify its early commands and mode were preserved.
    let _ = release_b_tx.send(());
    let resp_b = setup_b.await.expect("setup_b join")?;
    assert_eq!(resp_b.session_id.0.as_ref(), "sess-b");
    assert_eq!(
        conn.attached_session_commands("sess-b"),
        vec!["compact".to_owned(), "b-only".to_owned()]
    );
    assert_eq!(
        conn.attached_session_mode("sess-b").as_deref(),
        Some("plan")
    );
    Ok(())
}

#[tokio::test]
async fn newer_live_updates_after_attach_are_never_clobbered_by_earlier_stashed_updates()
-> Result<()> {
    let (client_write, server_read) = tokio::io::duplex(65_536);
    let (server_write, client_read) = tokio::io::duplex(65_536);

    let _agent_task = tokio::spawn(async move {
        let transport = acp::ByteStreams::new(server_write.compat_write(), server_read.compat());
        let _ = acp::Agent
            .v1()
            .name("ordering-agent")
            .on_receive_request(
                async move |_req: InitializeRequest,
                            responder: acp::v1::Responder<InitializeResponse>,
                            _cx: acp::v1::ConnectionTo<acp::Client>| {
                    responder.respond(
                        InitializeResponse::new(ProtocolVersion::V1)
                            .agent_capabilities(AgentCapabilities::new().load_session(true)),
                    )
                },
                acp::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: LoadSessionRequest,
                            responder: acp::v1::Responder<LoadSessionResponse>,
                            cx: acp::v1::ConnectionTo<acp::Client>| {
                    let sid = req.session_id;
                    // 1. Early updates BEFORE LoadSessionResponse.
                    let _ = cx.send_notification(SessionNotification::new(
                        sid.clone(),
                        SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new("early-mode")),
                    ));
                    let _ = cx.send_notification(SessionNotification::new(
                        sid.clone(),
                        SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(vec![
                            AvailableCommand::new("early-cmd", "Early"),
                        ])),
                    ));
                    // 2. LoadSessionResponse itself.
                    let resp = LoadSessionResponse::new().modes(SessionModeState::new(
                        "setup-mode",
                        vec![SessionMode::new("setup-mode", "Setup")],
                    ));
                    let res = responder.respond(resp);
                    // 3. Newer live updates immediately AFTER LoadSessionResponse.
                    let _ = cx.send_notification(SessionNotification::new(
                        sid.clone(),
                        SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new("live-mode")),
                    ));
                    let _ = cx.send_notification(SessionNotification::new(
                        sid,
                        SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(vec![
                            AvailableCommand::new("live-cmd", "Live"),
                            AvailableCommand::new("compact", "Compact"),
                        ])),
                    ));
                    res
                },
                acp::on_receive_request!(),
            )
            .connect_to(transport)
            .await;
    });

    let conn = AcpConnection::connect(
        "ordering-mock".to_owned(),
        client_write,
        client_read,
        AcpPermissionMode::AutoAllow,
        None,
        Duration::from_secs(5),
    )
    .await?;

    for idx in 0..20 {
        let sid = format!("sess-order-{idx}");
        conn.load_session(
            sid.clone(),
            PathBuf::from("/tmp"),
            Vec::new(),
            Duration::from_secs(5),
        )
        .await?;
        assert!(
            wait_for(Duration::from_secs(2), || {
                conn.attached_session_mode(&sid).as_deref() == Some("live-mode")
                    && conn.attached_session_commands(&sid) == vec!["live-cmd", "compact"]
            })
            .await,
            "session `{sid}` must settle on newer live updates, got mode={:?} commands={:?}",
            conn.attached_session_mode(&sid),
            conn.attached_session_commands(&sid),
        );
    }
    Ok(())
}
