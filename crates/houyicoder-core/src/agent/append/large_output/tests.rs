//! Tests for the inline preview a block marker carries.

use super::{PREVIEW_CHARS, preview_string};

/// An over-volume text keeps both of its ends inside the same volume, so a
/// build's opening lines and its closing failure are both visible.
#[test]
fn test_preview_carries_both_ends() {
    let mut text = "opening line\n".repeat(200);
    text.push_str("THE_FINAL_ERROR");
    let preview = preview_string(text.as_bytes());
    assert!(
        preview.starts_with("opening line"),
        "the head is kept: {preview}"
    );
    assert!(
        preview.ends_with("THE_FINAL_ERROR"),
        "the tail is kept: {preview}"
    );
    assert!(
        preview.chars().count() <= PREVIEW_CHARS,
        "the split keeps the original volume: {}",
        preview.chars().count()
    );
}

/// A text shorter than the preview volume passes whole, with no ellipsis.
#[test]
fn test_short_text_passes_whole() {
    let text = "short output";
    let preview = preview_string(text.as_bytes());
    assert_eq!(preview, text);
    assert!(!preview.contains('\u{2026}'), "{preview}");
}

/// Multi-byte characters are cut on character boundaries: the preview is
/// valid text and never splits a sequence.
#[test]
fn test_multibyte_cut_safe() {
    let mut text = "日志行\n".repeat(200);
    text.push_str("尾部错误");
    let preview = preview_string(text.as_bytes());
    assert!(
        preview.ends_with("尾部错误"),
        "the tail is cut on a character boundary: {preview}"
    );
    assert!(
        preview.chars().count() <= PREVIEW_CHARS,
        "the volume holds for multi-byte text: {}",
        preview.chars().count()
    );
}

/// A long line with no newline still yields both ends, so a single-line
/// blob does not lose its tail to the split.
#[test]
fn test_long_line_keeps_tail() {
    let mut text = "x".repeat(10_000);
    text.push_str("TAIL_OF_ONE_LINE");
    let preview = preview_string(text.as_bytes());
    assert!(
        preview.ends_with("TAIL_OF_ONE_LINE"),
        "the tail of a single-line blob is kept: {preview}"
    );
    assert!(
        preview.chars().count() <= PREVIEW_CHARS,
        "the volume holds: {}",
        preview.chars().count()
    );
}

/// A text built entirely of invalid UTF-8 bytes still produces a preview:
/// the lossy decode replaces what it cannot read instead of panicking.
#[test]
fn test_invalid_bytes_still_preview() {
    let mut bytes = vec![0xff_u8; 1_000];
    bytes.push(b'z');
    let preview = preview_string(&bytes);
    assert!(
        preview.ends_with('z'),
        "the tail survives the lossy decode: {preview}"
    );
}
