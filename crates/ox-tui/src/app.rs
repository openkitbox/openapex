//! Runtime wiring for `ox-tui`: non-blocking input, real frame commit through
//! shadow VT, fail-closed terminal reset, SIGWINCH resize and signal-driven
//! status/resume emission. Decisions stay in the pure modules; this file only
//! sequences them.

use std::io::{self, Read, Write};

use anyhow::{Context, Result};
use serde_json::Value;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;

use crate::contracts::{ApprovalFacts, PaintEvent, Question, Viewport};
use crate::frame::layout::{FrameLayout, ResizeDriver, ResizePhase};
use crate::input::gestures::Gesture;
use crate::input::{Action, Decoder, GestureState};
use crate::model::{EntryKind, TranscriptStore};
use crate::paint::MarkdownProcessor;
use crate::paint::markdown::sanitize_visible;
use crate::term::{AltScreen, ProgramStatus, ResumeReport};
use crate::transport::{Frame, RpcClient};
use crate::vt::{Grid, OwedBytes, diff_grids};

/// Runtime options parsed from the CLI.
#[derive(Debug, Clone)]
pub struct Options {
    /// Resume this session id (None = create a new one in the cwd).
    pub session: Option<String>,
    /// Working directory sent to the server (defaults to cwd).
    pub directory: Option<String>,
}

/// The running application state. Only this struct owns mutable session
/// state; other modules receive borrows and return decisions or bytes.
pub struct App {
    store: TranscriptStore,
    last_seq: Option<i64>,
    pending_question: Option<Question>,
    approval: Option<ApprovalFacts>,
    viewport: Viewport,
    markdown: MarkdownProcessor,
    decoder: Decoder,
    gestures: GestureState,
    alt: AltScreen,
    composer: String,
    status: &'static str,
    pending_tool: Option<crate::model::EntryId>,
    pending_prompt: Option<String>,
    pending_interrupt: bool,
    pending_approval_decision: Option<(String, &'static str)>,
    session_id: Option<String>,
    now_ms: u64,
    catalog: Option<Value>,
}

impl App {
    #[must_use]
    pub fn new(viewport: Viewport) -> Self {
        Self {
            store: TranscriptStore::new(),
            last_seq: None,
            pending_question: None,
            approval: None,
            viewport,
            markdown: MarkdownProcessor::new(),
            decoder: Decoder::new(),
            gestures: GestureState::new(),
            alt: AltScreen::new(),
            composer: String::new(),
            status: "idle",
            pending_tool: None,
            pending_prompt: None,
            pending_interrupt: false,
            pending_approval_decision: None,
            session_id: None,
            now_ms: 0,
            catalog: None,
        }
    }

