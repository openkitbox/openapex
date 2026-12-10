//! Automatic privacy decoration over the `Chat` seam, verified without a
//! network: the fake transport records exactly what the wire would carry.

use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use ox_context::privacy::Policy;
use ox_llm::chat_completions::chat::{BoxChatStream, Chat, ChatFuture};
use ox_llm::chat_completions::stream::StreamEvent;
use ox_llm::chat_completions::wire::{ChatMessage, ChatRequest, UserContent};
use ox_llm::error::ChatError;
use ox_llm::privacy::PrivacyLayer;

type Reply = Arc<dyn Fn(&ChatRequest) -> Vec<Result<StreamEvent, ChatError>> + Send + Sync>;

struct FakeChat {
    seen: Arc<Mutex<Option<ChatRequest>>>,
    reply: Reply,
}

impl Chat for FakeChat {
    fn stream_chat<'a>(&'a self, request: &'a ChatRequest) -> ChatFuture<'a> {
        let seen = Arc::clone(&self.seen);
        let reply = Arc::clone(&self.reply);
        let request = request.clone();
        Box::pin(async move {
            *seen.lock().expect("privacy test seen lock") = Some(request.clone());
            let events = reply(&request);
            Ok(Box::pin(futures_util::stream::iter(events)) as BoxChatStream)
        })
    }
}

fn layer() -> Arc<PrivacyLayer> {
    Arc::new(PrivacyLayer::new(Policy::default(), [3u8; 32]).expect("valid policy"))
}

fn user_text(request: &ChatRequest) -> &str {
    match &request.messages[0] {
        ChatMessage::User {
            content: UserContent::Text(text),
        } => text,
        other => panic!("unexpected message: {other:?}"),
    }
}

#[tokio::test]
async fn masks_outbound_and_restores_a_split_placeholder() {
    let seen = Arc::new(Mutex::new(None));
    let reply: Reply = Arc::new(|request| {
        let text = user_text(request);
        let start = text.find("<COMMON_SECRET_").expect("masked secret");
        let end = text[start..].find('>').expect("closing bracket") + start + 1;
        let placeholder = text[start..end].to_owned();
        let split = placeholder.len() / 2;
        vec![
            Ok(StreamEvent::TextDelta(format!(
                "echo {}",
                &placeholder[..split]
            ))),
            Ok(StreamEvent::TextDelta(format!(
                "{} done",
                &placeholder[split..]
            ))),
        ]
    });
    let fake = Arc::new(FakeChat {
        seen: Arc::clone(&seen),
        reply,
    });
    let chat = layer().wrap(fake);

    let request = ChatRequest::new(
        "test/model",
        vec![ChatMessage::user(
            "my key is sk-testprivacy0123456789abcdef",
        )],
    );
    let stream = chat.stream_chat(&request).await.expect("stream");
    let events: Vec<_> = stream.collect().await;

    let sent = user_text(
        seen.lock()
            .expect("privacy test seen lock")
            .as_ref()
            .expect("prompt captured"),
    )
    .to_owned();
    assert!(!sent.contains("sk-testprivacy0123456789abcdef"));
    assert!(sent.contains("<COMMON_SECRET_"));

    let text: String = events
        .into_iter()
        .filter_map(|event| match event {
            Ok(StreamEvent::TextDelta(text)) => Some(text),
            _ => None,
        })
        .collect();
    assert!(
        text.contains("sk-testprivacy0123456789abcdef"),
        "restored text: {text}"
    );
    assert!(!text.contains("<COMMON_SECRET_"));
}

#[tokio::test]
async fn restores_split_tool_arguments() {
    let seen = Arc::new(Mutex::new(None));
    let reply: Reply = Arc::new(|request| {
        let text = user_text(request);
        let start = text.find("<COMMON_SECRET_").expect("masked secret");
        let end = text[start..].find('>').expect("closing bracket") + start + 1;
        let placeholder = text[start..end].to_owned();
        let split = placeholder.len() / 2;
        vec![
            Ok(StreamEvent::ToolCallDelta {
                index: 0,
                id: Some("call_1".to_owned()),
                name: Some("lookup".to_owned()),
                arguments: format!("{{\"key\":\"{}", &placeholder[..split]),
            }),
            Ok(StreamEvent::ToolCallDelta {
                index: 0,
                id: None,
                name: None,
                arguments: format!("{}\"}}", &placeholder[split..]),
            }),
        ]
    });
    let fake = Arc::new(FakeChat {
        seen: Arc::clone(&seen),
        reply,
    });
    let chat = layer().wrap(fake);

    let request = ChatRequest::new(
        "test/model",
        vec![ChatMessage::user("use sk-testprivacy0123456789abcdef")],
    );
    let stream = chat.stream_chat(&request).await.expect("stream");
    let events: Vec<_> = stream.collect().await;

    let arguments: String = events
        .into_iter()
        .filter_map(|event| match event {
            Ok(StreamEvent::ToolCallDelta { arguments, .. }) => Some(arguments),
            _ => None,
        })
        .collect();
    assert_eq!(arguments, "{\"key\":\"sk-testprivacy0123456789abcdef\"}");
}

#[tokio::test]
async fn blocked_request_never_reaches_the_transport() {
    let mut policy = Policy::default();
    policy.actions.insert(
        ox_context::privacy::FindingKind::Email,
        ox_context::privacy::Decision::Block,
    );
    let layer = Arc::new(PrivacyLayer::new(policy, [4u8; 32]).expect("valid policy"));
    let seen = Arc::new(Mutex::new(None));
    let fake = Arc::new(FakeChat {
        seen: Arc::clone(&seen),
        reply: Arc::new(|_| Vec::new()),
    });
    let chat = layer.wrap(fake);

    let request = ChatRequest::new(
        "test/model",
        vec![ChatMessage::user("contact alice@example.com")],
    );
    let error = chat.stream_chat(&request).await.err().expect("blocked");
    assert!(matches!(error, ChatError::PrivacyBlocked));
    assert!(
        seen.lock().unwrap().is_none(),
        "transport must not be called"
    );
}
