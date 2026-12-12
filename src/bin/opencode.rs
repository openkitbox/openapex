//! `opencode` — the terminal client that attaches to the local ox service.
//!
//! It uses the service the server registered, starting one when nothing
//! answers, and runs the embedded upstream `cli-rs` TUI on top of it. Only
//! `ox_client` is linked here, so the server stack stays in `opencode-rs`.

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use ox_client::TuiOptions;

/// What the command line asks for; running the TUI unless a flag asks otherwise.
#[derive(Debug, Eq, PartialEq)]
enum Command {
    Run,
    Help,
    Version,
}

/// A parsed command line: what to do, and where the TUI should connect.
#[derive(Debug)]
struct Invocation {
    command: Command,
    options: TuiOptions,
}

const USAGE: &str = "usage: opencode [--server <url>] [--directory <dir>]\n       opencode (-h|--help) | (-V|--version)";

const HELP: &str = "\
usage: opencode [--server <url>] [--directory <dir>]
       opencode (-h|--help) | (-V|--version)

The client attaches to the service the server registered, starting one when
nothing answers. --server skips that lookup and needs the server's password in
OPENCODE_PASSWORD. --directory opens the given directory instead of the working
directory.";

fn main() -> ExitCode {
    let invocation = match arguments() {
        Ok(invocation) => invocation,
        Err(error) => {
            eprintln!("opencode: {error}");
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match invocation.command {
        Command::Help => {
            println!("{HELP}");
            ExitCode::SUCCESS
        }
        Command::Version => {
            println!("opencode {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Command::Run => match ox_client::run(invocation.options) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("opencode: {error:#}");
                ExitCode::FAILURE
            }
        },
    }
}

/// The process arguments as text, then parsed.
///
/// A non-UTF-8 argument is a usage error, not the panic `std::env::args` would
/// raise.
fn arguments() -> Result<Invocation> {
    let args = std::env::args_os()
        .skip(1)
        .map(|argument| {
            argument.into_string().map_err(|argument| {
                anyhow::anyhow!(
                    "argument is not valid UTF-8: {}",
                    argument.to_string_lossy()
                )
            })
        })
        .collect::<Result<Vec<String>>>()?;
    parse(args)
}

fn parse<I, S>(args: I) -> Result<Invocation>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut options = TuiOptions::default();
    let mut args = args.into_iter();
    while let Some(argument) = args.next() {
        match argument.as_ref() {
            "--server" => options.server = Some(value(&mut args, "--server")?),
            "--directory" => {
                options.directory = Some(PathBuf::from(value(&mut args, "--directory")?));
            }
            "-h" | "--help" => {
                return Ok(Invocation {
                    command: Command::Help,
                    options,
                });
            }
            "-V" | "--version" => {
                return Ok(Invocation {
                    command: Command::Version,
                    options,
                });
            }
            other => anyhow::bail!("unknown argument `{other}`"),
        }
    }
    Ok(Invocation {
        command: Command::Run,
        options,
    })
}

/// The value that follows `flag`: it has to be there, and a following flag is a
/// missing value rather than a value that happens to start with a dash.
fn value<I, S>(args: &mut I, flag: &str) -> Result<String>
where
    I: Iterator<Item = S>,
    S: AsRef<str>,
{
    let Some(value) = args.next() else {
        anyhow::bail!("{flag} needs a value");
    };
    let value = value.as_ref();
    anyhow::ensure!(!value.starts_with('-'), "{flag} needs a value");
    Ok(value.to_owned())
}
