//! Transport: the framed SSE event stream plus the HTTP request surface the
//! TUI drives (prompt, interrupt, permission reply, catalog lists, message
//! history). Nothing here knows how anything is rendered.
//!
//! Wire contract (evidence: completion research): `GET /api/event` yields
//! `data: {json}\n\n`; `session` without `after` is a 400, so a live-only
//! subscription uses the global stream and filters client-side. Reconnect is
//! always `?session=<id>&after=<lastSeq>` with exclusive `seq > after`.
//! Ephemeral events carry no `durable` seq; gaps there are tolerated.
//!
//! Connection discovery mirrors `ox-acp`'s backend (copied contract, not a
//! dependency): explicit URL > Unix-socket lease > configured TCP. This
//! client never starts or restarts a server. Every request carries
//! `x-opencode-directory`; the directory stored here is the one the server
//! echoes back, never the server's own cwd.

use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use futures_util::Stream;
use ox_core::config::Config;
use reqwest::header::{AUTHORIZATION, HeaderMap};
use serde_json::Value;
use url::Url;

const PROBE_TIMEOUT: Duration = Duration::from_millis(500);
const SOCKET_ORIGIN: &str = "http://localhost";
const DIRECTORY_HEADER: &str = "x-opencode-directory";

/// One decoded event frame (flattened envelope).
#[derive(Debug)]
pub struct Frame {
    /// Durable sequence number; `None` on ephemeral / hello frames.
    pub seq: Option<i64>,
    /// Durable aggregate (session) identity, when present.
    pub aggregate_id: Option<String>,
    /// Event type string, e.g. `session.text.delta`.
    pub kind: String,
    /// Event payload (`data` member of the envelope).
    pub data: Value,
}

/// A live SSE connection. `next` returns framing/JSON errors to the caller so
/// it can fail closed rather than reconnecting forever.
pub struct EventStream {
    inner: FrameDecoder,
    session: Option<String>,
}

impl EventStream {
    /// Open (or reopen) the event stream. Returns once headers are in; never
    /// waits for the first frame.
    ///
    /// Scoped streams require the cursor (`session` without `after` is a
    /// 400), so a live-only subscription uses the global stream and filters
    /// by session client-side.
    pub async fn open(
        http: &reqwest::Client,
        base: &str,
        session_id: Option<&str>,
        after: Option<i64>,
    ) -> Result<Self> {
        let url = match (session_id, after) {
            (Some(session), Some(seq)) => {
                format!("{base}/api/event?session={session}&after={seq}")
            }
            _ => format!("{base}/api/event"),
        };
        let response = http
            .get(&url)
            .send()
            .await
            .with_context(|| format!("event stream `{url}` failed"))?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            return Err(anyhow!("event stream `{url}` answered {status}: {body}"));
        }
        let stream = EventStream {
            inner: FrameDecoder {
                inner: Box::pin(response.bytes_stream()),
                buffer: Vec::new(),
                done: false,
            },
            session: session_id.map(str::to_owned),
        };
        Ok(stream)
    }

    /// Session this stream is scoped to, if any.
    #[must_use]
    pub fn session(&self) -> Option<&str> {
        self.session.as_deref()
    }

    /// Next frame, or `Ok(None)` when the stream ended.
    pub async fn next(&mut self) -> Result<Option<Frame>> {
        use futures_util::StreamExt;
        match self.inner.next().await {
            Some(Ok(frame)) => Ok(Some(frame)),
            Some(Err(error)) => Err(error),
            None => Ok(None),
        }
    }
}

/// Byte-buffered SSE framer: tolerates arbitrarily split chunks and split
/// UTF-8, drops `: heartbeat` comments, terminates frames on blank lines.
pub struct FrameDecoder {
    inner: Pin<Box<dyn Stream<Item = reqwest::Result<bytes::Bytes>> + Send>>,
    buffer: Vec<u8>,
    done: bool,
}

impl FrameDecoder {
    /// Build a decoder over an arbitrary byte stream (used by tests).
    #[must_use]
    pub fn new(inner: Pin<Box<dyn Stream<Item = reqwest::Result<bytes::Bytes>> + Send>>) -> Self {
        Self {
            inner,
            buffer: Vec::new(),
            done: false,
        }
    }
}

