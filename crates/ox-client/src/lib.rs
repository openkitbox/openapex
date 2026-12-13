//! Launches the upstream terminal client against a running ox service.
//!
//! This crate is the only one that knows the upstream `cli-rs` client crates
//! exist. Its `service` module finds the managed service that ox's server
//! registers — starting one when nothing answers, once across concurrent clients
//! — its `follow` module keeps the client usable when that service restarts, and
//! `run` puts the embedded TUI on top of both. It never links the server stack:
//! where the registration lives and what it holds is read from
//! `ox_schema::service`, the one implementation of that contract.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use anyhow::Result;
use opencode_api::client::Auth;
use opencode_api::client::Client;
use opencode_local::channel::Channels;
use opencode_local::cli_config::CliConfig;
use opencode_local::cli_config::Resolved;
use opencode_local::paths::Paths;
use opencode_tui::Args;
use opencode_tui::Deps;
use opencode_tui::Launch;
use opencode_tui::Route;
use opencode_tui::app::Roots;
use opencode_tui::plugins::host::External;

mod follow;
mod service;

use follow::Follow;
pub use service::Endpoint;
use service::{ensure_service, server_binary};

/// The variable holding the password that goes with an explicit `--server`.
const PASSWORD_VAR: &str = "OPENCODE_PASSWORD";

/// The choices the client command line offers; everything else takes its default.
#[derive(Debug, Default)]
pub struct TuiOptions {
    /// A server to use as given, instead of the managed service.
    pub server: Option<String>,
    /// The directory to open; the process working directory when unset.
    pub directory: Option<PathBuf>,
}

/// Whether this client follows the service it connects to.
///
/// Only the managed service — the one ox's server registers — is ox's to start
/// again. An explicit `--server` belongs to whoever passed it, so the client
/// neither restarts it nor claims it will resume by itself.
fn follows(server: Option<&str>) -> bool {
    server.is_none()
}

/// Runs the embedded TUI against the managed service, or against `options.server`,
/// until the terminal quits.
pub fn run(options: TuiOptions) -> Result<()> {
    // An explicit `--server` is the user's choice: it is neither followed nor
    // started, so only the managed service gets the follow transport.
    let managed = follows(options.server.as_deref());
    let endpoint = match options.server {
        Some(url) => Endpoint {
            url,
            password: server_password()?,
        },
        None => ensure_service()?,
    };
    let paths = Paths::from_env().context("failed to resolve the client's paths")?;
    let config = Resolved::new(CliConfig::new(&paths).get().unwrap_or_default(), |name| {
        std::env::var(name).ok()
    });
    // Requests go through a transport that finds the service again when one
    // fails, starting a replacement when it died; the plain HTTP transport it
    // forwards to is built the usual way. An explicit `--server` is the user's
    // choice, so it is neither followed nor started here.
    let client = if managed {
        let inner = Client::new(&endpoint.url)
            .with_context(|| format!("failed to use the server at {}", endpoint.url))?
            .transport()
            .clone();
        let follow = Follow::new(inner, endpoint.clone());
        Client::with_transport(&endpoint.url, Arc::new(follow))
            .with_context(|| format!("failed to use the server at {}", endpoint.url))?
    } else {
        Client::new(&endpoint.url)
            .with_context(|| format!("failed to use the server at {}", endpoint.url))?
    }
    .auth(Auth::password(endpoint.password));
    // Resolved once: the TUI takes the directory as its location and as the
    // `cwd` of its resume command, the only pair of owned copies at startup.
    let directory = resolve_directory(options.directory.as_deref())?;
    let location = directory
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("the directory {} is not UTF-8", directory.display()))?
        .to_owned();
    let config_dir = paths.config.clone();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("opencode-tui")
        .build()
        .context("failed to start the TUI's runtime")?;
    let launch = Launch {
        deps: Deps {
            client,
            directory: location.clone(),
            config,
            roots: Some(Roots {
                paths,
                storage_channel: Channels::from_env().storage,
            }),
            route: Route::Home,
            continue_: false,
            events: true,
            builtins: vec![
                opencode_mermaid::plugin().into(),
                opencode_latex::plugin().into(),
            ],
        },
        args: Args {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            local: true,
            // The follow transport restarts a service that died, so the TUI may
            // promise automatic resumption — but only for the managed service.
            managed,
            server_executable: server_binary(),
            cwd: Some(location),
            environment: Some(opencode_store::environment::session_environment()),
            ..Args::default()
        },
        keep: Box::new(()),
        plugins: Some(External {
            config_dir,
            cwd: directory,
        }),
        resume_token: None,
    };
    // The TUI runs its tasks on the runtime it is entered under.
    let _guard = runtime.enter();
    opencode_tui::run(launch).context("the terminal client failed")?;
    Ok(())
}

/// The password for `options.server`, which the environment supplies.
fn server_password() -> Result<String> {
    std::env::var(PASSWORD_VAR)
        .with_context(|| format!("{PASSWORD_VAR} must hold the password of the --server"))
}

/// The directory the TUI opens: `directory`, or the working directory, as the
/// real path (one directory, one location).
fn resolve_directory(directory: Option<&Path>) -> Result<PathBuf> {
    match directory {
        Some(directory) => std::fs::canonicalize(directory)
            .with_context(|| format!("failed to resolve the directory {}", directory.display())),
        None => std::env::current_dir().context("failed to read the current directory"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_managed_service_is_followed() {
        assert!(
            follows(None),
            "the managed service is ox's to restart, so the client follows it"
        );
        assert!(
            !follows(Some("http://10.0.0.1:14090")),
            "an explicit server belongs to the user: it is not restarted or promised"
        );
    }
}
