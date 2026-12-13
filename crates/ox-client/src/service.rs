//! The ox service this client talks to: where its endpoint is, and how to start
//! one when nothing answers.
//!
//! Owns two things: finding the endpoint a server registered, and starting one
//! server when no endpoint answers. Concurrent clients take a start lock, so a
//! home gets one service even when several clients start at once. Nothing here
//! links the server stack: the registration contract is read from
//! `ox_schema::service`.

use std::ffi::OsStr;
use std::fs::DirBuilder;
use std::fs::File;
use std::fs::OpenOptions;
use std::fs::TryLockError;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use opencode_api::client::Auth;
use opencode_api::client::Client;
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

/// The name of the server executable, as it is installed and built.
const SERVER_NAME: &str = if cfg!(windows) {
    "opencode-rs.exe"
} else {
    "opencode-rs"
};

/// Where a client connects, and the credentials it authenticates with.
#[derive(Clone)]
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

/// The service this client should use, starting one when none answers.
///
/// A missing, unreadable, or no-longer-answering registration starts one server
/// and then waits for its registration to answer. Concurrent clients take the
/// same start lock, so one server is started between them and the others wait
/// for it. When nothing answers within [`STARTUP_DEADLINE`] this fails with the
/// command that starts the service, so a client never talks to a server whose
/// registration it could not verify.
pub fn ensure_service() -> Result<Endpoint> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to start the service probe's runtime")?;
    let registration_path = registration_path();
    ensure_registered(
        &registration_path,
        &StartLock::lock_path(&registration_path),
        |registration| runtime.block_on(answers(registration)),
        start_service,
        STARTUP_DEADLINE,
        PROBE_INTERVAL,
    )
}

