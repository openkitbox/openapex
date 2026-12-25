//! Alma desktop/web/mobile protocol compatibility layer over `ox`.
//!
//! Translates Alma's REST + WebSocket contracts (`/api/health`, `/api/threads`,
//! `/api/models`, `/api/providers`, `/api/workspaces`, `/api/skills`,
//! `/api/handoff/tool-approvals`, `/ws/threads`, `/ws/handoff/tool-approvals`)
//! directly onto `ox-server::api::AppState` without duplicating sessions,
//! execution, tools, or permissions.

pub mod bridge;
pub mod routes;
pub mod store;
pub mod types;
pub mod ws;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use salvo::cors::Cors;
use salvo::http::Method;
use salvo::prelude::*;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use ox_server::api::AppState;

use crate::bridge::StreamHub;
use crate::store::SettingsStore;

/// Shared state injected into every `ox-alma` HTTP/WebSocket handler.
#[derive(Clone)]
pub struct AlmaState {
    pub app: AppState,
    pub hub: Arc<StreamHub>,
    pub settings: Arc<SettingsStore>,
}

impl AlmaState {
    /// Construct [`AlmaState`] backed by an existing `ox` [`AppState`].
    #[must_use]
    pub fn new(app: AppState, settings_path: Option<PathBuf>) -> Self {
        Self {
            app,
            hub: StreamHub::new(),
            settings: Arc::new(SettingsStore::load(settings_path)),
        }
    }
}

/// Reject all HTTP/WS admissions once the server composition begins shutting down.
#[handler]
async fn reject_when_closing(depot: &mut Depot, res: &mut Response, ctrl: &mut FlowCtrl) {
    let Some(alma) = routes::state(depot, res) else {
        ctrl.skip_rest();
        return;
    };
    if alma.app.is_closing() {
        ox_server::api::render_closing_response(res);
        ctrl.skip_rest();
    }
}

/// Enforce the managed-service Basic auth policy shared with `ox-server`.
#[handler]
async fn authenticate_service(
    req: &mut Request,
    depot: &mut Depot,
    res: &mut Response,
    ctrl: &mut FlowCtrl,
) {
    let Some(alma) = routes::state(depot, res) else {
        ctrl.skip_rest();
        return;
    };
    if ox_server::api::service_auth_allowed(req, alma.app.service_password.as_deref()) {
        return;
    }
    ox_server::api::render_service_unauthorized(res);
    ctrl.skip_rest();
}

