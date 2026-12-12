//! ox — pure-Rust, opencode v2 compatible chat-protocol server and ACP agent.
//!
//! One binary, two explicit modes picked by the first argument: `serve` runs
//! the HTTP server, and `acp` runs the Agent Client Protocol translator
//! (`src/acp`). With no subcommand, the binary starts the ordinary HTTP server.
//! The library half (`lib.rs`) exposes config/db/id/api so integration tests can
//! drive the real router.
//!
//! ox owns the process-wide allocator: turso's default `mimalloc` feature
//! (which would install its own `#[global_allocator]`) is disabled in
//! Cargo.toml so the declaration can live here.
//!
//! macOS deliberately uses the system allocator. mimalloc's arena keeps pages
//! it has returned to the OS counted in the process footprint there, because
//! macOS `madvise` uses `MADV_FREE` (a mark-reusable hint) where Linux uses
//! `MADV_DONTNEED` (an immediate return). A/B on a real 9.4 MiB transcript,
//! identical source, one prompt per turn:
//!
//! - mimalloc 3.6: footprint starts at 101 MiB, peaks at 119 MiB after the
//!   first turn, then never drops below 100 MiB (100 -> 109 MiB over six
//!   turns); RSS climbs monotonically 118 -> 163 MiB.
//! - system allocator: footprint starts at 33 MiB, reaches 52-53 MiB by turn
//!   four and then stays there — twenty turns end at 40 MiB, i.e. it rises and
//!   gives the pages back; RSS 113 -> 140 MiB and flat from turn four on.
//!
//! CPU is unchanged (6.68 s vs 6.69 s over 60 turns). Linux keeps mimalloc —
//! that is where `MADV_DONTNEED` makes it behave.

#[cfg(target_os = "macos")]
#[global_allocator]
static GLOBAL: std::alloc::System = std::alloc::System;

#[cfg(not(target_os = "macos"))]
#[global_allocator]
static GLOBAL: rustfs_mimalloc::MiMalloc = rustfs_mimalloc::MiMalloc;

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tracing_appender::non_blocking::{NonBlocking, WorkerGuard};
use tracing_subscriber::fmt::writer::{BoxMakeWriter, MakeWriterExt};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

static LOG_GUARDS: OnceLock<Vec<WorkerGuard>> = OnceLock::new();

#[derive(Debug, Default, Eq, PartialEq)]
struct LogOutputs {
    stdout: bool,
    log_file: Option<PathBuf>,
    exit_when_idle: bool,
    service: bool,
    home: Option<PathBuf>,
}

/// What the command line asks `ox` to run.
#[derive(Debug, Eq, PartialEq)]
enum Command {
    Serve(LogOutputs),
    Acp(Option<String>, LogOutputs),
}

const USAGE: &str = "usage: ox [flags] | ox serve [flags] | ox acp [flags]";

fn parse_command<I, S>(args: I) -> Result<Command>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut args = args.into_iter();
    let Some(first) = args.next() else {
        return Ok(Command::Serve(LogOutputs::default()));
    };
    match first.as_ref() {
        "serve" => Ok(Command::Serve(parse_server_args(args)?)),
        "acp" => {
            let (explicit_base, outputs) = parse_acp_args(args)?;
            Ok(Command::Acp(explicit_base, outputs))
        }
        flag if flag.starts_with('-') => {
            let server_args = std::iter::once(first).chain(args);
            Ok(Command::Serve(parse_server_args(server_args)?))
        }
        other => anyhow::bail!("unknown subcommand `{other}`; {USAGE}"),
    }
}

fn parse_server_args<I, S>(args: I) -> Result<LogOutputs>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut outputs = LogOutputs::default();
    let mut stdout_flag = None;
    let mut args = args.into_iter();
    while let Some(argument) = args.next() {
        match argument.as_ref() {
            "--log-file" => {
                let Some(path) = args.next() else {
                    anyhow::bail!("--log-file needs a path argument");
                };
                if path.as_ref().starts_with('-') {
                    anyhow::bail!("--log-file needs a path argument");
                }
                outputs.log_file = Some(PathBuf::from(path.as_ref()));
            }
            "--home" => {
                let path = args.next().context("--home needs a data directory")?;
                anyhow::ensure!(outputs.home.is_none(), "duplicate --home");
                let path = PathBuf::from(path.as_ref());
                anyhow::ensure!(path.is_absolute(), "--home requires an absolute path");
                outputs.home = Some(path);
            }
            "--exit-when-idle" => outputs.exit_when_idle = true,
            "--service" => outputs.service = true,
            "--stdout" => set_stdout_flag(&mut outputs, &mut stdout_flag, true)?,
            "--no-stdout" => set_stdout_flag(&mut outputs, &mut stdout_flag, false)?,
            other => anyhow::bail!("unknown argument `{other}`"),
        }
    }
    if outputs.home.is_some() {
        anyhow::ensure!(!outputs.service, "--home cannot be used with --service");
        anyhow::ensure!(outputs.log_file.is_none(), "--home uses its own log file");
    }
    Ok(outputs)
}