/// The HTTP client surface. Holds the resolved base, default headers
/// (directory + optional Basic), and session state.
pub struct OxClient {
    http: reqwest::Client,
    base: String,
    directory: String,
    /// Long-lived lease response for the unix-socket path; dropping it would
    /// release the server's client slot, so it lives as long as the client.
    /// Held to keep the unix-socket client slot alive; never read directly.
    lease: Option<reqwest::Response>,
}

impl OxClient {
    /// Build from an explicit base (already probed) or by discovery:
    /// explicit > Unix socket lease > configured TCP. The server is never
    /// started or restarted by the client.
    pub async fn connect(explicit_base: Option<String>, directory: String) -> Result<Self> {
        if let Some(base) = explicit_base {
            let (base, headers) = explicit_endpoint(&base)?;
            let http = client_builder(headers).build()?;
            let status = probe(&http, &base)
                .await
                .context("ox-tui: could not reach --server")?;
            ensure!(
                status.is_success(),
                "ox-tui: --server /api/info returned {status}"
            );
            return Ok(Self {
                http,
                base,
                directory,
                lease: None,
            });
        }
        if let Some(client) = Self::local_socket(&directory).await? {
            return Ok(client);
        }
        // Fall back to the configured TCP endpoint only; never compose an
        // in-process server (that is `ox acp`'s job, and starting one from a
        // client that is supposed to attach to a running server is wrong).
        let config = load_config()?;
        let base = format!("http://{}", config.listen);
        let http = client_builder(HeaderMap::new()).build()?;
        let status = probe(&http, &base)
            .await
            .context("ox-tui: could not reach the configured ox server")?;
        ensure!(
            status.is_success(),
            "ox-tui: configured server /api/info returned {status}"
        );
        Ok(Self {
            http,
            base,
            directory,
            lease: None,
        })
    }

    async fn local_socket(directory: &str) -> Result<Option<Self>> {
        let socket = ox_schema::paths::socket_path();
        let http = match reqwest::Client::builder()
            .unix_socket(socket.as_path())
            .redirect(reqwest::redirect::Policy::none())
            .build()
        {
            Ok(http) => http,
            Err(error) => {
                tracing::debug!(%error, path = %socket.display(), "ox-tui: unix socket client unavailable");
                return Ok(None);
            }
        };
        // Bound the wait for headers, not the lifetime of the streaming lease.
        let lease = tokio::time::timeout(
            PROBE_TIMEOUT,
            http.get(format!("{SOCKET_ORIGIN}/ox/lease")).send(),
        )
        .await;
        match lease {
            Ok(Ok(lease)) if lease.status().is_success() => Ok(Some(Self {
                http,
                base: SOCKET_ORIGIN.to_owned(),
                directory: directory.to_owned(),
                lease: Some(lease),
            })),
            Ok(Ok(response)) => {
                tracing::debug!(status = %response.status(), path = %socket.display(), "ox-tui: local socket is unavailable");
                Ok(None)
            }
            Ok(Err(error)) => {
                tracing::debug!(%error, path = %socket.display(), "ox-tui: local socket probe failed");
                Ok(None)
            }
            Err(_) => {
                tracing::debug!(path = %socket.display(), "ox-tui: local socket probe timed out");
                Ok(None)
            }
        }
    }

    /// Resolved HTTP origin (`http://localhost` for the unix socket).
    #[must_use]
    pub fn base(&self) -> &str {
        &self.base
    }

    #[must_use]
    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    /// The directory echoed back by the server (never the server's own cwd).
    #[must_use]
    pub fn directory(&self) -> &str {
        &self.directory
    }

    /// Adopt the directory a response echoed back, so later requests use the
    /// server's view of the project directory.
    pub fn adopt_directory(&mut self, directory: &str) {
        if !directory.is_empty() {
            self.directory = directory.to_owned();
        }
    }

    /// `POST /api/session/{sessionID}/prompt` — enqueue a turn. Returns the
    /// envelope `data` (`Inbox.Info`).
    pub async fn post_prompt(&self, session_id: &str, body: &Value) -> Result<Value> {
        let url = format!("{}/api/session/{session_id}/prompt", self.base);
        let response = self
            .with_directory(self.http.post(&url).json(body))
            .send()
            .await
            .with_context(|| format!("prompt POST `{url}` failed"))?;
        self.checked_json(response).await
    }

