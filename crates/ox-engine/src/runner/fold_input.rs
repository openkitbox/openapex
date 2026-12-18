//! The fold's view of a transcript: what a summarization request carries,
//! as opposed to what the live request carries.
//!
//! The live renderer ([`super::step::build_chat_messages`]) is byte-stable
//! on purpose — the historian's and compaction's prefix reuse depends on it —
//! so flat summarization renders through it and then tiers here, in place,
//! before it goes out. A same-model compaction summary instead starts as an
//! exact prefix of the live request and does not call [`tighten_tool_outputs`]
//! on its first attempt; local overflow first tries smaller segments, and
//! only an atomic unit or the provider's ladder falls back to [`elide_tool_outputs`],
//! logging an explicit cache-busting warning. Both degrees work over the `tool`
//! role only, because that is where a transcript's bytes are and where its
//! narrative is not:
//!
//! - [`tighten_tool_outputs`] — every flat request. A summary needs to know what
//!   a tool was asked and roughly what came back, not the 32 KiB the live
//!   request keeps for the model to act on. The cap here is a few KiB, head
//!   and tail, with the same marker shape the live view uses.
//! - [`elide_tool_outputs`] — the overflow fallback. When the request still
//!   does not fit, large tool results are replaced by one fixed sentence; the
//!   user's and the assistant's own text are never cut. A summary that lost
//!   its tool outputs is a worse summary; a fold that failed is no summary.
//!
//! Reference: codex `compact.rs` (`COMPACT_USER_MESSAGE_MAX_TOKENS`, the
//! `"Output exceeded the available model context and was truncated"`
//! elision), reduced to ox's single renderer.

use std::borrow::Cow;

use ox_core::text;
use ox_llm::chat_completions::wire::ChatMessage;

/// One tool result's cap inside a summarization request. The live request's
/// cap is 32 KiB; a summary reads the shape of a result, not its body.
pub(crate) const SUMMARY_TOOL_OUTPUT_CAP_BYTES: usize = 4 * 1024;
const SUMMARY_TOOL_OUTPUT_HEAD_BYTES: usize = 2 * 1024;

/// What a tool result becomes once the request has to give it up entirely.
/// A sentence the model can read as "there was output here", in the same
/// `{"output": …}` envelope a live result uses, so the transcript's shape
/// (call, then result) survives the elision.
pub(crate) const ELIDED_TOOL_OUTPUT: &str =
    r#"{"output":"Output exceeded the available model context and was truncated"}"#;

/// Bound every `tool` message to [`SUMMARY_TOOL_OUTPUT_CAP_BYTES`], head and
/// tail, in place. Results under the cap are not touched (and not copied).
pub(crate) fn tighten_tool_outputs(messages: &mut [ChatMessage]) {
    for message in messages {
        let ChatMessage::Tool { content, .. } = message else {
            continue;
        };
        if let Cow::Owned(bounded) = bound_for_summary(content) {
            *content = bounded;
        }
    }
}

/// Replace large `tool` messages with [`ELIDED_TOOL_OUTPUT`], in
/// place. Returns how many results were elided; `0` means the request had
/// nothing left to give up on this rung.
pub(crate) fn elide_tool_outputs(messages: &mut [ChatMessage]) -> usize {
    let mut elided = 0;
    for message in messages {
        let ChatMessage::Tool { content, .. } = message else {
            continue;
        };
        if content.len() > ELIDED_TOOL_OUTPUT.len() {
            *content = ELIDED_TOOL_OUTPUT.to_owned();
            elided += 1;
        }
    }
    elided
}

/// The renderer emits all results contiguously after their assistant call.
/// As in magic-context's tool arcs, that entire run is one atomic unit.
/// Move the suffix out without cloning messages. A single unit stays intact.
pub(super) fn split_body(body: &mut Vec<ChatMessage>) -> Option<Vec<ChatMessage>> {
    let middle = body.len() / 2;
    let boundary = (1..body.len())
        .filter(|&index| !matches!(body[index], ChatMessage::Tool { .. }))
        .min_by_key(|index| index.abs_diff(middle))?;
    Some(body.split_off(boundary))
}

/// Progress is measured in payload bytes, not number of messages: splitting
/// one huge message can produce many short summaries.
pub(super) fn body_bytes(body: &[ChatMessage]) -> usize {
    use ox_llm::chat_completions::wire::{UserContent, UserPart};
    body.iter()
        .map(|message| match message {
            ChatMessage::System { content }
            | ChatMessage::Tool { content, .. }
            | ChatMessage::User {
                content: UserContent::Text(content),
            } => content.len(),
            ChatMessage::User {
                content: UserContent::Parts(parts),
            } => parts
                .iter()
                .map(|part| match part {
                    UserPart::Text { text } => text.len(),
                    _ => 0,
                })
                .sum(),
            ChatMessage::Assistant {
                content,
                reasoning_content,
                tool_calls,
                ..
            } => {
                content.as_ref().map_or(0, String::len)
                    + reasoning_content.as_ref().map_or(0, String::len)
                    + tool_calls
                        .iter()
                        .flatten()
                        .map(|call| call.function.arguments.len())
                        .sum::<usize>()
            }
        })
        .sum()
}

/// Only plain text is divisible. Never split a call, a media bundle or
/// provider-specific replay proof into an invalid transcript.
pub(super) fn plain_text(body: &[ChatMessage]) -> Option<&str> {
    use ox_llm::chat_completions::wire::UserContent;
    match body {
        [
            ChatMessage::User {
                content: UserContent::Text(text),
            },
        ]
        | [
            ChatMessage::Assistant {
                content: Some(text),
                tool_calls: None,
                replay_state: None,
                reasoning_content: None,
            },
        ] => Some(text),
        _ => None,
    }
}

/// The head + marker + tail view of one result for a summary request.
/// Segment planning estimates the bounded size; admission bills this view.
pub(crate) fn bound_for_summary(content: &str) -> Cow<'_, str> {
    text::bound_head_tail(
        content,
        SUMMARY_TOOL_OUTPUT_CAP_BYTES,
        SUMMARY_TOOL_OUTPUT_HEAD_BYTES,
        |kept| {
            format!(
                "[output truncated for summary: {} bytes total; showing first {} and last {} bytes]",
                content.len(),
                kept.head.len(),
                kept.tail.len(),
            )
        },
    )
}

/// Serialize at most the requested number of bytes, even for a single
/// megabyte string. A short write makes serde stop instead of growing a Vec.
pub(super) fn limited_json(value: &serde_json::Value, limit: usize) -> Option<String> {
    struct Limited {
        bytes: Vec<u8>,
        limit: usize,
    }
    impl std::io::Write for Limited {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > self.limit - self.bytes.len() {
                return Err(std::io::ErrorKind::WriteZero.into());
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut out = Limited {
        bytes: Vec::new(),
        limit,
    };
    serde_json::to_writer(&mut out, value).ok()?;
    String::from_utf8(out.bytes).ok()
}