fn parse_acp_args<I, S>(args: I) -> Result<(Option<String>, LogOutputs)>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut explicit_base = None;
    let mut outputs = LogOutputs::default();
    let mut args = args.into_iter();
    while let Some(argument) = args.next() {
        match argument.as_ref() {
            "--server" => {
                let Some(url) = args.next() else {
                    anyhow::bail!("ox acp: --server needs a URL argument");
                };
                explicit_base = Some(url.as_ref().to_owned());
            }
            "--log-file" => {
                let Some(path) = args.next() else {
                    anyhow::bail!("ox acp: --log-file needs a path argument");
                };
                if path.as_ref().starts_with('-') {
                    anyhow::bail!("ox acp: --log-file needs a path argument");
                }
                outputs.log_file = Some(PathBuf::from(path.as_ref()));
            }
            "--no-stdout" => outputs.stdout = false,
            "--stdout" => anyhow::bail!(
                "ACP stdout is reserved for NDJSON; use --log-file or the default stderr logs"
            ),
            other => anyhow::bail!("ox acp: unknown argument `{other}`"),
        }
    }
    Ok((explicit_base, outputs))
}

fn set_stdout_flag(
    outputs: &mut LogOutputs,
    previous: &mut Option<bool>,
    enabled: bool,
) -> Result<()> {
    if previous
        .replace(enabled)
        .is_some_and(|previous| previous != enabled)
    {
        anyhow::bail!("cannot combine --stdout and --no-stdout");
    }
    outputs.stdout = enabled;
    Ok(())
}

fn split_log_path(path: &Path) -> (PathBuf, String) {
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("ox.log")
        .to_owned();
    (directory.to_owned(), filename)
}

fn rolling_log_writer(path: &Path) -> Result<(NonBlocking, WorkerGuard)> {
    let (directory, filename) = split_log_path(path);
    let appender = tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix(filename)
        .build(&directory)
        .with_context(|| format!("failed to open log file `{}`", path.display()))?;
    Ok(tracing_appender::non_blocking(appender))
}

/// Load `~/.ox/ox.toml`.
fn load_config() -> Result<ox::config::Config> {
    ox::config::Config::load()
}

fn load_service() -> Result<(
    ox_server::service::ServiceConfig,
    ox_server::service::ServicePaths,
)> {
    let home = ox_core::config::user_home();
    let config_dir = std::env::var_os("OPENCODE_CONFIG_DIR");
    let config_dir = config_dir.as_deref().map(Path::new);
    let xdg_config = std::env::var_os("XDG_CONFIG_HOME");
    let xdg_config = xdg_config.as_deref().map(Path::new);
    let xdg_state = std::env::var_os("XDG_STATE_HOME");
    let xdg_state = xdg_state.as_deref().map(Path::new);
    let channel = std::env::var("OPENCODE_CHANNEL").unwrap_or_else(|_| "latest".to_owned());
    let paths = ox_server::service::service_paths_for_process(
        &home, config_dir, xdg_config, xdg_state, &channel,
    );
    let config = ox_server::service::load_or_create_config(
        &paths.config_path,
        ox_server::service::default_port(&channel),
    )
    .with_context(|| {
        format!(
            "failed to load service config {}",
            paths.config_path.display()
        )
    })?;
    Ok((config, paths))
}

fn serve_options(outputs: &LogOutputs) -> ox::ServeOptions {
    ox::ServeOptions {
        exit_when_idle: outputs.exit_when_idle,
        ..ox::ServeOptions::default()
    }
}

fn main() -> Result<()> {
    let mut command = parse_command(std::env::args().skip(1))?;
    if let Command::Serve(outputs) = &mut command
        && let Some(path) = &outputs.home
    {
        let path = prepare_home(path)?;
        ox_schema::paths::set_ox_home(path.clone())
            .map_err(|_| anyhow::anyhow!("OX data directory already initialized"))?;
        outputs.log_file = Some(path.join("ox.log"));
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run_command(command))
}

// A dedicated development data root, not a security sandbox.
fn prepare_home(path: &Path) -> Result<PathBuf> {
    prepare_home_with_default(path, &ox_schema::paths::default_ox_home())
}

