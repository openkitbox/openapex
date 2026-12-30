//! SSE reader for `GET /api/event?session=<id>&after=<seq>`.
//!
//! The endpoint serves the upstream volatile stream when called without
//! parameters; with `session` + `after` it first replays that session's
//! durable log (exclusive cursor) and then continues live with no-dup
//! semantics at the boundary (header of `src/api/event.rs`). Frames are
//! `data: {json}\n\n` with an immediate `server.connected` frame and
//! `: heartbeat` comments every 15s.
//!
//! Reconnect discipline mirrors the server's own contract: a dropped or
//! lagged stream is reopened with `after=<last durable seq seen this turn>`
//! so durable events are not duplicated; ephemeral deltas (text/reasoning)
//! have no seq and a gap across a reconnect matches upstream's volatile
//! contract.

use std::time::Duration;

use futures_util::Stream;
use serde_json::Value;

use super::internal;

/// Maximum buffered size for a single SSE event frame (32 MiB).
const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;

type ByteStream = std::pin::Pin<Box<dyn Stream<Item = anyhow::Result<bytes::Bytes>> + Send>>;

/// One decoded event envelope: the flattened upstream `V2Event`.
#[derive(Debug)]
pub struct Frame {
    /// Durable sequence number; `None` on ephemeral frames and on the
    /// initial `server.connected` frame.
    pub seq: Option<i64>,
    /// Durable aggregate identity, when present.
    pub aggregate_id: Option<String>,
    /// Event type name, e.g. `session.text.delta`.
    pub kind: String,
    /// The event payload.
    pub data: Value,
}

/// A live SSE stream of [`Frame`]s, ending on transport errors (the caller
/// reconnects with its cursor per the server's documented repair path).
pub struct EventStream {
    inner: FrameDecoder,
}

/// Open (or reopen) the event stream for `session_id`.
///
/// `after` replays the durable log beyond the cursor; `None` connects live
/// only. Returns as soon as the response headers are in — never waits for
/// the first frame (the caller POSTs the prompt right after, and the hello
/// frame arrives as part of the stream).
pub async fn open(
    http: &reqwest::Client,
    base: &str,
    session_id: Option<&str>,
    after: Option<i64>,
) -> Result<EventStream, agent_client_protocol::Error> {
    open_with_timeout(
        http,
        base,
        session_id,
        after,
        super::backend::CONTROL_REQUEST_TIMEOUT,
    )
    .await
}

async fn open_with_timeout(
    http: &reqwest::Client,
    base: &str,
    session_id: Option<&str>,
    after: Option<i64>,
    header_timeout: Duration,
) -> Result<EventStream, agent_client_protocol::Error> {
    use futures_util::StreamExt as _;

    // Scoped streams require the cursor (`session` without `after` is a 400:
    // "pass `after=0`"), so a live-only subscription uses the global stream
    // and filters by session client-side.
    let url = match (session_id, after) {
        (Some(session), Some(seq)) => format!("{base}/api/event?session={session}&after={seq}"),
        _ => format!("{base}/api/event"),
    };
    let response = match tokio::time::timeout(header_timeout, http.get(&url).send()).await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => return Err(internal(format!("event stream `{url}` failed: {error}"))),
        Err(_) => {
            return Err(internal(format!(
                "event stream `{url}` timed out waiting for response headers"
            )));
        }
    };
    if !response.status().is_success() {
        let status = response.status().as_u16();
        let body = match tokio::time::timeout(header_timeout, response.text()).await {
            Ok(Ok(body)) => body,
            Ok(Err(error)) => return Err(internal(error)),
            Err(_) => {
                return Err(internal(format!(
                    "event stream `{url}` timed out reading error response ({status})"
                )));
            }
        };
        return Err(internal(format!(
            "event stream `{url}` answered {status}: {body}"
        )));
    }
    let body = response
        .bytes_stream()
        .map(|chunk| chunk.map_err(anyhow::Error::from));
    let stream = EventStream {
        inner: FrameDecoder::new(Box::pin(body), MAX_FRAME_BYTES),
    };
    Ok(stream)
}

impl EventStream {
    /// Next frame, or `Ok(None)` when the stream ended. Framing and JSON
    /// errors are returned to the turn so it can fail closed rather than
    /// reconnecting forever. The initial `server.connected` hello is yielded
    /// like any other frame; consumers drop it (it carries no `sessionID`).
    pub async fn next(&mut self) -> anyhow::Result<Option<Frame>> {
        use futures_util::StreamExt;
        match self.inner.next().await {
            Some(Ok(frame)) => Ok(Some(frame)),
            Some(Err(error)) => Err(error),
            None => Ok(None),
        }
    }
}

