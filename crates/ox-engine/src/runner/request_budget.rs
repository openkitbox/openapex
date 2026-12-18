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

#[derive(Debug, PartialEq)]
pub(crate) struct RequestBill {
    pub serialized_bytes: usize,
    pub content_bytes: usize,
    pub schema_bytes: usize,
    pub framing_bytes: usize,
    pub local_tokens: usize,
    pub estimated_input: u64,
    pub guarded_input: u64,
    pub unsupported_media: bool,
    /// Geometry retained to price a routed candidate's larger model name
    /// without reserializing the request.
    text_bytes: usize,
    image_tokens: u64,
    ratio: f64,
}

impl RequestBill {
    /// Guarded input for a wire request whose routed model name adds
    /// `extra_bytes` beyond the logical request's JSON-encoded model name.
    /// Derived from the same bill without changing the logical pressure fields.
    #[must_use]
    pub(crate) fn guarded_input_with_model_overhead(&self, extra_bytes: usize) -> u64 {
        if extra_bytes == 0 {
            return self.guarded_input;
        }
        let (_, _, guarded_input) = input_geometry(
            self.text_bytes.saturating_add(extra_bytes),
            self.image_tokens,
            self.ratio,
        );
        guarded_input
    }
}

fn input_geometry(text_bytes: usize, image_tokens: u64, ratio: f64) -> (usize, u64, u64) {
    let local_tokens = crate::mctx::tokens::heuristic_bytes(text_bytes);
    let estimated_input = (local_tokens as f64 * ratio).ceil() as u64 + image_tokens;
    let guarded_input = (estimated_input as f64 * 1.15).ceil() as u64;
    (local_tokens, estimated_input, guarded_input)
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
    Ok(request_size(request)?.bill(ratio))
}

/// Raw counts needed to price a request without revisiting its body.
struct RequestSize {
    serialized_bytes: usize,
    content_bytes: usize,
    schema_bytes: usize,
    image_url_bytes: usize,
    image_count: u64,
}

fn request_size(request: &ChatRequest) -> Result<RequestSize, serde_json::Error> {
    let mut content_bytes = 0usize;
    let mut replay_bytes = 0usize;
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
    Ok(RequestSize {
        serialized_bytes: serialized.0 + replay_bytes,
        content_bytes: content_bytes + image_url_bytes,
        schema_bytes: schema.0,
        image_url_bytes,
        image_count,
    })
}

impl RequestSize {
    #[must_use]
    fn bill(&self, ratio: f64) -> RequestBill {
        // Base64 image URLs are transport encoding, not model input tokens.
        // Calibrate only text, then reserve a fixed cost per image.
        let text_bytes = self.serialized_bytes.saturating_sub(self.image_url_bytes);
        let ratio = if ratio.is_finite() && ratio > 0.0 {
            ratio
        } else {
            1.0
        };
        let image_tokens = self.image_count.saturating_mul(IMAGE_INPUT_TOKENS);
        let (local_tokens, estimated_input, guarded_input) =
            input_geometry(text_bytes, image_tokens, ratio);
        RequestBill {
            serialized_bytes: self.serialized_bytes,
            content_bytes: self.content_bytes,
            schema_bytes: self.schema_bytes,
            framing_bytes: self
                .serialized_bytes
                .saturating_sub(self.content_bytes + self.schema_bytes),
            local_tokens,
            estimated_input,
            guarded_input,
            unsupported_media: self.image_count > 0,
            text_bytes,
            image_tokens,
            ratio,
        }
    }
}

#[must_use]
fn output_cap(limits: RuntimeLimits, requested: Option<u64>) -> Option<u64> {
    match (limits.output.known_cap(), requested) {
        (Some(cap), Some(requested)) => Some(cap.min(requested)),
        (cap, requested) => cap.or(requested),
    }
}

pub(crate) fn output(
    bill: &RequestBill,
    limits: RuntimeLimits,
    requested: Option<u64>,
) -> Result<Option<u64>, NeedsCompaction> {
    let mut selected = output_cap(limits, requested);
    let guarded_input = bill.guarded_input_with_model_overhead(limits.model_name_overhead);
    if limits
        .input
        .known_cap()
        .is_some_and(|input| guarded_input > input)
    {
        return Err(NeedsCompaction("input limit exceeded"));
    }
    if let Some(window) = limits.shared_context.known_cap() {
        let usable = window / 100 * 99 + window % 100 * 99 / 100;
        let room = usable
            .checked_sub(guarded_input)
            .filter(|room| *room > 0)
            .ok_or(NeedsCompaction("no positive output room"))?;
        // The remaining context window is not an advertised output limit. When
        // the output limit is unknown and the request declares none, leave
        // max_tokens omitted (None) so the wire uses the provider's own default
        // instead of sending a context-sized value the provider may reject. An
        // explicit requested cap still has to fit the remaining room.
        selected = selected.map(|cap| cap.min(room));
    }
    if selected == Some(0) {
        return Err(NeedsCompaction("zero output cap"));
    }
    Ok(selected)
}

/// Admit against the reserved output cap, but report the final request's
/// geometry for fold pressure without serializing the body twice.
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
    apply_limits(request, limits, ratio, layers)
}

fn apply_limits(
    request: &mut ChatRequest,
    limits: RuntimeLimits,
    ratio: f64,
    layers: Layers,
) -> anyhow::Result<RequestBill> {
    // Count the optional field on the first send and after a retry resets it.
    // Fitting the remaining window can only shorten its decimal representation.
    request.max_tokens = output_cap(limits, request.max_tokens);
    let mut size = request_size(request)?;
    let mut bill = size.bill(ratio);
    let selected = output(&bill, limits, request.max_tokens);
    // A successful explicit cap is positive and never grows. Charge the final
    // decimal width for pressure only; don't spend the savings on more output.
    if let (Some(reserved), Ok(Some(sent))) = (request.max_tokens, &selected)
        && *sent < reserved
    {
        size.serialized_bytes -= (reserved.ilog10() - sent.ilog10()) as usize;
        bill = size.bill(ratio);
    }
    let attributed = layers.attributed_bytes();
    tracing::debug!(model = %request.model, ?limits, ratio, ?layers,
        history_bytes = bill.content_bytes.saturating_sub(attributed),
        serialized_bytes = bill.serialized_bytes, content_bytes = bill.content_bytes, schema_bytes = bill.schema_bytes,
        escaping_framing_control_bytes = bill.framing_bytes,
        local_tokens = bill.local_tokens, estimated_input = bill.estimated_input,
        guarded_input = bill.guarded_input, unsupported_media = bill.unsupported_media,
        model_name_overhead = limits.model_name_overhead,
        admission_guarded_input = bill.guarded_input_with_model_overhead(limits.model_name_overhead),
        selected_output = ?selected, "request geometry estimate (not reported usage)");
    request.max_tokens = selected?;
    Ok(bill)
}
