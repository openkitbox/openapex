//! Wire-prefix fingerprinting and drift classification.
//!
//! A provider caches a request by its byte prefix: the tools array, the leading
//! system layers, the frozen head halves, the transcript body, and finally the
//! volatile memory tail. This module hashes those layers directly from the
//! borrowed request (streaming each message through `serde_json` into a small
//! FNV-1a 64-bit writer), without allocating the body or cloning a message.
//!
//! [`WireLayout`] records where the layers sit in a prepared request's message
//! list. Hidden suffixes (the compaction/historian task instruction, a nudged
//! re-ask, the final-step assistant prompt) are deliberately outside
//! `prefix_end`: they may change without rewriting the cached prefix, and
//! appended body rows are expected transcript growth. Any rewrite of an earlier
//! body row is reported as [`DriftLayer::Body`]; a tail-context change is
//! reported separately and never fails the old prefix on its own.
//!
//! Indices are computed from the assembly sequence, not from content matching,
//! so a fingerprint is deterministic and never mutates the request.

use std::io::{self, Write};

use ox_llm::chat_completions::wire::{ChatMessage, ChatRequest, ToolDef};
use serde::Serialize;

const FNV_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x00000100000001b3;

/// A JSON control byte cannot appear unescaped in a serialized value, so it
/// frames adjacent messages unambiguously (no delimiter can collide with body
/// bytes). Each layer hashes into its own writer, so the framing only needs to
/// separate values inside one layer.
const VALUE_FRAME: u8 = 0x1f;
const SERIALIZE_ERROR_FRAME: u8 = 0xff;

/// Streaming FNV-1a 64-bit hasher and an infallible [`Write`] adapter for
/// `serde_json::to_writer`.
struct Fnv64 {
    state: u64,
}

impl Fnv64 {
    fn new() -> Self {
        Self {
            state: FNV_OFFSET_BASIS,
        }
    }

    fn update(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.state ^= u64::from(*byte);
            self.state = self.state.wrapping_mul(FNV_PRIME);
        }
    }

    fn finish(self) -> u64 {
        self.state
    }
}

impl Write for Fnv64 {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Write one framed JSON value into `hasher`.
fn hash_value<T: Serialize>(hasher: &mut Fnv64, value: &T) {
    hasher.update(&[VALUE_FRAME]);
    if hasher_write_json(hasher, value).is_err() {
        // Chat wires serialize infallibly; keep a deterministic marker if a
        // future wire shape ever needs a fallible custom serializer.
        hasher.update(&[SERIALIZE_ERROR_FRAME]);
    }
}

fn hasher_write_json<T: Serialize>(hasher: &mut Fnv64, value: &T) -> Result<(), serde_json::Error> {
    serde_json::to_writer(&mut *hasher, value)
}

fn hash_optional_message(message: Option<&ChatMessage>) -> u64 {
    match message {
        Some(message) => hash_messages(std::slice::from_ref(message)),
        None => Fnv64::new().finish(),
    }
}

fn hash_messages(messages: &[ChatMessage]) -> u64 {
    let mut hasher = Fnv64::new();
    for message in messages {
        hash_value(&mut hasher, message);
    }
    hasher.finish()
}

fn hash_tools(tools: &[ToolDef]) -> u64 {
    let mut hasher = Fnv64::new();
    for tool in tools {
        hash_value(&mut hasher, tool);
    }
    hasher.finish()
}

/// Where the cacheable layers sit in a prepared [`ChatRequest`]'s message list.
///
/// `head_start` is the index of the first leading message after the system
/// layers: index 0 is the static system layer and, when present, index 1 is the
/// frozen instruction layer. `head_len` counts the present synthetic head
/// halves (`m0`, `m1`). `tail` is the volatile memory-tail message when one was
/// appended. `prefix_end` is the exclusive end of the cacheable prefix and
/// excludes hidden suffixes (instruction, nudge, final-step prompt).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WireLayout {
    /// First message after the leading system layers.
    pub head_start: usize,
    /// Number of synthetic head messages (`m0`, `m1`) at `head_start`.
    pub head_len: usize,
    /// Index of the volatile tail-context message, when present.
    pub tail: Option<usize>,
    /// Exclusive end of the cacheable message prefix.
    pub prefix_end: usize,
}

