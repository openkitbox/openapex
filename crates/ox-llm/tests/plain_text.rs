use ox_llm::{
    config::LlmConfig,
    plain_text::{PlainTextClient, PlainTextError},
};
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::TcpListener,
    time::Duration,
};

async fn exchange(reply: Value) -> Result<String, PlainTextError> {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut bytes = Vec::new();
        let (header_end, length) = loop {
            let mut buffer = [0; 4096];
            let count = socket.read(&mut buffer).unwrap();
            assert!(count > 0);
            bytes.extend_from_slice(&buffer[..count]);
            if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                let headers = std::str::from_utf8(&bytes[..end])
                    .unwrap()
                    .to_ascii_lowercase();
                assert!(headers.starts_with("post /v1/chat/completions http/1.1"));
                assert!(headers.contains("authorization: bearer synthetic-key"));
                assert!(!headers.contains("x-session-id"));
                let length = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .unwrap()
                    .trim()
                    .parse::<usize>()
                    .unwrap();
                break (end + 4, length);
            }
        };
        while bytes.len() < header_end + length {
            let mut buffer = [0; 4096];
            let count = socket.read(&mut buffer).unwrap();
            assert!(count > 0);
            bytes.extend_from_slice(&buffer[..count]);
        }
        let body: Value = serde_json::from_slice(&bytes[header_end..header_end + length]).unwrap();
        assert_eq!(
            body,
            json!({"model":"text-model","messages":[{"role":"user","content":"你好"}],"stream":false})
        );
        let reply = reply.to_string();
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", reply.len(), reply).unwrap();
    });
    let config: LlmConfig = serde_json::from_value(json!({
        "default_model":"test/text-model",
        "providers":{"test":{"base_url":format!("http://{address}"),"api_key":"synthetic-key"}}
    }))
    .unwrap();
    let result = PlainTextClient::new(&config)
        .unwrap()
        .generate("你好")
        .await;
    server.join().unwrap();
    result
}

#[tokio::test]
async fn ordinary_text_over_http() {
    let result = exchange(json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"你好！"}}]})).await;
    assert_eq!(result.unwrap(), "你好！");
}

#[tokio::test]
async fn rejects_tool_output_even_with_text() {
    let result = exchange(json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"text","tool_calls":[{"id":"call"}]}}]})).await;
    assert!(matches!(result, Err(PlainTextError::InvalidResponse)));
}

#[test]
fn requires_configured_model_and_supported_protocol() {
    assert!(matches!(
        PlainTextClient::new(&LlmConfig::default()),
        Err(PlainTextError::NoModel)
    ));
    let config: LlmConfig = serde_json::from_value(json!({"default_model":"test/model","providers":{"test":{"base_url":"http://127.0.0.1:1","protocol":"messages"}}})).unwrap();
    assert!(matches!(
        PlainTextClient::new(&config),
        Err(PlainTextError::UnsupportedProtocol)
    ));
}