const HOME_MARKER: &str = ".ox-development-home";
const HOME_MARKER_CONTENT: &[u8] = b"ox-development-home-v1\n";

fn prepare_home_with_default(path: &Path, default: &Path) -> Result<PathBuf> {
    use std::io::{Read, Write};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
    anyhow::ensure!(
        path.is_absolute()
            && !path
                .components()
                .any(|c| c == std::path::Component::ParentDir),
        "--home needs an absolute directory without '..'"
    );
    let parent = path
        .parent()
        .context("--home needs a parent directory")?
        .canonicalize()?;
    let path = parent.join(path.file_name().context("--home needs a directory name")?);
    let canonical_default = match default.canonicalize() {
        Ok(path) => path,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => default
            .parent()
            .context("default OX parent missing")?
            .canonicalize()?
            .join(default.file_name().context("default OX name missing")?),
        Err(e) => return Err(e.into()),
    };
    for production in [default, canonical_default.as_path()] {
        anyhow::ensure!(
            !path.starts_with(production) && !production.starts_with(&path),
            "--home must be separate from the default OX directory"
        );
    }
    // SAFETY: geteuid has no arguments or memory preconditions.
    let uid = unsafe { libc::geteuid() };
    let fresh = match std::fs::DirBuilder::new().mode(0o700).create(&path) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => false,
        Err(e) => return Err(e.into()),
    };
    let meta = std::fs::symlink_metadata(&path)?;
    anyhow::ensure!(
        meta.is_dir() && meta.uid() == uid && meta.mode() & 0o777 == 0o700,
        "--home must be a private owned directory, not a symlink"
    );
    let marker = path.join(HOME_MARKER);
    if fresh {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&marker)?
            .write_all(HOME_MARKER_CONTENT)?;
    } else {
        let meta = std::fs::symlink_metadata(&marker).context("--home is not initialized by OX")?;
        anyhow::ensure!(
            meta.is_file()
                && meta.uid() == uid
                && meta.mode() & 0o777 == 0o600
                && meta.nlink() == 1,
            "invalid --home marker"
        );
        let mut bytes = Vec::new();
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&marker)?
            .take((HOME_MARKER_CONTENT.len() + 1) as u64)
            .read_to_end(&mut bytes)?;
        anyhow::ensure!(
            bytes == HOME_MARKER_CONTENT,
            "invalid --home marker contents"
        );
        // Refuse existing link aliases throughout the dedicated tree. This is
        // a startup check, not protection against concurrent modifications.
        let mut dirs = vec![path.clone()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir)? {
                let entry = entry?;
                let meta = std::fs::symlink_metadata(entry.path())?;
                anyhow::ensure!(
                    meta.uid() == uid
                        && !meta.file_type().is_symlink()
                        && (meta.is_dir() || meta.nlink() == 1),
                    "unsafe entry in --home: {}",
                    entry.path().display()
                );
                if meta.is_dir() {
                    dirs.push(entry.path());
                }
            }
        }
    }
    Ok(path)
}

async fn run_command(command: Command) -> Result<()> {
    match command {
        Command::Acp(explicit_base, outputs) => {
            if let Some(base) = &explicit_base {
                ox::acp::validate_base(base)?;
            }
            init_tracing(&outputs, true)?;
            let config = load_config()?;
            ox::acp::run(explicit_base, config).await
        }
        Command::Serve(outputs) => {
            init_tracing(&outputs, false)?;
            let mut config = load_config()?;
            if outputs.home.is_some() {
                config.db_path = ox_schema::paths::ox_home().join("ox.db");
                config.listen = "127.0.0.1:0".to_owned();
            }
            if outputs.service {
                let (service, paths) = load_service()?;
                let idle = outputs
                    .exit_when_idle
                    .then_some(ox::ServeOptions::default().grace);
                return ox::run_service(config, service, paths.registration_path, idle).await;
            }
            tracing::info!(
                listen = %config.listen,
                db = %config.db_path.display(),
                providers = config.llm.providers.len(),
                models = config.llm.models.len(),
                "starting ox"
            );
            ox::run_with(config, serve_options(&outputs)).await
        }
    }
}

