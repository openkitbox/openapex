//! NDJSON framing and the 16 MiB single-line limit.
//!
//! Usage for the transport task: feed each socket chunk into [`FrameDecoder::push`],
//! then call [`parse_frame`] on every returned line. A [`FrameError::TooLong`]
//! terminates the connection; other errors are protocol-level responses whose
//! numeric code is available from [`FrameError::rpc_code`].

use std::mem;

use serde_json::Value;

/// Largest allowed frame, excluding the trailing newline.
pub(crate) const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameError {
    /// The line grew past [`MAX_LINE_BYTES`]; the connection must close.
    TooLong,
    /// Syntax error or invalid UTF-8; JSON-RPC code -32700.
    InvalidJson,
    /// A JSON array (batch) is not supported; JSON-RPC code -32600.
    Batch,
    /// A non-object root; JSON-RPC code -32600.
    InvalidRequest,
}

impl FrameError {
    pub(crate) fn rpc_code(self) -> i64 {
        match self {
            Self::TooLong | Self::InvalidJson => -32700,
            Self::Batch | Self::InvalidRequest => -32600,
        }
    }

    pub(crate) fn must_close(self) -> bool {
        matches!(self, Self::TooLong)
    }
}

/// Buffers socket bytes until newline-delimited frames are complete.
#[derive(Debug, Default)]
pub(crate) struct FrameDecoder {
    pending: Vec<u8>,
}

impl FrameDecoder {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Return every complete line in `chunk`, without its newline.
    ///
    /// A partial trailing line stays buffered until a later `push`. Returned
    /// buffers are owned because they leave the decoder; parsing borrows them.
    pub(crate) fn push(&mut self, chunk: &[u8]) -> Result<Vec<Vec<u8>>, FrameError> {
        let mut lines = Vec::new();
        let mut rest = chunk;
        while let Some(index) = rest.iter().position(|byte| *byte == b'\n') {
            self.pending.extend_from_slice(&rest[..index]);
            if self.pending.len() > MAX_LINE_BYTES {
                self.pending.clear();
                return Err(FrameError::TooLong);
            }
            lines.push(mem::take(&mut self.pending));
            rest = &rest[index + 1..];
        }
        self.pending.extend_from_slice(rest);
        if self.pending.len() > MAX_LINE_BYTES {
            self.pending.clear();
            return Err(FrameError::TooLong);
        }
        Ok(lines)
    }
}

/// Parse one complete line as a single JSON-RPC object.
pub(crate) fn parse_frame(line: &[u8]) -> Result<Value, FrameError> {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let value: Value = serde_json::from_slice(line).map_err(|_| FrameError::InvalidJson)?;
    if value.is_array() {
        return Err(FrameError::Batch);
    }
    if !value.is_object() {
        return Err(FrameError::InvalidRequest);
    }
    Ok(value)
}
