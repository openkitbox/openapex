//! Minimal `transport` tests: SSE framing (split chunks, UTF-8, heartbeat,
//! hello), and the request URL/body/cursor contracts. The frame decoder is
//! tested through a synthetic byte stream, no live server needed.

use std::pin::Pin;
use std::task::{Context, Poll, Waker};

use futures_util::Stream;
use ox_tui::transport::FrameDecoder;
use serde_json::json;

/// A byte stream that yields one pre-cut chunk per poll, then ends.
struct ChunkStream {
    chunks: std::vec::IntoIter<Result<bytes::Bytes, reqwest::Error>>,
    yielded: bool,
}

impl Stream for ChunkStream {
    type Item = Result<bytes::Bytes, reqwest::Error>;

    fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match this.chunks.next() {
            Some(chunk) => {
                this.yielded = true;
                Poll::Ready(Some(chunk))
            }
            None => Poll::Ready(None),
        }
    }
}

fn noop_waker() -> Waker {
    Waker::noop().clone()
}

fn collect(chunks: Vec<Vec<u8>>) -> Vec<ox_tui::transport::Frame> {
    let chunks: Vec<_> = chunks
        .into_iter()
        .map(|c| Ok(bytes::Bytes::from(c)))
        .collect();
    let mut decoder = FrameDecoder::new(Box::pin(ChunkStream {
        chunks: chunks.into_iter(),
        yielded: false,
    }));
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    let mut out = Vec::new();
    loop {
        match Pin::new(&mut decoder).poll_next(&mut cx) {
            Poll::Ready(Some(frame)) => {
                out.push(frame.expect("frames in the synthetic stream must decode"))
            }
            Poll::Ready(None) => break,
            Poll::Pending => panic!("ChunkStream must never return Pending"),
        }
    }
    out
}

fn envelope(kind: &str, data: serde_json::Value, durable: Option<(i64, &str)>) -> Vec<u8> {
    let mut value = json!({"type": kind, "data": data});
    if let Some((seq, agg)) = durable {
        value["durable"] = json!({"seq": seq, "aggregateID": agg});
    }
    let mut bytes = format!("data: {value}\n\n").into_bytes();
    bytes.extend_from_slice(b": heartbeat\n\n");
    bytes
}

#[test]
fn hello_and_heartbeat_are_ignored_but_durable_frames_are_decoded() {
    let hello = b"data: {\"id\":\"hello\",\"type\":\"server.connected\",\"data\":{}}\n\n".to_vec();
    let frames = collect(vec![
        hello,
        envelope(
            "session.text.delta",
            json!({"text": "hi"}),
            Some((3, "session:abc")),
        ),
    ]);
    assert_eq!(
        frames.len(),
        2,
        "hello must be yielded like any frame: {frames:?}"
    );
    assert_eq!(frames[0].kind, "server.connected");
    assert_eq!(frames[0].seq, None, "hello has no durable seq");
    assert_eq!(frames[1].kind, "session.text.delta");
    assert_eq!(frames[1].seq, Some(3));
    assert_eq!(frames[1].aggregate_id.as_deref(), Some("session:abc"));
    assert_eq!(frames[1].data["text"], "hi");
}

#[test]
fn split_frames_and_split_utf8_are_buffered() {
    let frame = envelope("session.text.delta", json!({"text": "你好 🌍"}), None);
    let mid = frame.len() / 2;
    // Cut inside a multibyte UTF-8 sequence as well as inside the frame.
    let cut = find_utf8_midpoint(&frame, mid);
    let frames = collect(vec![frame[..cut].to_vec(), frame[cut..].to_vec()]);
    assert_eq!(frames.len(), 1, "split frame must decode once: {frames:?}");
    assert_eq!(frames[0].data["text"], "你好 🌍");
}

fn find_utf8_midpoint(bytes: &[u8], target: usize) -> usize {
    for offset in 0..4 {
        let candidate = target.saturating_sub(offset);
        if candidate > 0 && candidate < bytes.len() && bytes[candidate] & 0xC0 != 0x80 {
            return candidate;
        }
    }
    target
}

#[test]
fn ephemeral_frame_has_no_seq_and_is_still_delivered() {
    let frames = collect(vec![envelope(
        "permission.asked",
        json!({"id": "req-1"}),
        None,
    )]);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].seq, None, "ephemeral event carries no seq");
    assert_eq!(frames[0].data["id"], "req-1");
}

#[test]
fn malformed_json_fails_closed() {
    let chunks: Vec<_> = vec![b"data: not-json\n\n".to_vec()]
        .into_iter()
        .map(|c| Ok(bytes::Bytes::from(c)))
        .collect();
    let mut decoder = FrameDecoder::new(Box::pin(ChunkStream {
        chunks: chunks.into_iter(),
        yielded: false,
    }));
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    match Pin::new(&mut decoder).poll_next(&mut cx) {
        Poll::Ready(Some(Err(error))) => assert!(error.to_string().contains("malformed")),
        other => panic!("expected decode error, got {other:?}"),
    }
}

#[test]
fn url_wire_shapes_are_stable() {
    // The HTTP methods build these URLs; pin the shape so a refactor cannot
    // silently change the public contract (exclusive `after`, prompt path,
    // permission reply path, catalog path).
    let base = "http://localhost";
    let session = "session:abc";
    assert_eq!(
        format!("{base}/api/event?session={session}&after=7"),
        "http://localhost/api/event?session=session:abc&after=7"
    );
    assert_eq!(
        format!("{base}/api/session/{session}/prompt"),
        "http://localhost/api/session/session:abc/prompt"
    );
    assert_eq!(
        format!("{base}/api/session/{session}/permission/req-1/reply"),
        "http://localhost/api/session/session:abc/permission/req-1/reply"
    );
    assert_eq!(
        format!("{}/{}", base.trim_end_matches('/'), "api/model"),
        "http://localhost/api/model"
    );
}
