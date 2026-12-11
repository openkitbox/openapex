//! `ox-tui` — fullscreen terminal client for ox, rendered with nsh.
//!
//! Usage: ox-tui [--session <id>] [--directory <dir>]

use anyhow::{Context, Result};
use nsh_engine::HostChannel;
use nsh_platform_tui::{AppOptions, AppView, Input, Modifiers, run_app};
use ox_tui::components::app_root;
use ox_tui::host::Host;
use ox_tui::transport::RpcClient;
use ratatui_core::terminal::Terminal;
use ratatui_crossterm::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui_crossterm::crossterm::execute;
use ratatui_crossterm::crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use serde_json::json;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use tokio::sync::mpsc;

fn main() -> ExitCode {
    match real_main() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ox-tui: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn args() -> Result<(Option<String>, Option<String>)> {
    let mut session = None;
    let mut directory = None;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--session" => session = Some(it.next().context("--session needs an id")?),
            "--directory" | "-d" => {
                directory = Some(it.next().context("--directory needs a path")?)
            }
            "--help" | "-h" => {
                println!("ox-tui [--session <id>] [--directory <dir>]");
                std::process::exit(0);
            }
            other => anyhow::bail!("ox-tui: unknown argument `{other}`"),
        }
    }
    Ok((session, directory))
}

fn key_name(code: &KeyCode) -> String {
    match code {
        KeyCode::Char(c) => c.to_string(),
        KeyCode::Enter => "Enter".into(),
        KeyCode::Esc => "Escape".into(),
        KeyCode::Tab | KeyCode::BackTab => "Tab".into(),
        KeyCode::Backspace => "Backspace".into(),
        KeyCode::Delete => "Delete".into(),
        KeyCode::Insert => "Insert".into(),
        KeyCode::Home => "Home".into(),
        KeyCode::End => "End".into(),
        KeyCode::PageUp => "PageUp".into(),
        KeyCode::PageDown => "PageDown".into(),
        KeyCode::Left => "ArrowLeft".into(),
        KeyCode::Right => "ArrowRight".into(),
        KeyCode::Up => "ArrowUp".into(),
        KeyCode::Down => "ArrowDown".into(),
        KeyCode::F(n) => format!("F{n}"),
        _ => "Unidentified".into(),
    }
}

fn modifiers(flags: KeyModifiers) -> Modifiers {
    Modifiers {
        ctrl: flags.contains(KeyModifiers::CONTROL),
        alt: flags.contains(KeyModifiers::ALT),
        shift: flags.contains(KeyModifiers::SHIFT),
        cmd: flags.contains(KeyModifiers::SUPER),
        alt_graph: false,
    }
}

fn rpc_socket_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".ox/run/ox-rpc.sock")
}

fn real_main() -> Result<()> {
    let (session_opt, directory_opt) = args()?;
    let directory = directory_opt.unwrap_or_else(|| {
        std::env::current_dir()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    });

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    let (client, session_id) = runtime.block_on(async {
        let socket = rpc_socket_path();
        let client = RpcClient::connect(&socket, &directory).await?;
        let session_id = match session_opt {
            Some(id) => id,
            None => {
                let created = client
                    .call("session.create", json!({ "title": "ox-tui" }))
                    .await?;
                created
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .context("session.create result has no id")?
                    .to_owned()
            }
        };
        Ok::<_, anyhow::Error>((Arc::new(client), session_id))
    })?;

    let host_channel = HostChannel::new();
    let host = Host::new(host_channel.clone(), session_id.clone());

    // Component -> RPC calls. Handlers run on the engine thread and must be
    // quick: hand the work to the async loop through this channel.
    let (calls_tx, mut calls_rx) = mpsc::unbounded_channel::<(String, serde_json::Value)>();
    let submit_tx = calls_tx.clone();
    host_channel.handle("ox.submit", move |call| {
        let text = call
            .data()
            .get("text")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let _ = submit_tx.send(("submit".into(), json!({ "text": text })));
        call.resolve(json!({ "ok": true }));
    });
    let quit_tx = calls_tx.clone();
    host_channel.handle("ox.quit", move |call| {
        let _ = quit_tx.send(("quit".into(), json!({})));
        call.resolve(json!({ "ok": true }));
    });

    // RPC events -> nsh host events.
    let event_host = host.clone();
    let event_client = client.clone();
    runtime.spawn(async move {
        let mut stream = match event_client.subscribe(event_host.session_id(), -1).await {
            Ok(stream) => stream,
            Err(error) => {
                tracing::warn!(%error, "event subscribe failed");
                return;
            }
        };
        loop {
            match stream.next().await {
                Ok(Some(frame)) => {
                    let _ = event_host.publish_frame(&frame);
                }
                Ok(None) => break,
                Err(error) => {
                    tracing::warn!(%error, "event stream error");
                    break;
                }
            }
        }
    });

    // The async loop drains component calls into RPC.
    let call_client = client.clone();
    let call_session = session_id.clone();
    runtime.spawn(async move {
        while let Some((name, data)) = calls_rx.recv().await {
            match name.as_str() {
                "submit" => {
                    let text = data
                        .get("text")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("");
                    let _ = Host::submit(&call_client, &call_session, text).await;
                }
                "quit" => break,
                _ => {}
            }
        }
    });

    // Terminal setup belongs to the host, not the nsh surface.
    let mut stdout = io::stdout();
    enable_raw_mode()?;
    execute!(
        stdout,
        event::EnableMouseCapture,
        event::PushKeyboardEnhancementFlags(
            event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
        )
    )?;
    let backend = ratatui_crossterm::CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut options = AppOptions::default();
    options.host = host_channel.clone();
    let mut view = AppView::new(options);
    view.load(app_root())?;

    let result = run_app(&mut terminal, &mut view, |wait| {
        if event::poll(wait)? {
            match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    // Quit is the embedder's decision, not the surface's.
                    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                    if (ctrl && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('q')))
                        || (!ctrl && key.code == KeyCode::Char('q'))
                    {
                        return Ok(nsh_platform_tui::RunEvent::Exit);
                    }
                    let input = Input::Key {
                        key: key_name(&key.code),
                        modifiers: modifiers(key.modifiers),
                        release: false,
                    };
                    return Ok(nsh_platform_tui::RunEvent::Input(input));
                }
                Event::Paste(text) => {
                    return Ok(nsh_platform_tui::RunEvent::Input(Input::Paste(text)));
                }
                Event::Resize(_, _) => return Ok(nsh_platform_tui::RunEvent::Redraw),
                _ => return Ok(nsh_platform_tui::RunEvent::Idle),
            }
        }
        Ok(nsh_platform_tui::RunEvent::Idle)
    });

    let _ = execute!(
        io::stdout(),
        event::PopKeyboardEnhancementFlags,
        event::DisableMouseCapture
    );
    let _ = disable_raw_mode();
    result?;
    runtime.shutdown_background();
    Ok(())
}
