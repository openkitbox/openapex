//! Connection-local session links and in-flight turn signals. Selection is
//! authoritative in ox, not cached here.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use agent_client_protocol::v1::schema::{McpServer, SystemPrompt};
use agent_client_protocol::{Error, ErrorCode};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use ox_schema::support::ModelRef;

use crate::internal;

#[derive(Deserialize)]
pub(crate) struct SessionInfo {
    pub(crate) id: String,
    pub(crate) location: Location,
    pub(crate) agent: Option<String>,
    pub(crate) model: Option<ModelRef>,
}

#[derive(Deserialize)]
pub(crate) struct Location {
    pub(crate) directory: String,
}

impl SessionInfo {
    pub(crate) fn directory_header(&self) -> Result<String, Error> {
        directory_header(Path::new(&self.location.directory))
    }
}

#[derive(Default, Clone)]
pub(crate) struct Sessions {
    state: Arc<Mutex<SessionsState>>,
}

#[derive(Default)]
struct SessionsState {
    links: HashMap<String, Link>,
    next_restore_generation: u64,
}

impl SessionsState {
    fn alloc_restore_generation(&mut self) -> u64 {
        self.next_restore_generation = self.next_restore_generation.wrapping_add(1);
        if self.next_restore_generation == 0 {
            self.next_restore_generation = 1;
        }
        self.next_restore_generation
    }
}

struct Link {
    directory_header: String,
    last_seq: Option<i64>,
    context_window: Option<u64>,
    turn: Option<Arc<Turn>>,
    restoring: bool,
    restore_generation: u64,
    detaching: bool,
}

#[derive(Clone, Default)]
pub(super) enum TurnState {
    #[default]
    PreAdmission,
    Admitting,
    Admitted,
    Interrupted,
    Settled,
    InterruptFailed(String),
}

#[derive(Default)]
pub(super) struct Turn {
    pub(super) detached: CancellationToken,
    pub(super) finished: CancellationToken,
    pub(super) cancelled: CancellationToken,
    state: Mutex<TurnState>,
}

impl Turn {
    pub(super) fn is_cancelled(&self) -> bool {
        self.cancelled.is_cancelled() || self.detached.is_cancelled()
    }

    pub(super) async fn wait_cancel(&self) {
        tokio::select! {
            () = self.cancelled.cancelled() => {}
            () = self.detached.cancelled() => {}
        }
    }

    pub(super) fn set_state(&self, next: TurnState) {
        if let Ok(mut state) = self.state.lock() {
            *state = next;
        }
    }

    pub(super) fn state(&self) -> TurnState {
        self.state
            .lock()
            .map(|state| state.clone())
            .unwrap_or_else(|_| {
                TurnState::InterruptFailed("ACP turn state is unavailable".to_owned())
            })
    }
}

pub(crate) enum CancelTarget {
    ActiveTurn,
    Idle(String),
}

/// Reserves a link while its backend work is being settled. An error leaves
/// the link available for retry rather than losing track of live work.
pub(crate) struct Detach {
    pub(super) sessions: Sessions,
    pub(super) id: String,
    pub(super) directory: String,
    pub(super) turn: Option<Arc<Turn>>,
    armed: bool,
}

impl Detach {
    pub(super) async fn finish(mut self) -> Result<(), Error> {
        if let Some(turn) = &self.turn {
            turn.detached.cancel();
            turn.finished.cancelled().await;
        }
        let mut state = self.sessions.lock()?;
        state.links.remove(&self.id);
        self.armed = false;
        Ok(())
    }
}

impl Drop for Detach {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(mut state) = self.sessions.lock()
            && let Some(link) = state.links.get_mut(&self.id)
        {
            link.detaching = false;
        }
    }
}

pub(super) struct Restore<'a> {
    sessions: &'a Sessions,
    id: String,
    created: bool,
    generation: u64,
    armed: bool,
}

impl Restore<'_> {
    pub(super) fn commit(
        mut self,
        directory_header: String,
        context_window: Option<u64>,
    ) -> Result<(), Error> {
        let mut state = self.sessions.lock()?;
        let Some(link) = state.links.get_mut(&self.id) else {
            return Err(internal("ACP session restore was cancelled"));
        };
        if link.detaching || !link.restoring || link.restore_generation != self.generation {
            return Err(internal("ACP session restore was cancelled"));
        }
        link.directory_header = directory_header;
        link.context_window = context_window;
        link.restoring = false;
        link.restore_generation = 0;
        self.armed = false;
        Ok(())
    }
}