    /// `POST /api/session/{sessionID}/interrupt` — abort the running turn.
    pub async fn post_interrupt(&self, session_id: &str) -> Result<bool> {
        let url = format!("{}/api/session/{session_id}/interrupt", self.base);
        let response = self
            .with_directory(self.http.post(&url))
            .send()
            .await
            .with_context(|| format!("interrupt POST `{url}` failed"))?;
        let value = self.checked_json(response).await?;
        Ok(value
            .get("interrupted")
            .and_then(Value::as_bool)
            .unwrap_or(false))
    }

    /// `POST /api/session/{sessionID}/permission/{requestID}/reply`.
    pub async fn post_permission_reply(
        &self,
        session_id: &str,
        request_id: &str,
        decision: &str,
        message: Option<&str>,
    ) -> Result<()> {
        let url = format!(
            "{}/api/session/{session_id}/permission/{request_id}/reply",
            self.base
        );
        let mut payload = serde_json::json!({ "decision": decision });
        if let Some(message) = message {
            payload["message"] = Value::String(message.to_owned());
        }
        let response = self
            .with_directory(self.http.post(&url).json(&payload))
            .send()
            .await
            .with_context(|| format!("permission reply POST `{url}` failed"))?;
        self.checked(response).await?;
        Ok(())
    }

    /// `GET /api/session/{id}/message` — history for rebuild after reconnect.
    pub async fn list_messages(&self, session_id: &str, cursor: Option<&str>) -> Result<Value> {
        let mut url = format!("{}/api/session/{session_id}/message?limit=100", self.base);
        match cursor {
            Some(cursor) => {
                url.push_str("&cursor=");
                url.extend(url::form_urlencoded::byte_serialize(cursor.as_bytes()));
            }
            None => url.push_str("&order=asc"),
        }
        let response = self
            .with_directory(self.http.get(&url))
            .send()
            .await
            .with_context(|| format!("message list GET `{url}` failed"))?;
        self.checked_json(response).await
    }

    /// `GET /api/model|provider|agent` — catalog rows (directory echoed).
    /// Returns the full envelope; callers read `location.directory`.
    pub async fn list_catalog(&self, path: &str) -> Result<Value> {
        let url = format!(
            "{}/{}",
            self.base.trim_end_matches('/'),
            path.trim_start_matches('/')
        );
        let response = self
            .with_directory(self.http.get(&url))
            .send()
            .await
            .with_context(|| format!("catalog GET `{url}` failed"))?;
        self.checked_json(response).await
    }

    fn with_directory(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        request.header(DIRECTORY_HEADER, &self.directory)
    }

    async fn checked(&self, response: reqwest::Response) -> Result<reqwest::Response> {
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(anyhow!("{status}: {body}"));
        }
        Ok(response)
    }

    async fn checked_json(&self, response: reqwest::Response) -> Result<Value> {
        let response = self.checked(response).await?;
        response
            .json()
            .await
            .context("decoding ox response JSON failed")
    }
}

impl Drop for OxClient {
    fn drop(&mut self) {
        // Dropping the lease releases the server's client slot explicitly.
        drop(self.lease.take());
    }
}

fn client_builder(headers: HeaderMap) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .default_headers(headers)
}

async fn probe(http: &reqwest::Client, base: &str) -> reqwest::Result<reqwest::StatusCode> {
    let response = http
        .get(format!("{base}/api/info"))
        .timeout(PROBE_TIMEOUT)
        .send()
        .await?;
    Ok(response.status())
}

fn load_config() -> Result<Config> {
    let path = default_config_path();
    Config::load_from(path)
}

fn default_config_path() -> PathBuf {
    // Mirrors ox's `~/.ox/ox.toml` convention; `OX_CONFIG_PATH` wins when set.
    if let Ok(path) = std::env::var("OX_CONFIG_PATH")
        && !path.is_empty()
    {
        return PathBuf::from(path);
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join(".ox").join("ox.toml");
    }
    PathBuf::from("ox.toml")
}