/// Index and separator length of the earliest `\n\n` or `\r\n\r\n` event
/// separator at or after `scan_from`.
fn find_boundary(buffer: &[u8], scan_from: usize) -> Option<(usize, usize)> {
    let mut index = scan_from.min(buffer.len());
    while index < buffer.len() {
        let rest = &buffer[index..];
        if rest.starts_with(b"\n\n") {
            return Some((index, 2));
        }
        if rest.starts_with(b"\r\n\r\n") {
            return Some((index, 4));
        }
        index += 1;
    }
    None
}

/// Parse one framed SSE event body (`data:` lines joined by newlines).
fn decode(body: &str) -> anyhow::Result<Frame> {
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

fn decode_event(event: &[u8]) -> anyhow::Result<Option<Frame>> {
    let mut body = String::new();
    let mut has_data = false;
    for line in event.split(|byte| *byte == b'\n') {
        let line = std::str::from_utf8(line)
            .map_err(|error| anyhow::anyhow!("malformed SSE UTF-8: {error}"))?;
        let line = line.strip_suffix('\r').unwrap_or(line);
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

/// SSE framing: events are separated by blank lines; `data:` lines carry the
/// JSON payload; comments (`: heartbeat`) and other fields are ignored.
///
/// The buffer is bytes, not `String`: a transport chunk can split a multibyte
/// UTF-8 sequence, and only a complete framed event is guaranteed valid UTF-8
/// (`data: {json}` is ASCII framing around UTF-8 payload bytes).
struct FrameDecoder {
    inner: ByteStream,
    buffer: Vec<u8>,
    scan_from: usize,
    max_frame_bytes: usize,
    done: bool,
}

impl FrameDecoder {
    fn new(inner: ByteStream, max_frame_bytes: usize) -> Self {
        Self {
            inner,
            buffer: Vec::new(),
            scan_from: 0,
            max_frame_bytes,
            done: false,
        }
    }

    fn fail_oversized(&mut self) -> std::task::Poll<Option<anyhow::Result<Frame>>> {
        self.buffer.clear();
        self.scan_from = 0;
        self.done = true;
        std::task::Poll::Ready(Some(Err(anyhow::anyhow!(
            "SSE frame exceeds maximum size of {} bytes",
            self.max_frame_bytes
        ))))
    }
}

impl Stream for FrameDecoder {
    type Item = anyhow::Result<Frame>;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if let Some((boundary, sep_len)) = find_boundary(&this.buffer, this.scan_from) {
                if boundary + sep_len > this.max_frame_bytes {
                    return this.fail_oversized();
                }
                let decoded = decode_event(&this.buffer[..boundary]);
                this.buffer.drain(..boundary + sep_len);
                this.scan_from = 0;
                return match decoded {
                    Ok(Some(frame)) => std::task::Poll::Ready(Some(Ok(frame))),
                    Ok(None) => continue,
                    Err(error) => std::task::Poll::Ready(Some(Err(error))),
                };
            }
            if this.buffer.len() > this.max_frame_bytes {
                return this.fail_oversized();
            }
            // Overlap by 3 bytes so a `\r\n\r\n` split across chunks is never missed.
            this.scan_from = this.buffer.len().saturating_sub(3);
            if this.done {
                return std::task::Poll::Ready(None);
            }
            match this.inner.as_mut().poll_next(cx) {
                std::task::Poll::Pending => return std::task::Poll::Pending,
                std::task::Poll::Ready(None) => this.done = true,
                std::task::Poll::Ready(Some(Ok(chunk))) => this.buffer.extend_from_slice(&chunk),
                std::task::Poll::Ready(Some(Err(error))) => {
                    this.buffer.clear();
                    this.scan_from = 0;
                    this.done = true;
                    return std::task::Poll::Ready(Some(Err(error)));
                }
            }
            if this.done && !this.buffer.is_empty() {
                let buffered = this.buffer.len();
                this.buffer.clear();
                this.scan_from = 0;
                return std::task::Poll::Ready(Some(Err(anyhow::anyhow!(
                    "incomplete SSE frame at EOF ({buffered} bytes buffered)"
                ))));
            }
        }
    }
}

#[cfg(test)]
#[path = "stream_tests.rs"]
mod tests;