    /// Apply one server event frame to the model / interactions. Pure with
    /// respect to I/O: no network, no tty.
    pub fn on_event(&mut self, frame: &Frame) {
        if frame.kind == "server.connected" {
            return;
        }
        // Durable cursor only moves forward (exclusive `after` on replay).
        // Advance before the match so early-return branches still track it.
        if let Some(seq) = frame.seq
            && self.last_seq.is_none_or(|last| seq > last)
        {
            self.last_seq = Some(seq);
        }
        if frame.kind.starts_with("session.") && frame.kind.ends_with(".delta") {
            if frame.kind == "session.reasoning.delta" {
                return; // reasoning is not shown inline in the first version
            }
            if let Some(text) = frame.data.get("text").and_then(Value::as_str) {
                // Stream into the tail immediately (zero-alloc append); the
                // markdown processor still detects table/code completions.
                self.store.stream_append(text);
                for event in self.markdown.push(text) {
                    if !matches!(event, PaintEvent::Text(_)) {
                        self.store.apply(event);
                    }
                }
            }
            self.status = "working";
            return;
        }
        match frame.kind.as_str() {
            "session.tool.called" | "session.tool.input.delta" | "session.tool.progress" => {
                let name = frame
                    .data
                    .get("tool")
                    .and_then(Value::as_str)
                    .unwrap_or("tool");
                let summary = frame
                    .data
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("running");
                let id = self.store.push_entry(
                    EntryKind::RawBytes,
                    &format!("• {name} {summary}"),
                    false,
                );
                self.pending_tool = Some(id);
                self.status = "working";
            }
            "session.tool.success" | "session.tool.failed" => {
                if let Some(id) = self.pending_tool.take() {
                    self.store.finalize(id);
                }
            }
            "session.execution.succeeded" => {
                for event in self.markdown.flush() {
                    self.store.apply(event);
                }
                self.status = "done";
            }
            "session.execution.failed" | "session.execution.interrupted" => {
                for event in self.markdown.flush() {
                    self.store.apply(event);
                }
                self.status = "error";
            }
            "permission.asked" => {
                // `permission.asked.id` is the wire id used by the reply call.
                if let Some(request_id) = frame.data.get("id").and_then(Value::as_str) {
                    let description = frame
                        .data
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("approve tool use?");
                    self.store
                        .push_entry(EntryKind::SemanticNotice, description, false);
                    self.approval = Some(ApprovalFacts {
                        request_id: request_id.to_owned(),
                        settled_generation: 0,
                        file: None,
                        diff_visible: false,
                        controls_visible: false,
                    });
                    self.status = "blocked";
                }
            }
            "permission.replied" => {
                self.approval = None;
                self.status = "working";
            }
            "form.created" => {
                if let Some(id) = frame.data.get("id").and_then(Value::as_str) {
                    self.pending_question = Some(Question {
                        id: id.to_owned(),
                        prompt: frame
                            .data
                            .get("prompt")
                            .and_then(Value::as_str)
                            .unwrap_or("answer?")
                            .to_owned(),
                        options: Vec::new(),
                        freeform: true,
                    });
                    self.status = "blocked";
                }
            }
            "form.replied" | "form.cancelled" => {
                self.pending_question = None;
                self.status = "working";
            }
            "session.renamed" => {
                if let Some(title) = frame.data.get("title").and_then(Value::as_str) {
                    self.store.push_entry(
                        EntryKind::SemanticNotice,
                        &format!("session: {title}"),
                        true,
                    );
                }
            }
            "session.compaction.started" | "session.compaction.completed" => {
                self.store
                    .push_entry(EntryKind::SemanticNotice, "context compacted", true);
            }
            other
                if other.starts_with("shell.")
                    || other.contains("job")
                    || other.starts_with("mcp.") =>
            {
                self.store
                    .push_entry(EntryKind::SemanticNotice, other, true);
            }
            _ => {}
        }
    }

