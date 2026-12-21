//! Byte line framing for the server-sent event stream.

use crate::stream_decoder::{ChunkAction, StreamDecoder};
use houyicoder_protocol::llm::{LlmEvent, ProviderError};
use serde_json::Value;

/// A bounded byte buffer that frames newline-terminated SSE lines. The scanned
/// offset avoids rescanning bytes already checked for a newline while a line is
/// incomplete, and an unterminated line is rejected at the configured cap.
pub(super) struct LineBuffer {
    raw: Vec<u8>,
    scanned: usize,
    max_line_bytes: usize,
}

impl LineBuffer {
    /// Create a line buffer that rejects a single line above the byte cap.
    pub(super) fn new(max_line_bytes: usize) -> Self {
        Self {
            raw: Vec::new(),
            scanned: 0,
            max_line_bytes,
        }
    }

    /// Append bytes and return every complete newline-terminated line.
    ///
    /// A newline byte cannot occur inside a multi-byte UTF-8 sequence, so
    /// decoding at the line boundary never splits a character. Decoding each
    /// network chunk as it arrives replaced the halves of a character split
    /// across chunks with replacement marks.
    pub(super) fn extend(&mut self, bytes: &[u8]) -> Result<Vec<String>, ProviderError> {
        self.raw.extend_from_slice(bytes);
        let mut lines = Vec::new();
        loop {
            let Some(rel) = self.raw[self.scanned..].iter().position(|&b| b == b'\n') else {
                self.scanned = self.raw.len();
                if self.raw.len() > self.max_line_bytes {
                    return Err(self.too_long());
                }
                break;
            };
            let pos = self.scanned + rel;
            if pos > self.max_line_bytes {
                return Err(self.too_long());
            }
            lines.push(String::from_utf8_lossy(&self.raw[..pos]).into_owned());
            self.raw.drain(..=pos);
            self.scanned = 0;
        }
        Ok(lines)
    }

    /// Take the unterminated remainder at end of stream, if any, so a final
    /// data line whose newline never arrived is still decoded.
    pub(super) fn flush_trailing(&mut self) -> Result<Option<String>, ProviderError> {
        if self.raw.is_empty() {
            self.scanned = 0;
            return Ok(None);
        }
        if self.raw.len() > self.max_line_bytes {
            return Err(self.too_long());
        }
        let line = String::from_utf8_lossy(&self.raw).into_owned();
        self.raw.clear();
        self.scanned = 0;
        Ok(Some(line))
    }

    fn too_long(&self) -> ProviderError {
        ProviderError::StreamProtocol(format!("SSE line exceeded {} bytes", self.max_line_bytes))
    }
}

/// Feed one framed SSE line to the decoder, appending its events to
/// out_events. Returns true when the stream is finished, either by the
/// terminal marker or by the decoder asking to break.
pub(super) fn feed_sse_line(
    raw_line: &str,
    decoder: &mut StreamDecoder,
    out_events: &mut Vec<LlmEvent>,
) -> Result<bool, ProviderError> {
    let line = raw_line.trim();
    if line.is_empty() || !line.starts_with("data: ") {
        return Ok(false);
    }
    let data = &line[6..];
    if data == "[DONE]" {
        return Ok(true);
    }
    let Ok(json) = serde_json::from_str::<Value>(data) else {
        return Ok(false);
    };
    out_events.clear();
    let action = decoder.handle_chunk(&json, out_events)?;
    Ok(action == ChunkAction::BreakStream)
}
