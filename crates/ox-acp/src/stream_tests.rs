use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use futures_util::{Stream, StreamExt as _};
use salvo::conn::Listener as _;
use salvo::http::header::{CONTENT_TYPE, HeaderValue};
use salvo::prelude::{Depot, Response, Router, Server};
use tokio::sync::{Notify, mpsc};

use super::{Frame, FrameDecoder, MAX_FRAME_BYTES, find_boundary, open_with_timeout};
use crate::backend::{LeaseDrain, Lifetime};

fn decoder_from_chunks(chunks: Vec<anyhow::Result<Bytes>>, max_frame_bytes: usize) -> FrameDecoder {
    FrameDecoder::new(
        Box::pin(futures_util::stream::iter(chunks)),
        max_frame_bytes,
    )
}

#[tokio::test]
async fn decodes_lf_and_crlf_frames_and_ignores_comments() -> anyhow::Result<()> {
    let payload = concat!(
        ": heartbeat\n\n",
        "data: {\"type\":\"server.connected\",\"data\":{}}\n\n",
        ": keepalive\r\n\r\n",
        "data: {\"type\":\"session.text.delta\",\"data\":{\"delta\":\"hi\"},\"durable\":{\"seq\":7,\"aggregateID\":\"ses_1\"}}\r\n\r\n",
        "data: {\r\n",
        "data: \"type\": \"multiline\",\r\n",
        "data: \"data\": {\"ok\": true}\r\n",
        "data: }\r\n\r\n",
    );
    let mut decoder = decoder_from_chunks(
        vec![Ok(Bytes::from_static(payload.as_bytes()))],
        MAX_FRAME_BYTES,
    );

    let first = decoder.next().await.expect("first frame")?;
    assert_eq!(first.kind, "server.connected");
    assert_eq!(first.seq, None);

    let second = decoder.next().await.expect("second frame")?;
    assert_eq!(second.kind, "session.text.delta");
    assert_eq!(second.seq, Some(7));
    assert_eq!(second.aggregate_id.as_deref(), Some("ses_1"));
    assert_eq!(second.data["delta"], "hi");

    let third = decoder.next().await.expect("third frame")?;
    assert_eq!(third.kind, "multiline");
    assert_eq!(third.data["ok"], true);

    assert!(
        decoder.next().await.is_none(),
        "expected clean EOF after last frame"
    );
    Ok(())
}

#[tokio::test]
async fn decodes_crlf_and_multibyte_utf8_split_across_one_byte_chunks() -> anyhow::Result<()> {
    let payload = "data: {\"type\":\"utf8.test\",\"data\":{\"text\":\"你好🚀世界\"}}\r\n\r\n\
                   data: {\"type\":\"second\",\"data\":{\"text\":\"ok\"}}\n\n";
    let chunks: Vec<anyhow::Result<Bytes>> = payload
        .as_bytes()
        .iter()
        .map(|byte| Ok(Bytes::copy_from_slice(&[*byte])))
        .collect();
    let mut decoder = decoder_from_chunks(chunks, MAX_FRAME_BYTES);

    let first = decoder.next().await.expect("first utf8 frame")?;
    assert_eq!(first.kind, "utf8.test");
    assert_eq!(first.data["text"], "你好🚀世界");

    let second = decoder.next().await.expect("second frame")?;
    assert_eq!(second.kind, "second");
    assert_eq!(second.data["text"], "ok");

    assert!(
        decoder.next().await.is_none(),
        "expected EOF after second frame"
    );
    Ok(())
}

#[tokio::test]
async fn scan_from_advances_monotonically_and_resets_after_frame() -> anyhow::Result<()> {
    let (tx, mut rx) = mpsc::unbounded_channel::<anyhow::Result<Bytes>>();
    let stream = futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx));
    let mut decoder = FrameDecoder::new(Box::pin(stream), MAX_FRAME_BYTES);

    // Feed a partial chunk with no boundary and verify scan_from moves forward
    // while keeping a 3-byte overlap for `\r\n\r\n`.
    tx.send(Ok(Bytes::from_static(b"data: {\"type\":\"chunked\",")))?;
    let pending = futures_util::poll!(decoder.next());
    assert!(
        pending.is_pending(),
        "incomplete frame should remain pending"
    );
    assert_eq!(decoder.scan_from, decoder.buffer.len().saturating_sub(3));
    assert!(
        decoder.scan_from > 0,
        "scan_from must advance past scanned prefix"
    );

    let prev_scan = decoder.scan_from;
    tx.send(Ok(Bytes::from_static(b"\"data\":{\"n\":1}}\r\n\r")))?;
    let pending = futures_util::poll!(decoder.next());
    assert!(
        pending.is_pending(),
        "missing final LF of CRLFCRLF should stay pending"
    );
    assert!(
        decoder.scan_from > prev_scan,
        "scan_from should advance monotonically across partial chunks"
    );

    tx.send(Ok(Bytes::from_static(b"\n")))?;
    let frame = decoder.next().await.expect("completed frame")?;
    assert_eq!(frame.kind, "chunked");
    assert_eq!(frame.data["n"], 1);
    assert_eq!(
        decoder.scan_from, 0,
        "scan_from must reset after draining a frame"
    );
    Ok(())
}