impl WireLayout {
    /// Layout for an explicit assembly sequence.
    pub(crate) const fn new(
        head_start: usize,
        head_len: usize,
        tail: Option<usize>,
        prefix_end: usize,
    ) -> Self {
        Self {
            head_start,
            head_len,
            tail,
            prefix_end,
        }
    }

    /// Layout for a [`prefixed_request`](crate::mctx::historian::prefixed_request)-shaped
    /// request: `system[0]`, optional `system[1]`, head halves, body, optional
    /// tail, then the hidden instruction as the final user message.
    ///
    /// Tool-result pairing may splice placeholders into the body before the
    /// tail, so the tail is derived from the end of the final request (it
    /// remains immediately before the instruction), not from a pre-pairing
    /// index.
    pub(crate) fn prefixed(
        messages_len: usize,
        instructions_present: bool,
        head_len: usize,
        tail_present: bool,
    ) -> Self {
        let head_start = 1 + usize::from(instructions_present);
        let prefix_end = messages_len.saturating_sub(1);
        let tail = tail_present.then(|| prefix_end.saturating_sub(1));
        Self {
            head_start,
            head_len,
            tail,
            prefix_end,
        }
    }

    /// Layout for a flat hidden request with a single leading system message
    /// and the hidden instruction as the final user message.
    pub(crate) fn flat_hidden(messages_len: usize) -> Self {
        Self {
            head_start: 1,
            head_len: 0,
            tail: None,
            prefix_end: messages_len.saturating_sub(1),
        }
    }
}

/// Stable wire-layer fingerprints for one request boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WireFingerprint {
    /// Hash of the advertised tool schema array, in order.
    pub tools: u64,
    /// Hash of the static first system message.
    pub system_static: u64,
    /// Hash of the frozen second system message, when present.
    pub instructions: u64,
    /// Hash of the first synthetic head half, when present.
    pub m0: u64,
    /// Hash of the second synthetic head half, when present.
    pub m1: u64,
    /// Hash of the volatile tail-context message, present or absent.
    pub tail: u64,
    /// Hash of the transcript body (between the head halves and the tail).
    pub body: u64,
    /// Number of messages in the transcript body.
    pub body_len: usize,
    /// Hash of the whole message prefix through `prefix_end`.
    pub prefix: u64,
    /// Number of messages in the whole prefix.
    pub prefix_len: usize,
}

impl WireFingerprint {
    /// Hash `request` according to `layout`. Borrows the request throughout;
    /// nothing is mutated or retained.
    pub(crate) fn of(request: &ChatRequest, layout: &WireLayout) -> Self {
        let resolved = resolve_layout(request.messages.len(), layout);
        let messages = &request.messages;
        let system_static = if resolved.head_start >= 1 {
            hash_optional_message(messages.first())
        } else {
            Fnv64::new().finish()
        };
        let instructions = if resolved.head_start >= 2 {
            hash_optional_message(messages.get(1))
        } else {
            Fnv64::new().finish()
        };
        let m0 = if resolved.head_len >= 1 {
            hash_optional_message(messages.get(resolved.head_start))
        } else {
            Fnv64::new().finish()
        };
        let m1 = if resolved.head_len >= 2 {
            hash_optional_message(messages.get(resolved.head_start + 1))
        } else {
            Fnv64::new().finish()
        };
        let tail = hash_optional_message(resolved.tail.and_then(|index| messages.get(index)));
        let body_slice = &messages[resolved.body_start..resolved.body_end];
        let body = hash_messages(body_slice);
        let prefix = hash_messages(&messages[..resolved.prefix_end]);
        Self {
            tools: hash_tools(request.tools.as_slice()),
            system_static,
            instructions,
            m0,
            m1,
            tail,
            body,
            body_len: body_slice.len(),
            prefix,
            prefix_len: resolved.prefix_end,
        }
    }
}

