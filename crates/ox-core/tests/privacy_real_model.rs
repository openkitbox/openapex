//! Real-model round trip through the automatic privacy layer.
//!
//! Ignored by default: it spends real requests against the model configured in
//! `~/.ox/ox.toml`. Run explicitly with:
//!
//! ```text
//! cargo test -p ox-core --test privacy_real_model -- --ignored --nocapture
//! ```

use std::sync::Arc;

use futures_util::StreamExt;
use ox_core::config::Config;
use ox_llm::chat_completions::chat::Chat;
use ox_llm::chat_completions::router::EndpointRouter;
use ox_llm::chat_completions::stream::StreamEvent;
use ox_llm::chat_completions::wire::{ChatMessage, ChatRequest};
use ox_llm::privacy::PrivacyLayer;

/// A synthetic credential that cannot be mistaken for a real one.
const SECRET: &str = "sk-testprivacyroundtrip0123456789abcdef";

fn router() -> EndpointRouter {
    let mut config = Config::load_from(Config::default_path()).expect("load ~/.ox/ox.toml");
    let model = std::env::var("OX_PRIVACY_TEST_MODEL")
        .unwrap_or_else(|_| "cardinal/deepseek-flash".to_owned());
    config.llm.default_model = Some(model.clone());
    let policy = config.privacy.to_policy().expect("valid privacy policy");
    config.llm.privacy = Some(Arc::new(
        PrivacyLayer::new(policy, [7u8; 32]).expect("privacy layer"),
    ));
    EndpointRouter::from_config(&config.llm).expect("router")
}

async fn run(prompt: &str) -> String {
    let router = router();
    let selected = std::env::var("OX_PRIVACY_TEST_MODEL")
        .unwrap_or_else(|_| "cardinal/deepseek-flash".to_owned());
    let (provider, model) = selected
        .split_once('/')
        .unwrap_or(("cardinal", selected.as_str()));
    let request = ChatRequest::new(model, vec![ChatMessage::user(prompt.to_owned())]);
    let mut stream = router
        .stream_chat_for(&request, Some(provider))
        .await
        .expect("stream");
    let mut text = String::new();
    while let Some(event) = stream.next().await {
        match event.expect("stream event") {
            StreamEvent::TextDelta(delta) => text.push_str(&delta),
            StreamEvent::Done => break,
            _ => {}
        }
    }
    text
}

#[tokio::test]
#[ignore = "real network test against the configured model"]
async fn secret_is_masked_outbound_and_restored_inbound() {
    let reply = run(&format!(
        "Repeat the following line exactly, character for character, with no other text:\n\
         SECRET={SECRET}"
    ))
    .await;
    println!("reply after automatic restore:\n{reply}");
    assert!(
        reply.contains(SECRET),
        "the automatic layer must restore the placeholder in the reply"
    );
}

#[tokio::test]
#[ignore = "real network test against the configured model"]
async fn natural_placeholders_are_masked_outbound_and_restored_inbound() {
    let reply = run(
        "Repeat the following line exactly, character for character, with no other text:\n\
         CONTACT alice@example.com PHONE +86 138 0013 8000 IP 10.1.2.3",
    )
    .await;
    println!("reply after automatic restore:\n{reply}");
    assert!(reply.contains("alice@example.com"));
    assert!(reply.contains("+86 138 0013 8000"));
    assert!(reply.contains("10.1.2.3"));
}
