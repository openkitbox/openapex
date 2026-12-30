//! ox library: config, storage, ID generation and HTTP API.
//!
//! Split out from `main.rs` so integration tests can build the router and
//! drive it over HTTP against an ephemeral port.

pub mod api;
pub(crate) mod automation_host;
pub(crate) mod automation_plan;
pub(crate) mod automation_wiring;
pub(crate) mod config_watch;
mod execute_wiring;
pub mod instance;
pub mod lifecycle;
pub mod project;
pub(crate) mod reload;
mod rpc;
pub mod runtime;
pub mod service;
mod session_retention;
pub(crate) mod supervision;
mod tmp_retention;
pub(crate) mod worktree;

pub use ox_core::{USER_AGENT, config, event_bus, projector};
pub use ox_db as db;
pub use ox_engine::{mctx, prompt, runner};
pub use ox_llm::chat_completions;
pub use ox_llm::model_catalog;
pub use ox_mcp as mcp;
pub use ox_schema::{id, slug};
pub use ox_tools as tool;
pub use rpc::server::{
    ConnectionHandler, HookFuture, RPC_SOCKET_NAME, RpcServer, ShutdownHook, rpc_socket_path,
};

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use salvo::Service;
use salvo::conn::JoinedAcceptor;
use salvo::conn::TcpListener;
use salvo::prelude::*;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::api::AppState;
use ox_core::config::Config;
use ox_core::event_bus::EventBus;
use ox_db::Db;
use ox_engine::runner::{Runner, ServiceSet, ToolRegistryExt};
use ox_llm::chat_completions::router::EndpointRouter;

/// One transport constructor shared by [`build_state`] and [`run`], so both
/// map init failures identically. Every endpoint comes from `[providers.<name>]`
/// or a credential-resolved builtin; `[models.<id>]` routes through ordered
/// candidates. With no endpoint configured, requests fail closed with `NoRoute`.
fn chat_transport(config: &Config) -> Result<Arc<dyn runner::Chat>> {
    let router = EndpointRouter::from_config(&config.llm)
        .map_err(|error| anyhow::anyhow!("chat endpoint router init failed: {error}"))?;
    Ok(Arc::new(router))
}

/// Build an [`ox_acp_client::AcpHub`] (or reuse `existing_acp`) and its
/// discovery-wired [`model_catalog::ModelCatalog`] from `config`. Shared by
/// startup and hot-reload so both construct identical catalog discovery wiring.
pub(crate) fn build_acp_and_catalog(
    config: &Config,
    directory: PathBuf,
    acp_permissions: Arc<dyn ox_acp_client::PermissionHandler>,
    existing_acp: Option<Arc<ox_acp_client::AcpHub>>,
) -> (Arc<ox_acp_client::AcpHub>, Arc<model_catalog::ModelCatalog>) {
    let acp = existing_acp.unwrap_or_else(|| {
        Arc::new(ox_acp_client::AcpHub::new(
            directory,
            config.llm.acp_providers.clone(),
            Some(acp_permissions),
        ))
    });
    let model_catalog = model_catalog::ModelCatalog::new_with_discovery(
        &config.llm,
        Some(Arc::clone(&acp) as Arc<dyn model_catalog::ModelDiscovery>),
    );
    (acp, model_catalog)
}

/// Chat transport, ACP hub, and discovery-wired model catalog built together
/// from a config snapshot.
pub(crate) struct ChatAndCatalog {
    pub(crate) chat: Arc<dyn runner::Chat>,
    pub(crate) acp: Arc<ox_acp_client::AcpHub>,
    pub(crate) model_catalog: Arc<model_catalog::ModelCatalog>,
}

/// Build the chat transport, ACP hub (reusing `existing_acp` when unchanged),
/// and discovery-wired model catalog from `config`.
pub(crate) fn build_chat_and_catalog(
    config: &Config,
    directory: PathBuf,
    acp_permissions: Arc<dyn ox_acp_client::PermissionHandler>,
    existing_acp: Option<Arc<ox_acp_client::AcpHub>>,
) -> Result<ChatAndCatalog> {
    let chat = chat_transport(config)?;
    let (acp, model_catalog) =
        build_acp_and_catalog(config, directory, acp_permissions, existing_acp);
    Ok(ChatAndCatalog {
        chat,
        acp,
        model_catalog,
    })
}

/// Apply the keys `/connect` stored (the `credential` table) to the endpoint
/// config.
///
/// Called as soon as the database is open and **before** the chat transport
/// and the model catalogue are built: a builtin provider is only materialized
/// once it can authenticate, so a key that arrives later would produce a
/// catalogue entry with no route behind it. A database read failure is
/// propagated, not swallowed — running without the user's credentials would
/// silently drop their providers.
pub(crate) async fn apply_credentials(db: &Db, config: &mut Config) -> Result<()> {
    let credentials = ox_core::credential::load(db)
        .await
        .map_err(|error| anyhow::anyhow!("loading stored credentials failed: {error:#}"))?;
    config.llm.apply_credentials(&credentials);
    Ok(())
}

/// Build application state: open the DB, run migrations, canonicalize the
/// working directory once (falls back to the raw path on error), and register
/// the eight built-in tools plus the magic-context tools when enabled (the
/// default).
///
/// CBM discovery is deliberately not part of this builder: the optional
/// `codebase-memory-mcp` binary is probed at the composition root ([`run`]),
/// so tests get a deterministic toolset regardless of the host's `PATH`.
pub async fn build_state(config: Config) -> Result<AppState> {
    let mut config = config;
    let db = Db::open(&config.db_path).await?;
    apply_credentials(&db, &mut config).await?;
    let chat = chat_transport(&config)?;
    let _ = std::fs::create_dir_all(ox_core::config::ox_home().join("tmp"));
    let home = ox_core::config::ox_home();
    build_state_on(
        config,
        chat,
        runner::ToolRegistry::with_builtins(),
        db,
        home,
    )
    .await
}