/// Build the complete Salvo router serving Alma's REST and WebSocket endpoints.
#[must_use]
pub fn build_router(state: AlmaState) -> Router {
    let cors = Cors::new()
        .allow_origin(salvo::cors::Any)
        .allow_methods(vec![
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers(salvo::cors::Any)
        .into_handler();

    Router::new()
        .hoop(cors)
        .hoop(affix_state::inject(state))
        .hoop(reject_when_closing)
        .hoop(authenticate_service)
        .push(api_router())
        .push(ws_router())
}

fn api_router() -> Router {
    Router::with_path("api")
        // Health
        .push(Router::with_path("health").get(routes::health::get_health))
        // Catalog: models, providers, settings, skills, MCP
        .push(Router::with_path("models").get(routes::catalog::get_models))
        .push(Router::with_path("providers").get(routes::catalog::get_providers))
        .push(
            Router::with_path("settings")
                .get(routes::catalog::get_settings)
                .put(routes::catalog::put_settings),
        )
        .push(Router::with_path("tool-model").get(routes::catalog::get_tool_model))
        .push(
            Router::with_path("skills")
                .get(routes::catalog::get_skills)
                .push(Router::with_path("{id}").get(routes::catalog::get_skill_by_id)),
        )
        .push(Router::with_path("mcp-servers").get(routes::catalog::get_mcp_servers))
        .push(
            Router::with_path("mcp-client")
                .push(Router::with_path("resources").get(routes::catalog::get_mcp_resources)),
        )
        // Threads (sessions)
        .push(
            Router::with_path("threads")
                .get(routes::threads::list_threads)
                .post(routes::threads::create_thread)
                .push(
                    Router::with_path("{id}")
                        .get(routes::threads::get_thread)
                        .put(routes::threads::update_thread)
                        .patch(routes::threads::update_thread)
                        .delete(routes::threads::delete_thread)
                        .push(Router::with_path("turns").get(routes::threads::get_thread_turns))
                        .push(
                            Router::with_path("messages").get(routes::threads::get_thread_messages),
                        )
                        .push(Router::with_path("compact").post(routes::threads::compact_thread))
                        .push(Router::with_path("branch").post(routes::threads::branch_thread))
                        .push(
                            Router::with_path("regenerate-title")
                                .post(routes::threads::regenerate_title),
                        )
                        .push(
                            Router::with_path("context-usage")
                                .get(routes::threads::get_context_usage),
                        )
                        .push(
                            Router::with_path("context-images")
                                .get(routes::threads::get_context_images),
                        )
                        .push(Router::with_path("goal").get(routes::threads::get_goal))
                        .push(Router::with_path("loop").get(routes::threads::get_loop))
                        .push(
                            Router::with_path("file-writes")
                                .get(routes::thread_artifacts::get_file_writes),
                        )
                        .push(
                            Router::with_path("diff-stats")
                                .get(routes::thread_artifacts::get_diff_stats),
                        )
                        .push(Router::with_path("traces").get(routes::threads::get_thread_traces))
                        .push(
                            Router::with_path("subagent-messages")
                                .get(routes::thread_artifacts::get_subagent_messages),
                        )
                        .push(
                            Router::with_path("subagents").push(
                                Router::with_path("live")
                                    .get(routes::thread_artifacts::get_live_subagents),
                            ),
                        ),
                ),
        )
        .push(
            Router::with_path("messages").push(
                Router::with_path("{id}")
                    .delete(routes::threads::delete_message)
                    .push(Router::with_path("rollback").post(routes::threads::rollback_message))
                    .push(Router::with_path("trace").get(routes::threads::get_message_trace)),
            ),
        )
        .push(
            Router::with_path("search")
                .push(Router::with_path("threads").get(routes::threads::search_threads)),
        )
        // Workspaces & filesystem
        .push(
            Router::with_path("workspaces")
                .get(routes::workspaces::list_workspaces)
                .post(routes::workspaces::create_workspace)
                .push(
                    Router::with_path("{id}")
                        .get(routes::workspaces::get_workspace)
                        .push(
                            Router::with_path("files")
                                .get(routes::workspaces::list_workspace_files),
                        )
                        .push(
                            Router::with_path("file").get(routes::workspaces::read_workspace_file),
                        )
                        .push(
                            Router::with_path("git")
                                .push(
                                    Router::with_path("is-repo")
                                        .get(routes::workspaces::git_is_repo),
                                )
                                .push(
                                    Router::with_path("status").get(routes::workspaces::git_status),
                                ),
                        )
                        .push(
                            Router::with_path("pinned-references")
                                .get(routes::stubs::pinned_references),
                        ),
                ),
        )
        .push(
            Router::with_path("fs")
                .push(Router::with_path("browse").get(routes::workspaces::fs_browse)),
        )
        // Handoff tool approvals & questions
        .push(
            Router::with_path("handoff")
                .push(
                    Router::with_path("tool-approvals")
                        .get(routes::handoff::list_approvals)
                        .post(routes::handoff::respond_approval)
                        .push(
                            Router::with_path("grants")
                                .get(routes::handoff::list_approval_grants)
                                .delete(routes::handoff::revoke_approval_grants),
                        ),
                )
                .push(
                    Router::with_path("user-questions")
                        .get(routes::handoff::list_questions)
                        .post(routes::handoff::respond_question),
                ),
        )
        // Memories & Cron
        .push(
            Router::with_path("memories")
                .get(routes::memories::list_memories)
                .post(routes::memories::create_memory)
                .push(Router::with_path("stats").get(routes::memories::get_memory_stats))
                .push(Router::with_path("search").post(routes::memories::search_memories))
                .push(
                    Router::with_path("{id}")
                        .put(routes::memories::update_memory)
                        .delete(routes::memories::delete_memory),
                ),
        )
        .push(
            Router::with_path("cron").get(routes::cron::list_jobs).push(
                Router::with_path("jobs").get(routes::cron::list_jobs).push(
                    Router::with_path("{id}")
                        .delete(routes::cron::delete_job)
                        .push(Router::with_path("toggle").post(routes::cron::toggle_job))
                        .push(Router::with_path("run").post(routes::cron::run_job)),
                ),
            ),
        )
        // Startup probe compatibility stubs
        .push(startup_stubs_router())
}

fn startup_stubs_router() -> Router {
    Router::new()
        .push(Router::with_path("bots").get(routes::stubs::bots_list))
        .push(Router::with_path("rooms").get(routes::stubs::rooms_list))
        .push(Router::with_path("prompts").get(routes::stubs::empty_array))
        .push(Router::with_path("prompt-apps").get(routes::stubs::empty_array))
        .push(Router::with_path("thread-labels").get(routes::stubs::empty_array))
        .push(Router::with_path("remote-hosts").get(routes::stubs::empty_array))
        .push(
            Router::with_path("plugins")
                .get(routes::stubs::empty_array)
                .push(Router::with_path("commands").get(routes::stubs::empty_array))
                .push(Router::with_path("updates").get(routes::stubs::empty_array)),
        )
        .push(
            Router::with_path("refs")
                .push(Router::with_path("kinds").get(routes::stubs::ref_kinds))
                .push(Router::with_path("context").get(routes::stubs::ref_context))
                .push(Router::with_path("search").get(routes::stubs::empty_array)),
        )
        .push(
            Router::with_path("trash")
                .push(Router::with_path("threads").get(routes::stubs::trash_threads)),
        )
        .push(
            Router::with_path("update")
                .push(Router::with_path("status").get(routes::stubs::update_status)),
        )
        .push(
            Router::with_path("mobile-relay")
                .push(Router::with_path("status").get(routes::stubs::mobile_relay_status)),
        )
        .push(Router::with_path("personal").get(routes::stubs::personal_state))
        .push(
            Router::with_path("herdr")
                .push(Router::with_path("{**rest}").get(routes::stubs::empty_object)),
        )
        .push(
            Router::with_path("lead")
                .push(Router::with_path("{**rest}").get(routes::stubs::empty_array)),
        )
        .push(
            Router::with_path("legion")
                .push(Router::with_path("{**rest}").get(routes::stubs::empty_array)),
        )
        .push(
            Router::with_path("team")
                .push(Router::with_path("{**rest}").get(routes::stubs::empty_object)),
        )
}

fn ws_router() -> Router {
    Router::with_path("ws")
        .push(Router::with_path("threads").goal(ws::threads_ws))
        .push(
            Router::with_path("handoff")
                .push(Router::with_path("tool-approvals").goal(ws::approvals_ws))
                .push(Router::with_path("user-questions").goal(ws::user_questions_ws)),
        )
        .push(Router::with_path("settings").goal(ws::settings_ws))
        .push(Router::with_path("providers").goal(ws::keepalive_ws))
        .push(Router::with_path("plugins").goal(ws::keepalive_ws))
        .push(Router::with_path("iab-host").goal(ws::keepalive_ws))
        .push(Router::with_path("mcp-resources").goal(ws::keepalive_ws))
        .push(Router::with_path("memory").goal(ws::keepalive_ws))
        .push(Router::with_path("skills").goal(ws::keepalive_ws))
}

/// Running Alma compatibility server handle bound to a local TCP port.
pub struct AlmaListener {
    addr: SocketAddr,
    stop: CancellationToken,
    server_task: JoinHandle<()>,
    bridge_task: JoinHandle<()>,
}

impl AlmaListener {
    /// Bind `listen` (e.g. `"127.0.0.1:23001"` or `"127.0.0.1:0"`), start the
    /// `EventBus` bridge, and begin serving Alma requests over `app`.
    pub async fn start(
        listen: &str,
        app: AppState,
        settings_path: Option<PathBuf>,
    ) -> Result<Self> {
        let tcp = TcpListener::new(listen.to_owned()).try_bind().await?;
        let addr = tcp.local_addr()?;
        let alma_state = AlmaState::new(app.clone(), settings_path);
        let stop = app.runtime.stop().child_token();
        let bridge_task = alma_state
            .hub
            .spawn_bridge(app.clone(), app.bus.clone(), stop.clone());
        let router = build_router(alma_state);

        let server = Server::new(tcp);
        let handle = server.handle();
        let stop_for_watcher = stop.clone();
        let server_task = tokio::spawn(async move {
            let watcher = tokio::spawn(async move {
                stop_for_watcher.cancelled().await;
                handle.stop_graceful(Duration::from_secs(2));
            });
            server.serve(router).await;
            watcher.abort();
        });

        tracing::info!(listen = %addr, "ox-alma compatibility server listening");
        Ok(Self {
            addr,
            stop,
            server_task,
            bridge_task,
        })
    }

    /// Actual bound socket address (useful when binding `:0` in tests).
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Stop the Alma compatibility listener and wait for its tasks to exit.
    pub async fn finish(self) {
        self.stop.cancel();
        let _ = self.server_task.await;
        let _ = self.bridge_task.await;
    }
}