impl Drop for Restore<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(mut state) = self.sessions.lock()
            && let Some(link) = state.links.get_mut(&self.id)
            && link.restoring
            && link.restore_generation == self.generation
        {
            if self.created && !link.detaching {
                state.links.remove(&self.id);
            } else {
                link.restoring = false;
                link.restore_generation = 0;
            }
        }
    }
}

impl Sessions {
    pub(crate) fn bind(
        &self,
        id: String,
        directory_header: String,
        initial_seq: Option<i64>,
        context_window: Option<u64>,
    ) -> Result<(), Error> {
        let mut state = self.lock()?;
        state
            .links
            .entry(id)
            .and_modify(|link| {
                link.directory_header.clone_from(&directory_header);
                if let Some(seq) = initial_seq {
                    link.last_seq = Some(link.last_seq.map_or(seq, |prev| prev.max(seq)));
                }
                link.context_window = context_window;
            })
            .or_insert_with(|| Link {
                directory_header,
                last_seq: initial_seq,
                context_window,
                turn: None,
                restoring: false,
                restore_generation: 0,
                detaching: false,
            });
        Ok(())
    }

    pub(super) fn begin_restore(
        &self,
        id: &str,
        directory_header: String,
    ) -> Result<Restore<'_>, Error> {
        let mut state = self.lock()?;
        if let Some(link) = state.links.get(id) {
            if link.detaching || link.restoring {
                return Err(internal("ACP session is already closing or restoring"));
            }
            if link
                .turn
                .as_ref()
                .is_some_and(|turn| !turn.finished.is_cancelled())
            {
                return Err(internal("ACP session already has an active turn"));
            }
        }
        let generation = state.alloc_restore_generation();
        let created = if let Some(link) = state.links.get_mut(id) {
            link.restoring = true;
            link.restore_generation = generation;
            false
        } else {
            state.links.insert(
                id.to_owned(),
                Link {
                    directory_header,
                    last_seq: None,
                    context_window: None,
                    turn: None,
                    restoring: true,
                    restore_generation: generation,
                    detaching: false,
                },
            );
            true
        };
        Ok(Restore {
            sessions: self,
            id: id.to_owned(),
            created,
            generation,
            armed: true,
        })
    }

    pub(crate) fn directory(&self, id: &str) -> Result<String, Error> {
        self.with_link(id, |link| link.directory_header.clone())
    }

    pub(crate) fn last_seq(&self, id: &str) -> Option<i64> {
        self.lock()
            .ok()?
            .links
            .get(id)
            .and_then(|link| link.last_seq)
    }

    pub(crate) fn set_last_seq(&self, id: &str, seq: i64) {
        if let Ok(mut state) = self.lock()
            && let Some(link) = state.links.get_mut(id)
        {
            link.last_seq = Some(link.last_seq.map_or(seq, |prev| prev.max(seq)));
        }
    }

    pub(crate) fn context_window(&self, id: &str) -> Option<u64> {
        self.lock()
            .ok()?
            .links
            .get(id)
            .and_then(|link| link.context_window)
    }

    pub(crate) fn set_context_window(&self, id: &str, context_window: Option<u64>) {
        if let Ok(mut state) = self.lock()
            && let Some(link) = state.links.get_mut(id)
        {
            link.context_window = context_window;
        }
    }

    pub(super) fn begin_turn(&self, id: &str) -> Result<(String, Arc<Turn>), Error> {
        self.with_link(id, |link| {
            if link
                .turn
                .as_ref()
                .is_some_and(|turn| !turn.finished.is_cancelled())
            {
                return Err(internal("ACP session already has an active turn"));
            }
            let turn = Arc::new(Turn::default());
            link.turn = Some(turn.clone());
            Ok((link.directory_header.clone(), turn))
        })?
    }

    pub(super) fn detach(&self, id: &str) -> Result<Option<Detach>, Error> {
        let mut state = self.lock()?;
        let Some(link) = state.links.get_mut(id) else {
            return Ok(None);
        };
        if link.detaching {
            return Err(internal("ACP session is already closing"));
        }
        link.detaching = true;
        Ok(Some(Detach {
            sessions: self.clone(),
            id: id.to_owned(),
            directory: link.directory_header.clone(),
            turn: link
                .turn
                .as_ref()
                .filter(|turn| !turn.finished.is_cancelled())
                .cloned(),
            armed: true,
        }))
    }

    pub(crate) fn cancel(&self, id: &str) -> Result<CancelTarget, Error> {
        self.with_link(id, |link| {
            if let Some(turn) = link
                .turn
                .as_ref()
                .filter(|turn| !turn.finished.is_cancelled())
            {
                turn.cancelled.cancel();
                CancelTarget::ActiveTurn
            } else {
                CancelTarget::Idle(link.directory_header.clone())
            }
        })
    }

    pub(crate) fn active_turns_for_shutdown(&self) -> Vec<(String, String, Arc<Turn>)> {
        let Ok(state) = self.lock() else {
            return Vec::new();
        };
        let mut turns = Vec::new();
        for (id, link) in &state.links {
            if let Some(turn) = &link.turn {
                turn.detached.cancel();
                turns.push((id.clone(), link.directory_header.clone(), Arc::clone(turn)));
            }
        }
        turns
    }

    fn with_link<T>(&self, id: &str, f: impl FnOnce(&mut Link) -> T) -> Result<T, Error> {
        let mut state = self.lock()?;
        let link = state.links.get_mut(id).ok_or_else(|| {
            Error::new(ErrorCode::RESOURCE_NOT_FOUND, "Resource not found")
                .data("unknown ACP session")
        })?;
        if link.detaching {
            return Err(internal("ACP session is closing"));
        }
        if link.restoring {
            return Err(internal("ACP session is restoring"));
        }
        Ok(f(link))
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, SessionsState>, Error> {
        self.state
            .lock()
            .map_err(|_| internal("ACP session state is unavailable"))
    }
}

