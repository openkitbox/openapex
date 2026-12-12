//! Launches the upstream terminal client against a running ox service.
//!
//! This crate is the only one that knows the upstream `cli-rs` client crates
//! exist. It finds the managed service that ox's server registers — starting one
//! when nothing answers — and runs the embedded TUI on top of it. It never links
//! the server stack: where the registration lives and what it holds is read from
//! `ox_schema::service`, the one implementation of that contract.

use std::ffi::OsStr;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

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
use ox_schema::service::Registration;
use ox_schema::service::channel_from_env;
use ox_schema::service::read_registration;
use ox_schema::service::service_paths_from_env;

/// How long a service this crate started has to register itself and answer.
const STARTUP_DEADLINE: Duration = Duration::from_secs(10);

/// How often that wait re-reads the registration and probes it.
const PROBE_INTERVAL: Duration = Duration::from_millis(100);

/// How long a single probe may take. Without this bound a registration whose
/// host blackholes packets would outlive [`STARTUP_DEADLINE`], because the
/// probe itself would never return.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// The variable holding the password that goes with an explicit `--server`.
const PASSWORD_VAR: &str = "OPENCODE_PASSWORD";

/// The name of the server executable, as it is installed and built.
const SERVER_NAME: &str = if cfg!(windows) {
    "opencode-rs.exe"
} else {
    "opencode-rs"
};

/// Where a client connects, and the credentials it authenticates with.
pub struct Endpoint {
    pub url: String,
    pub password: String,
}

impl std::fmt::Debug for Endpoint {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Endpoint")
            .field("url", &self.url)
            .field("password", &"[REDACTED]")
            .finish()
    }
}

/// The choices the client command line offers; everything else takes its default.
#[derive(Debug, Default)]
pub struct TuiOptions {
    /// A server to use as given, instead of the managed service.
    pub server: Option<String>,
    /// The directory to open; the process working directory when unset.
    pub directory: Option<PathBuf>,
}

/// The service this client should use, starting one when none answers.
///
/// A missing, unreadable, or no-longer-answering registration starts one server
/// and then waits for its registration to answer. When nothing answers within
/// [`STARTUP_DEADLINE`] this fails with the command that starts the service, so a
/// client never talks to a server whose registration it could not verify.
pub fn ensure_service() -> Result<Endpoint> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to start the service probe's runtime")?;
    ensure_registered(
        &registration_path(),
        |registration| runtime.block_on(answers(registration)),
        start_service,
        STARTUP_DEADLINE,
        PROBE_INTERVAL,
    )
}

/// [`ensure_service`] with the registration path, the probe, and the start step
/// passed in, so its wait is testable without a service or a home directory.
fn ensure_registered(
    registration_path: &Path,
    mut probe: impl FnMut(&Registration) -> bool,
    start: impl FnOnce() -> Result<()>,
    deadline: Duration,
    step: Duration,
) -> Result<Endpoint> {
    if let Some(endpoint) = registered(registration_path, &mut probe) {
        return Ok(endpoint);
    }
    start()?;
    let began = Instant::now();
    loop {
        if let Some(endpoint) = registered(registration_path, &mut probe) {
            return Ok(endpoint);
        }
        if began.elapsed() >= deadline {
            return Err(anyhow::anyhow!(
                "no ox service answered within {}s; start one with `opencode-rs serve --service`",
                deadline.as_secs_f64()
            ));
        }
        std::thread::sleep(step);
    }
}

/// The endpoint of the service whose registration at `registration_path` answers.
fn registered(
    registration_path: &Path,
    probe: &mut impl FnMut(&Registration) -> bool,
) -> Option<Endpoint> {
    let registration = read_registration(registration_path).ok()?;
    if !probe(&registration) {
        return None;
    }
    Some(Endpoint {
        url: registration.url,
        password: registration.password,
    })
}

/// Whether the server named by `registration` answers an authenticated request.
///
/// Bounded by [`PROBE_TIMEOUT`] so a peer that accepts the connection and never
/// replies cannot outlast the startup deadline.
async fn answers(registration: &Registration) -> bool {
    let Ok(client) = Client::new(&registration.url) else {
        return false;
    };
    let client = client.auth(Auth::password(registration.password.as_str()));
    matches!(
        tokio::time::timeout(PROBE_TIMEOUT, client.server_info()).await,
        Ok(Ok(_))
    )
}

/// The registration path of this process's channel, derived exactly as the
/// server derives it: `OPENCODE_CONFIG_DIR` is already the `opencode` directory,
/// the XDG roots are roots, and an unset channel is `latest`.
fn registration_path() -> PathBuf {
    service_paths_from_env(&channel_from_env()).registration_path
}

/// Starts the server detached: `serve --service` writes its own registration,
/// which the wait then reads.
fn start_service() -> Result<()> {
    let binary = server_binary().ok_or_else(|| {
        anyhow::anyhow!(
            "cannot find `{SERVER_NAME}` next to this binary or on PATH; start it with `opencode-rs serve --service`"
        )
    })?;
    let mut command = std::process::Command::new(&binary);
    command
        .arg("serve")
        .arg("--service")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // The service outlives the terminal that started it, so it gets its own
    // process group: the terminal's SIGHUP must not reach it.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to start {}", binary.display()))?;
    // Reap it whenever it exits, so a service that stops early leaves no zombie
    // behind this long-lived client.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// The server executable: the one beside this binary — a build tree's
/// `target/release` and an installed pair both have it — else one on `PATH`.
fn server_binary() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok();
    server_binary_from(exe.as_deref(), std::env::var_os("PATH").as_deref())
}