    /// Feed terminal input bytes into the decoder and apply actions. Returns
    /// `true` when the caller should quit.
    pub fn on_input(&mut self, bytes: &[u8], now_ms: u64, unread: bool) -> Result<bool> {
        self.now_ms = now_ms;
        self.decoder.feed(bytes);
        for action in self.decoder.flush_due(now_ms, unread) {
            if self.apply_action(action)? {
                return Ok(true);
            }
        }
        for action in self.decoder.drain() {
            if self.apply_action(action)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn apply_action(&mut self, action: Action) -> Result<bool> {
        match action {
            Action::Text(text) | Action::Paste(text) => {
                let clean = sanitize_visible(&text);
                // While an approval is pending, y/n are decisions, not text.
                if let Some(facts) = self.approval.as_ref() {
                    let decision = match clean.trim() {
                        "y" => Some("once"),
                        "n" => Some("reject"),
                        _ => None,
                    };
                    if let Some(decision) = decision {
                        self.pending_approval_decision = Some((facts.request_id.clone(), decision));
                        return Ok(false);
                    }
                }
                // Control bytes must never reach the target grid: they would
                // either inject terminal sequences or fail the shadow verify.
                self.composer.push_str(&clean);
            }
            Action::Key("enter") => {
                let text = std::mem::take(&mut self.composer);
                if !text.trim().is_empty() {
                    let clean = sanitize_visible(&text);
                    self.store.push_entry(EntryKind::UserTurn, &clean, false);
                    self.pending_prompt = Some(clean);
                }
            }
            Action::Key("escape") => {
                if self.gestures.on_esc(self.now_ms) == Gesture::InterruptTurn {
                    self.pending_interrupt = true;
                }
            }
            Action::Key("ctrl+c") => {
                if self.gestures.on_ctrl_c(self.now_ms) == Gesture::Quit {
                    return Ok(true);
                }
            }
            Action::Key(_) | Action::Move { .. } | Action::Reply(_) => {}
        }
        Ok(false)
    }

    pub fn take_prompt(&mut self) -> Option<String> {
        self.pending_prompt.take()
    }

    /// Take an explicit approval decision (request id, decision word).
    pub fn take_approval_decision(&mut self) -> Option<(String, &'static str)> {
        self.pending_approval_decision.take()
    }

    pub fn take_interrupt(&mut self) -> bool {
        std::mem::take(&mut self.pending_interrupt)
    }

    /// Install the catalog fetched at startup via `catalog.list`.
    pub fn set_catalog(&mut self, catalog: Option<Value>) {
        self.catalog = catalog;
    }

    #[must_use]
    pub fn catalog(&self) -> Option<&Value> {
        self.catalog.as_ref()
    }

    #[must_use]
    pub fn viewport(&self) -> Viewport {
        self.viewport
    }

    #[must_use]
    pub fn store(&self) -> &TranscriptStore {
        &self.store
    }

    #[must_use]
    pub fn last_seq(&self) -> Option<i64> {
        self.last_seq
    }

    #[must_use]
    pub fn status(&self) -> &'static str {
        self.status
    }

    #[must_use]
    pub fn approval(&self) -> Option<&ApprovalFacts> {
        self.approval.as_ref()
    }

    #[must_use]
    pub fn composer(&self) -> &str {
        &self.composer
    }

    /// Record the geometry at which the approval diff was fully visible.
    pub fn settle_approval(&mut self) {
        if let Some(facts) = &mut self.approval {
            facts.settled_generation = u64::from(self.viewport.rows);
            facts.diff_visible = true;
            facts.controls_visible = true;
        }
    }

    /// Markdown events still pending at turn end.
    pub fn flush_markdown(&mut self) -> Vec<PaintEvent<'static>> {
        self.markdown.flush()
    }

    #[must_use]
    pub fn status_report(&self) -> Option<Vec<u8>> {
        let state = match self.status {
            "working" => "working",
            "done" => "done",
            "error" => "error",
            "blocked" => "blocked",
            _ => "idle",
        };
        let kind = if self.approval.is_some() {
            Some("permission")
        } else if self.pending_question.is_some() {
            Some("question")
        } else {
            None
        };
        ProgramStatus {
            state,
            id: None,
            kind,
            progress: None,
            app: "ox",
            title: None,
            msg: None,
        }
        .to_bytes()
        .ok()
    }

    #[must_use]
    pub fn resume_report(
        &self,
        session_id: Option<&str>,
        token: &str,
        now_s: u64,
    ) -> Option<Vec<u8>> {
        let mut argv: Vec<String> = std::env::args().collect();
        if let Some(id) = session_id {
            argv.push("--session".to_owned());
            argv.push(id.to_owned());
        }
        ResumeReport {
            pid: std::process::id(),
            session_id: session_id.map(str::to_owned),
            argv,
            cwd: std::env::current_dir()
                .ok()
                .map(|path| path.to_string_lossy().into_owned()),
        }
        .to_bytes(token, now_s)
        .ok()
    }

    #[must_use]
    pub fn alt(&self) -> &AltScreen {
        &self.alt
    }

    pub fn alt_mut(&mut self) -> &mut AltScreen {
        &mut self.alt
    }