pub(super) fn setup_directory(
    cwd: &Path,
    roots: &[PathBuf],
    mcp_servers: &[McpServer],
    system_prompt: Option<&SystemPrompt>,
) -> Result<String, Error> {
    let directory = directory_header(cwd)?;
    for root in roots {
        validate_directory(root).map_err(|_| Error::invalid_params().data("additionalDirectories must contain absolute UTF-8 paths without control characters"))?;
    }
    // The public HTTP API has no trusted session-scoped way to apply these.
    if !roots.is_empty() {
        return Err(Error::invalid_params()
            .data("additionalDirectories is not supported by the ox backend"));
    }
    // Requested-but-unsupported setup must fail closed: silently omitting it
    // would make the editor's session differ from its declared configuration.
    if !mcp_servers.is_empty() {
        return Err(Error::invalid_params().data(
            "ACP per-session MCP servers are unavailable: ox cannot prove session-local tool isolation",
        ));
    }
    if system_prompt.is_some() {
        return Err(Error::invalid_params().data("systemPrompt is not supported by the ox backend"));
    }
    Ok(directory)
}

/// IDs are interpolated into HTTP path and query segments. ox session IDs are
/// opaque strings; reject separators and dot-only segments before any HTTP I/O.
pub(crate) fn validate_id(id: &str) -> Result<(), Error> {
    if id.is_empty()
        || matches!(id, "." | "..")
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err(Error::invalid_params().data("invalid session ID"));
    }
    Ok(())
}

/// ox percent-decodes this header once; encode literal percent signs, spaces
/// and non-ASCII bytes so the HTTP parser cannot alter the path.
pub(crate) fn directory_header(path: &Path) -> Result<String, Error> {
    let raw = validate_directory(path)?;
    let mut header = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_graphic() && byte != b'%' {
            header.push(char::from(byte));
        } else {
            write!(header, "%{byte:02X}").map_err(internal)?;
        }
    }
    Ok(header)
}

pub(super) fn validate_directory(path: &Path) -> Result<&str, Error> {
    let invalid = || {
        Error::invalid_params()
            .data("cwd must be an absolute UTF-8 path without control characters")
    };
    let raw = path
        .to_str()
        .filter(|path| !path.chars().any(char::is_control))
        .ok_or_else(invalid)?;
    if !path.is_absolute() {
        return Err(invalid());
    }
    Ok(raw)
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