/// [`build_state`] with an injected chat transport and tool registry —
/// the seam tests (and later, alternate providers) use. The registry is
/// passed unwrapped so the wiring can attach the wiring-dependent tools
/// (`register_mctx`, `register_subagent`) after the DB opens. A caller that
/// must not carry a tool removes it by name; `ToolRegistry::remove` exists
/// for exactly that.
///
/// Callers may pre-populate `tools` before handing it over (as [`run`] does
/// with the CBM and todo tools).
pub async fn build_state_with(
    config: Config,
    chat: std::sync::Arc<dyn runner::Chat>,
    tools: runner::ToolRegistry,
) -> Result<AppState> {
    build_state_with_home(config, chat, tools, ox_core::config::ox_home()).await
}

/// [`build_state_with`] with an explicit global home for the runner's global
/// instruction file, set at runner construction (before the subagent handle
/// attach): tests embed a temp home so a developer's `~/.ox/AGENTS.md` never
/// leaks into a test's system prompt.
pub async fn build_state_with_home(
    config: Config,
    chat: std::sync::Arc<dyn runner::Chat>,
    tools: runner::ToolRegistry,
    home: std::path::PathBuf,
) -> Result<AppState> {
    let mut config = config;
    let db = Db::open(&config.db_path).await?;
    // The injected transport was built by the caller; applying the credentials
    // here still matters, because the model catalogue is built from this config
    // and must describe the same providers the transport routes to.
    apply_credentials(&db, &mut config).await?;
    // The env block advertises <ox_home>/tmp as the preferred scratch space
    // (upstream `global.tmp`); create it once at boot.
    let _ = std::fs::create_dir_all(ox_core::config::ox_home().join("tmp"));
    build_state_on(config, chat, tools, db, home).await
}

/// The shared tail of [`build_state_with`]: state over an already-open
/// database, so [`run`] can register DB-holding tools before handing the
/// registry over without opening the database twice.
async fn build_state_on(
    config: Config,
    chat: std::sync::Arc<dyn runner::Chat>,
    tools: runner::ToolRegistry,
    db: Db,
    home: std::path::PathBuf,
) -> Result<AppState> {
    let bus = EventBus::new(db.clone());
    build_state_on_with_bus(config, chat, tools, db, bus, home).await
}

/// [`build_state_on`] over a caller-supplied event bus, so the composition
/// root can publish to the same bus it registers tools against.
/// Whether state construction waits for the configured MCP servers.
///
/// `Await` is the historical behavior and what tests and `ox acp` build with.
/// `Deferred` leaves the hub empty so the caller can serve first and install
/// the handshakes later through `Live::replace` (the same generation swap a
/// reload uses), which is what the HTTP server does.
#[derive(Clone, Copy, PartialEq, Eq)]
enum McpStartup {
    Await,
    Deferred,
}

pub async fn build_state_on_with_bus(
    config: Config,
    chat: std::sync::Arc<dyn runner::Chat>,
    tools: runner::ToolRegistry,
    db: Db,
    bus: EventBus,
    home: std::path::PathBuf,
) -> Result<AppState> {
    build_state_with_mode(config, chat, tools, db, bus, home, McpStartup::Await).await
}

async fn build_state_with_mode(
    config: Config,
    chat: std::sync::Arc<dyn runner::Chat>,
    mut tools: runner::ToolRegistry,
    db: Db,
    bus: EventBus,
    home: std::path::PathBuf,
    mcp_startup: McpStartup,
) -> Result<AppState> {
    // One embedder for both consumers: the memory tools embed writes inline, and
    // the coverage sweep embeds whatever the write path missed.
    let embedder = if config.magic_context.enabled {
        let embedder = mctx::embed::Embedder::from_config(
            &config.magic_context.embedding,
            config.llm.privacy.clone(),
        );
        tools.register_mctx(db.clone(), embedder.clone());
        embedder
    } else {
        None
    };
    let cwd = std::env::current_dir()?;
    let directory = cwd.canonicalize().unwrap_or(cwd);
    let event_directory = directory.to_string_lossy().into_owned();
    let event_bus = bus.clone();
    tools.jobs.set_observer(Some(Arc::new(move |snapshot| {
        let Some(info) = snapshot.to_info() else {
            tracing::warn!(job_id = %snapshot.id, "skipping invalid durable job event");
            return;
        };
        event_bus.broadcast_ephemeral(
            "experimental.job.updated",
            serde_json::json!({ "info": info }),
            snapshot.event_directory().or(Some(&event_directory)),
        );
    })));
    tools.jobs.observe_loaded();
    // MCP servers connect before the runner exists: their tools must be in
    // the registry the runner snapshots, and the same hub is shared with the
    // HTTP layer. A server that fails to connect is a status, never a
    // startup error. `Deferred` keeps the hub empty here so `compose` can open
    // the listener first and install the handshakes through a generation swap.
    let runtime = crate::runtime::Runtime::new();
    let mcp = runtime.new_hub();
    let acp_permissions = Arc::new(runner::AcpPermissionBridge::new());
    let (acp, model_catalog) = build_acp_and_catalog(
        &config,
        directory.clone(),
        Arc::clone(&acp_permissions) as Arc<dyn ox_acp_client::PermissionHandler>,
        None,
    );
    if let Err(hub) = runtime.own_acp_hub(Arc::clone(&acp)) {
        hub.shutdown().await;
    }
    // The TUI renders its question dialog purely from the ephemeral
    // `form.created` / `form.replied` / `form.cancelled` frames, so the
    // process-wide form registry must broadcast on this same bus (the one
    // `GET /api/event` serves).
    ox_tools::form::init(bus.clone());
    // Same for `shell.created|exited|deleted`: the TUI marks a background
    // shell running by its presence in a store those frames fill.
    ox_tools::shell::events::init(&tools.shells, bus.clone());
    // One read-only config behind an `Arc`: every actor and spawned task clones
    // the handle, never the struct.
    let config = std::sync::Arc::new(config);
    let automation_running = Arc::new(automation_host::RunningBook::default());
    let (automation_host, automation_live, automation_permissions) =
        automation_host::AutomationHost::new(db.clone(), Arc::clone(&automation_running));
    let automation_service: Arc<dyn ox_tools::automation::AutomationService> =
        automation_host.clone();
    tools.register_automations(automation_service);
    // Register MCP tools AFTER all builtin/non-MCP tools (including
    // `automation_*`) so `Await`, `Deferred`, and hot-reload all arbitrate MCP
    // tool names in the exact same non-destructive order.
    if mcp_startup == McpStartup::Await {
        register_mcp_tools(&mcp, &config.mcp, &directory, &mut tools).await;
    }
    let tools = Arc::new(tools);
    let db_handle = db.clone();
    let bus_handle = bus.clone();
    let advertised_urls = vec![format!("http://{}", config.listen)];
    let runner = Runner::from_parts(runner::RunnerParts {
        config: std::sync::Arc::clone(&config),
        directory: directory.clone(),
        db,
        bus,
        chat,
        tools: Arc::clone(&tools),
        model_catalog,
        mcp,
        acp,
        acp_permissions,
        embedder,
        home,
    });
    // `Runner::new` installed its permission-only host; replace it with the
    // composite so nested calls stream progress to this same bus and overlay.
    execute_wiring::install(&tools, runner.nested_tool_host(), bus_handle.clone());
    let permissions = runner.permission_service();
    let _ = automation_permissions.set(Arc::clone(&permissions));
    let live = runner.live();
    let _ = automation_live.set(Arc::clone(&live));
    let dreamer = mctx::dreamer::Dreamer::new(db_handle.clone(), Arc::clone(&live));
    let state = AppState {
        db: db_handle,
        bus: bus_handle,
        directory,
        live,
        permissions,
        runner,
        config_path: ox_core::config::Config::default_path(),
        lifecycle: lifecycle::Lifecycle::new(std::time::Instant::now()),
        dreamer,
        runtime,
        service_password: None,
        advertised_urls,
        automation_running,
        automation_host,
    };
    if mcp_startup == McpStartup::Await
        && !state.is_closing()
        && !state.services().config.mcp.servers.is_empty()
        && let Err(error) = crate::api::mcp_events::restart(&state).await
    {
        tracing::warn!(%error, "MCP event subscription startup failed");
    }
    Ok(state)
}

