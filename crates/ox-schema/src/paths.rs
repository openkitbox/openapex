//! Filesystem locations shared by the server and its clients.
//!
//! Everything lives under `<home>/.ox/run`. The user home lookup is
//! [`user_home`] (`dirs::home_dir()`, falling back to `.`), which
//! `ox_core::config::user_home()` delegates to, so both halves cannot drift.
//!
//! A unix socket path must fit `sun_path`: on macOS the whole path has to be
//! shorter than 104 bytes. That is not checked at runtime here.

use std::{path::PathBuf, sync::OnceLock};

static OX_HOME: OnceLock<PathBuf> = OnceLock::new();

/// Set the data root once, before starting the runtime.
pub fn set_ox_home(path: PathBuf) -> Result<(), PathBuf> {
    OX_HOME.set(path)
}

pub fn has_explicit_home() -> bool {
    OX_HOME.get().is_some()
}

pub fn ox_home() -> PathBuf {
    OX_HOME.get().cloned().unwrap_or_else(default_ox_home)
}

/// The user's home directory, falling back to `.` when it cannot be determined.
///
/// This is the one home lookup for the server and its clients, so a path one
/// side reports stays resolvable for the other.
#[must_use]
pub fn user_home() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

#[must_use]
pub fn default_ox_home() -> PathBuf {
    user_home().join(".ox")
}

/// Directory holding the socket and the start-up lock (`~/.ox/run`).
#[must_use]
pub fn run_dir() -> PathBuf {
    ox_home().join("run")
}

/// The server's unix domain socket (`~/.ox/run/ox.sock`).
#[must_use]
pub fn socket_path() -> PathBuf {
    run_dir().join("ox.sock")
}

/// The lock file serialising server start-up (`~/.ox/run/ox.lock`).
#[must_use]
pub fn lock_path() -> PathBuf {
    run_dir().join("ox.lock")
}

/// Where a detached server writes its log (`~/.ox/ox.log`).
#[must_use]
pub fn server_log_path() -> PathBuf {
    ox_home().join("ox.log")
}
