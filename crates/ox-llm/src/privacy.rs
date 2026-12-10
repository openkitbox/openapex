//! Automatic privacy layer over the [`Chat`] seam.
//!
//! One decorator covers all three protocols because they share the canonical
//! [`ChatRequest`] and [`StreamEvent`] types:
//!
//! - outbound: every natural-language field of the request is masked before
//!   the transport serializes it;
//! - inbound: streamed text, reasoning and tool-argument fragments are mapped
//!   back with the same request-local mapping, including placeholders split
//!   across chunks.
//!
//! Tool definitions are deliberately not scanned: their schemas and examples
//! are static prose, and masking them produces false positives without
//! protecting a live value. Tool results (`ChatMessage::Tool`) are scanned.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use futures_core::Stream;

use ox_context::privacy::{Decision, Engine, Policy, PrivacyError, Redactions, Segment};

use crate::chat_completions::chat::{BoxChatStream, Chat, ChatFuture};
use crate::chat_completions::stream::StreamEvent;
use crate::chat_completions::wire::{ChatMessage, ChatRequest, UserContent, UserPart};
use crate::error::ChatError;

/// Shared, process-wide privacy state. Cheap to clone through `Arc`.
pub struct PrivacyLayer {
    engine: Mutex<Engine>,
}

impl fmt::Debug for PrivacyLayer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PrivacyLayer")
    }
}

impl PrivacyLayer {
    pub fn new(policy: Policy, key: [u8; 32]) -> Result<Self, PrivacyError> {
        Ok(Self {
            engine: Mutex::new(Engine::new(policy, key)?),
        })
    }

    /// Wrap `chat` so every request is masked and every stream is restored.
    #[must_use]
    pub fn wrap(self: &Arc<Self>, chat: Arc<dyn Chat>) -> Arc<dyn Chat> {
        Arc::new(PrivacyChat {
            inner: chat,
            layer: Arc::clone(self),
        })
    }

    /// Mask one free-form text value. Used by non-chat clients (one-shot text,
    /// embeddings) that bypass the `Chat` seam.
    pub fn mask_text(&self, text: &str) -> Result<(String, Redactions), ChatError> {
        let mut engine = self
            .engine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut redactions = Redactions::new();
        let body = mask(&mut engine, text, &mut redactions)?;
        Ok((body, redactions))
    }

    /// Restore one free-form text value with the mapping from [`Self::mask_text`].
    #[must_use]
    pub fn restore_text(&self, text: &str, redactions: &Redactions) -> String {
        redactions.restore(text)
    }

    /// Mask one canonical request. Returns the mapping needed to restore the
    /// response; an empty mapping means the request was touched by nothing.
    pub fn mask_request(
        &self,
        request: &ChatRequest,
    ) -> Result<(ChatRequest, Redactions), ChatError> {
        let mut masked = request.clone();
        let mut redactions = Redactions::new();
        let mut engine = self
            .engine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        for message in &mut masked.messages {
            match message {
                ChatMessage::System { content } => {
                    *content = mask(&mut engine, content, &mut redactions)?;
                }
                ChatMessage::User { content } => match content {
                    UserContent::Text(text) => {
                        *text = mask(&mut engine, text, &mut redactions)?;
                    }
                    UserContent::Parts(parts) => {
                        for part in parts {
                            match part {
                                UserPart::Text { text } => {
                                    *text = mask(&mut engine, text, &mut redactions)?;
                                }
                                UserPart::Image { image_url }
                                    if !image_url.url.starts_with("data:") =>
                                {
                                    image_url.url =
                                        mask(&mut engine, &image_url.url, &mut redactions)?;
                                }
                                UserPart::Image { .. } => {}
                            }
                        }
                    }
                },
                ChatMessage::Assistant {
                    content,
                    tool_calls,
                    reasoning_content,
                    ..
                } => {
                    if let Some(content) = content {
                        *content = mask(&mut engine, content, &mut redactions)?;
                    }
                    if let Some(reasoning) = reasoning_content {
                        *reasoning = mask(&mut engine, reasoning, &mut redactions)?;
                    }
                    if let Some(calls) = tool_calls {
                        for call in calls {
                            call.function.arguments =
                                mask(&mut engine, &call.function.arguments, &mut redactions)?;
                        }
                    }
                }
                ChatMessage::Tool { content, .. } => {
                    *content = mask(&mut engine, content, &mut redactions)?;
                }
            }
        }
        Ok((masked, redactions))
    }
}

fn mask(
    engine: &mut Engine,
    value: &str,
    redactions: &mut Redactions,
) -> Result<String, ChatError> {
    if value.is_empty() {
        return Ok(String::new());
    }
    let inspection = engine
        .inspect(vec![Segment {
            value: value.to_owned(),
        }])
        .map_err(|error| ChatError::Upstream(format!("privacy policy error: {error}")))?;
    if inspection.decision == Decision::Block {
        return Err(ChatError::PrivacyBlocked);
    }
    redactions.merge(inspection.redactions);
    Ok(inspection.body)
}

/// A [`Chat`] decorator: mask outbound, restore inbound.
struct PrivacyChat {
    inner: Arc<dyn Chat>,
    layer: Arc<PrivacyLayer>,
}

