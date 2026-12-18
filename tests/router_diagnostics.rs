//! Router warnings must not expose the body needed by the caller's classifier.

use std::io;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ox_llm::chat_completions::{ChatError, ChatMessage, ChatRequest, EndpointRouter};
use ox_llm::config::{CandidateConfig, LlmConfig, ModelRouteConfig, ProviderConfig};
use tokio::net::TcpListener;

const OVERFLOW: &str = "context_length_exceeded: private-provider-body";

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl io::Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn router(listener: &TcpListener) -> EndpointRouter {
    let mut config = LlmConfig::default();
    let mut candidates = Vec::new();
    for provider in ["primary", "backup", "unused"] {
        config.providers.insert(
            provider.into(),
            ProviderConfig {
                base_url: format!("http://{}/private-url", listener.local_addr().unwrap()),
                api_key: None,
                protocol: None,
                limits: Default::default(),
            },
        );
        candidates.push(CandidateConfig {
            provider: provider.into(),
            model: "logical".into(),
        });
    }
    config
        .models
        .insert("logical".into(), ModelRouteConfig { candidates });
    EndpointRouter::from_config(&config).unwrap()
}

async fn serve(listener: TcpListener) -> anyhow::Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    for (status, body) in [(429, "private-throttle"), (400, OVERFLOW)] {
        let (mut socket, _) = listener.accept().await?;
        let mut request = BufReader::new(&mut socket);
        let mut length = None;
        let mut line = String::new();
        while request.read_line(&mut line).await? > 0 && line != "\r\n" {
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = Some(value.trim().parse::<usize>()?);
            }
            line.clear();
        }
        let mut payload = vec![0; length.expect("JSON request has a length")];
        request.read_exact(&mut payload).await?;
        let reply = format!(
            "HTTP/1.1 {status} Error\r\nContent-Length: {}\r\nRetry-After: 3\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(reply.as_bytes()).await?;
    }
    Ok(())
}

#[tokio::test]
async fn warnings_omit_bodies_but_failover_and_classification_keep_the_original_error() {
    use ox_llm::chat_completions::chat::Chat;

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let router = router(&listener);
    let request = ChatRequest::new("logical", vec![ChatMessage::user("hello")]);
    let capture = Capture::default();
    let writer = capture.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let (result, served) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(router.stream_chat(&request), serve(listener))
    })
    .await
    .expect("router should reach backup after 429");
    served.unwrap();
    let Err(ChatError::Http {
        status,
        body,
        retry_after,
    }) = result
    else {
        panic!("400 must stop failover and preserve the HTTP error");
    };
    assert_eq!(status, 400);
    assert_eq!(body, OVERFLOW, "the caller classifies overflow by body");
    assert_eq!(retry_after, Some(Duration::from_secs(3)));
    let bytes = capture.0.lock().unwrap();
    assert_safe_warnings(str::from_utf8(&bytes).unwrap());
}

fn assert_safe_warnings(log: &str) {
    let attempts: Vec<_> = log
        .lines()
        .filter(|line| line.contains("WARN") && line.contains("chat endpoint attempt failed"))
        .collect();
    assert_eq!(attempts.len(), 2, "expected both route warnings: {log}");
    for secret in [
        "private-provider-body",
        "context_length_exceeded",
        "private-throttle",
        "private-url",
    ] {
        assert!(!log.contains(secret), "router leaked {secret}: {log}");
    }
    for (line, provider, status, failover) in [
        (attempts[0], "primary", 429, true),
        (attempts[1], "backup", 400, false),
    ] {
        assert!(line.contains("error_kind=http"), "{line}");
        assert!(line.contains("model=logical"), "{line}");
        assert!(line.contains(&format!("provider={provider}")), "{line}");
        assert!(line.contains(&format!("status={status}")), "{line}");
        assert!(line.contains(&format!("failover={failover}")), "{line}");
    }
}