#[tokio::test]
async fn oversized_frame_fails_closed_without_boundary() {
    let chunks = vec![
        Ok(Bytes::from_static(b"data: {\"type\":\"big\",\"data\":\"")),
        Ok(Bytes::from(vec![b'a'; 64])),
        Ok(Bytes::from_static(b"\"}\n\n")),
    ];
    let mut decoder = decoder_from_chunks(chunks, 64);

    let err = decoder
        .next()
        .await
        .expect("oversized frame should yield error")
        .expect_err("oversized frame must fail");
    assert!(
        err.to_string().contains("exceeds maximum size"),
        "unexpected error: {err}"
    );
    assert!(
        decoder.next().await.is_none(),
        "decoder must terminate after fail-closed cap violation"
    );
}

#[tokio::test]
async fn oversized_single_chunk_frame_with_boundary_fails_closed() {
    let raw = format!(
        "data: {{\"type\":\"big\",\"data\":\"{}\"}}\r\n\r\n",
        "x".repeat(80)
    );
    let mut decoder = decoder_from_chunks(vec![Ok(Bytes::from(raw))], 64);

    let err = decoder
        .next()
        .await
        .expect("oversized frame should yield error")
        .expect_err("oversized frame with boundary must fail");
    assert!(
        err.to_string().contains("exceeds maximum size"),
        "unexpected error: {err}"
    );
    assert!(decoder.next().await.is_none(), "decoder must stay done");
}

#[tokio::test]
async fn multiple_small_frames_in_one_chunk_succeed_above_single_frame_cap() -> anyhow::Result<()> {
    let frame_a = "data: {\"type\":\"a\",\"data\":{}}\n\n";
    let frame_b = "data: {\"type\":\"b\",\"data\":{}}\n\n";
    let combined = format!("{frame_a}{frame_b}");
    let cap = frame_a.len();
    assert!(
        combined.len() > cap,
        "combined chunk should exceed single-frame cap"
    );

    let mut decoder = decoder_from_chunks(vec![Ok(Bytes::from(combined))], cap);
    let first: Frame = decoder.next().await.expect("first frame")?;
    let second: Frame = decoder.next().await.expect("second frame")?;
    assert_eq!(first.kind, "a");
    assert_eq!(second.kind, "b");
    assert!(decoder.next().await.is_none());
    Ok(())
}

#[tokio::test]
async fn incomplete_frame_at_eof_fails_closed() {
    let mut decoder = decoder_from_chunks(
        vec![Ok(Bytes::from_static(b"data: {\"type\":\"partial\"}"))],
        MAX_FRAME_BYTES,
    );
    let err = decoder
        .next()
        .await
        .expect("incomplete EOF should yield error")
        .expect_err("incomplete EOF must fail");
    assert!(
        err.to_string().contains("incomplete SSE frame at EOF"),
        "unexpected error: {err}"
    );
    assert!(decoder.next().await.is_none());
}

#[test]
fn find_boundary_handles_mixed_and_offset_separators() {
    assert_eq!(find_boundary(b"data: 1\n\n", 0), Some((7, 2)));
    assert_eq!(find_boundary(b"data: 1\r\n\r\n", 0), Some((7, 4)));
    assert_eq!(find_boundary(b"data: 1\r\n\r\n", 7), Some((7, 4)));
    assert_eq!(find_boundary(b"data: 1\r\n\r\n", 8), None);
    assert_eq!(find_boundary(b"data: 1\r\n\n", 0), Some((8, 2)));
    assert_eq!(find_boundary(b"short", 100), None);
}

struct MockStreamBody {
    rx: mpsc::Receiver<String>,
}

impl Stream for MockStreamBody {
    type Item = Result<String, std::convert::Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx).map(|item| item.map(Ok))
    }
}

struct LeaseMockState {
    heartbeats_sent: AtomicUsize,
    closed: Notify,
}

