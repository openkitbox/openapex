use ox_llm::plain_text_service::{
    DevelopmentTextConfig, DevelopmentTextService, MAX_INPUT_BYTES, TextRequest, TextServiceError,
};
use serde_json::json;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

fn config(address: &str, enabled: bool) -> DevelopmentTextConfig {
    serde_json::from_value(json!({"enabled":enabled,"llm":{"default_model":"test/model","providers":{"test":{"base_url":format!("http://{address}")}}}})).expect("text service fixture config parses")
}

#[tokio::test]
async fn capability_and_input_validation() {
    assert!(DevelopmentTextService::new(config("127.0.0.1:1", false)).is_err());
    assert!(serde_json::from_value::<TextRequest>(json!({"text":"hello","tools":[]})).is_err());
    let service = DevelopmentTextService::new(config("127.0.0.1:1", true)).unwrap();
    for text in [" ".to_owned(), "x".repeat(MAX_INPUT_BYTES + 1)] {
        assert_eq!(
            service.generate(TextRequest { text }).await.unwrap_err(),
            TextServiceError::InvalidInput
        );
    }
}

#[tokio::test]
async fn fixed_request_and_real_response() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let service =
        DevelopmentTextService::new(config(&listener.local_addr().unwrap().to_string(), true))
            .unwrap();
    let fixture = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = std::io::BufReader::new(&mut socket);
        use std::io::BufRead;
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line, "POST /v1/chat/completions HTTP/1.1\r\n");
        let mut length = 0;
        loop {
            line.clear();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            json!({"model":"model","messages":[{"role":"user","content":"manual"}],"stream":false})
        );
        let response = json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"fixture response"}}]}).to_string();
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            response.len(),
            response
        )
        .unwrap();
    });
    assert_eq!(
        service
            .generate(TextRequest {
                text: "manual".into()
            })
            .await
            .unwrap()
            .text,
        "fixture response"
    );
    fixture.join().unwrap();
}
