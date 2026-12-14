//! Whole-request estimates, separate from provider-reported usage and mctx policy.
//! Pure measurement borrows the final paired request. `apply` owns logging and
//! wiring. Media parts get a fixed conservative input reservation instead of their
//! base64 wire bytes; `unsupported_media` stays set for callers that require a
//! media-free request (hidden compaction).

use ox_llm::chat_completions::wire::{ChatMessage, ChatRequest, UserContent, UserPart};
use ox_llm::model_catalog::RuntimeLimits;

/// Conservative input reservation per image part.
///
/// Providers tokenize images by their decoded picture, not by the base64 text
/// that carries them: charging the data URL's wire bytes (a multi-megabyte
/// screenshot is hundreds of thousands of `bytes / 4` tokens) would reject
/// ordinary image turns, while skipping media admission entirely lets an
/// over-window history through unchecked. One fixed reservation per image
/// keeps media-bearing requests inside the same admission guard without
/// charging the transport encoding.
const IMAGE_INPUT_TOKENS: u64 = 8_192;

/// Assembler-owned content attribution; history is the remainder after pairing.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Layers {
    pub system_static: usize,
    pub frozen: usize,
    pub m0: usize,
    pub m1: usize,
    pub context_snapshot: usize,
    pub delta: usize,
    pub recall: usize,
    pub final_step: usize,
}

impl Layers {
    fn attributed_bytes(&self) -> usize {
        self.system_static
            + self.frozen
            + self.m0
            + self.m1
            + self.context_snapshot
            + self.delta
            + self.recall
            + self.final_step
    }
}

#[derive(Debug)]
pub(crate) struct RequestBill {
    pub serialized_bytes: usize,
    pub content_bytes: usize,
    pub schema_bytes: usize,
    pub framing_bytes: usize,
    pub local_tokens: usize,
    pub estimated_input: u64,
    pub guarded_input: u64,
    pub unsupported_media: bool,
}

