//! The bridge: state + behavior of the `ox acp` translator.
//!
//! One [`Bridge`] per stdio connection maps ACP sessions to ox sessions
//! (identity mapping: the ox id IS the ACP id) and turns each `session/prompt`
//! into a subscribed-then-POSTed turn whose SSE frames stream out as ACP
//! updates until a turn-level terminator arrives.

use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol as acp;
use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, AvailableCommand, AvailableCommandsUpdate, Implementation,
    InitializeRequest, InitializeResponse, LoadSessionRequest, LoadSessionResponse,
    NewSessionRequest, NewSessionResponse, PromptCapabilities, PromptRequest, SessionId,
    SessionNotification, SessionUpdate, SetSessionConfigOptionRequest,
    SetSessionConfigOptionResponse, SetSessionModeRequest, SetSessionModeResponse, StopReason,
};
use ox_schema::permission::Asked;
use ox_schema::support::ModelRef;
use serde::Deserialize;
use serde_json::{Value, json};

use super::backend::CONTROL_REQUEST_TIMEOUT;
use super::client_requests;
use super::client_requests::PermissionCall;
use super::config_options::{Catalog, Change};
use super::internal;
use super::session::{
    CancelTarget, SessionInfo, Sessions, Turn, TurnState, setup_directory, validate_id,
};
use super::stream::{self, Frame};
use super::translate;
use super::wire_error;

/// Total budget for best-effort `/interrupt` calls when the ACP client disconnects.
const SHUTDOWN_INTERRUPT_TIMEOUT: Duration = Duration::from_secs(5);

/// Reconnect backoff schedule after mid-turn SSE stream EOF (up to 3 reconnects).
const SSE_RECONNECT_BACKOFFS: [Duration; 3] = [
    Duration::from_millis(100),
    Duration::from_millis(300),
    Duration::from_secs(1),
];

enum PromptPostError {
    Rejected(acp::Error),
    Uncertain(acp::Error),
}

struct PromptAdmissionGuard<'a> {
    turn: &'a Turn,
    armed: bool,
}

impl<'a> PromptAdmissionGuard<'a> {
    fn arm(turn: &'a Turn) -> Self {
        turn.set_state(TurnState::Admitting);
        Self { turn, armed: true }
    }

    fn resolve(mut self, state: TurnState) {
        self.turn.set_state(state);
        self.armed = false;
    }
}

impl Drop for PromptAdmissionGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.turn.set_state(TurnState::Admitted);
        }
    }
}

struct PermissionFinishGuard {
    requests: client_requests::ClientRequests,
    request_id: String,
}

impl Drop for PermissionFinishGuard {
    fn drop(&mut self) {
        self.requests.finish_permission(&self.request_id);
    }
}

struct FormFinishGuard {
    requests: client_requests::ClientRequests,
    form_id: String,
}

impl Drop for FormFinishGuard {
    fn drop(&mut self) {
        self.requests.finish_form(&self.form_id);
    }
}

#[derive(Deserialize)]
struct Data<T> {
    data: T,
}

/// How a turn ended: a stop reason for the editor, or ox's error verbatim.
enum TurnEnd {
    Settle(StopReason),
    Failed(String),
}

/// Synchronously admitted prompt turn whose `finished` guard is armed before
/// spawning the async driver so pipelined cancel/close frames see an active turn.
pub(crate) struct ActivePrompt {
    directory: String,
    turn: Arc<Turn>,
    _finished: tokio_util::sync::DropGuard,
}

/// Shared bridge state: cheap to clone into every ACP handler.
#[derive(Clone)]
pub struct Bridge {
    pub(super) http: reqwest::Client,
    pub(super) base: Arc<str>,
    pub(super) sessions: Sessions,
    pub(super) client_requests: super::client_requests::ClientRequests,
}

impl Bridge {
    #[must_use]
    pub fn new(http: reqwest::Client, base: String) -> Self {
        Self {
            http,
            base: base.into(),
            sessions: Sessions::default(),
            client_requests: super::client_requests::ClientRequests::default(),
        }
    }

