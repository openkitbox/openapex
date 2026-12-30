use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use agent_client_protocol as acp;
use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, CancelNotification, CloseSessionRequest, CloseSessionResponse, ContentBlock,
    ContentChunk, Implementation, InitializeRequest, InitializeResponse, LoadSessionRequest,
    LoadSessionResponse, NewSessionRequest, NewSessionResponse, PermissionOption,
    PermissionOptionKind, PromptRequest, PromptResponse, RequestPermissionOutcome,
    RequestPermissionRequest, RequestPermissionResponse, ResumeSessionRequest,
    ResumeSessionResponse, SelectedPermissionOutcome, SessionCapabilities, SessionConfigOption,
    SessionConfigOptionCategory, SessionConfigSelectOption, SessionId, SessionNotification,
    SessionSystemPromptCapabilities, SessionUpdate, SetSessionConfigOptionRequest,
    SetSessionConfigOptionResponse, StopReason, TextContent, ToolCall, ToolCallId, ToolCallStatus,
    ToolCallUpdate, ToolCallUpdateFields, ToolKind,
};
use anyhow::Result;
use ox_acp_client::{
    AcpConnection, AcpError, DiscoveredConfig, PermissionFuture, PermissionHandler,
    PromptTurnResponse, discover_from_config_options,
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
        .new_session(PathBuf::from("/tmp"), None, Duration::from_secs(5))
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
        .new_session(PathBuf::from("/tmp"), None, Duration::from_secs(5))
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
        Duration::from_secs(5),
    )
    .await?;
    assert!(conn.is_session_attached("sess-load-ok"));

    // -32002 RESOURCE_NOT_FOUND classification.
    let missing_err = conn
        .load_session(
            "sess-missing".to_owned(),
            PathBuf::from("/tmp"),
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
        .new_session(PathBuf::from("/tmp"), None, Duration::from_secs(5))
        .await?;
    let resp_b = conn
        .new_session(PathBuf::from("/tmp"), None, Duration::from_secs(5))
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