/// [`ensure_service`] with the registration path, its lock path, the probe, and
/// the start step passed in, so its wait is testable without a service or a home
/// directory.
///
/// Only the client that takes the lock starts a service; a client that finds the
/// lock held waits for the holder's server instead of starting a second one. The
/// wait re-tries the lock on every poll, so a starter that died or failed hands
/// the job to the next client instead of stranding its peers until `deadline`.
/// Either way the wait is bounded by `deadline` and polls every `step`.
fn ensure_registered(
    registration_path: &Path,
    lock_path: &Path,
    mut probe: impl FnMut(&Registration) -> bool,
    mut start: impl FnMut() -> Result<()>,
    deadline: Duration,
    step: Duration,
) -> Result<Endpoint> {
    let began = Instant::now();
    // Held for as long as this client is the starter, so its peers wait for the
    // start it is making rather than racing it.
    let mut lock: Option<StartLock> = None;
    loop {
        if let Some(endpoint) = registered(registration_path, &mut probe) {
            return Ok(endpoint);
        }
        if lock.is_none() {
            let acquired = StartLock::try_acquire(lock_path)?;
            if let Some(acquired) = acquired {
                // A peer may have finished starting between the probe above and
                // the lock here — releasing it just as this client took it — so
                // probe once more before starting a duplicate of its service.
                if let Some(endpoint) = registered(registration_path, &mut probe) {
                    return Ok(endpoint);
                }
                start()?;
                lock = Some(acquired);
            }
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

/// The lock a client takes while it starts a service.
///
/// Holds the lock for as long as it lives; the OS releases it when the process
/// dies, however it dies. The lock file is never removed: deleting it would let
/// a second client lock a fresh inode.
#[derive(Debug)]
struct StartLock {
    _file: File,
}

impl StartLock {
    /// Where the lock for the registration at `registration_path` lives: beside
    /// it and named after it, so a client of another channel — whose service has
    /// its own `service-<channel>.json` registration — never waits on, or holds,
    /// this channel's lock.
    fn lock_path(registration_path: &Path) -> PathBuf {
        let stem = registration_path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| "service".to_owned());
        registration_path.with_file_name(format!("{stem}.start.lock"))
    }

    /// Take the lock at `path` without blocking; `None` means another client
    /// holds it and is starting the service.
    fn try_acquire(path: &Path) -> Result<Option<Self>> {
        create_private_dir(path)?;
        let mut options = OpenOptions::new();
        options.create(true).truncate(false).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let file = options
            .open(path)
            .with_context(|| format!("cannot open lock file `{}`", path.display()))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => {
                Err(error).with_context(|| format!("cannot lock `{}`", path.display()))
            }
        }
    }
}

/// Create the parent directory of `file` (and ancestors) at 0700 if missing.
fn create_private_dir(file: &Path) -> Result<()> {
    let Some(dir) = file.parent().filter(|dir| !dir.as_os_str().is_empty()) else {
        return Ok(());
    };
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder
        .create(dir)
        .with_context(|| format!("cannot create `{}`", dir.display()))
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
pub(crate) fn server_binary() -> Option<PathBuf> {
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
        let lock_path = StartLock::lock_path(&path);
        let starts = std::cell::Cell::new(0_u32);

        let endpoint = ensure_registered(
            &path,
            &lock_path,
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
        let lock_path = StartLock::lock_path(&path);
        let starts = std::cell::Cell::new(0_u32);

        let error = ensure_registered(
            &path,
            &lock_path,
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

    #[test]
    fn a_free_lock_starts_the_service_once() {
        let directory = scratch("free-lock");
        let path = directory.join("service.json");
        let lock_path = StartLock::lock_path(&path);
        let starts = std::cell::Cell::new(0_u32);

        let endpoint = ensure_registered(
            &path,
            &lock_path,
            |registration| registration.url.ends_with(":49374"),
            || {
                starts.set(starts.get() + 1);
                // A real service writes its registration once it is up.
                registration(&path);
                Ok(())
            },
            Duration::from_secs(2),
            Duration::from_millis(1),
        )
        .expect("the client holding the lock starts the service and joins it");

        assert_eq!(starts.get(), 1, "one client starts exactly one service");
        assert_eq!(
            endpoint.url, "http://127.0.0.1:49374",
            "the endpoint is the one the started service registered"
        );
        assert_eq!(
            endpoint.password, "secret",
            "the started service's registration supplies the password"
        );

        std::fs::remove_dir_all(&directory).expect("the scratch directory must be removable");
    }

    #[test]
    fn a_held_lock_does_not_start_a_second_service() {
        let directory = scratch("held-lock");
        let path = directory.join("service.json");
        let lock_path = StartLock::lock_path(&path);
        let _held = StartLock::try_acquire(&lock_path)
            .expect("the lock file must be acquirable")
            .expect("a fresh scratch lock is free");
        let starts = std::cell::Cell::new(0_u32);

        let error = ensure_registered(
            &path,
            &lock_path,
            |_| false,
            || {
                starts.set(starts.get() + 1);
                Ok(())
            },
            Duration::ZERO,
            Duration::from_millis(1),
        )
        .expect_err("a client that did not take the lock must not start a service");

        assert_eq!(
            starts.get(),
            0,
            "only the client holding the lock starts the service"
        );
        let message = error.to_string();
        assert!(
            message.contains("opencode-rs serve --service"),
            "the error tells the user how to start the service: {message}"
        );

        std::fs::remove_dir_all(&directory).expect("the scratch directory must be removable");
    }

    #[test]
    fn a_lock_holder_s_restart_is_joined_by_the_waiter() {
        let directory = scratch("join");
        let path = directory.join("service.json");
        let lock_path = StartLock::lock_path(&path);
        // The holder's previous registration, whose server is not answering.
        registration_with_url(&path, "http://127.0.0.1:49375");
        let _held = StartLock::try_acquire(&lock_path)
            .expect("the lock file must be acquirable")
            .expect("a fresh scratch lock is free");
        let starts = std::cell::Cell::new(0_u32);
        let probes = std::cell::Cell::new(0_u32);

        let endpoint = ensure_registered(
            &path,
            &lock_path,
            |current| {
                probes.set(probes.get() + 1);
                if probes.get() == 2 {
                    // The holder's restart publishes a live registration while
                    // this client is still polling.
                    registration_with_url(&path, "http://127.0.0.1:49374");
                }
                current.url.ends_with(":49374")
            },
            || {
                starts.set(starts.get() + 1);
                Ok(())
            },
            Duration::from_secs(2),
            Duration::from_millis(1),
        )
        .expect("the waiter joins the holder's restart instead of starting a service");

        assert_eq!(
            endpoint.url, "http://127.0.0.1:49374",
            "the waiter returns the endpoint the holder's restart registered"
        );
        assert_eq!(
            starts.get(),
            0,
            "the waiter never starts a second service beside a starting one"
        );

        std::fs::remove_dir_all(&directory).expect("the scratch directory must be removable");
    }

    #[test]
    fn a_waiter_takes_over_a_holder_that_stops_starting() {
        let directory = scratch("takeover");
        let path = directory.join("service.json");
        let lock_path = StartLock::lock_path(&path);
        let held = StartLock::try_acquire(&lock_path)
            .expect("the lock file must be acquirable")
            .expect("a fresh scratch lock is free");
        let (started, observed) = std::sync::mpsc::channel();
        let waiter = {
            let path = path.clone();
            let lock_path = lock_path.clone();
            std::thread::spawn(move || {
                ensure_registered(
                    &path,
                    &lock_path,
                    |registration| registration.url.ends_with(":49374"),
                    || {
                        registration(&path);
                        started.send(()).expect("the test observes the start");
                        Ok(())
                    },
                    Duration::from_secs(5),
                    Duration::from_millis(5),
                )
            })
        };
        // The holder dies without publishing a registration: its lock is
        // released, and the job passes to the client that is already waiting.
        std::thread::sleep(Duration::from_millis(50));
        drop(held);

        let endpoint = waiter
            .join()
            .expect("the waiter must not panic")
            .expect("the waiter starts the service once the holder's lock is gone");
        observed
            .try_recv()
            .expect("the waiter is the client that started the service");
        assert_eq!(
            endpoint.url, "http://127.0.0.1:49374",
            "the endpoint is the one the waiter started"
        );

        std::fs::remove_dir_all(&directory).expect("the scratch directory must be removable");
    }

    #[test]
    fn the_lock_of_a_registration_is_named_after_it() {
        let latest =
            StartLock::lock_path(Path::new("/home/tester/.local/state/opencode/service.json"));
        let dev = StartLock::lock_path(Path::new(
            "/home/tester/.local/state/opencode/service-dev.json",
        ));

        assert_eq!(
            latest,
            Path::new("/home/tester/.local/state/opencode/service.start.lock"),
            "a release channel's lock sits beside its own registration"
        );
        assert_eq!(
            dev,
            Path::new("/home/tester/.local/state/opencode/service-dev.start.lock"),
            "another channel's client must not wait on this channel's lock"
        );
    }

    /// A registration naming `url`, written as the server writes it.
    fn registration_with_url(path: &Path, url: &str) {
        std::fs::write(
            path,
            format!(
                r#"{{"id":"reg-1","version":"local","url":"{url}","pid":1,"password":"secret"}}"#
            ),
        )
        .expect("the registration must be writable");
    }
}
