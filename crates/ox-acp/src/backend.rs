//! Select the ox HTTP backend and manage its lifetime for one ACP connection.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use ox_core::config::Config;
use reqwest::header::{AUTHORIZATION, HeaderMap};
use reqwest::{Client, Response};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use url::Url;

/// Timeout for control-plane HTTP requests and SSE response headers.
pub(crate) const CONTROL_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);
const SOCKET_ORIGIN: &str = "http://localhost";

pub(super) struct Backend {
    pub(super) http: Client,
    pub(super) base: String,
    pub(super) lifetime: Lifetime,
}

/// Background drain for a `/ox/lease` SSE response body.
///
/// Consumes periodic server heartbeats so the socket buffer never stalls, and
/// aborts the task on drop or shutdown so the HTTP connection closes promptly
/// and releases the server's lease guard.
pub(super) struct LeaseDrain {
    task: Option<JoinHandle<()>>,
}

impl LeaseDrain {
    pub(super) fn spawn(lease: Response) -> Self {
        Self {
            task: Some(spawn_lease_drain(lease)),
        }
    }

    async fn shutdown(mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Drop for LeaseDrain {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

pub(super) fn spawn_lease_drain(mut lease: Response) -> JoinHandle<()> {
    tokio::spawn(async move { while let Ok(Some(_)) = lease.chunk().await {} })
}

pub(super) enum Lifetime {
    Attached,
    Leased(LeaseDrain),
    Owned {
        stop: CancellationToken,
        served: JoinHandle<Result<()>>,
    },
}

impl Backend {
    pub(super) async fn connect(explicit_base: Option<String>, config: Config) -> Result<Self> {
        if let Some(base) = explicit_base {
            let (base, headers) = explicit_endpoint(&base)?;
            let http = Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .default_headers(headers)
                .build()?;
            let status = probe(&http, &base)
                .await
                .context("ox acp: could not reach --server")?;
            ensure!(
                status.is_success(),
                "ox acp: --server /api/info returned {status}"
            );
            return Ok(Self {
                http,
                base,
                lifetime: Lifetime::Attached,
            });
        }
        if let Some(backend) = Self::local_socket().await? {
            return Ok(backend);
        }
        let base = format!("http://{}", config.listen);
        let http = Client::builder().connect_timeout(CONNECT_TIMEOUT).build()?;
        if probe(&http, &base)
            .await
            .is_ok_and(|status| status.is_success())
        {
            return Ok(Self {
                http,
                base,
                lifetime: Lifetime::Attached,
            });
        }
        Self::start(http, config).await
    }

    async fn local_socket() -> Result<Option<Self>> {
        let socket = ox_schema::paths::socket_path();
        let http = Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .unix_socket(socket.as_path())
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        // Bound the wait for headers, not the lifetime of the streaming lease.
        let lease = tokio::time::timeout(
            PROBE_TIMEOUT,
            http.get(format!("{SOCKET_ORIGIN}/ox/lease")).send(),
        )
        .await;
        match lease {
            Ok(Ok(lease)) if lease.status().is_success() => {
                return Ok(Some(Self {
                    http,
                    base: SOCKET_ORIGIN.to_owned(),
                    lifetime: Lifetime::Leased(LeaseDrain::spawn(lease)),
                }));
            }
            Ok(Ok(response)) => {
                tracing::debug!(status = %response.status(), path = %socket.display(), "local ACP socket is unavailable");
            }
            Ok(Err(error)) => {
                tracing::debug!(%error, path = %socket.display(), "local ACP socket probe failed");
            }
            Err(_) => {
                tracing::debug!(path = %socket.display(), "local ACP socket probe timed out");
            }
        }
        // Automatic discovery can still use the configured TCP endpoint.
        Ok(None)
    }

    async fn start(http: Client, mut config: Config) -> Result<Self> {
        use salvo::conn::Listener as _;

        // Bind before composing so a bind failure cannot leave an open DB or children.
        let acceptor = salvo::conn::TcpListener::new("127.0.0.1:0")
            .try_bind()
            .await
            .context("ox acp: binding an ephemeral port failed")?;
        let addr = acceptor
            .local_addr()
            .context("ox acp: reading the bound port failed")?;
        config.listen = addr.to_string();
        let (state, router) = ox_server::compose(config)
            .await
            .context("ox acp: composing the in-process server failed")?;
        let stop = state.runtime.stop().clone();
        let served = tokio::spawn(ox_server::serve_on(acceptor, state, router));
        tracing::info!(%addr, "ox acp owns an in-process server");
        Ok(Self {
            http,
            base: format!("http://{addr}"),
            lifetime: Lifetime::Owned { stop, served },
        })
    }
}

impl Lifetime {
    pub(super) async fn shutdown(self) {
        match self {
            Self::Attached => {}
            Self::Leased(drain) => drain.shutdown().await,
            Self::Owned { stop, served } => {
                stop.cancel();
                match served.await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => tracing::error!(%error, "ox acp: in-process server failed"),
                    Err(error) => tracing::error!(%error, "ox acp: serve task did not finish"),
                }
            }
        }
    }
}

async fn probe(http: &Client, base: &str) -> reqwest::Result<reqwest::StatusCode> {
    let response = http
        .get(format!("{base}/api/info"))
        .timeout(PROBE_TIMEOUT)
        .send()
        .await?;
    Ok(response.status())
}

pub(super) fn parse_url(base: &str) -> Result<Url> {
    let url = Url::parse(base).context("ox acp: invalid --server URL")?;
    ensure!(
        matches!(url.scheme(), "http" | "https") && url.has_host(),
        "ox acp: --server must be an http(s) URL"
    );
    ensure!(
        url.query().is_none() && url.fragment().is_none(),
        "ox acp: --server cannot include a query or fragment"
    );
    if !is_loopback(&url) && std::env::var_os("OX_ACP_ALLOW_REMOTE").is_none() {
        anyhow::bail!(
            "ox acp: remote --server requires OX_ACP_ALLOW_REMOTE=1 (prompts are sent in clear text)"
        );
    }
    Ok(url)
}

fn is_loopback(url: &Url) -> bool {
    match url.host_str() {
        Some("localhost") => true,
        Some(host) => host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback()),
        None => false,
    }
}

fn explicit_endpoint(base: &str) -> Result<(String, HeaderMap)> {
    let mut url = parse_url(base)?;
    let mut headers = HeaderMap::new();
    if !url.username().is_empty() || url.password().is_some() {
        let username = percent_encoding::percent_decode_str(url.username())
            .decode_utf8()
            .context("ox acp: --server username is not UTF-8")?;
        let password = percent_encoding::percent_decode_str(url.password().unwrap_or_default())
            .decode_utf8()
            .context("ox acp: --server password is not UTF-8")?;
        ensure!(
            !username.contains(':'),
            "ox acp: invalid Basic username in --server URL"
        );
        let mut authorization = reqwest::header::HeaderValue::from_str(&format!(
            "Basic {}",
            base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                format!("{username}:{password}")
            )
        ))?;
        authorization.set_sensitive(true);
        headers.insert(AUTHORIZATION, authorization);
        url.set_username("")
            .map_err(|_| anyhow!("ox acp: invalid --server credentials"))?;
        url.set_password(None)
            .map_err(|_| anyhow!("ox acp: invalid --server credentials"))?;
    }
    Ok((url.as_str().trim_end_matches('/').to_owned(), headers))
}
