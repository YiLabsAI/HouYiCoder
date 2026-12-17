//! Byte line framing for the server-sent event stream.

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