    /// Build the target grid from the transcript for a frame. Body rows come
    /// from entries (one painted row per line, clipped to the body window);
    /// the footer band sits at the owned band bottom. Source text is never
    /// copied per frame — each cell borrows the entry's `str`.
    #[must_use]
    pub fn render_target(&self, prev: &Grid) -> Grid {
        let (layout, solution) = FrameLayout::solve(
            &self.viewport,
            FrameLayout::footer_height(&self.viewport, 0),
        );
        let mut target = Grid::new(self.viewport.cols, self.viewport.rows);
        let body_rows = usize::from(layout.footer_top.saturating_sub(1));
        let mut row = 1u16;
        for entry in self.store.entries() {
            if entry.hide_inline || row as usize > body_rows {
                continue;
            }
            for line in entry.source.lines() {
                if row as usize > body_rows {
                    break;
                }
                for (index, ch) in line.chars().enumerate() {
                    if index >= usize::from(self.viewport.cols) {
                        break;
                    }
                    let mut cell = crate::vt::BLANK;
                    cell.ch = ch;
                    let idx = (usize::from(row - 1) * usize::from(self.viewport.cols)) + index;
                    if let Some(slot) = target.cells.get_mut(idx) {
                        *slot = cell;
                    }
                }
                row += 1;
            }
        }
        // Composer line in the footer band.
        let composer_row = layout
            .footer_top
            .saturating_add(solution.footer_height.saturating_sub(2));
        if composer_row <= self.viewport.rows {
            for (index, ch) in self.composer.chars().enumerate() {
                if index >= usize::from(self.viewport.cols) {
                    break;
                }
                let mut cell = crate::vt::BLANK;
                cell.ch = ch;
                let idx = (usize::from(composer_row - 1) * usize::from(self.viewport.cols)) + index;
                if let Some(slot) = target.cells.get_mut(idx) {
                    *slot = cell;
                }
            }
        }
        // Cursor sits at the end of the composer line.
        target.cursor_row = composer_row.min(self.viewport.rows);
        target.cursor_col = (self.composer.chars().count() as u16 + 1).min(self.viewport.cols);
        target.autowrap = prev.autowrap;
        target.pending_wrap = prev.pending_wrap;
        target
    }

    /// Commit one frame: diff against the shadow, self-check the emitted
    /// bytes by replaying them, and only then hand them to the writer.
    pub(crate) fn commit_frame(&self, shadow: &Grid, writer: &mut TerminalOutput) -> Result<Grid> {
        let target = self.render_target(shadow);
        let bytes = diff_grids(shadow, &target, 1, self.viewport.rows);
        shadow.verify(&bytes, &target)?; // fail closed: never emit an unchecked frame
        writer.write_all(&bytes)?;
        Ok(target)
    }