#[salvo::handler]
async fn mock_lease(depot: &mut Depot, res: &mut Response) {
    let state = depot
        .get_typed::<Arc<LeaseMockState>>()
        .expect("lease mock state");
    let (tx, rx) = mpsc::channel::<String>(1);
    let state = Arc::clone(state);
    tokio::spawn(async move {
        if tx.send(": lease\n\n".to_owned()).await.is_err() {
            state.closed.notify_one();
            return;
        }
        let mut interval = tokio::time::interval(Duration::from_millis(5));
        loop {
            tokio::select! {
                () = tx.closed() => {
                    state.closed.notify_one();
                    return;
                }
                _ = interval.tick() => {
                    // Send a substantial payload per tick so an unread response
                    // would quickly stall the bounded channel / socket buffer.
                    let chunk = format!(": heartbeat {}\n\n", "x".repeat(4096));
                    if tx.send(chunk).await.is_err() {
                        state.closed.notify_one();
                        return;
                    }
                    state.heartbeats_sent.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
    });
    res.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    res.stream(MockStreamBody { rx });
}

#[tokio::test]
async fn backend_lease_drain_consumes_heartbeats_and_closes_on_shutdown() -> anyhow::Result<()> {
    let state = Arc::new(LeaseMockState {
        heartbeats_sent: AtomicUsize::new(0),
        closed: Notify::new(),
    });
    let acceptor = salvo::conn::TcpListener::new("127.0.0.1:0")
        .try_bind()
        .await?;
    let addr = acceptor.local_addr()?;
    let router = Router::with_path("ox/lease")
        .hoop(salvo::affix_state::inject(Arc::clone(&state)))
        .get(mock_lease);
    let server = tokio::spawn(Server::new(acceptor).serve(router));

    let http = reqwest::Client::builder().no_proxy().build()?;
    let response = http.get(format!("http://{addr}/ox/lease")).send().await?;
    assert!(response.status().is_success());

    let lifetime = Lifetime::Leased(LeaseDrain::spawn(response));

    // Wait until the server has pushed many heartbeats without blocking.
    tokio::time::timeout(Duration::from_secs(3), async {
        while state.heartbeats_sent.load(Ordering::SeqCst) < 25 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("lease drain should keep consuming heartbeats without stalling server");

    let closed_waiter = state.closed.notified();
    lifetime.shutdown().await;
    tokio::time::timeout(Duration::from_secs(3), closed_waiter)
        .await
        .expect("server lease task should observe connection close promptly after shutdown");

    server.abort();
    Ok(())
}

#[tokio::test]
async fn backend_lease_drop_aborts_drain_and_releases_server_stream() -> anyhow::Result<()> {
    let state = Arc::new(LeaseMockState {
        heartbeats_sent: AtomicUsize::new(0),
        closed: Notify::new(),
    });
    let acceptor = salvo::conn::TcpListener::new("127.0.0.1:0")
        .try_bind()
        .await?;
    let addr = acceptor.local_addr()?;
    let router = Router::with_path("ox/lease")
        .hoop(salvo::affix_state::inject(Arc::clone(&state)))
        .get(mock_lease);
    let server = tokio::spawn(Server::new(acceptor).serve(router));

    let http = reqwest::Client::builder().no_proxy().build()?;
    let response = http.get(format!("http://{addr}/ox/lease")).send().await?;
    assert!(response.status().is_success());

    let lifetime = Lifetime::Leased(LeaseDrain::spawn(response));
    tokio::time::timeout(Duration::from_secs(3), async {
        while state.heartbeats_sent.load(Ordering::SeqCst) < 5 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("lease drain should consume initial heartbeats");

    let closed_waiter = state.closed.notified();
    drop(lifetime);
    tokio::time::timeout(Duration::from_secs(3), closed_waiter)
        .await
        .expect(
            "dropping Lifetime::Leased without shutdown must still abort drain and close lease",
        );

    server.abort();
    Ok(())
}

#[salvo::handler]
async fn slow_headers_event_stream(res: &mut Response) {
    tokio::time::sleep(Duration::from_secs(5)).await;
    res.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
}

#[salvo::handler]
async fn delayed_body_event_stream(res: &mut Response) {
    let (tx, rx) = mpsc::channel::<String>(2);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        let _ = tx
            .send("data: {\"type\":\"server.connected\",\"data\":{}}\r\n\r\n".to_owned())
            .await;
    });
    res.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    res.stream(MockStreamBody { rx });
}

#[tokio::test]
async fn open_times_out_on_hung_headers_but_not_long_lived_body() -> anyhow::Result<()> {
    let acceptor = salvo::conn::TcpListener::new("127.0.0.1:0")
        .try_bind()
        .await?;
    let addr = acceptor.local_addr()?;
    let router = Router::new()
        .push(Router::with_path("slow/api/event").get(slow_headers_event_stream))
        .push(Router::with_path("live/api/event").get(delayed_body_event_stream));
    let server = tokio::spawn(Server::new(acceptor).serve(router));

    let http = reqwest::Client::builder().no_proxy().build()?;

    let err = open_with_timeout(
        &http,
        &format!("http://{addr}/slow"),
        None,
        None,
        Duration::from_millis(60),
    )
    .await
    .err()
    .expect("hung response headers must time out");
    assert!(
        err.data
            .as_ref()
            .and_then(serde_json::Value::as_str)
            .is_some_and(|msg| msg.contains("timed out")),
        "expected timeout error, got {err:?}"
    );

    // Once headers arrive within the timeout, the body stream itself must not
    // be killed when frames arrive later than `header_timeout`.
    let mut stream = open_with_timeout(
        &http,
        &format!("http://{addr}/live"),
        None,
        None,
        Duration::from_millis(60),
    )
    .await
    .expect("live stream headers should succeed quickly");
    let frame = stream
        .next()
        .await?
        .expect("delayed body frame should arrive after header timeout");
    assert_eq!(frame.kind, "server.connected");

    server.abort();
    Ok(())
}