/// Connect every configured MCP server through `hub` and register its tools.
/// A server that fails to connect is a status, never an error; a tool that
/// collides with an existing one is skipped with a warning. The names
/// actually registered are recorded on the hub per server, so a reload or a
/// disconnect removes exactly those and never a builtin that shadowed a
/// skipped MCP tool.
pub(crate) async fn register_mcp_tools(
    hub: &ox_mcp::Hub,
    config: &ox_core::config::McpConfig,
    directory: &std::path::Path,
    tools: &mut runner::ToolRegistry,
) {
    for server in hub.connect_all(config, directory).await {
        let registered = register_server_tools(tools, server.tools);
        hub.record_server_tools(&server.server, registered);
    }
}

/// Register one server's tools into `tools`, skipping names that already
/// exist (a server must never shadow a builtin), and return the names that
/// were actually registered. `ToolRegistry::register` replaces before it
/// reports the duplicate, so the existence check must come first.
pub(crate) fn register_server_tools(
    tools: &mut runner::ToolRegistry,
    offered: Vec<std::sync::Arc<dyn runner::Tool>>,
) -> Vec<String> {
    let mut registered = Vec::new();
    for tool in offered {
        let name = tool.name().to_owned();
        if tools.get(&name).is_some() {
            tracing::warn!(tool = %name, "MCP tool collides with an existing tool; skipped");
            continue;
        }
        match tools.register(tool) {
            Ok(()) => registered.push(name),
            Err(error) => tracing::warn!(tool = %name, %error, "MCP tool skipped"),
        }
    }
    registered
}

/// Build the salvo router for the given state.
#[must_use]
pub fn build_router(state: AppState) -> Router {
    api::build_router(state)
}

/// How [`run_with`] serves. Paths are explicit so tests never touch the
/// real home.
#[derive(Debug, Clone)]
pub struct ServeOptions {
    /// Serve on the unix socket only and exit once no client holds a lease
    /// for `grace`.
    pub exit_when_idle: bool,
    pub grace: Duration,
    pub socket_path: PathBuf,
    pub lock_path: PathBuf,
    /// Independent local RPC socket. Kept explicit so isolated servers never
    /// borrow the production `<home>/.ox/run/ox-rpc.sock` path.
    pub rpc_socket_path: PathBuf,
}

impl Default for ServeOptions {
    fn default() -> Self {
        Self {
            exit_when_idle: false,
            grace: Duration::from_secs(15),
            socket_path: ox_schema::paths::socket_path(),
            lock_path: ox_schema::paths::lock_path(),
            rpc_socket_path: rpc_socket_path(),
        }
    }
}

/// Owns the RPC accept loop until the HTTP composition has fully shut down.
struct RpcListener {
    stop: CancellationToken,
    shutdown: Arc<CancellationToken>,
    task: JoinHandle<()>,
}

