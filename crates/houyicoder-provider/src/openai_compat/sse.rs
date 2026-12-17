//! Byte line framing for the server-sent event stream.

use crate::stream_decoder::{ChunkAction, StreamDecoder};
use houyicoder_protocol::llm::LlmEvent;
use serde_json::Value;

/// Take every complete newline-terminated line from the raw byte buffer,
/// leaving a partial trailing line for the next network chunk.
///
/// A newline byte cannot occur inside a multi-byte UTF-8 sequence, so decoding
/// at the line boundary never splits a character. Decoding each network chunk
/// as it arrives replaced the halves of a character split across chunks with
/// replacement marks.
pub(super) fn decode_complete_lines(raw_buf: &mut Vec<u8>) -> Vec<String> {
    let mut lines = Vec::new();
    while let Some(pos) = raw_buf.iter().position(|&b| b == b'\n') {
        let line = String::from_utf8_lossy(&raw_buf[..pos]).into_owned();
        raw_buf.drain(..=pos);
        lines.push(line);
    }
    lines
}

/// Take the unterminated remainder at end of stream, if any, so a final data
/// line whose newline never arrived is still decoded. Returns None when the
/// buffer is empty.
pub(super) fn flush_trailing_line(raw_buf: &mut Vec<u8>) -> Option<String> {
    if raw_buf.is_empty() {
        return None;
    }
    let line = String::from_utf8_lossy(raw_buf).into_owned();
    raw_buf.clear();
    Some(line)
}

/// Feed one framed SSE line to the decoder, appending its events to
/// out_events. Returns true when the stream is finished, either by the
/// terminal marker or by the decoder asking to break.
pub(super) fn feed_sse_line(
    raw_line: &str,
    decoder: &mut StreamDecoder,
    out_events: &mut Vec<LlmEvent>,
) -> bool {
    let line = raw_line.trim();
    if line.is_empty() || !line.starts_with("data: ") {
        return false;
    }
    let data = &line[6..];
    if data == "[DONE]" {
        return true;
    }
    let Ok(json) = serde_json::from_str::<Value>(data) else {
        return false;
    };
    out_events.clear();
    let action = decoder.handle_chunk(&json, out_events);
    action == ChunkAction::BreakStream
}