pub(super) fn parse_url(base: &str) -> Result<Url> {
    let url = Url::parse(base).context("ox-tui: invalid --server URL")?;
    ensure!(
        matches!(url.scheme(), "http" | "https") && url.has_host(),
        "ox-tui: --server must be an http(s) URL"
    );
    ensure!(
        url.query().is_none() && url.fragment().is_none(),
        "ox-tui: --server cannot include a query or fragment"
    );
    if !is_loopback(&url) && std::env::var_os("OX_TUI_ALLOW_REMOTE").is_none() {
        anyhow::bail!(
            "ox-tui: remote --server requires OX_TUI_ALLOW_REMOTE=1 (prompts are sent in clear text)"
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
        let username = percent_decode(url.username())?;
        let decoded_password = url.password().map(percent_decode).transpose()?;
        let pass = decoded_password.unwrap_or_default();
        ensure!(
            !username.contains(':'),
            "ox-tui: invalid Basic username in --server URL"
        );
        let mut authorization = reqwest::header::HeaderValue::from_str(&format!(
            "Basic {}",
            base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                format!("{username}:{pass}")
            )
        ))?;
        authorization.set_sensitive(true);
        headers.insert(AUTHORIZATION, authorization);
        url.set_username("")
            .map_err(|_| anyhow!("ox-tui: invalid --server credentials"))?;
        url.set_password(None)
            .map_err(|_| anyhow!("ox-tui: invalid --server credentials"))?;
    }
    Ok((url.as_str().trim_end_matches('/').to_owned(), headers))
}

fn percent_decode(value: &str) -> Result<String> {
    // `percent-encoding` is a transitive dep of `url`; decode manually to
    // avoid adding it directly (keeps the dependency surface minimal).
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..=i + 2]).unwrap_or("");
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).context("ox-tui: --server credentials are not UTF-8")
}

/// Index of the `\n\n` event separator, if a complete frame is buffered.
fn find_boundary(buffer: &[u8]) -> Option<usize> {
    buffer.windows(2).position(|pair| pair == b"\n\n")
}

fn decode(body: &str) -> Result<Frame> {
    let mut value: Value = serde_json::from_str(body)
        .map_err(|error| anyhow::anyhow!("malformed SSE data JSON: {error}"))?;
    let object = value
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("malformed SSE data: expected a JSON object"))?;
    let kind = object
        .remove("type")
        .and_then(|value| value.as_str().map(str::to_owned))
        .ok_or_else(|| anyhow::anyhow!("malformed SSE data: missing string type"))?;
    let seq = object
        .get("durable")
        .and_then(|durable| durable.get("seq"))
        .and_then(Value::as_i64);
    let aggregate_id = object
        .get("durable")
        .and_then(|durable| durable.get("aggregateID"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let data = object.remove("data").unwrap_or(Value::Null);
    Ok(Frame {
        seq,
        aggregate_id,
        kind,
        data,
    })
}

fn decode_event(event: &[u8]) -> Result<Option<Frame>> {
    let mut body = String::new();
    let mut has_data = false;
    for line in event.split(|byte| *byte == b'\n') {
        let line = std::str::from_utf8(line)
            .map_err(|error| anyhow::anyhow!("malformed SSE UTF-8: {error}"))?;
        if let Some(data) = line
            .strip_prefix("data: ")
            .or_else(|| line.strip_prefix("data:"))
        {
            has_data = true;
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(data);
        }
    }
    if !has_data {
        return Ok(None);
    }
    decode(&body).map(Some)
}

impl Stream for FrameDecoder {
    type Item = Result<Frame>;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if let Some(boundary) = find_boundary(&this.buffer) {
                let event: Vec<u8> = this.buffer.drain(..boundary + 2).collect();
                return match decode_event(&event) {
                    Ok(Some(frame)) => std::task::Poll::Ready(Some(Ok(frame))),
                    Ok(None) => continue,
                    Err(error) => std::task::Poll::Ready(Some(Err(error))),
                };
            }
            if this.done {
                return std::task::Poll::Ready(None);
            }
            match this.inner.as_mut().poll_next(cx) {
                std::task::Poll::Pending => return std::task::Poll::Pending,
                std::task::Poll::Ready(None) => this.done = true,
                std::task::Poll::Ready(Some(Ok(chunk))) => this.buffer.extend_from_slice(&chunk),
                std::task::Poll::Ready(Some(Err(error))) => {
                    this.done = true;
                    return std::task::Poll::Ready(Some(Err(error.into())));
                }
            }
            if this.done && !this.buffer.is_empty() {
                let buffered = this.buffer.len();
                this.buffer.clear();
                return std::task::Poll::Ready(Some(Err(anyhow::anyhow!(
                    "incomplete SSE frame at EOF ({buffered} bytes buffered)"
                ))));
            }
        }
    }
}