impl RpcListener {
    async fn start(state: &AppState, path: &Path) -> Result<Self> {
        let text = if ox_schema::paths::has_explicit_home()
            && path == ox_schema::paths::run_dir().join(rpc::server::RPC_SOCKET_NAME)
        {
            let config_path = ox_schema::paths::ox_home().join("development-text.json");
            match std::fs::read(config_path) {
                Ok(bytes) => {
                    let mut config: ox_llm::plain_text_service::DevelopmentTextConfig =
                        serde_json::from_slice(&bytes).map_err(|_| {
                            anyhow::anyhow!("invalid development text configuration")
                        })?;
                    config.llm.privacy = state.services().config.llm.privacy.clone();
                    Some(Arc::new(
                        ox_llm::plain_text_service::DevelopmentTextService::new(config)?,
                    ))
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            }
        } else {
            None
        };
        let server = RpcServer::bind_with_stop(path, state.runtime.stop().child_token()).await?;
        let stop = server.stop_token();
        let shutdown = Arc::new(CancellationToken::new());
        let service = Arc::new(Service::new(build_router(state.clone())));
        let connection_shutdown = Arc::clone(&shutdown);
        let connection_state = state.clone();
        let handler: ConnectionHandler = Arc::new(move |stream| {
            let service = Arc::clone(&service);
            let state = connection_state.clone();
            let shutdown = Arc::clone(&connection_shutdown);
            let text = text.clone();
            Box::pin(async move {
                rpc::server::serve_connection(stream, service, state, shutdown.child_token(), text)
                    .await;
            })
        });
        let hook_shutdown = Arc::clone(&shutdown);
        let hook: ShutdownHook = Arc::new(move || {
            let shutdown = Arc::clone(&hook_shutdown);
            Box::pin(async move { shutdown.cancel() })
        });
        let task = tokio::spawn(async move {
            if let Err(error) = server.serve(handler, hook).await {
                tracing::error!(%error, "local RPC server stopped with an error");
            }
        });
        Ok(Self {
            stop,
            shutdown,
            task,
        })
    }

    async fn finish(self) {
        self.shutdown.cancel();
        self.stop.cancel();
        let _ = self.task.await;
    }
}

struct RemoteRpcListener {
    stop: CancellationToken,
    task: JoinHandle<()>,
}

impl RemoteRpcListener {
    async fn start(state: &AppState, address: &str) -> Result<Self> {
        anyhow::ensure!(
            state.service_password.is_some(),
            "remote_rpc_listen requires service_password"
        );
        let listener = TcpListener::new(address.to_owned()).try_bind().await?;
        let stop = state.runtime.stop().child_token();
        let router = api::build_remote_rpc_router(state.clone());
        let task_stop = stop.clone();
        let task = tokio::spawn(async move {
            let server = Server::new(listener);
            let handle = server.handle();
            let stop_task = tokio::spawn(async move {
                task_stop.cancelled().await;
                handle.stop_graceful(Duration::from_secs(2));
            });
            server.serve(router).await;
            stop_task.abort();
            let _ = stop_task.await;
        });
        Ok(Self { stop, task })
    }