#[derive(Debug, thiserror::Error)]
#[error("request needs compaction: {0}")]
pub(crate) struct NeedsCompaction(pub &'static str);

struct Counter(usize);

impl std::io::Write for Counter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Byte length of `value` as a JSON string, including its quotes and escaping.
fn json_string_len(value: &str) -> usize {
    let mut counter = Counter(0);
    if serde_json::to_writer(&mut counter, value).is_err() {
        return value.len() + 2;
    }
    counter.0
}

pub(crate) fn measure(request: &ChatRequest, ratio: f64) -> Result<RequestBill, serde_json::Error> {
    let mut content_bytes = 0usize;
    let mut replay_bytes = 0usize;
    let mut unsupported_media = false;
    let mut image_count = 0u64;
    let mut image_url_bytes = 0usize;
    for message in &request.messages {
        match message {
            ChatMessage::System { content } | ChatMessage::Tool { content, .. } => {
                content_bytes += content.len()
            }
            ChatMessage::User { content } => match content {
                UserContent::Text(text) => content_bytes += text.len(),
                UserContent::Parts(parts) => {
                    for part in parts {
                        match part {
                            UserPart::Text { text } => content_bytes += text.len(),
                            UserPart::Image { image_url } => {
                                unsupported_media = true;
                                image_count += 1;
                                image_url_bytes += image_url.url.len();
                            }
                        }
                    }
                }
            },
            ChatMessage::Assistant {
                content,
                reasoning_content,
                tool_calls,
                replay_state,
            } => {
                content_bytes += content.as_ref().map_or(0, String::len);
                content_bytes += reasoning_content.as_ref().map_or(0, String::len);
                // serde skips this internal field, but the Messages writer
                // adds the native blocks in place of `reasoning_content` when
                // they match the endpoint. Count only the excess over that
                // already-serialized reasoning field, so replayed thinking is
                // never charged twice while the bytes still stay bounded above
                // what the wire carries.
                if let Some(state) = replay_state.as_deref() {
                    let reasoning_json = reasoning_content.as_deref().map_or(0, json_string_len);
                    replay_bytes += state.extra_wire_bytes().saturating_sub(reasoning_json);
                }
                for call in tool_calls.iter().flatten() {
                    content_bytes += call.function.name.len() + call.function.arguments.len();
                }
            }
        }
    }
    // Responses replay rides the request instead of an assistant message, but
    // the writer emits those raw items on the wire. Count them once so
    // admission sees every byte the endpoint will receive.
    replay_bytes += request.responses_replay_state.as_deref().map_or(
        0,
        ox_llm::responses::replay::ResponsesReplayState::extra_wire_bytes,
    );
    // serde skips the native state but the Messages writer emits its blocks.
    // Count them once in content bytes and mirror them into the serialized
    // total, leaving the framing remainder unchanged.
    content_bytes += replay_bytes;
    let mut schema = Counter(0);
    if !request.tools.is_empty() {
        serde_json::to_writer(&mut schema, request.tools.as_slice())?;
    }
    let mut serialized = Counter(0);
    serde_json::to_writer(&mut serialized, request)?;
    // `replay_bytes` is already in `content_bytes`; mirrored into the
    // serialized total because the actual wire includes what serde skipped.
    let serialized_bytes = serialized.0 + replay_bytes;
    // Base64 image URLs are transport encoding, not model input tokens. Size
    // the text estimate from the wire minus those URLs, then reserve one fixed
    // conservative input cost per image below.
    let text_bytes = serialized_bytes.saturating_sub(image_url_bytes);
    let local_tokens = crate::mctx::tokens::heuristic_bytes(text_bytes);
    let ratio = if ratio.is_finite() && ratio > 0.0 {
        ratio
    } else {
        1.0
    };
    let estimated_input = (local_tokens as f64 * ratio).ceil() as u64
        + image_count.saturating_mul(IMAGE_INPUT_TOKENS);
    Ok(RequestBill {
        serialized_bytes,
        content_bytes: content_bytes + image_url_bytes,
        schema_bytes: schema.0,
        framing_bytes: serialized_bytes.saturating_sub(content_bytes + image_url_bytes + schema.0),
        local_tokens,
        estimated_input,
        guarded_input: (estimated_input as f64 * 1.15).ceil() as u64,
        unsupported_media,
    })
}

pub(crate) fn output(
    bill: &RequestBill,
    limits: RuntimeLimits,
    requested: Option<u64>,
) -> Result<Option<u64>, NeedsCompaction> {
    let mut cap = limits.output.tokens();
    if limits
        .input
        .tokens()
        .is_some_and(|input| bill.guarded_input > input)
    {
        return Err(NeedsCompaction("input limit exceeded"));
    }
    if let Some(window) = limits.shared_context.tokens() {
        let usable = window / 100 * 99 + window % 100 * 99 / 100;
        let room = usable
            .checked_sub(bill.guarded_input)
            .filter(|room| *room > 0)
            .ok_or(NeedsCompaction("no positive output room"))?;
        cap = Some(cap.map_or(room, |output| output.min(room)));
    }
    let selected = match (cap, requested) {
        (Some(cap), Some(requested)) => Some(cap.min(requested)),
        (cap, requested) => cap.or(requested),
    };
    if selected == Some(0) {
        return Err(NeedsCompaction("zero output cap"));
    }
    Ok(selected)
}

/// Applies the budget to `request`, returning the measurement behind the
/// decision so callers that need the bill do not serialize the request twice.
pub(crate) fn apply(
    ctx: &super::drain::DrainCtx,
    request: &mut ChatRequest,
    provider: &str,
    layers: Layers,
) -> anyhow::Result<RequestBill> {
    let limits = ctx
        .model_catalog
        .runtime_limits_for(Some(provider), &request.model)?;
    let ratio = crate::mctx::calibration::ratio_for(
        &ctx.calibrations,
        &ctx.session_id,
        provider,
        &request.model,
    );
    let bill = measure(request, ratio)?;
    let selected = output(&bill, limits, request.max_tokens);
    let attributed = layers.attributed_bytes();
    tracing::debug!(model = %request.model, ?limits, ratio, ?layers,
        history_bytes = bill.content_bytes.saturating_sub(attributed),
        serialized_bytes = bill.serialized_bytes, content_bytes = bill.content_bytes, schema_bytes = bill.schema_bytes,
        escaping_framing_control_bytes = bill.framing_bytes,
        local_tokens = bill.local_tokens, estimated_input = bill.estimated_input,
        guarded_input = bill.guarded_input, unsupported_media = bill.unsupported_media,
        selected_output = ?selected, "request geometry estimate (not reported usage)");
    request.max_tokens = selected?;
    Ok(bill)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use ox_llm::chat_completions::wire::ImageUrl;
    use ox_llm::messages::MessagesReplayState;
    use ox_llm::messages::ReplayBlock;
    use ox_llm::model_catalog::Limit;

    fn limits(input: u64, window: u64, output: u64) -> RuntimeLimits {
        RuntimeLimits {
            shared_context: Limit::Known {
                tokens: window,
                source: "test",
            },
            input: Limit::Known {
                tokens: input,
                source: "test",
            },
            output: Limit::Known {
                tokens: output,
                source: "test",
            },
            candidates: 1,
            stale: false,
        }
    }

    fn media_request(text: String, url: String) -> ChatRequest {
        ChatRequest::new(
            "deepseek-flash",
            vec![ChatMessage::User {
                content: UserContent::Parts(vec![
                    UserPart::Text { text },
                    UserPart::Image {
                        image_url: ImageUrl { url },
                    },
                ]),
            }],
        )
    }

    #[test]
    fn layers_attribution_includes_context_snapshot_bytes() {
        let base = Layers {
            system_static: 1,
            frozen: 2,
            m0: 3,
            m1: 4,
            context_snapshot: 0,
            delta: 5,
            recall: 6,
            final_step: 7,
        };
        assert_eq!(
            base.attributed_bytes(),
            28,
            "sum covers the seven non-tail layers"
        );
        let with_tail = Layers {
            context_snapshot: 9,
            ..base
        };
        assert_eq!(
            with_tail.attributed_bytes(),
            37,
            "tail bytes must be attributed so history_bytes does not double-count them"
        );
    }

    #[test]
    fn native_messages_replay_is_not_charged_twice_against_reasoning_content() {
        let reasoning = "r".repeat(800_000);
        let replay = MessagesReplayState::new(
            "cardinal",
            "https://example.invalid/v1/messages",
            "deepseek-flash",
            vec![ReplayBlock::Thinking {
                index: 0,
                thinking: reasoning.clone(),
                signature: "sig".to_owned(),
            }],
            None,
            None,
        );
        let request = ChatRequest::new(
            "deepseek-flash",
            vec![ChatMessage::Assistant {
                content: Some("done".to_owned()),
                tool_calls: None,
                reasoning_content: Some(reasoning),
                replay_state: Some(Arc::new(replay)),
            }],
        );
        let bill = measure(&request, 1.0).expect("measure request");
        assert!(
            bill.guarded_input < 250_000,
            "the replayed thinking must be counted once, got {} guarded tokens",
            bill.guarded_input
        );
        let selected = output(&bill, limits(320_000, 320_000, 393_216), Some(393_216))
            .expect("replayed thinking history fits the window");
        assert!(
            selected.is_some(),
            "a request with native replay must keep output room, got {selected:?}"
        );
    }

    #[test]
    fn media_request_still_enforces_input_admission() {
        // 1.5M ASCII bytes is ~375k tokens, over the 320k window; the image
        // must not bypass the input guard just because it carries media.
        let request = media_request("x".repeat(1_500_000), "data:image/png;base64,AA".to_owned());
        let bill = measure(&request, 1.0).expect("measure request");
        assert!(
            bill.unsupported_media,
            "the test request carries an image part"
        );
        let error = output(&bill, limits(320_000, 320_000, 393_216), Some(393_216))
            .expect_err("over-window media history must not be admitted");
        assert_eq!(
            error.0, "input limit exceeded",
            "the guard rejects the oversized media request locally: {}",
            error.0
        );
    }

    #[test]
    fn media_request_does_not_charge_base64_wire_bytes() {
        let request = media_request(
            "look at this".to_owned(),
            format!("data:image/png;base64,{}", "A".repeat(2_000_000)),
        );
        let bill = measure(&request, 1.0).expect("measure request");
        assert!(
            bill.guarded_input < 20_000,
            "a 2 MB base64 screenshot must not become hundreds of thousands of tokens, got {}",
            bill.guarded_input
        );
        assert!(
            bill.guarded_input >= IMAGE_INPUT_TOKENS,
            "the image still carries its conservative input reservation, got {}",
            bill.guarded_input
        );
        let selected = output(&bill, limits(320_000, 320_000, 393_216), Some(393_216))
            .expect("small media request is admitted");
        assert!(
            selected.is_some_and(|tokens| tokens < 393_216),
            "output is capped to the window room even with media, got {selected:?}"
        );
    }
}