    /// `initialize` — echo the negotiated protocol version and advertise the
    /// v1 surface (load, image + embedded context prompts, session lifecycle;
    /// no MCP).
    #[must_use]
    pub fn initialize(&self, request: InitializeRequest) -> InitializeResponse {
        self.client_requests
            .set_capabilities(request.client_capabilities);
        // Only ACP v1 is implemented; answering V1 (never echoing a draft v2)
        // tells a newer client to fall back.
        InitializeResponse::new(ProtocolVersion::V1)
            .agent_info(Implementation::new("ox", env!("CARGO_PKG_VERSION")))
            .agent_capabilities(
                AgentCapabilities::new()
                    .load_session(true)
                    .session_capabilities(super::lifecycle::capabilities())
                    .prompt_capabilities(
                        PromptCapabilities::new().image(true).embedded_context(true),
                    ),
            )
    }

    /// `session/new` — create the ox session scoped to the editor's `cwd`.
    pub async fn new_session(
        &self,
        request: NewSessionRequest,
    ) -> Result<NewSessionResponse, acp::Error> {
        let directory = setup_directory(
            &request.cwd,
            &request.additional_directories,
            &request.mcp_servers,
            request.system_prompt.as_ref(),
        )?;
        let request = self
            .http
            .post(format!("{}/api/session", self.base))
            .json(&json!({}));
        let info: SessionInfo = Self::send_data(request, &directory).await?;
        validate_id(&info.id)?;
        let directory = info.directory_header()?;
        let (catalog, model) = self.configuration(&info, &directory).await?;
        let context_window = catalog.context_window(model.as_ref());
        let response = NewSessionResponse::new(info.id.clone())
            .modes(catalog.modes(info.agent.as_deref()))
            .config_options(catalog.options(model.as_ref(), info.agent.as_deref()));
        self.sessions
            .bind(info.id, directory, Some(0), context_window)?;
        Ok(response)
    }

    /// `session/load` — the editor reopened a thread: verify the session,
    /// replay its transcript as ACP updates, then answer with the mode state.
    /// The replay reads through `message.list`, which applies the mctx
    /// dropped-content overlay, so the editor sees the same transcript the
    /// model saw.
    pub async fn load_session(
        &self,
        request: LoadSessionRequest,
        connection: &acp::v1::ConnectionTo<acp::Client>,
    ) -> Result<LoadSessionResponse, acp::Error> {
        let directory = setup_directory(
            &request.cwd,
            &request.additional_directories,
            &request.mcp_servers,
            request.system_prompt.as_ref(),
        )?;
        let restored = self
            .restore_session(&request.session_id, &directory, Some(connection))
            .await?;
        Ok(LoadSessionResponse::new()
            .modes(restored.modes)
            .config_options(restored.options))
    }

    pub(super) async fn replay(
        &self,
        session: &SessionId,
        directory: &str,
        connection: &acp::v1::ConnectionTo<acp::Client>,
    ) -> Result<(), acp::Error> {
        // Walk every page (the cursor embeds the order, so later pages send
        // only `limit` + `cursor` — src/api/session.rs rejects the pair).
        let mut cursor: Option<String> = None;
        let mut first_page = true;
        let mut pages = 0usize;
        loop {
            pages += 1;
            if pages > 500 {
                return Err(internal("message history exceeds 500 pages"));
            }
            let mut url = format!("{}/api/session/{}/message?limit=100", self.base, session.0);
            if let Some(cursor) = &cursor {
                url.push_str("&cursor=");
                url.extend(url::form_urlencoded::byte_serialize(cursor.as_bytes()));
            } else if first_page {
                url.push_str("&order=asc");
            }
            let page: Value = Self::send(self.http.get(url), directory)
                .await?
                .json()
                .await
                .map_err(internal)?;
            first_page = false;
            let messages = page
                .get("data")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice);
            for message in messages {
                for update in translate::replay_message(message) {
                    let notification = SessionNotification::new(session.clone(), update);
                    connection
                        .send_notification(notification)
                        .map_err(internal)?;
                }
            }
            cursor = page
                .pointer("/cursor/next")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if cursor.is_none() || messages.is_empty() {
                break;
            }
        }