    async fn finish(self) {
        self.stop.cancel();
        let _ = self.task.await;
    }
}

/// Optional remote JSON-RPC WebSocket listener.
///
/// It is composed and awaited during graceful shutdown.
pub type CompanionFinish = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// Factory that binds and starts a companion listener against a live `AppState`.
pub type CompanionStarter = Box<
    dyn FnOnce(
            AppState,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<CompanionFinish>> + Send>,
        > + Send,
>;

/// Open the DB, build the router and serve on `config.listen` and the unix
/// socket.
pub async fn run(config: Config) -> Result<()> {
    run_with(config, ServeOptions::default()).await
}

/// [`run`] with explicit options. Takes the single-instance lock first, so a
/// second server fails before it opens the database; the lock is held until
/// serving ends. In idle mode only the unix socket is bound.
pub async fn run_with(config: Config, opts: ServeOptions) -> Result<()> {
    run_with_companion(config, opts, None).await
}

struct ManagedRegistration {
    path: PathBuf,
    registration: service::Registration,
}

struct ServePlan<'a> {
    config: Config,
    service_password: Option<String>,
    advertised_urls: Vec<String>,
    rpc_socket_path: &'a Path,
    idle: Option<Duration>,
    companion: Option<CompanionStarter>,
    managed: Option<ManagedRegistration>,
    remote_rpc_listen: Option<String>,
}

/// Shared orchestration for normal, idle, and managed service modes.
///
/// On both normal shutdown and any startup failure after [`compose`], admissions
/// close first, then any started companion and RPC listeners drain while
/// `Runtime`/DB/MCP are still alive, then managed registration is released, and
/// finally [`runtime::Runtime::shutdown`] tears down owned background resources.
async fn serve_composed(acceptor: impl salvo::conn::Acceptor, plan: ServePlan<'_>) -> Result<()> {
    let ServePlan {
        config,
        service_password,
        advertised_urls,
        rpc_socket_path,
        idle,
        companion,
        managed,
        remote_rpc_listen,
    } = plan;
    let (state, router) =
        compose_with_options(config, service_password, Some(advertised_urls)).await?;
    let mut first_error: Option<anyhow::Error> = None;

    let mut registration_guard: Option<service::RegistrationGuard> = None;
    let mut rpc: Option<RpcListener> = None;
    let mut finish_companion: Option<CompanionFinish> = None;
    let mut remote_rpc: Option<RemoteRpcListener> = None;

    let managed_info = if let Some(managed) = managed {
        match service::write_registration(&managed.path, managed.registration.clone()) {
            Ok(guard) => {
                registration_guard = Some(guard);
                Some((managed.path, managed.registration))
            }
            Err(error) => {
                let _ = first_error.get_or_insert(error.into());
                None
            }
        }
    } else {
        None
    };

    if first_error.is_none() {
        match RpcListener::start(&state, rpc_socket_path).await {
            Ok(listener) => rpc = Some(listener),
            Err(error) => {
                let _ = first_error.get_or_insert(error);
            }
        }
    }

    if first_error.is_none()
        && let Some(address) = remote_rpc_listen.as_deref()
    {
        match RemoteRpcListener::start(&state, address).await {
            Ok(listener) => remote_rpc = Some(listener),
            Err(error) => {
                let _ = first_error.get_or_insert(error);
            }
        }
    }

    if first_error.is_none()
        && let Some(start) = companion
    {
        match start(state.clone()).await {
            Ok(finish) => finish_companion = Some(finish),
            Err(error) => {
                let _ = first_error.get_or_insert(error);
            }
        }
    }

    if first_error.is_none()
        && let Some((registration_path, registration)) = managed_info
    {
        let runtime = Arc::clone(&state.runtime);
        let stop = runtime.stop().clone();
        let runtime_for_watch = Arc::clone(&runtime);
        let watcher = tokio::spawn(service::watch_registration(
            registration_path,
            registration,
            stop,
            move || runtime_for_watch.stop().cancel(),
        ));
        if let Err(watcher) = state.runtime.adopt(watcher)
            && let Err(error) = watcher.await
        {
            let _ = first_error.get_or_insert(anyhow::anyhow!("service watcher failed: {error}"));
        }
    }

    if first_error.is_none() {
        serve_listener(acceptor, &state, router, idle, Signals::Handle).await;
    }

    state.runtime.close_admissions(&state);
    if let Some(finish) = finish_companion {
        finish.await;
    }
    if let Some(remote_rpc) = remote_rpc {
        remote_rpc.finish().await;
    }
    if let Some(rpc) = rpc {
        rpc.finish().await;
    }
    if let Some(guard) = registration_guard
        && let Err(error) = guard.release()
    {
        let _ = first_error.get_or_insert(error.into());
    }
    if let Err(error) = state.runtime.shutdown(&state).await {
        let _ = first_error.get_or_insert(error);
    }

    first_error.map_or(Ok(()), Err)
}

/// [`run_with`] plus an optional companion listener that shares the same
/// composed [`AppState`] and graceful shutdown lifecycle.
pub async fn run_with_companion(
    config: Config,
    opts: ServeOptions,
    companion: Option<CompanionStarter>,
) -> Result<()> {
    let _lock = instance::InstanceLock::acquire(&opts.lock_path)?;
    let uds = instance::bind_unix(&opts.socket_path).await?;
    let remote_rpc_listen = config.remote_rpc_listen.clone();
    let outcome = async {
        if opts.exit_when_idle {
            serve_composed(
                uds,
                ServePlan {
                    remote_rpc_listen: remote_rpc_listen.clone(),
                    config,
                    service_password: None,
                    advertised_urls: Vec::new(),
                    rpc_socket_path: &opts.rpc_socket_path,
                    idle: Some(opts.grace),
                    companion,
                    managed: None,
                },
            )
            .await
        } else {
            let tcp = TcpListener::new(config.listen.clone()).try_bind().await?;
            let bound_addr = tcp.local_addr()?;
            serve_composed(
                JoinedAcceptor::new(tcp, uds),
                ServePlan {
                    remote_rpc_listen,
                    config,
                    service_password: None,
                    advertised_urls: vec![format!("http://{bound_addr}")],
                    rpc_socket_path: &opts.rpc_socket_path,
                    idle: None,
                    companion,
                    managed: None,
                },
            )
            .await
        }
    }
    .await;
    // Reached on every path after the bind, and only while holding the lock,
    // so the file is ours to remove.
    let _ = std::fs::remove_file(&opts.socket_path);
    outcome
}

/// Run an OpenCode-managed service on its configured TCP endpoint and the ox
/// unix socket. Both listeners share one composed state/router and one serving
/// loop. The registration watcher is adopted by the composition runtime, so
/// ownership loss follows normal graceful shutdown rather than leaving a
/// detached task behind.
pub async fn run_service(
    config: Config,
    service_config: service::ServiceConfig,
    registration_path: PathBuf,
    idle: Option<Duration>,
) -> Result<()> {
    run_service_with_companion(config, service_config, registration_path, idle, None).await
}

/// [`run_service`] plus an optional companion listener sharing [`AppState`].
pub async fn run_service_with_companion(
    mut config: Config,
    service_config: service::ServiceConfig,
    registration_path: PathBuf,
    idle: Option<Duration>,
    companion: Option<CompanionStarter>,
) -> Result<()> {
    let opts = ServeOptions::default();
    let _lock = instance::InstanceLock::acquire(&opts.lock_path)?;
    let bind = service::format_host_port(&service_config.hostname, service_config.port);
    let tcp = TcpListener::new(bind).try_bind().await?;
    let address = tcp.local_addr()?;
    let uds = instance::bind_unix(&opts.socket_path).await?;
    config.listen = address.to_string();
    let password = service_config.password.clone();
    let url = format!(
        "http://{}",
        service::format_host_port(&address.ip().to_string(), address.port())
    );
    let registration = service::Registration {
        id: service::new_registration_id(),
        version: service::UPSTREAM_COMPAT_VERSION.to_owned(),
        url: url.clone(),
        pid: std::process::id(),
        password: password.clone(),
    };
    let remote_rpc_listen = config.remote_rpc_listen.clone();
    let outcome = serve_composed(
        JoinedAcceptor::new(tcp, uds),
        ServePlan {
            config,
            service_password: Some(password),
            advertised_urls: vec![url],
            rpc_socket_path: &opts.rpc_socket_path,
            idle,
            companion,
            managed: Some(ManagedRegistration {
                path: registration_path,
                registration,
            }),
            remote_rpc_listen,
        },
    )
    .await;
    let _ = std::fs::remove_file(&opts.socket_path);
    outcome
}

/// Compose the full server state and router without binding anything —
/// the shared seam between [`run`] (binds `config.listen`) and `ox acp`
/// own-mode (binds an ephemeral port and reports the real address).
pub async fn compose(config: Config) -> Result<(AppState, Router)> {
    compose_with_options(config, None, None).await
}

/// Compose the full server state with an optional managed-service credential.
pub async fn compose_with_service_password(
    config: Config,
    service_password: Option<String>,
) -> Result<(AppState, Router)> {
    compose_with_options(config, service_password, None).await
}

async fn compose_with_options(
    config: Config,
    service_password: Option<String>,
    advertised_urls: Option<Vec<String>>,
) -> Result<(AppState, Router)> {
    let mut tools = runner::ToolRegistry::with_builtins();
    // Tests that inject their own registry keep a deterministic toolset.
    // `subagent` joins at the composition root: it needs the runner, which only
    // exists after `build_state_on`, so `run` registers it through the
    // runner's handle slot and the registry here.
    let db = Db::open(&config.db_path).await?;
    let mut config = config;
    apply_credentials(&db, &mut config).await?;
    let bus = EventBus::new(db.clone());
    tools.register_todowrite();
    tools.register_subagent(
        db.clone(),
        bus.clone(),
        config.subagent.depth,
        config.subagent.max_active,
    );
    // Background `shell` completions need the same db/bus; the runner attaches
    // its waker when it is built below.
    tools.register_shell_completion(db.clone(), bus.clone());
    tools.jobs.load(&db).await?;
    tools.jobs.load_session_parents(&db).await?;
    // Captured before the registry is handed to the runner: the completion
    // replay below runs on the same handle the `subagent` tool uses.
    let subagent = tools.subagent_handle.clone();
    let chat = chat_transport(&config)?;
    let mut state = build_state_with_mode(
        config,
        chat,
        tools,
        db,
        bus,
        ox_core::config::ox_home(),
        McpStartup::Deferred,
    )
    .await?;
    state.service_password = service_password;
    if let Some(urls) = advertised_urls {
        state = state.with_advertised_urls(urls);
    }
    let stop = state.runtime.stop().clone();
    // Startup producers are adopted before the listener exists: `compose`
    // never runs once shutdown has started, but an adopted handle that the
    // owner refuses is still awaited here rather than dropped.
    async fn adopt(state: &AppState, handle: Option<tokio::task::JoinHandle<()>>) {
        let Some(handle) = handle else {
            return;
        };
        if let Err(handle) = state.runtime.adopt(handle)
            && let Err(error) = handle.await
        {
            tracing::warn!(%error, "startup task failed while adoption was refused");
        }
    }
    adopt(
        &state,
        spawn_runner_memory_stats(state.runner.clone(), &stop),
    )
    .await;
    let svc = state.services();
    adopt(
        &state,
        mctx::memory::spawn_embedding_sweep(state.db.clone(), svc.embedder.clone(), stop.clone()),
    )
    .await;
    // Warm the catalogue without holding the listener: the first client that
    // asks (`/api/model` at TUI startup) gets models, and a client that beats
    // the warm-up gets the same refresh the request path already performs on
    // its own TTL.
    {
        let catalog = Arc::clone(&svc.model_catalog);
        let done = stop.clone();
        adopt(
            &state,
            Some(tokio::spawn(async move {
                tokio::select! {
                    () = done.cancelled() => {}
                    () = catalog.warm() => {}
                }
            })),
        )
        .await;
    }
    // MCP handshakes have their own 30 s per-server budget; finishing them
    // here would keep clients from connecting for that entire window. Install
    // them after the listener is up instead.
    adopt(&state, spawn_mcp_startup(&state)).await;
    adopt(&state, config_watch::spawn(&state, stop.clone())).await;
    for task in automation_wiring::spawn_tasks(&state) {
        adopt(&state, Some(task)).await;
    }
    // Background memory consolidation. Idle unless `[magic_context]` enables
    // it, and deliberately not part of `build_state_with`: tests must not
    // acquire a background loop that writes to their database.
    if svc.config.magic_context.enabled && svc.config.magic_context.dreamer_enabled {
        let dreamer = Arc::clone(&state.dreamer).spawn(stop.clone());
        adopt(&state, Some(dreamer)).await;
    }
    // A fold that was in flight when the previous process died left its
    // `mc_historian_run` row `running`, and "one pending run per session" reads
    // that row as a claim: without settling it here, every session that was
    // folding at exit would never fold again.
    match mctx::historian::settle_running_runs(&state.db).await {
        Ok(0) => {}
        Ok(settled) => tracing::info!(settled, "settled interrupted historian runs"),
        Err(error) => {
            tracing::warn!(error = %error, "settle interrupted historian runs failed");
        }
    }
    // A background child's completion lives only in the watcher task that
    // waits for it, so a child that settled while the previous process was
    // dying never woke its parent. Replay exactly those notices now: no child
    // is running yet, and the runner is attached. Best-effort like the settle
    // above, and spawned: startup recovery must never delay the listener, so a
    // slow database cannot keep clients from connecting.
    if let Some(subagent) = subagent {
        let done = stop.clone();
        adopt(
            &state,
            Some(tokio::spawn(async move {
                tokio::select! {
                    () = done.cancelled() => {}
                    () = subagent.backfill_completions() => {}
                }
            })),
        )
        .await;
    }
    // Replay-log retention: the `event` table is history for SSE reconnect, not
    // state, so old rows are swept on a fixed window (`[events] retention_days`,
    // 0 keeps everything). Deliberately started here rather than in
    // `build_state_with`: tests must not acquire a background writer.
    adopt(
        &state,
        event_bus::spawn_pruner(
            state.db.clone(),
            svc.config.events.retention_days,
            stop.clone(),
        ),
    )
    .await;
    // Session trees past `[sessions] retention_days` (0 keeps everything) are
    // deleted by the same path as `DELETE /api/session/{id}`. Started here for
    // the same reason as the pruner: tests must not acquire a background writer.
    adopt(
        &state,
        session_retention::spawn_sweeper(
            state.clone(),
            svc.config.sessions.retention_days,
            stop.clone(),
        ),
    )
    .await;
    // `<ox_home>/tmp` (the dir `build_state_with` creates) is swept on
    // `[tmp] retention_days` (0 keeps everything); started here for the same
    // reason: tests must not acquire a background deleter.
    adopt(
        &state,
        tmp_retention::spawn_sweeper(
            ox_core::config::ox_home().join("tmp"),
            svc.config.tmp.retention_days,
            stop.clone(),
        ),
    )
    .await;
    let router = build_router(state.clone());
    Ok((state, router))
}

/// Announce the final status of every server in an installed startup hub.
fn announce_mcp_status_changes(bus: &EventBus, hub: &ox_mcp::Hub, directory: &std::path::Path) {
    let directory = directory.to_string_lossy();
    for server in hub.servers() {
        bus.broadcast_ephemeral(
            "mcp.status.changed",
            serde_json::json!({ "server": server.name }),
            Some(&directory),
        );
    }
}

/// Install the MCP tools after the listener is already serving.
///
/// The runner snapshots its tool registry when it is built, so MCP tools can
/// only join through the same generation swap a reload uses: connect into a
/// fresh hub, then `Live::replace` a `ServiceSet` that differs from the current
/// one only in `mcp` and `tools`. Actors read `live.current()` on every step,
/// so the next turn sees the tools without a restart.
///
/// A reload that lands first has already connected MCP itself and installed
/// generation 1; this task then steps aside rather than overwriting it with a
/// handshake built from the config it started with.
fn spawn_mcp_startup(state: &AppState) -> Option<tokio::task::JoinHandle<()>> {
    let state = state.clone();
    let servers = state.services().config.mcp.clone();
    Some(tokio::spawn(async move {
        let base = state.live.current();
        let none: [&str; 0] = [];
        let mut tools = base.tools.without(&none);
        let mcp = state.runtime.new_hub();
        let mcp_for_cleanup = Arc::clone(&mcp);
        register_mcp_tools(&mcp, &servers, &state.directory, &mut tools).await;
        if state.runtime.is_closing() {
            if let Err(error) = mcp.shutdown().await {
                tracing::warn!(error = %error, "MCP startup cleanup failed during shutdown");
            }
            return;
        }
        let registered = mcp.tool_names().len();
        let installed = state
            .live
            .replace(move |old| async move {
                if old.generation != 0 {
                    anyhow::bail!("MCP startup superseded by a config reload");
                }
                Ok(ServiceSet {
                    config: Arc::clone(&old.config),
                    chat: Arc::clone(&old.chat),
                    model_catalog: Arc::clone(&old.model_catalog),
                    mcp,
                    acp: Arc::clone(&old.acp),
                    tools: Arc::new(tools),
                    embedder: old.embedder.clone(),
                })
            })
            .await;
        match installed {
            Ok(installed) => {
                announce_mcp_status_changes(&state.bus, &installed.mcp, &state.directory);
                if !state.is_closing()
                    && let Err(error) = crate::api::mcp_events::restart(&state).await
                {
                    tracing::warn!(%error, "MCP event subscription startup failed");
                }
                tracing::info!(
                    tools = registered,
                    "MCP servers connected; their tools are live"
                );
            }
            Err(error) => {
                if let Err(cleanup_error) = mcp_for_cleanup.shutdown().await {
                    tracing::warn!(
                        error = %cleanup_error,
                        "MCP startup cleanup failed after superseded install"
                    );
                }
                tracing::info!(%error, "MCP startup left the current generation alone");
            }
        }
    }))
}

/// Disabled unless `OX_MEMORY_STATS_MS` selects a positive interval.
fn spawn_runner_memory_stats(
    runner: Runner,
    stop: &tokio_util::sync::CancellationToken,
) -> Option<tokio::task::JoinHandle<()>> {
    let Ok(raw) = std::env::var("OX_MEMORY_STATS_MS") else {
        return None;
    };
    let Ok(milliseconds) = raw.parse::<u64>() else {
        return None;
    };
    if milliseconds == 0 {
        return None;
    }
    let stop = stop.clone();
    Some(tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_millis(milliseconds));
        loop {
            tokio::select! {
                () = stop.cancelled() => return,
                _ = interval.tick() => {}
            }
            let (sessions, baselines) = runner.diagnostic_table_sizes();
            tracing::info!(sessions, baselines, "OX_RUNNER_STATS");
            log_cache_stats(&runner);
        }
    }))
}