    /// Post the pending prompt/interrupt. Event consumption lives in the
    /// async loop's `select!`, so a key press can commit a frame without
    /// waiting for the next RPC event.
    pub async fn dispatch(&mut self, client: &RpcClient) -> Result<()> {
        if let Some(prompt) = self.take_prompt() {
            let session = self.session_id.as_deref().unwrap_or("new");
            client
                .call(
                    "session.submit",
                    serde_json::json!({ "sessionID": session, "text": prompt }),
                )
                .await?;
        }
        if self.take_interrupt() {
            let session = self.session_id.as_deref().unwrap_or("new");
            client
                .call(
                    "session.interrupt",
                    serde_json::json!({ "sessionID": session }),
                )
                .await
                .ok();
        }
        Ok(())
    }
}

/// The RPC socket lives under the configured ox home.
fn rpc_socket_path() -> std::path::PathBuf {
    ox_schema::paths::run_dir().join("ox-rpc.sock")
}

async fn probe_rpc_socket(path: &std::path::Path) -> bool {
    tokio::net::UnixStream::connect(path).await.is_ok()
}

async fn wait_for_rpc_socket(path: &std::path::Path) -> Result<()> {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            if probe_rpc_socket(path).await {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await
    .context("ox-tui: spawned server did not open the RPC socket in 30s")
}

/// Spawn `ox serve` when no RPC socket is live. The child is owned by the
/// process and killed on drop; an existing server is never restarted.
struct ServerChildGuard {
    child: std::process::Child,
}

impl Drop for ServerChildGuard {
    fn drop(&mut self) {
        // Best-effort: never leave a server we started running after exit.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_server() -> Result<ServerChildGuard> {
    use std::process::{Command, Stdio};
    let candidates =
        std::iter::once(std::env::var_os("OX_SERVER_BIN").map(std::path::PathBuf::from))
            .chain(std::iter::once(std::env::current_exe().ok().and_then(
                |exe| {
                    exe.parent()
                        .map(|parent| parent.join(if cfg!(windows) { "ox.exe" } else { "ox" }))
                },
            )))
            .chain(std::iter::once(std::path::PathBuf::from("ox").into()))
            .flatten();
    let mut last_error = None;
    for candidate in candidates {
        let mut command = Command::new(&candidate);
        command
            .arg("serve")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match command.spawn() {
            Ok(child) => return Ok(ServerChildGuard { child }),
            Err(error) => last_error = Some(error),
        }
    }
    Err(anyhow::anyhow!(
        "ox-tui: no RPC socket and no usable ox server binary ({}); set OX_SERVER_BIN",
        last_error
            .map(|e| e.to_string())
            .unwrap_or_else(|| "not found".to_owned())
    ))
}

/// Raw mode guard: canonical input/ECHO/signals are disabled while the TUI
/// owns the tty; `Drop` restores the original termios on every exit path.
struct RawMode {
    fd: i32,
    original: libc::termios,
}

impl RawMode {
    fn enter() -> Option<Self> {
        // SAFETY: zeroed termios is valid POD storage for tcgetattr to fill.
        let mut original: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: fd 0 is stdin and `original` is a valid writable termios.
        if unsafe { libc::tcgetattr(0, &mut original) } != 0 {
            // Not a tty (e.g. a smoke run): no raw mode, nothing to restore.
            return None;
        }
        {
            let mut raw = original;
            raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG);
            raw.c_iflag &= !(libc::IXON | libc::ICRNL);
            raw.c_cc[libc::VMIN] = 1;
            raw.c_cc[libc::VTIME] = 0;
            // SAFETY: same fd and a fully initialised copy of the original
            // termios, so restoring in Drop is always valid.
            unsafe {
                libc::tcsetattr(0, libc::TCSANOW, &raw);
            }
        }
        Some(Self { fd: 0, original })
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        // SAFETY: `original` was read from this fd in `enter`; restoring it
        // cannot fail in a way that affects memory safety.
        unsafe {
            libc::tcsetattr(self.fd, libc::TCSANOW, &self.original);
        }
    }
}

/// Entry point for the `ox-tui` binary. Connects, restores session history
/// if resuming, then runs the loop until quit/gesture.
pub async fn run(opts: Options) -> Result<()> {
    let directory = match opts.directory {
        Some(directory) => directory,
        None => std::env::current_dir()?.to_string_lossy().into_owned(),
    };
    // 1. Locate the local RPC socket; spawn a server only when none accepts
    //    connections. Never unlink or kill a socket/process we did not create.
    let socket = rpc_socket_path();
    let _server_guard = if probe_rpc_socket(&socket).await {
        None
    } else {
        let guard = spawn_server()?;
        wait_for_rpc_socket(&socket).await?;
        Some(guard)
    };
    // 2. Handshake binds `directory` to this connection; the echoed
    //    directory is the single source for catalog/session calls.
    let client = RpcClient::connect(&socket, &directory).await?;
    // 3. Resume the given session or create one in the current directory.
    let session = match opts.session {
        Some(id) => id,
        None => {
            let created = client
                .call("session.create", serde_json::json!({ "title": "ox-tui" }))
                .await?;
            created
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("session.create result has no id"))?
                .to_owned()
        }
    };
    let viewport = Viewport {
        cols: 80,
        rows: 24,
        composer_lines: 1,
    };
    let mut app = App::new(viewport);
    app.session_id = Some(session.clone());
    let mut stream = client.subscribe(&session, -1).await?;
    // Catalog is fetched once at startup via the RPC-native synthetic method.
    let catalog = client
        .call("catalog.list", serde_json::json!({}))
        .await
        .ok();
    app.set_catalog(catalog);

    // Drop guard first: every return path restores the terminal modes.
    let _raw = RawMode::enter();
    let mut tty = TerminalOutput::new();
    tty.write_all(crate::term::startup_modes().as_slice())?;
    // OSC 7577 resume hint (read-only; rex needs a trust rule to act on it).
    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Some(report) = app.resume_report(Some(&session), "ox-tui", now_s) {
        tty.write_all(&report)?;
    }
    tty.flush()?;

    // Non-blocking stdin: a blocking reader on a dedicated thread feeds a
    // channel so the async loop can wait on input and RPC events simultaneously.
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(64);
    tokio::task::spawn_blocking(move || {
        let mut stdin = io::stdin();
        let mut buffer = [0u8; 256];
        loop {
            match stdin.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.blocking_send(buffer[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut sigwinch = signal(SignalKind::window_change())?;
    let mut resize = ResizeDriver::new();
    let mut shadow = app.render_target(&Grid::new(viewport.cols, viewport.rows));
    let initial = app.commit_frame(&shadow, &mut tty)?;
    shadow = initial;

    loop {
        tokio::select! {
            incoming = rx.recv() => {
                let Some(bytes) = incoming else { break };
                let now_ms = unix_ms();
                if app.on_input(&bytes, now_ms, false)? {
                    break;
                }
            }
            frame = stream.next() => {
                match frame? {
                    Some(frame) if frame.kind == "event.subscription.ended" => {
                        // Backpressure or shutdown ends this subscription.
                        // Resume from the higher of the reported seq and the
                        // last applied event; never replay backwards.
                        let after = frame
                            .seq
                            .into_iter()
                            .chain(app.last_seq())
                            .max()
                            .unwrap_or(-1);
                        stream = client.subscribe(&session, after).await?;
                    }
                    Some(frame) => {
                        // Scoped replay can deliver durable rows already
                        // seen; never move the cursor backwards.
                        if frame.seq.is_some_and(|seq| {
                            app.last_seq().is_some_and(|last| seq <= last)
                        }) {
                            // skip duplicate replay frame
                        } else {
                            app.on_event(&frame);
                        }
                    }
                    None => {
                        // The end notification drops the only sender, so the
                        // channel closes right after it. Reconnect from the
                        // last applied seq instead of leaving the TUI.
                        let after = app.last_seq().unwrap_or(-1);
                        stream = client.subscribe(&session, after).await?;
                    }
                }
            }
            _ = sigwinch.recv() => {
                // SIGWINCH pipe: light frame first, shadow untouched until
                // the terminal's own reflow is measured by the CPR probe.
                resize.on_winch(viewport.rows, viewport.cols);
                if resize.phase() == ResizePhase::Light {
                    continue;
                }
            }
        }
        app.dispatch(&client).await?;
        shadow = app.commit_frame(&shadow, &mut tty)?;
        // A successfully committed frame means the approval diff was fully
        // rendered at this geometry: only now may its credentials settle.
        if app.approval().is_some() {
            app.settle_approval();
        }
        if let Some((id, decision)) = app.take_approval_decision() {
            let allowed = decision == "reject"
                || app.approval().is_some_and(|facts| {
                    crate::ui::approval_readiness(facts, &app.viewport())
                        == crate::ui::Readiness::Ready
                });
            if allowed {
                client
                    .call(
                        "permission.reply",
                        serde_json::json!({
                            "sessionID": session,
                            "requestID": id,
                            "decision": decision,
                        }),
                    )
                    .await?;
            }
        }
        if let Some(status) = app.status_report() {
            tty.write_all(&status)?;
        }
        tty.flush()?;
    }
    // Explicit reset on the normal path; `RawMode::drop` handles the rest.
    tty.write_all(crate::term::shutdown_reset())?;
    tty.flush()?;
    Ok(())
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The tty writer with an owed-bytes queue: every frame is buffered before
/// being offered to stdout so a partial write never loses control bytes.
pub(crate) struct TerminalOutput {
    owed: OwedBytes,
    out: io::Stdout,
}

impl TerminalOutput {
    fn new() -> Self {
        Self {
            owed: OwedBytes::new(),
            out: io::stdout(),
        }
    }

    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.owed.push(bytes.to_vec());
        let frame = self.owed.take_all();
        match self.out.write_all(&frame) {
            Ok(()) => Ok(()),
            // A failed write puts the whole frame back at the head of the
            // queue so the next attempt keeps byte order (control bytes
            // never disappear).
            Err(error) => {
                self.owed.push(frame);
                Err(error)
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}