/// Hash one prepared request at its recorded layout boundaries.
pub(crate) fn fingerprint(request: &ChatRequest, layout: &WireLayout) -> WireFingerprint {
    WireFingerprint::of(request, layout)
}

/// A wire layer whose hash changed relative to the previous request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DriftLayer {
    /// Tool schemas changed.
    Tools,
    /// Static system layer changed.
    System,
    /// Frozen instruction layer changed.
    Instructions,
    /// First synthetic head half changed.
    M0,
    /// Second synthetic head half changed.
    M1,
    /// An earlier transcript-body message changed or the body shrank.
    Body,
}

impl DriftLayer {
    /// Stable layer label for diagnostic logs.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Tools => "tools",
            Self::System => "system",
            Self::Instructions => "instructions",
            Self::M0 => "m0",
            Self::M1 => "m1",
            Self::Body => "body",
        }
    }
}

/// Unexpected prefix drift plus the separately-classified tail change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WireDrift {
    /// Layers before the tail that no longer match the previous prefix.
    pub drift: Vec<DriftLayer>,
    /// Whether the volatile tail context changed.
    pub tail_changed: bool,
}

impl WireDrift {
    /// Compare `current` against `previous`.
    ///
    /// Direct layer hashes catch tools/system/instructions/head changes. The
    /// body comparison rehashes the current body's first `previous.body_len`
    /// messages, so appended transcript rows are expected growth while a
    /// rewritten older row is reported as [`DriftLayer::Body`]. The tail is a
    /// separate field and never enters `drift`.
    pub(crate) fn compare(
        previous: &WireFingerprint,
        current: &WireFingerprint,
        request: &ChatRequest,
        layout: &WireLayout,
    ) -> Self {
        let mut drift = Vec::new();
        if previous.tools != current.tools {
            drift.push(DriftLayer::Tools);
        }
        if previous.system_static != current.system_static {
            drift.push(DriftLayer::System);
        }
        if previous.instructions != current.instructions {
            drift.push(DriftLayer::Instructions);
        }
        if previous.m0 != current.m0 {
            drift.push(DriftLayer::M0);
        }
        if previous.m1 != current.m1 {
            drift.push(DriftLayer::M1);
        }
        let resolved = resolve_layout(request.messages.len(), layout);
        let body = &request.messages[resolved.body_start..resolved.body_end];
        let body_matches = if previous.body_len > body.len() {
            false
        } else {
            let prefix_hash = if previous.body_len == body.len() {
                current.body
            } else {
                hash_messages(&body[..previous.body_len])
            };
            prefix_hash == previous.body
        };
        if !body_matches {
            drift.push(DriftLayer::Body);
        }
        Self {
            drift,
            tail_changed: previous.tail != current.tail,
        }
    }

    /// Whether the old cached prefix still matches (tail volatility aside).
    pub(crate) fn live_prefix_match(&self) -> bool {
        self.drift.is_empty()
    }

    /// Stable comma-separated layer names for logs; `none` when clean.
    pub(crate) fn labels(&self) -> String {
        if self.drift.is_empty() {
            "none".to_owned()
        } else {
            let labels: Vec<&str> = self.drift.iter().map(|layer| layer.as_str()).collect();
            labels.join(",")
        }
    }
}

struct ResolvedLayout {
    head_start: usize,
    head_len: usize,
    prefix_end: usize,
    body_start: usize,
    body_end: usize,
    tail: Option<usize>,
}

/// Clamp a layout to the actual message list so a malformed or stale index can
/// never panic a diagnostic path.
fn resolve_layout(messages_len: usize, layout: &WireLayout) -> ResolvedLayout {
    let prefix_end = layout.prefix_end.min(messages_len);
    let head_start = layout.head_start.min(prefix_end);
    let head_len = layout.head_len.min(prefix_end.saturating_sub(head_start));
    let body_start = head_start + head_len;
    let tail = layout.tail.filter(|&index| index < prefix_end);
    let body_end = match tail {
        Some(index) if index >= body_start => index,
        _ => prefix_end,
    };
    ResolvedLayout {
        head_start,
        head_len,
        prefix_end,
        body_start,
        body_end,
        tail,
    }
}
