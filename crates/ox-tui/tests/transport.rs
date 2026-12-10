//! Transport tests: NDJSON framing, handshake golden, concurrent request
//! correlation, and notification → `Frame` dispatch. A loopback Unix listener
//! plays the server, so no live ox server or configured home is needed.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use ox_tui::transport::{
    FrameDecoder, FrameError, MAX_LINE_BYTES, RpcClient, frame_from_notification, parse_frame,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::time::{Duration, timeout};

static SOCKET_SEQ: AtomicU64 = AtomicU64::new(0);

struct SocketDir(PathBuf);

impl Drop for SocketDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0.join("rpc.sock"));
        let _ = std::fs::remove_dir(&self.0);
    }
}

fn socket() -> (SocketDir, PathBuf, UnixListener) {
    let dir = std::env::temp_dir().join(format!(
        "ox-tui-rpc-test-{}-{}",
        std::process::id(),
        SOCKET_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("test socket directory must be creatable");
    let path = dir.join("rpc.sock");
    let listener = UnixListener::bind(&path).expect("test socket must bind");
    (SocketDir(dir), path, listener)
}

/// One framed request. `pending` keeps extra lines from a read that carried
/// more than one frame, so a concurrent client never loses a request.
async fn next_request(
    socket: &mut UnixStream,
    decoder: &mut FrameDecoder,
    pending: &mut VecDeque<Vec<u8>>,
) -> Value {
    if let Some(line) = pending.pop_front() {
        return parse_frame(&line).expect("request must be a JSON object");
    }
    let mut buffer = [0u8; 4096];
    loop {
        let count = timeout(Duration::from_secs(5), socket.read(&mut buffer))
            .await
            .expect("mock server must not wait forever for a request")
            .expect("mock server read must succeed");
        assert!(count > 0, "client closed before sending a request");
        let lines = decoder
            .push(&buffer[..count])
            .expect("client must send valid NDJSON");
        let mut lines = lines.into_iter();
        if let Some(line) = lines.next() {
            pending.extend(lines);
            return parse_frame(&line).expect("request must be a JSON object");
        }
    }
}

async fn write_frame(socket: &mut UnixStream, value: &Value) {
    let mut wire = serde_json::to_vec(value).expect("mock response must serialize");
    wire.push(b'\n');
    socket
        .write_all(&wire)
        .await
        .expect("mock server write must succeed");
}

fn hello_result(id: &Value, directory: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "protocol": "ox-local-rpc",
            "version": 1,
            "location": { "directory": directory },
        },
    })
}

fn ok_result(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

#[test]
fn ndjson_buffers_half_lines_and_rejects_bad_roots() {
    let mut decoder = FrameDecoder::new();
    assert!(
        decoder
            .push(b"{\"jsonrpc\":\"2.0\",\"")
            .expect("partial line must buffer")
            .is_empty()
    );
    let lines = decoder
        .push(b"id\":1}\n[1,2]\n42\nnot-json\n")
        .expect("complete lines must be returned");
    assert_eq!(lines.len(), 4, "each newline yields one line");
    assert_eq!(parse_frame(&lines[0]).expect("object root")["id"], 1);
    assert_eq!(parse_frame(&lines[1]).unwrap_err(), FrameError::Batch);
    assert_eq!(
        parse_frame(&lines[2]).unwrap_err(),
        FrameError::InvalidRequest
    );
    assert_eq!(parse_frame(&lines[3]).unwrap_err(), FrameError::InvalidJson);
    assert_eq!(FrameError::InvalidJson.code(), -32700);
    assert_eq!(FrameError::Batch.code(), -32600);
}

#[test]
fn ndjson_enforces_the_16_mib_line_limit() {
    let mut decoder = FrameDecoder::new();
    let chunk = vec![b'a'; MAX_LINE_BYTES];
    decoder.push(&chunk).expect("exactly the limit is allowed");
    assert_eq!(
        decoder.push(b"b\n").unwrap_err(),
        FrameError::TooLong,
        "one byte past the limit must fail closed"
    );
}

#[tokio::test]
async fn hello_is_the_first_request_with_golden_params() {
    let (_dir, path, listener) = socket();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("client must connect");
        let mut decoder = FrameDecoder::new();
        let mut pending: VecDeque<Vec<u8>> = VecDeque::new();
        let first = next_request(&mut stream, &mut decoder, &mut pending).await;
        assert_eq!(first["jsonrpc"], "2.0");
        assert_eq!(first["id"], 1, "hello must be request 1");
        assert_eq!(first["method"], "hello", "hello must be the first request");
        assert_eq!(
            first["params"],
            json!({
                "protocol": "ox-local-rpc",
                "version": 1,
                "client": { "name": "ox-tui", "version": env!("CARGO_PKG_VERSION") },
                "location": { "directory": "/proj" },
            }),
            "hello params are a wire golden"
        );
        write_frame(&mut stream, &hello_result(&first["id"], "/proj")).await;
    });
    let client = RpcClient::connect(&path, "/proj")
        .await
        .expect("hello must succeed");
    assert_eq!(client.resolved_directory(), "/proj");
    server.await.expect("mock server must finish");
}