impl Chat for PrivacyChat {
    fn stream_chat<'a>(&'a self, request: &'a ChatRequest) -> ChatFuture<'a> {
        Box::pin(async move {
            let (masked, redactions) = self.layer.mask_request(request)?;
            let stream = self.inner.stream_chat(&masked).await?;
            Ok(restore_stream(stream, redactions))
        })
    }

    fn stream_chat_for<'a>(
        &'a self,
        request: &'a ChatRequest,
        provider: Option<&'a str>,
    ) -> ChatFuture<'a> {
        Box::pin(async move {
            let (masked, redactions) = self.layer.mask_request(request)?;
            let stream = self.inner.stream_chat_for(&masked, provider).await?;
            Ok(restore_stream(stream, redactions))
        })
    }
}

fn restore_stream(stream: BoxChatStream, redactions: Redactions) -> BoxChatStream {
    if redactions.is_empty() {
        stream
    } else {
        Box::pin(RestoringStream::new(stream, redactions))
    }
}

/// Restores placeholders across chunk boundaries.
struct RestoringStream {
    inner: BoxChatStream,
    redactions: Redactions,
    queue: VecDeque<StreamEvent>,
    text: String,
    reasoning: String,
    tool_arguments: BTreeMap<u32, String>,
}

impl RestoringStream {
    fn new(inner: BoxChatStream, redactions: Redactions) -> Self {
        Self {
            inner,
            redactions,
            queue: VecDeque::new(),
            text: String::new(),
            reasoning: String::new(),
            tool_arguments: BTreeMap::new(),
        }
    }

    fn enqueue(&mut self, event: StreamEvent) {
        match event {
            StreamEvent::TextDelta(delta) => self.push_text(delta),
            StreamEvent::ReasoningDelta(delta) => self.push_reasoning(delta),
            StreamEvent::ToolCallDelta {
                index,
                id,
                name,
                arguments,
            } => self.push_tool(index, id, name, arguments),
            StreamEvent::Finish { reason } => {
                self.flush();
                self.queue.push_back(StreamEvent::Finish { reason });
            }
            StreamEvent::Done => {
                self.flush();
                self.queue.push_back(StreamEvent::Done);
            }
            other => self.queue.push_back(other),
        }
    }

    fn push_text(&mut self, delta: String) {
        self.text.push_str(&delta);
        let (safe, kept) = split(&self.redactions, &self.text);
        let safe = safe.to_owned();
        self.text = kept.to_owned();
        if !safe.is_empty() {
            self.queue
                .push_back(StreamEvent::TextDelta(self.redactions.restore(&safe)));
        }
    }

    fn push_reasoning(&mut self, delta: String) {
        self.reasoning.push_str(&delta);
        let (safe, kept) = split(&self.redactions, &self.reasoning);
        let safe = safe.to_owned();
        self.reasoning = kept.to_owned();
        if !safe.is_empty() {
            self.queue
                .push_back(StreamEvent::ReasoningDelta(self.redactions.restore(&safe)));
        }
    }

    fn push_tool(
        &mut self,
        index: u32,
        id: Option<String>,
        name: Option<String>,
        arguments: String,
    ) {
        let pending = self.tool_arguments.entry(index).or_default();
        pending.push_str(&arguments);
        let (safe, kept) = split(&self.redactions, pending);
        let safe = safe.to_owned();
        *pending = kept.to_owned();
        if !safe.is_empty() {
            self.queue.push_back(StreamEvent::ToolCallDelta {
                index,
                id,
                name,
                arguments: self.redactions.restore(&safe),
            });
        } else if id.is_some() || name.is_some() {
            self.queue.push_back(StreamEvent::ToolCallDelta {
                index,
                id,
                name,
                arguments: String::new(),
            });
        }
    }

    fn flush(&mut self) {
        if !self.text.is_empty() {
            let text = std::mem::take(&mut self.text);
            self.queue
                .push_back(StreamEvent::TextDelta(self.redactions.restore(&text)));
        }
        if !self.reasoning.is_empty() {
            let reasoning = std::mem::take(&mut self.reasoning);
            self.queue.push_back(StreamEvent::ReasoningDelta(
                self.redactions.restore(&reasoning),
            ));
        }
        for (index, arguments) in std::mem::take(&mut self.tool_arguments) {
            if !arguments.is_empty() {
                self.queue.push_back(StreamEvent::ToolCallDelta {
                    index,
                    id: None,
                    name: None,
                    arguments: self.redactions.restore(&arguments),
                });
            }
        }
    }
}

fn split<'a>(redactions: &Redactions, buffer: &'a str) -> (&'a str, &'a str) {
    redactions.split_pending(buffer)
}

impl Stream for RestoringStream {
    type Item = Result<StreamEvent, ChatError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if let Some(event) = this.queue.pop_front() {
            return Poll::Ready(Some(Ok(event)));
        }
        loop {
            match this.inner.as_mut().poll_next(cx) {
                Poll::Ready(Some(Ok(event))) => {
                    this.enqueue(event);
                    if let Some(event) = this.queue.pop_front() {
                        return Poll::Ready(Some(Ok(event)));
                    }
                }
                Poll::Ready(Some(Err(error))) => return Poll::Ready(Some(Err(error))),
                Poll::Ready(None) => {
                    this.flush();
                    if let Some(event) = this.queue.pop_front() {
                        return Poll::Ready(Some(Ok(event)));
                    }
                    return Poll::Ready(None);
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}