/// [`server_binary`] as a decision over a starting binary and a `PATH`.
#[must_use]
fn server_binary_from(exe: Option<&Path>, path: Option<&OsStr>) -> Option<PathBuf> {
    let sibling = exe
        .and_then(Path::parent)
        .map(|directory| directory.join(SERVER_NAME))
        .filter(|candidate| candidate.is_file());
    if sibling.is_some() {
        return sibling;
    }
    let path = path?;
    std::env::split_paths(path)
        .map(|dir| dir.join(SERVER_NAME))
        .find(|candidate| candidate.is_file())
}

/// Runs the embedded TUI against the managed service, or against `options.server`,
/// until the terminal quits.
pub fn run(options: TuiOptions) -> Result<()> {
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
    let client = Client::new(&endpoint.url)
        .with_context(|| format!("failed to use the server at {}", endpoint.url))?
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
            // ox starts the service when it is absent, but it has no
            // restart-and-resume flow, so the TUI must not promise one.
            managed: false,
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

    /// A fresh directory under the system temporary directory.
    fn scratch(label: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("ox-client-{label}-{}", ox_schema::id::id("t")));
        std::fs::create_dir_all(&directory).expect("the scratch directory must be creatable");
        directory
    }

    /// An executable placeholder named like the server.
    fn server_file(directory: &Path) -> PathBuf {
        let path = directory.join(SERVER_NAME);
        std::fs::write(&path, b"#!/bin/sh\nexit 0\n").expect("the server file must be writable");
        path
    }

    fn registration(path: &Path) {
        std::fs::write(
            path,
            br#"{"id":"reg-1","version":"local","url":"http://127.0.0.1:49374","pid":1,"password":"secret"}"#,
        )
        .expect("the registration must be writable");
    }

    #[test]
    fn the_server_beside_this_binary_wins_over_path() {
        let beside = scratch("beside");
        let sibling = server_file(&beside);
        let elsewhere = scratch("elsewhere");
        let on_path = server_file(&elsewhere);
        let exe = beside.join("opencode");

        assert_eq!(
            server_binary_from(Some(&exe), Some(elsewhere.as_os_str())).as_deref(),
            Some(sibling.as_path()),
            "a sibling server is preferred to one on PATH: {} was not chosen over {}",
            on_path.display(),
            sibling.display()
        );

        std::fs::remove_dir_all(&beside).expect("the scratch directory must be removable");
        std::fs::remove_dir_all(&elsewhere).expect("the scratch directory must be removable");
    }

    #[test]
    fn the_path_supplies_the_server_when_no_sibling_exists() {
        let beside = scratch("no-sibling");
        let elsewhere = scratch("path-only");
        let on_path = server_file(&elsewhere);
        let exe = beside.join("opencode");

        assert_eq!(
            server_binary_from(Some(&exe), Some(elsewhere.as_os_str())).as_deref(),
            Some(on_path.as_path()),
            "PATH is searched when the running binary has no server beside it"
        );
        assert_eq!(
            server_binary_from(Some(&exe), Some(OsStr::new(""))),
            None,
            "an empty PATH finds no server"
        );
        assert_eq!(
            server_binary_from(None, None),
            None,
            "with neither a sibling nor a PATH there is no server to start"
        );

        std::fs::remove_dir_all(&beside).expect("the scratch directory must be removable");
        std::fs::remove_dir_all(&elsewhere).expect("the scratch directory must be removable");
    }

    #[test]
    fn a_live_registration_is_used_without_starting_a_server() {
        let directory = scratch("live");
        let path = directory.join("service.json");
        registration(&path);
        let starts = std::cell::Cell::new(0_u32);

        let endpoint = ensure_registered(
            &path,
            |registration| registration.url.ends_with(":49374"),
            || {
                starts.set(starts.get() + 1);
                Ok(())
            },
            STARTUP_DEADLINE,
            PROBE_INTERVAL,
        )
        .expect("a live registration answers, so no wait is needed");

        assert_eq!(
            endpoint.url, "http://127.0.0.1:49374",
            "the endpoint is the registration's URL"
        );
        assert_eq!(
            endpoint.password, "secret",
            "the endpoint carries the registration's password"
        );
        assert_eq!(
            starts.get(),
            0,
            "an answering service is never raced by a second server"
        );

        std::fs::remove_dir_all(&directory).expect("the scratch directory must be removable");
    }

    #[test]
    fn an_unreachable_service_fails_closed_with_the_start_command() {
        let directory = scratch("unreachable");
        let path = directory.join("service.json");
        registration(&path);
        let starts = std::cell::Cell::new(0_u32);

        let error = ensure_registered(
            &path,
            |_| false,
            || {
                starts.set(starts.get() + 1);
                Ok(())
            },
            Duration::ZERO,
            PROBE_INTERVAL,
        )
        .expect_err("a registration whose server does not answer must not be used");

        assert_eq!(
            starts.get(),
            1,
            "one server is started when nothing answers"
        );
        let message = error.to_string();
        assert!(
            message.contains("opencode-rs serve --service"),
            "the error tells the user how to start the service: {message}"
        );

        std::fs::remove_dir_all(&directory).expect("the scratch directory must be removable");
    }
}