#[tokio::test]
async fn concurrent_calls_receive_their_own_out_of_order_responses() {
    let (_dir, path, listener) = socket();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("client must connect");
        let mut decoder = FrameDecoder::new();
        let mut pending: VecDeque<Vec<u8>> = VecDeque::new();
        let hello = next_request(&mut stream, &mut decoder, &mut pending).await;
        write_frame(&mut stream, &hello_result(&hello["id"], "/proj")).await;

        let first = next_request(&mut stream, &mut decoder, &mut pending).await;
        let second = next_request(&mut stream, &mut decoder, &mut pending).await;
        assert_eq!(first["method"], "session.create");
        assert_eq!(second["method"], "session.create");
        assert_ne!(first["id"], second["id"], "ids must be unique");
        write_frame(
            &mut stream,
            &ok_result(&second["id"], json!({ "tag": "b" })),
        )
        .await;
        write_frame(&mut stream, &ok_result(&first["id"], json!({ "tag": "a" }))).await;
    });
    let client = RpcClient::connect(&path, "/proj")
        .await
        .expect("hello must succeed");
    let (first, second) = tokio::join!(
        client.call("session.create", json!({ "tag": "a" })),
        client.call("session.create", json!({ "tag": "b" }))
    );
    assert_eq!(first.expect("first call")["tag"], "a");
    assert_eq!(second.expect("second call")["tag"], "b");
    server.await.expect("mock server must finish");
}

#[tokio::test]
async fn rpc_error_carries_the_server_code_and_message() {
    let (_dir, path, listener) = socket();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("client must connect");
        let mut decoder = FrameDecoder::new();
        let mut pending: VecDeque<Vec<u8>> = VecDeque::new();
        let hello = next_request(&mut stream, &mut decoder, &mut pending).await;
        write_frame(&mut stream, &hello_result(&hello["id"], "/proj")).await;
        let request = next_request(&mut stream, &mut decoder, &mut pending).await;
        write_frame(
            &mut stream,
            &json!({
                "jsonrpc": "2.0",
                "id": request["id"],
                "error": { "code": -32001, "message": "session not found" },
            }),
        )
        .await;
    });
    let client = RpcClient::connect(&path, "/proj")
        .await
        .expect("hello must succeed");
    let error = client
        .call("session.get", json!({ "sessionID": "missing" }))
        .await
        .expect_err("RPC error must surface");
    let rpc = error
        .downcast_ref::<ox_tui::transport::RpcError>()
        .expect("error type must be RpcError");
    assert_eq!(rpc.code, -32001);
    assert_eq!(rpc.message, "session not found");
    server.await.expect("mock server must finish");
}