fn init_tracing(outputs: &LogOutputs, acp: bool) -> Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let mut guards = Vec::new();
    let mut writer = if acp {
        Some(BoxMakeWriter::new(std::io::stderr))
    } else if outputs.stdout {
        Some(BoxMakeWriter::new(std::io::stdout))
    } else {
        None
    };

    // Server mode logs to ~/.ox/ox.log by default. ACP keeps stderr unless
    // --log-file is explicit because its stdout is reserved for NDJSON.
    let log_file = outputs
        .log_file
        .clone()
        .or_else(|| (!acp).then(ox_schema::paths::server_log_path));
    if let Some(path) = &log_file {
        let (file_writer, guard) = rolling_log_writer(path)?;
        guards.push(guard);
        let file_writer = BoxMakeWriter::new(file_writer);
        writer = Some(match writer {
            Some(writer) => BoxMakeWriter::new(writer.and(file_writer)),
            None => file_writer,
        });
    }

    let subscriber = tracing_subscriber::registry().with(filter);
    if let Some(writer) = writer {
        subscriber
            .with(tracing_subscriber::fmt::layer().with_writer(writer))
            .try_init()
            .context("failed to initialize tracing")?;
    } else {
        subscriber
            .try_init()
            .context("failed to initialize tracing")?;
    }
    LOG_GUARDS
        .set(guards)
        .map_err(|_| anyhow::anyhow!("tracing guards already initialized"))?;
    Ok(())
}

#[cfg(test)]
mod home_tests {
    use super::*;

    #[test]
    fn configured_home_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let default = ox_schema::paths::default_ox_home();
        assert_eq!(ox::config::Config::default_path(), default.join("ox.toml"));
        let root = prepare_home_with_default(&tmp.path().join("dev"), &tmp.path().join("default"))
            .unwrap();
        ox_schema::paths::set_ox_home(root.clone()).unwrap();
        assert_eq!(ox::config::Config::default_path(), root.join("ox.toml"));
        assert_eq!(ox::config::Config::default().db_path, root.join("ox.db"));
        assert_eq!(ox_schema::paths::server_log_path(), root.join("ox.log"));
        let opts = serve_options(&LogOutputs::default());
        assert_eq!(opts.socket_path, root.join("run/ox.sock"));
        assert_eq!(opts.rpc_socket_path, root.join("run/ox-rpc.sock"));
        assert_eq!(opts.lock_path, root.join("run/ox.lock"));
        assert_eq!(ox_schema::paths::default_ox_home(), default);
    }

    #[test]
    fn private_home_reuse() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let tmp = tempfile::tempdir().unwrap();
        let default = tmp.path().join("production");
        let path = tmp.path().join("dev");
        let prepared = prepare_home_with_default(&path, &default).unwrap();
        std::fs::write(prepared.join("data"), b"preserved").unwrap();
        assert_eq!(
            prepare_home_with_default(&path, &default).unwrap(),
            prepared
        );
        assert_eq!(std::fs::read(prepared.join("data")).unwrap(), b"preserved");
        assert!(prepare_home_with_default(&path, &path).is_err());
        assert!(prepare_home_with_default(&path, &path.join("production")).is_err());
        let alias = tmp.path().join("alias");
        symlink(&prepared, &alias).unwrap();
        assert!(prepare_home_with_default(&alias, &default).is_err());
        symlink(&default, prepared.join("linked")).unwrap();
        assert!(prepare_home_with_default(&path, &default).is_err());
        std::fs::remove_file(prepared.join("linked")).unwrap();
        std::fs::set_permissions(&prepared, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(prepare_home_with_default(&path, &default).is_err());
    }

    #[test]
    fn rejects_unmarked_and_invalid_marker() {
        use std::os::unix::fs::{DirBuilderExt, symlink};
        let tmp = tempfile::tempdir().unwrap();
        let default = tmp.path().join("production");
        let path = tmp.path().join("dev");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        assert!(prepare_home_with_default(&path, &default).is_err());
        std::fs::remove_dir(&path).unwrap();
        prepare_home_with_default(&path, &default).unwrap();
        let marker = path.join(HOME_MARKER);
        std::fs::write(&marker, b"wrong").unwrap();
        assert!(prepare_home_with_default(&path, &default).is_err());
        std::fs::remove_file(&marker).unwrap();
        symlink(tmp.path().join("missing"), &marker).unwrap();
        assert!(prepare_home_with_default(&path, &default).is_err());
    }

    #[test]
    fn home_arguments() {
        for args in [
            vec!["--home", "/tmp/ox-dev"],
            vec!["serve", "--home", "/tmp/ox-dev"],
        ] {
            let Command::Serve(opts) = parse_command(args).unwrap() else {
                panic!("expected serve")
            };
            assert_eq!(opts.home, Some(PathBuf::from("/tmp/ox-dev")));
        }
        for args in [
            vec!["--home"],
            vec!["--home", "relative"],
            vec!["--home", "/tmp/dev", "--service"],
            vec!["acp", "--home", "/tmp/dev"],
            vec!["--home", "/tmp/dev", "--log-file", "/tmp/log"],
        ] {
            assert!(parse_command(args).is_err());
        }
    }
}
