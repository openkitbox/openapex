//! `ox-tui` — fx-style inline/scrollback coding-agent client for ox.
//!
//! Typical use inside a rex terminal (rex keeps the conversation in its
//! scrollback and can restore it after a restart once an OSC 7577 resume
//! rule trusts this binary):
//!
//! ```text
//! ox-tui [--session <id>] [--directory <dir>]
//! ```

use std::process::ExitCode;

fn main() -> ExitCode {
    match real_main() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ox-tui: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn real_main() -> anyhow::Result<()> {
    let mut session = None;
    let mut directory = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--session" => session = args.next(),
            "--directory" | "-d" => directory = args.next(),
            "--help" | "-h" => {
                println!("ox-tui [--session <id>] [--directory <dir>]");
                return Ok(());
            }
            other => anyhow::bail!("ox-tui: unknown argument `{other}`"),
        }
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(ox_tui::app::run(ox_tui::app::Options {
        session,
        directory,
    }));
    // `run()` owns every scoped guard (terminal reset and any server it
    // spawned) and has already dropped them. The stdin reader blocks in
    // `spawn_blocking` on an open tty; a normal Runtime drop waits for that
    // task forever, so quit would emit the reset but never exit. Shut the
    // runtime down without waiting for the detached reader.
    runtime.shutdown_background();
    result
}