#[tokio::test]
async fn notifications_become_frames_and_ended_closes_the_stream() {
    let (_dir, path, listener) = socket();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("client must connect");
        let mut decoder = FrameDecoder::new();
        let mut pending: VecDeque<Vec<u8>> = VecDeque::new();
        let hello = next_request(&mut stream, &mut decoder, &mut pending).await;
        write_frame(&mut stream, &hello_result(&hello["id"], "/proj")).await;
        let subscribe = next_request(&mut stream, &mut decoder, &mut pending).await;
        assert_eq!(subscribe["method"], "event.subscribe");
        assert_eq!(
            subscribe["params"],
            json!({ "session": "ses_1", "after": 5 })
        );
        write_frame(
            &mut stream,
            &ok_result(
                &subscribe["id"],
                json!({ "subscriptionID": "sub_1", "latestSeq": 5, "replayed": 1 }),
            ),
        )
        .await;
        write_frame(
            &mut stream,
            &json!({
                "jsonrpc": "2.0",
                "method": "event.heartbeat",
                "params": { "subscriptionID": "sub_1", "lastSeq": 5 },
            }),
        )
        .await;
        write_frame(
            &mut stream,
            &json!({
                "jsonrpc": "2.0",
                "method": "event.emit",
                "params": {
                    "subscriptionID": "sub_1",
                    "seq": 6,
                    "event": {
                        "id": "evt_1",
                        "created": 1,
                        "type": "session.text.delta",
                        "data": { "text": "hi" },
                        "durable": { "aggregateID": "ses_1", "seq": 6, "version": 1 },
                    },
                },
            }),
        )
        .await;
        write_frame(
            &mut stream,
            &json!({
                "jsonrpc": "2.0",
                "method": "event.subscription.ended",
                "params": { "subscriptionID": "sub_1", "reason": "complete", "lastSeq": 6 },
            }),
        )
        .await;
    });

    let client = RpcClient::connect(&path, "/proj")
        .await
        .expect("hello must succeed");
    let mut stream = client
        .subscribe("ses_1", 5)
        .await
        .expect("subscribe must succeed");
    assert_eq!(stream.subscription_id(), "sub_1");
    assert_eq!(stream.latest_seq(), 5);
    assert_eq!(stream.replayed(), 1);

    let frame = stream
        .next()
        .await
        .expect("channel stays open while subscribed")
        .expect("event.emit must become a frame");
    assert_eq!(frame.kind, "session.text.delta");
    assert_eq!(frame.seq, Some(6));
    assert_eq!(frame.aggregate_id.as_deref(), Some("ses_1"));
    assert_eq!(frame.data["text"], "hi");

    let ended = stream
        .next()
        .await
        .expect("ended must be delivered")
        .expect("ended must become a frame");
    assert_eq!(ended.kind, "event.subscription.ended");
    assert_eq!(ended.seq, Some(6));
    assert_eq!(ended.data["lastSeq"], 6);
    assert!(
        stream
            .next()
            .await
            .expect("closed channel is not an error")
            .is_none(),
        "ended drops the sender so the app loop sees the end"
    );
    server.await.expect("mock server must finish");
}

#[test]
fn ephemeral_events_have_no_durable_cursor() {
    let notification = json!({
        "jsonrpc": "2.0",
        "method": "event.emit",
        "params": {
            "seq": 9,
            "event": { "type": "permission.asked", "data": { "id": "req-1" } },
        },
    });
    let frame = frame_from_notification(&notification)
        .expect("notification must decode")
        .expect("event.emit produces a frame");
    assert_eq!(frame.kind, "permission.asked");
    assert_eq!(
        frame.seq, None,
        "ephemeral events must not move the durable cursor"
    );
    assert_eq!(frame.data["id"], "req-1");
    let heartbeat = json!({ "method": "event.heartbeat", "params": {} });
    assert!(
        frame_from_notification(&heartbeat)
            .expect("heartbeat must decode")
            .is_none()
    );
}