        Ok(())
    }

    pub(super) async fn send(
        request: reqwest::RequestBuilder,
        directory: &str,
    ) -> Result<reqwest::Response, acp::Error> {
        Self::checked(
            request
                .header("x-opencode-directory", directory)
                .timeout(CONTROL_REQUEST_TIMEOUT)
                .send()
                .await
                .map_err(internal)?,
        )
        .await
    }

    pub(super) async fn send_unbounded(
        request: reqwest::RequestBuilder,
        directory: &str,
    ) -> Result<reqwest::Response, acp::Error> {
        Self::checked(
            request
                .header("x-opencode-directory", directory)
                .send()
                .await
                .map_err(internal)?,
        )
        .await
    }

    pub(super) async fn checked(
        response: reqwest::Response,
    ) -> Result<reqwest::Response, acp::Error> {
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.map_err(internal)?;
            return Err(wire_error(status.as_u16(), &body));
        }
        Ok(response)
    }

    pub(super) async fn send_data<T: serde::de::DeserializeOwned>(
        request: reqwest::RequestBuilder,
        directory: &str,
    ) -> Result<T, acp::Error> {
        let envelope: Data<T> = Self::send(request, directory)
            .await?
            .json()
            .await
            .map_err(internal)?;
        Ok(envelope.data)
    }

    pub(super) async fn session_info(
        &self,
        id: &str,
        directory: &str,
    ) -> Result<SessionInfo, acp::Error> {
        validate_id(id)?;
        let info: SessionInfo = Self::send_data(
            self.http.get(format!("{}/api/session/{id}", self.base)),
            directory,
        )
        .await?;
        if info.id != id {
            return Err(internal("ox returned a different session"));
        }
        Ok(info)
    }

    async fn catalog(&self, directory: &str) -> Result<Catalog, acp::Error> {
        let (agents, models) = tokio::try_join!(
            Self::send_data(self.http.get(format!("{}/api/agent", self.base)), directory),
            Self::send_data(self.http.get(format!("{}/api/model", self.base)), directory),
        )?;
        Ok(Catalog { agents, models })
    }

    async fn effective_model(
        &self,
        info: &SessionInfo,
        directory: &str,
    ) -> Result<Option<ModelRef>, acp::Error> {
        if let Some(model) = &info.model {
            return Ok(Some(model.clone()));
        }
        Self::send_data(
            self.http.get(format!("{}/api/model/default", self.base)),
            directory,
        )
        .await
    }

    pub(super) async fn configuration(
        &self,
        info: &SessionInfo,
        directory: &str,
    ) -> Result<(Catalog, Option<ModelRef>), acp::Error> {
        // Listing can refresh the catalog; model/default reads its snapshot.
        let catalog = self.catalog(directory).await?;
        let model = self.effective_model(info, directory).await?;
        Ok((catalog, model))
    }

    /// Fetch ox's command catalogue for `session` (`GET /api/command`).
    /// Returns `Ok(None)` if the session was concurrently detached.
    pub(crate) async fn fetch_available_commands(
        &self,
        session: &SessionId,
    ) -> Result<Option<Vec<AvailableCommand>>, acp::Error> {
        let mut commands = Vec::new();
        let Ok(directory) = self.sessions.directory(&session.0) else {
            return Ok(None);
        };
        let request = self.http.get(format!("{}/api/command", self.base));
        let data = Self::send_data::<Vec<Value>>(request, &directory).await?;
        for command in &data {
            if let (Some(name), Some(description)) = (
                command.get("name").and_then(Value::as_str),
                command.get("description").and_then(Value::as_str),
            ) {
                commands.push(AvailableCommand::new(name, description));
            }
        }
        Ok(Some(commands))
    }

    pub(crate) fn notify_available_commands(
        session: &SessionId,
        commands: Vec<AvailableCommand>,
        connection: &acp::v1::ConnectionTo<acp::Client>,
    ) -> Result<(), acp::Error> {
        let update = SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(commands));
        let notification = SessionNotification::new(session.clone(), update);
        connection
            .send_notification(notification)
            .map_err(internal)?;
        Ok(())
    }

    /// `available_commands_update`: push ox's command catalogue (currently
    /// empty — emitted anyway so slash-command support lights up when ox
    /// grows one).
    pub(crate) async fn send_available_commands(
        &self,
        session: &SessionId,
        connection: &acp::v1::ConnectionTo<acp::Client>,
    ) -> Result<(), acp::Error> {
        if let Some(commands) = self.fetch_available_commands(session).await? {
            Self::notify_available_commands(session, commands, connection)?;
        }
        Ok(())
    }

    /// `session/set_mode` — switch the same ox agent as the mode config option.
    pub async fn set_session_mode(
        &self,
        request: SetSessionModeRequest,
    ) -> Result<SetSessionModeResponse, acp::Error> {
        let session = &request.session_id.0;
        let directory = self.sessions.directory(session)?;
        let agents = Self::send_data(
            self.http.get(format!("{}/api/agent", self.base)),
            &directory,
        )
        .await?;
        let catalog = Catalog {
            agents,
            models: Vec::new(),
        };
        let agent = catalog.agent(&request.mode_id.0)?;
        self.apply_change(session, &directory, Change::Agent(agent))
            .await?;
        Ok(SetSessionModeResponse::new())
    }

    pub async fn set_config_option(
        &self,
        request: SetSessionConfigOptionRequest,
    ) -> Result<SetSessionConfigOptionResponse, acp::Error> {
        let value = request
            .value
            .as_value_id()
            .ok_or_else(|| acp::Error::invalid_params().data("expected a select value"))?;
        let session = &request.session_id.0;
        let directory = self.sessions.directory(session)?;
        let info = self.session_info(session, &directory).await?;
        let directory = info.directory_header()?;
        let (catalog, model) = self.configuration(&info, &directory).await?;
        let change = catalog.resolve(model.as_ref(), &request.config_id.0, &value.0)?;
        self.apply_change(session, &directory, change).await?;
        let info = self.session_info(session, &directory).await?;
        let model = self.effective_model(&info, &directory).await?;
        self.sessions
            .set_context_window(session, catalog.context_window(model.as_ref()));
        Ok(SetSessionConfigOptionResponse::new(
            catalog.options(model.as_ref(), info.agent.as_deref()),
        ))
    }

    async fn apply_change(
        &self,
        session: &str,
        directory: &str,
        change: Change<'_>,
    ) -> Result<(), acp::Error> {
        let (endpoint, payload) = match change {
            Change::Agent(agent) => ("agent", json!({"agent": agent})),
            Change::Model(model) => ("model", json!({"model": model})),
        };
        let request = self
            .http
            .post(format!("{}/api/session/{session}/{endpoint}", self.base))
            .json(&payload);
        Self::send(request, directory).await?;
        Ok(())
    }

    /// Synchronously coordinate `session/cancel` on the dispatch loop.
    ///
    /// Active turns are signalled in place with zero async I/O; idle sessions
    /// return their directory header so the caller can post `/interrupt` off
    /// the dispatch loop.
    pub(crate) fn begin_cancel(&self, session_id: &SessionId) -> Option<String> {
        let session = &session_id.0;
        match self.sessions.cancel(session) {
            Ok(CancelTarget::ActiveTurn) => {
                tracing::debug!(session = %session, "ACP cancel delegated to active turn");
                None
            }
            Ok(CancelTarget::Idle(directory)) => Some(directory),
            Err(_) => None,
        }
    }

    pub(crate) async fn post_interrupt_logged(&self, session: &str, directory: &str) {
        if let Err(error) = self.post_interrupt(session, directory).await {
            tracing::warn!(
                session = %session,
                error = %error,
                "ACP cancel interrupt failed"
            );
        }
    }

    /// `session/cancel` — signal the in-flight turn (which owns the single
    /// `/interrupt` POST once admitted), or send one out-of-band interrupt when
    /// no ACP turn is active.
    pub async fn cancel(&self, session_id: &SessionId) {
        if let Some(directory) = self.begin_cancel(session_id) {
            self.post_interrupt_logged(&session_id.0, &directory).await;
        }
    }

    /// Best-effort cleanup when the ACP client disconnects: signal every active
    /// turn and interrupt any remote session whose turn may still be running.
    pub async fn shutdown(&self) {
        let targets: Vec<(String, String)> = self
            .sessions
            .active_turns_for_shutdown()
            .into_iter()
            .filter(|(_, _, turn)| {
                matches!(
                    turn.state(),
                    TurnState::Admitting | TurnState::Admitted | TurnState::InterruptFailed(_)
                )
            })
            .map(|(session, directory, _)| (session, directory))
            .collect();
        if targets.is_empty() {
            return;
        }
        let interrupts = targets.into_iter().map(|(session, directory)| async move {
            if let Err(error) = self.post_interrupt(&session, &directory).await {
                tracing::warn!(
                    session = %session,
                    error = %error,
                    "ACP disconnect interrupt failed"
                );
            }
        });
        if tokio::time::timeout(
            SHUTDOWN_INTERRUPT_TIMEOUT,
            futures_util::future::join_all(interrupts),
        )
        .await
        .is_err()
        {
            tracing::warn!("ACP disconnect interrupt cleanup timed out");
        }
    }

    /// Synchronously reserve the turn on the ACP dispatch loop before spawning
    /// its async driver so pipelined `session/cancel` / `session/close` frames
    /// always coordinate with this turn.
    pub(crate) fn begin_prompt(&self, request: &PromptRequest) -> Result<ActivePrompt, acp::Error> {
        let (directory, turn) = self.sessions.begin_turn(&request.session_id.0)?;
        let finished = turn.finished.clone().drop_guard();
        Ok(ActivePrompt {
            directory,
            turn,
            _finished: finished,
        })
    }

    /// Run one prompt turn: subscribe → POST → translate → settle.
    ///
    /// `Err` carries ox's HTTP error verbatim for the JSON-RPC error reply.
    pub(crate) async fn run_prompt(
        &self,
        request: &PromptRequest,
        active: ActivePrompt,
        connection: &acp::v1::ConnectionTo<acp::Client>,
    ) -> Result<StopReason, acp::Error> {
        let ActivePrompt {
            directory,
            turn,
            _finished,
        } = active;
        let session = &request.session_id.0;
        let turn_token = self.client_requests.request_token();
        let _turn_cleanup = turn_token.clone().drop_guard();
        let result = self
            .drive_turn(session, &directory, request, connection, &turn, &turn_token)
            .await;
        turn_token.cancel();
        result
    }

    /// The turn loop: subscribe first (the no-dup replay/live contract makes
    /// the ordering lossless), then POST, then translate frames until a
    /// turn-level terminator. A dropped stream reconnects once with the last
    /// durable seq (the server's documented repair path); ephemeral deltas
    /// may gap across a reconnect, matching upstream's volatile contract.
    async fn drive_turn(
        &self,
        session: &str,
        directory: &str,
        request: &PromptRequest,
        connection: &acp::v1::ConnectionTo<acp::Client>,
        turn: &Turn,
        turn_token: &tokio_util::sync::CancellationToken,
    ) -> Result<StopReason, acp::Error> {
        if turn.is_cancelled() {
            return Ok(StopReason::Cancelled);
        }
        let mut stream = tokio::select! {
            biased;
            () = turn.wait_cancel() => return Ok(StopReason::Cancelled),
            result = stream::open(&self.http, &self.base, Some(session), None) => result?,
        };
        if turn.is_cancelled() {
            return Ok(StopReason::Cancelled);
        }
        let body = prompt_body(request)?;
        let admission = PromptAdmissionGuard::arm(turn);
        let post_result = tokio::select! {
            biased;
            () = turn.detached.cancelled() => {
                admission.resolve(TurnState::Admitted);
                return match self.post_interrupt(session, directory).await {
                    Ok(()) => {
                        turn.set_state(TurnState::Interrupted);
                        Ok(StopReason::Cancelled)
                    }
                    Err(error) => {
                        turn.set_state(TurnState::InterruptFailed(error.to_string()));
                        Err(error)
                    }
                };
            }
            result = self.post_prompt(session, directory, &body) => result,
        };
        match post_result {
            Ok(()) => admission.resolve(TurnState::Admitted),
            Err(PromptPostError::Rejected(error)) => {
                admission.resolve(TurnState::PreAdmission);
                return Err(error);
            }
            Err(PromptPostError::Uncertain(error)) => {
                admission.resolve(TurnState::Admitted);
                if turn.cancelled.is_cancelled() {
                    match self.post_interrupt(session, directory).await {
                        Ok(()) => turn.set_state(TurnState::Interrupted),
                        Err(interrupt_error) => {
                            turn.set_state(TurnState::InterruptFailed(interrupt_error.to_string()));
                        }
                    }
                }
                return Err(error);
            }
        }

        let mut tool_names = translate::ToolNames::new();
        let mut compaction_ids = translate::CompactionIds::new();
        let mut usage = translate::UsageTracker::new(self.sessions.context_window(session));
        let mut last_seq = self.sessions.last_seq(session);
        let mut reconnects = 0usize;
        let mut interrupt_requested = false;

        loop {
            tokio::select! {
            biased;
            () = turn.wait_cancel(), if !interrupt_requested => {
                interrupt_requested = true;
                match self.post_interrupt(session, directory).await {
                    Ok(()) => turn.set_state(TurnState::Interrupted),
                    Err(error) => {
                        turn.set_state(TurnState::InterruptFailed(error.to_string()));
                        return Err(error);
                    }
                }
            }
            frame = stream.next() => match frame {
                    Err(error) => {
                        return Err(internal(format!("event stream frame failed: {error}")));
                    }
                    Ok(None) => {
                        let Some(&backoff) = SSE_RECONNECT_BACKOFFS.get(reconnects) else {
                            tracing::warn!(
                                session,
                                reconnects,
                                "event stream ended repeatedly mid-turn"
                            );
                            return Err(internal("event stream ended before a terminal turn event"));
                        };
                        reconnects += 1;
                        tracing::info!(
                            session,
                            reconnects,
                            backoff_ms = backoff.as_millis(),
                            after = ?last_seq,
                            "event stream ended; reconnecting"
                        );
                        let sleep = tokio::time::sleep(backoff);
                        tokio::pin!(sleep);
                        tokio::select! {
                            biased;
                            () = turn.detached.cancelled() => {
                                return Err(internal("event stream reconnect interrupted by session close"));
                            }
                            () = turn.cancelled.cancelled(), if !interrupt_requested => {
                                interrupt_requested = true;
                                match self.post_interrupt(session, directory).await {
                                    Ok(()) => turn.set_state(TurnState::Interrupted),
                                    Err(error) => {
                                        turn.set_state(TurnState::InterruptFailed(error.to_string()));
                                        return Err(error);
                                    }
                                }
                            }
                            () = &mut sleep => {}
                        }
                        // Reconnect through the documented replay path when a
                        // durable cursor is known; otherwise fall back to the
                        // live-only global stream.
                        let reopen = stream::open(&self.http, &self.base, Some(session), last_seq);
                        tokio::pin!(reopen);
                        stream = loop {
                            tokio::select! {
                                biased;
                                () = turn.detached.cancelled() => {
                                    return Err(internal("event stream reconnect interrupted by session close"));
                                }
                                () = turn.cancelled.cancelled(), if !interrupt_requested => {
                                    interrupt_requested = true;
                                    match self.post_interrupt(session, directory).await {
                                        Ok(()) => turn.set_state(TurnState::Interrupted),
                                        Err(error) => {
                                            turn.set_state(TurnState::InterruptFailed(error.to_string()));
                                            return Err(error);
                                        }
                                    }
                                }
                                result = &mut reopen => break result?,
                            }
                        };
                    }
                    Ok(Some(frame)) => {
                        // A reply settled elsewhere (including a 300s server
                        // timeout) withdraws the matching ACP dialog. Handle
                        // it before `accept_frame`: child replies carry only
                        // their own session ID, not the parent's.
                        if frame.kind == "permission.replied" {
                            if let Some(request_id) = frame
                                .data
                                .get("requestID")
                                .and_then(Value::as_str)
                            {
                                self.client_requests.cancel_permission(request_id);
                            }
                            continue;
                        }
                        if matches!(frame.kind.as_str(), "form.replied" | "form.cancelled") {
                            if let Some(form_id) = frame
                                .data
                                .get("id")
                                .and_then(Value::as_str)
                                .or_else(|| frame.data.pointer("/form/id").and_then(Value::as_str))
                            {
                                self.client_requests.cancel_form(form_id);
                            }
                            continue;
                        }
                        let prev_seq = last_seq;
                        if !accept_frame(&mut last_seq, &frame, session) {
                            continue;
                        }
                        if last_seq != prev_seq
                            && let Some(seq) = last_seq
                        {
                            self.sessions.set_last_seq(session, seq);
                        }
                        if frame.kind == "permission.asked" {
                            match serde_json::from_value::<Asked>(frame.data.clone()) {
                                Ok(asked) => {
                                    let Some(settled) =
                                        self.client_requests.begin_permission(&asked.id)
                                    else {
                                        continue;
                                    };
                                    let requests = self.client_requests.clone();
                                    let http = self.http.clone();
                                    let base = self.base.clone();
                                    let connection_for_task = connection.clone();
                                    let directory_for_task = directory.to_owned();
                                    let cancellation = turn_token.clone();
                                    let requested = asked.clone();
                                    let client_session = session.to_owned();
                                    // Use a runtime task, not `ConnectionTo::spawn`:
                                    // an editor disconnect must not abort the
                                    // fail-closed rejection POST.
                                    tokio::spawn(async move {
                                        let _finish = PermissionFinishGuard {
                                            requests: requests.clone(),
                                            request_id: requested.id.clone(),
                                        };
                                        let result = requests
                                            .request_permission(
                                                &http,
                                                &base,
                                                PermissionCall {
                                                    asked: &requested,
                                                    client_session: &client_session,
                                                    connection: &connection_for_task,
                                                    cancellation: &cancellation,
                                                    directory: &directory_for_task,
                                                    settled: &settled,
                                                },
                                            )
                                            .await;
                                        if let Err(error) = result {
                                            tracing::debug!(error = %error, "ACP permission request failed closed");
                                        }
                                    });
                                }
                                Err(error) => {
                                    tracing::warn!(error = %error, "invalid permission.asked event");
                                }
                            }
                        }
                        if frame.kind == "form.created" {
                            let form = frame.data.get("form").cloned().unwrap_or(Value::Null);
                            if !self.client_requests.supports_form_elicitation() {
                                if let Err(error) = client_requests::ClientRequests::settle_form_for_task(
                                    &self.http,
                                    &self.base,
                                    &form,
                                    directory,
                                ).await {
                                    tracing::warn!(error = %error, "unsupported elicitation form cleanup failed");
                                }
                                continue;
                            }
                            let Some(form_id) = form
                                .get("id")
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                            else {
                                tracing::warn!("invalid form.created event: missing form id");
                                continue;
                            };
                            if !self.client_requests.begin_form(&form_id) {
                                continue;
                            }
                            let requests = self.client_requests.clone();
                            let http = self.http.clone();
                            let base = self.base.clone();
                            let connection_for_task = connection.clone();
                            let directory_for_task = directory.to_owned();
                            let cancellation = turn_token.clone();
                            // Use a runtime task, not `ConnectionTo::spawn`:
                            // an editor disconnect must not abort the
                            // fail-closed form cancellation DELETE.
                            tokio::spawn(async move {
                                let _finish = FormFinishGuard {
                                    requests: requests.clone(),
                                    form_id,
                                };
                                let result = requests
                                    .request_elicitation(
                                        &http,
                                        &base,
                                        &form,
                                        &connection_for_task,
                                        &cancellation,
                                        &directory_for_task,
                                    )
                                    .await;
                                if let Err(error) = result {
                                    cleanup_failed_form(
                                        &http,
                                        &base,
                                        &form,
                                        &directory_for_task,
                                        &error,
                                        "ACP elicitation request failed closed",
                                    )
                                    .await;
                                }
                            });
                        }
                        match self.consume(
                            &frame,
                            &mut tool_names,
                            &mut compaction_ids,
                            &mut usage,
                            request,
                            connection,
                        )? {
                            Some(TurnEnd::Settle(stop)) => {
                                turn.set_state(TurnState::Settled);
                                return Ok(stop);
                            }
                            Some(TurnEnd::Failed(message)) => {
                                turn.set_state(TurnState::Settled);
                                return Err(acp::Error::internal_error().data(message));
                            }
                            None => {}
                        }
                    }
                }
            }
        }
    }

    /// Translate one frame; returns `Some(end)` on a turn terminator.
    fn consume(
        &self,
        frame: &Frame,
        tool_names: &mut translate::ToolNames,
        compaction_ids: &mut translate::CompactionIds,
        usage: &mut translate::UsageTracker,
        request: &PromptRequest,
        connection: &acp::v1::ConnectionTo<acp::Client>,
    ) -> Result<Option<TurnEnd>, acp::Error> {
        if frame.kind == "session.tool.input.started" {
            translate::learn_tool_name(tool_names, &frame.data);
        }
        for update in translate::translate_with_state(
            &frame.kind,
            &frame.data,
            tool_names,
            compaction_ids,
            usage,
        ) {
            if !self.client_requests.allows_update(&update) {
                continue;
            }
            let notification = SessionNotification::new(request.session_id.clone(), update);
            connection
                .send_notification(notification)
                .map_err(internal)?;
        }
        Ok(match frame.kind.as_str() {
            "session.execution.succeeded" => Some(TurnEnd::Settle(StopReason::EndTurn)),
            // ox's turn-level failure carries the provider/tool error; it goes
            // back to the editor verbatim as a JSON-RPC error.
            "session.execution.failed" => Some(TurnEnd::Failed(
                frame
                    .data
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("ox turn failed")
                    .to_owned(),
            )),
            "session.execution.interrupted" => Some(TurnEnd::Settle(StopReason::Cancelled)),
            _ => None,
        })
    }

    async fn post_prompt(
        &self,
        session: &str,
        directory: &str,
        body: &Value,
    ) -> Result<(), PromptPostError> {
        let response = self
            .http
            .post(format!("{}/api/session/{}/prompt", self.base, session))
            .header("x-opencode-directory", directory)
            .timeout(CONTROL_REQUEST_TIMEOUT)
            .json(body)
            .send()
            .await
            .map_err(|error| PromptPostError::Uncertain(internal(error)))?;
        let status = response.status();
        if !status.is_success() {
            let text = response
                .text()
                .await
                .map_err(|error| PromptPostError::Uncertain(internal(error)))?;
            let error = wire_error(status.as_u16(), &text);
            return Err(if status.is_client_error() {
                PromptPostError::Rejected(error)
            } else {
                PromptPostError::Uncertain(error)
            });
        }
        Ok(())
    }

    async fn post_interrupt(&self, session: &str, directory: &str) -> Result<(), acp::Error> {
        let url = format!("{}/api/session/{}/interrupt", self.base, session);
        Self::send(self.http.post(url), directory).await?;
        Ok(())
    }
}