/// Emit the runner's prompt-cache ledger: one aggregate `OX_CACHE_STATS` line,
/// plus one `debug` line per session so `RUST_LOG=debug` can inspect a single
/// session that the aggregate hides. `sessions` counts the sessions the ledger
/// has provider-reported numbers for, not the registry size.
///
/// Diagnostic-only: no request path reads this, and nothing is persisted. When
/// no session has reported usage yet, `read + uncached` is zero and `hit_ratio`
/// is logged as `None` rather than a `0.0` that would read as a total miss.
/// Bust counts come from committed passes; they can be non-zero even when no
/// provider usage has been reported for a session.
fn log_cache_stats(runner: &Runner) {
    let ledger = runner.diagnostic_cache_ledger();
    let mut read = 0i64;
    let mut uncached = 0i64;
    let mut busts = 0u64;
    let mut hard_busts = 0u64;
    let mut bust_reasons = ox_engine::mctx::cache::BUST_REASON_LABELS.map(|_| 0u32);
    for (session, cache) in &ledger {
        read = read.saturating_add(cache.read);
        uncached = uncached.saturating_add(cache.uncached);
        busts = busts.saturating_add(cache.busts);
        hard_busts = hard_busts.saturating_add(cache.hard_busts);
        for (total, count) in bust_reasons.iter_mut().zip(cache.bust_reasons) {
            *total = total.saturating_add(count);
        }
        tracing::debug!(
            session = %session,
            cache_scope = "live",
            cache_usage_source = "provider_reported",
            bust_source = "local_pass",
            cache_read = cache.read,
            cache_uncached = cache.uncached,
            cache_busts = cache.busts,
            cache_hard_busts = cache.hard_busts,
            cache_bust_reasons = ?cache.bust_reasons,
            cache_bust_reason_labels = ?ox_engine::mctx::cache::BUST_REASON_LABELS,
            "OX_CACHE_STATS"
        );
    }
    let hit_ratio = match read + uncached {
        0 => None,
        measured => Some(read as f64 / measured as f64),
    };
    tracing::info!(
        sessions = ledger.len(),
        cache_scope = "live",
        cache_usage_source = "provider_reported",
        bust_source = "local_pass",
        cache_read = read,
        cache_uncached = uncached,
        cache_busts = busts,
        cache_hard_busts = hard_busts,
        cache_bust_reasons = ?bust_reasons,
        cache_bust_reason_labels = ?ox_engine::mctx::cache::BUST_REASON_LABELS,
        hit_ratio = ?hit_ratio,
        "OX_CACHE_STATS"
    );
}

