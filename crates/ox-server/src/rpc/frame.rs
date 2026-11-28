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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_line_is_not_parsed() {
        let mut decoder = FrameDecoder::new();
        let partial = decoder
            .push(b"{\"jsonrpc\":\"2.0\"")
            .expect("partial chunk is buffered");
        assert!(partial.is_empty(), "no frame until the newline arrives");

        let lines = decoder.push(b",\"id\":1}\n").expect("final chunk");
        assert_eq!(lines.len(), 1);
        let value = parse_frame(&lines[0]).expect("complete line is JSON");
        assert_eq!(value.get("id"), Some(&serde_json::Value::from(1)));
    }

    #[test]
    fn multiple_lines_in_one_chunk_are_returned_in_order() {
        let mut decoder = FrameDecoder::new();
        let lines = decoder
            .push(b"{\"id\":1}\n{\"id\":2}\n{\"id\":3}\n")
            .expect("three complete lines");
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], b"{\"id\":1}");
        assert_eq!(lines[1], b"{\"id\":2}");
        assert_eq!(lines[2], b"{\"id\":3}");
        assert!(decoder.push(b"").expect("empty chunk").is_empty());
    }

    #[test]
    fn invalid_json_reports_parse_error_code() {
        let error = parse_frame(b"{not json").expect_err("invalid JSON is rejected");
        assert_eq!(error, FrameError::InvalidJson);
        assert_eq!(error.rpc_code(), -32700);
        assert!(!error.must_close());
    }

    #[test]
    fn batch_and_scalar_frames_are_rejected() {
        assert_eq!(parse_frame(b"[1,2]"), Err(FrameError::Batch));
        assert_eq!(parse_frame(b"42"), Err(FrameError::InvalidRequest));
    }

    #[test]
    fn line_over_limit_is_terminal() {
        let mut decoder = FrameDecoder::new();
        let error = decoder
            .push(&vec![b'x'; MAX_LINE_BYTES + 1])
            .expect_err("one byte over the limit fails");
        assert_eq!(error, FrameError::TooLong);
        assert!(error.must_close(), "oversized line closes the connection");
    }

    #[test]
    fn line_at_limit_is_accepted() {
        let mut chunk = vec![b'x'; MAX_LINE_BYTES];
        chunk.push(b'\n');
        let mut decoder = FrameDecoder::new();
        let lines = decoder
            .push(&chunk)
            .expect("exactly at the limit is allowed");
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].len(), MAX_LINE_BYTES);
    }
}