async fn cleanup_failed_form(
    http: &reqwest::Client,
    base: &str,
    form: &Value,
    directory: &str,
    error: &acp::Error,
    message: &'static str,
) {
    if let Err(settle_error) =
        client_requests::ClientRequests::settle_form_for_task(http, base, form, directory).await
    {
        tracing::warn!(error = %settle_error, %message, "elicitation form cleanup failed");
    }
    tracing::debug!(error = %error, %message);
}

/// Translate an ACP prompt into ox's `PromptBody` JSON (`src/api/session.rs`):
/// text blocks concatenate into `text`; images become upstream `PromptInput`
/// file inputs `{ "uri": "data:<mime>;base64,<data>" }` (the server
/// materializes them). Resource links are rejected because ox cannot safely
/// materialize arbitrary ACP URIs without downloading or changing content.
fn prompt_body(request: &PromptRequest) -> Result<Value, acp::Error> {
    let mut text = String::new();
    let mut files = Vec::new();
    for block in &request.prompt {
        match super::content::prompt_block(block)? {
            super::content::PromptBlock::Text(value) => text.push_str(value),
            super::content::PromptBlock::Image { data, mime_type } => {
                files.push(json!({
                    "uri": format!("data:{mime_type};base64,{data}"),
                }));
            }
            super::content::PromptBlock::ResourceLink => {
                return Err(internal("resource link prompts are not supported by ox"));
            }
            super::content::PromptBlock::EmbeddedText(value) => {
                text.push_str(value);
                text.push('\n');
            }
        }
    }
    let mut body = json!({ "text": text });
    if !files.is_empty() {
        body["files"] = json!(files);
    }
    Ok(body)
}

fn accept_frame(last_seq: &mut Option<i64>, frame: &Frame, session: &str) -> bool {
    // The live-only subscription is global: other sessions' traffic passes
    // through and is dropped before it can advance the reconnect cursor.
    let frame_session = frame
        .data
        .get("sessionID")
        .and_then(Value::as_str)
        .or_else(|| {
            frame
                .data
                .pointer("/form/sessionID")
                .and_then(Value::as_str)
        });
    // V2 child asks carry the child session ID and the calling family's ID in
    // `metadata.parentID`; dropping them would hang the parent's approval.
    let child_of = frame.kind == "permission.asked"
        && frame
            .data
            .pointer("/metadata/parentID")
            .and_then(Value::as_str)
            == Some(session);
    if frame_session != Some(session) && !child_of {
        return false;
    }
    match (frame.seq, frame.aggregate_id.as_deref()) {
        (Some(seq), Some(aggregate_id)) if aggregate_id == session => {
            *last_seq = Some(last_seq.map_or(seq, |prev| prev.max(seq)));
        }
        (Some(_), _) | (None, Some(_)) => return false,
        (None, None) => {}
    }
    true
}