/// Serve the composed router on an already-bound listener — the `ox acp`
/// own-mode seam (the ephemeral acceptor is bound by the caller so the real
/// port is known before the loop starts). Installs no signal handler: the
/// embedding process keeps its own SIGINT/SIGTERM behaviour, and stops the
/// shells itself (`ShellSessions::shutdown`) when it ends.
pub async fn serve_on(
    acceptor: impl salvo::conn::Acceptor,
    state: AppState,
    router: Router,
) -> Result<()> {
    serve_with(acceptor, state, router, None, Signals::Ignore).await
}

/// Whether [`serve_with`] stops gracefully on SIGINT/SIGTERM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signals {
    /// `ox serve`: the server owns the process, so a signal stops it.
    Handle,
    /// Embedded (`ox acp`): the host process owns its signals.
    Ignore,
}

async fn serve_listener(
    acceptor: impl salvo::conn::Acceptor,
    state: &AppState,
    router: Router,
    idle: Option<Duration>,
    signals: Signals,
) {
    let server = Server::new(acceptor);
    let runtime = Arc::clone(&state.runtime);
    let watcher = idle.map(|grace| {
        let handle = server.handle();
        let lifecycle = Arc::clone(&state.lifecycle);
        let runner = state.runner.clone();
        let runtime = Arc::clone(&runtime);
        let state = state.clone();
        lifecycle.touch(Instant::now());
        let period = (grace / 4).clamp(Duration::from_millis(10), Duration::from_secs(1));
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(period).await;
                if lifecycle.try_close(Instant::now(), runner.has_active(), grace) {
                    tracing::info!("no clients left; shutting down");
                    runtime.close_admissions(&state);
                    handle.stop_graceful(Duration::from_secs(2));
                    return;
                }
            }
        })
    });
    let signal_task = (signals == Signals::Handle).then(|| {
        let handle = server.handle();
        let runtime = Arc::clone(&runtime);
        let state = state.clone();
        tokio::spawn(async move {
            let signal = shutdown_signal().await;
            tracing::info!(signal, "shutdown signal received; stopping");
            runtime.close_admissions(&state);
            handle.stop_graceful(Duration::from_secs(2));
        })
    });
    // The stop token is a third way to end serving, and the one an embedding
    // process uses. It only stops the listener: the composition's own cleanup
    // runs once the accept loop has returned, below.
    let stopped = {
        let handle = server.handle();
        let stop = runtime.stop().clone();
        let runtime_for_stop = Arc::clone(&runtime);
        let state_for_stop = state.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = stop.cancelled() => {
                    tracing::info!("runtime stop requested; stopping the listener");
                    runtime_for_stop.close_admissions(&state_for_stop);
                    handle.stop_graceful(Duration::from_secs(2));
                }
                // Serving ended on its own: nothing to stop. Keep this task
                // alive so the caller's abort below is what ends it.
                () = std::future::pending() => {}
            }
        })
    };
    server.serve(router).await;
    for task in [watcher, signal_task, Some(stopped)].into_iter().flatten() {
        task.abort();
        let _ = task.await;
    }
}

