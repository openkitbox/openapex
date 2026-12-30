//! `POST /api/location/reload`: re-read `ox.toml` and hot-swap the services
//! derived from it (upstream `location.reload`).
//!
//! **Hot keys** (rebuilt on every reload): the whole LLM section
//! (`[providers]`, `[models]`, `context_caps`, `default_model`) becomes a new
//! `EndpointRouter` plus a pre-warmed `ModelCatalog` (unchanged ACP provider
//! configs reuse the running `AcpHub`, while changed ACP configs drain active
//! turns before retiring the old hub); `[mcp]` becomes a new `Hub` plus the
//! MCP tools in a rebuilt `ToolRegistry`.
//!
//! **Pinned keys** (kept at the running value, with a `warn!` naming each):
//! `listen`, `db_path`, `event_heartbeat_ms`, `[events]`, `[sessions]`, `[turn]`,
//! `[subagent]`, `[magic_context]` (see `Config::pin_restart_only`).
//!
//! Everything is built inside `Live::replace`, so concurrent reloads
//! serialize and each starts from the previous generation. Any failure (bad
//! TOML, every model endpoint down) leaves the running services untouched.
//! A new registry is the old one minus the MCP tools the old hub registered
//! (`Hub::tool_names`, recorded by `register_mcp_tools` from what it really
//! registered, never from what merely collided with a builtin) plus the new
//! hub's tools, so builtins are never removed.
//!
//! Known deviations from upstream: a failed reload keeps the old services
//! (upstream has already invalidated them); pending forms are not cancelled;
//! refresh events are stamped with the requesting directory only.

use std::collections::BTreeSet;
use std::sync::Arc;

use anyhow::{Context, Result};
use ox_core::config::Config;
use ox_engine::runner::ServiceSet;
use serde_json::{Value, json};

use crate::api::AppState;
use crate::{ChatAndCatalog, apply_credentials, build_chat_and_catalog, register_mcp_tools};

enum ConfigSource<'a> {
    Disk,
    Bytes(&'a [u8]),
}

/// Reload the configuration from disk (strict: fails closed if `ox.toml` is
/// missing or unreadable) and swap the services; on success announce the
/// change to clients of `directory`.
pub(crate) async fn run(state: &AppState, directory: &str) -> Result<()> {
    run_with_source(state, directory, ConfigSource::Disk).await
}

/// Reload the configuration from already-read bytes (eliminating double-read
/// TOCTOU in the config watcher) and swap the services; on success announce
/// the change to clients of `directory`.
pub(crate) async fn run_with_bytes(state: &AppState, directory: &str, raw: &[u8]) -> Result<()> {
    run_with_source(state, directory, ConfigSource::Bytes(raw)).await
}

async fn run_with_source(
    state: &AppState,
    directory: &str,
    source: ConfigSource<'_>,
) -> Result<()> {
    // The config load runs inside the gate, so a reload that reads later always
    // installs later and pins against the generation it replaces.
    let mut was: BTreeSet<String> = BTreeSet::new();
    let mut candidate_acp: Option<Arc<ox_acp_client::AcpHub>> = None;
    let mut retired_acp: Option<Arc<ox_acp_client::AcpHub>> = None;
    let mut candidate_mcp: Option<Arc<ox_mcp::Hub>> = None;
    let was_slot = &mut was;
    let candidate_acp_slot = &mut candidate_acp;
    let retired_acp_slot = &mut retired_acp;
    let candidate_mcp_slot = &mut candidate_mcp;
    let outcome = state
        .live
        .replace(|old| async move {
            let next = match source {
                ConfigSource::Disk => {
                    let raw = tokio::fs::read(&state.config_path)
                        .await
                        .with_context(|| format!("read config {}", state.config_path.display()))?;
                    Config::parse_from_bytes(state.config_path.clone(), &raw)
                        .with_context(|| format!("reload {}", state.config_path.display()))?
                }
                ConfigSource::Bytes(raw) => {
                    Config::parse_from_bytes(state.config_path.clone(), raw)
                        .with_context(|| format!("reload {}", state.config_path.display()))?
                }
            };
            let config_path_display = state.config_path.display().to_string();
            let mut next = tokio::task::spawn_blocking(move || {
                let mut next = next;
                next.attach_privacy()?;
                Ok::<Config, anyhow::Error>(next)
            })
            .await
            .context("join privacy reload task")?
            .with_context(|| format!("reload privacy {config_path_display}"))?;
            // Keys `/connect` stored live in the database, not in `ox.toml`, so
            // every reload re-reads them before the transport is rebuilt —
            // otherwise a hot reload would forget a provider connected in this
            // process' lifetime.
            apply_credentials(&state.db, &mut next).await?;
            for name in next.pin_restart_only(&old.config) {
                tracing::warn!(
                    key = name,
                    "config key requires a restart; keeping the running value"
                );
            }
            let reuse_acp = next.llm.acp_providers == old.config.llm.acp_providers;
            let ChatAndCatalog {
                chat,
                acp,
                model_catalog,
            } = build_chat_and_catalog(
                &next,
                state.directory.clone(),
                state.runner.acp_permission_bridge() as Arc<dyn ox_acp_client::PermissionHandler>,
                reuse_acp.then(|| Arc::clone(&old.acp)),
            )?;
            if !reuse_acp {
                if let Err(hub) = state.runtime.own_acp_hub(Arc::clone(&acp)) {
                    hub.shutdown().await;
                    anyhow::bail!("server is shutting down");
                }
                *candidate_acp_slot = Some(Arc::clone(&acp));
            }
            model_catalog.refresh().await?;
            let mcp = state.runtime.new_hub();
            *candidate_mcp_slot = Some(Arc::clone(&mcp));
            let stale = old.mcp.tool_names();
            let stale: Vec<&str> = stale.iter().map(String::as_str).collect();
            let mut tools = old.tools.without(&stale);
            register_mcp_tools(&mcp, &next.mcp, &state.directory, &mut tools).await;
            *was_slot = old.mcp.servers().into_iter().map(|s| s.name).collect();
            if !reuse_acp {
                *retired_acp_slot = Some(Arc::clone(&old.acp));
            }
            Ok(ServiceSet {
                config: Arc::new(next),
                chat,
                model_catalog,
                mcp,
                acp,
                tools: Arc::new(tools),
                embedder: old.embedder.clone(),
            })
        })
        .await;

    let after = match outcome {
        Ok(after) => after,
        Err(error) => {
            if let Some(acp) = candidate_acp {
                acp.shutdown().await;
                state.runtime.remove_acp_hub(&acp);
            }
            if let Some(mcp) = candidate_mcp
                && let Err(cleanup_error) = mcp.shutdown().await
            {
                tracing::warn!(
                    error = %cleanup_error,
                    "reload candidate MCP hub cleanup failed"
                );
            }
            return Err(error);
        }
    };

    if let Some(retired) = retired_acp
        && !Arc::ptr_eq(&retired, &after.acp)
    {
        retired.begin_drain();
        let active_turns = retired.active_turns();
        if active_turns == 0 {
            retired.shutdown().await;
            state.runtime.remove_acp_hub(&retired);
        } else {
            tracing::info!(
                active_turns,
                "deferring retired ACP hub shutdown until active turns finish"
            );
            let runtime = Arc::clone(&state.runtime);
            tokio::spawn(async move {
                retired.drain_and_shutdown().await;
                runtime.remove_acp_hub(&retired);
            });
        }
    }
    announce(state, directory, &was, &after);
    if let Err(error) = crate::api::mcp_events::restart(state).await {
        tracing::warn!(%error, "MCP event subscription rebuild failed");
    }
    Ok(())
}

/// Ephemeral refresh frames (never persisted), stamped with the requesting
/// directory. `config.updated`, `command.updated`, `skill.updated` and
/// `agent.updated` are not sent: that data does not derive from `ox.toml`.
fn announce(
    state: &AppState,
    directory: &str,
    was: &BTreeSet<String>,
    after: &ox_engine::runner::Services,
) {
    let bus = &state.bus;
    let emit = |kind: &str, data: Value| bus.broadcast_ephemeral(kind, data, Some(directory));
    emit("location.shutdown", json!({}));
    emit("provider.updated", json!({}));
    emit("model.updated", json!({}));
    let now: BTreeSet<String> = after.mcp.servers().into_iter().map(|s| s.name).collect();
    for name in now.union(was) {
        emit("mcp.status.changed", json!({ "server": name }));
    }
    for name in &now {
        emit("mcp.resources.changed", json!({ "server": name }));
    }
}