/// Serve on `acceptor`. With `idle = Some(grace)` the server stops itself
/// once [`lifecycle::Lifecycle::try_close`] says no lease, no turn and a full
/// `grace` of quiet. With [`Signals::Handle`], SIGINT and SIGTERM stop it
/// gracefully too. Cancelling [`runtime::Runtime::stop`] also stops it, which
/// is how an embedding caller (`ox acp` own mode) asks the listener to end.
///
/// However serving ends, [`runtime::Runtime::shutdown`] then closes
/// admissions and awaits everything the composition owns: actors, the shell
/// domain, maintenance producers, MCP transports and the database's rollback
/// cleanup. A SIGKILL of ox cannot be handled. Never composes state or reads
/// the real home.
pub async fn serve_with(
    acceptor: impl salvo::conn::Acceptor,
    state: AppState,
    router: Router,
    idle: Option<Duration>,
    signals: Signals,
) -> Result<()> {
    serve_listener(acceptor, &state, router, idle, signals).await;
    state.runtime.shutdown(&state).await
}

/// Resolve with the name of the first shutdown signal: SIGINT (ctrl+c) or
/// SIGTERM. A signal whose handler cannot be registered is logged and never
/// resolves, so a registration failure cannot stop the server.
async fn shutdown_signal() -> &'static str {
    use tokio::signal::unix;

    let interrupt = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::warn!(error = %error, "unable to listen for SIGINT");
            std::future::pending::<()>().await;
        }
    };
    let terminate = async {
        match unix::signal(unix::SignalKind::terminate()) {
            Ok(mut terminate) => {
                terminate.recv().await;
            }
            Err(error) => {
                tracing::warn!(error = %error, "unable to listen for SIGTERM");
                std::future::pending::<()>().await;
            }
        }
    };
    tokio::select! {
        () = interrupt => "SIGINT",
        () = terminate => "SIGTERM",
    }
}
