//! Tests for this module.

use std::sync::atomic::{AtomicBool, Ordering};

use crate::capture::CaptureStop;
use crate::capture::CaptureStopReason;

use super::*;

#[test]
fn test_tail_keeps_last_lines() {
    let tail = CommandTail::new();
    tail.push_bytes(b"one\ntwo\nthree\nfour\nfive\nsix\nseven\n");
    assert_eq!(
        tail.snapshot(),
        vec!["three", "four", "five", "six", "seven"],
        "the window holds the most recent lines"
    );
}

#[test]
fn test_tail_joins_split_chunks() {
    let tail = CommandTail::new();
    tail.push_bytes(b"hel");
    tail.push_bytes(b"lo\nwor");
    tail.push_bytes(b"ld\n");
    assert_eq!(tail.snapshot(), vec!["hello", "world"]);
}

#[test]
fn test_tail_shortens_long_lines() {
    let tail = CommandTail::new();
    tail.push_bytes(format!("{}\n", "x".repeat(TAIL_LINE_CHARS + 50)).as_bytes());
    let lines = tail.snapshot();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].chars().count(), TAIL_LINE_CHARS);
}

/// A line still being written, with no newline yet, is shortened to the same
/// cap as a finished one: a snapshot never hands the row a line longer than it
/// can show.
#[test]
fn test_tail_shortens_partial_line() {
    let tail = CommandTail::new();
    tail.push_bytes("x".repeat(TAIL_LINE_CHARS + 80).as_bytes());
    let lines = tail.snapshot();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].chars().count(), TAIL_LINE_CHARS);
}

#[test]
fn test_tail_shows_partial_line() {
    let tail = CommandTail::new();
    tail.push_bytes(b"first\nstill writing");
    assert_eq!(tail.snapshot(), vec!["first", "still writing"]);
}

/// A codepoint read across two chunks is held until its bytes are whole, so
/// the window shows the character instead of a replacement mark.
#[test]
fn test_tail_waits_for_codepoint() {
    let tail = CommandTail::new();
    let snowman = "\u{2603}".as_bytes();
    tail.push_bytes(&snowman[..2]);
    assert!(
        tail.snapshot().is_empty(),
        "half a codepoint is not shown as anything"
    );
    tail.push_bytes(&snowman[2..]);
    assert_eq!(tail.snapshot(), vec!["\u{2603}"]);
}

/// A byte that cannot start a codepoint is replaced and skipped, so the text
/// after it still reaches the window.
#[test]
fn test_tail_replaces_bad_byte() {
    let tail = CommandTail::new();
    tail.push_bytes(b"ok \xff done\nnext\n");
    assert_eq!(tail.snapshot(), vec!["ok \u{fffd} done", "next"]);
}

#[test]
fn test_tail_decodes_utf16_chunks() {
    let tail = CommandTail::with_encoding(OutputEncoding::Utf16Le);
    let bytes: Vec<u8> = "中文\n".encode_utf16().flat_map(u16::to_le_bytes).collect();
    tail.push_encoded(CapturedStream::Stdout, &bytes[..3]);
    assert_eq!(tail.snapshot(), vec!["中"]);
    tail.push_encoded(CapturedStream::Stdout, &bytes[3..]);
    assert_eq!(tail.snapshot(), vec!["中文"]);
}

/// A receiver that records what it saw and answers with a fixed verdict, so
/// the test can prove the tail neither swallows nor duplicates a chunk.
struct RecordingReceiver {
    seen: Mutex<Vec<(CapturedStream, Vec<u8>)>>,
    verdict: CaptureVerdict,
}

impl RawOutputReceiver for RecordingReceiver {
    fn receive(&self, stream: CapturedStream, bytes: &[u8]) -> CaptureVerdict {
        self.seen
            .lock()
            .expect("recording lock")
            .push((stream, bytes.to_vec()));
        self.verdict.clone()
    }
}

#[test]
fn test_tailing_passes_chunks() {
    let capture = Arc::new(RecordingReceiver {
        seen: Mutex::new(Vec::new()),
        verdict: CaptureVerdict::Continue,
    });
    let tail = CommandTail::new();
    let tee = TailingReceiver::new(tail.clone(), Some(capture.clone()));
    assert_eq!(
        tee.receive(CapturedStream::Stdout, b"hello\n"),
        CaptureVerdict::Continue
    );
    assert_eq!(tail.snapshot(), vec!["hello"]);
    let seen = capture.seen.lock().expect("recording lock");
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, CapturedStream::Stdout);
    assert_eq!(seen[0].1, b"hello\n");
}

#[test]
fn test_tailing_keeps_stop_verdict() {
    let stop = CaptureVerdict::Stop(CaptureStop {
        reason: CaptureStopReason::ByteBudget,
        stdout_bytes: 10,
        stderr_bytes: 0,
    });
    let capture = Arc::new(RecordingReceiver {
        seen: Mutex::new(Vec::new()),
        verdict: stop.clone(),
    });
    let tee = TailingReceiver::new(CommandTail::new(), Some(capture));
    assert_eq!(
        tee.receive(CapturedStream::Stdout, b"x"),
        stop,
        "the tail must not hide a stop the capture asked for"
    );
}

#[test]
fn test_tailing_without_capture() {
    let tee = TailingReceiver::new(CommandTail::new(), None);
    assert_eq!(
        tee.receive(CapturedStream::Stderr, b"note\n"),
        CaptureVerdict::Continue
    );
}

/// The last chunk can cut a character. Flushing at end of stream completes
/// it, so the window ends with the text the command printed.
#[test]
fn test_tail_finish_completes_char() {
    let tail = CommandTail::with_encoding(OutputEncoding::Utf16Le);
    let bytes: Vec<u8> = "x中".encode_utf16().flat_map(u16::to_le_bytes).collect();
    // Cut inside the second unit: the decoder holds its leading byte.
    tail.push_encoded(CapturedStream::Stdout, &bytes[..3]);
    assert_eq!(tail.snapshot(), vec!["x"]);
    tail.finish();
    assert_eq!(
        tail.snapshot(),
        vec!["x\u{fffd}"],
        "the cut unit is replaced rather than silently dropped"
    );
}

/// A character already complete before the stream ended is not duplicated
/// by the flush.
#[test]
fn test_tail_finish_keeps_text() {
    let tail = CommandTail::new();
    tail.push_bytes(b"whole\npart");
    tail.finish();
    assert_eq!(tail.snapshot(), vec!["whole", "part"]);
}

/// The receiver's flush reaches both its tail and the capture, so a capture
/// that buffers an incomplete unit also completes it.
#[test]
fn test_tailing_finish_reaches_both() {
    let tail = CommandTail::with_encoding(OutputEncoding::Utf16Le);
    let capture = Arc::new(RecordingReceiver {
        seen: Mutex::new(Vec::new()),
        verdict: CaptureVerdict::Continue,
    });
    let tee = TailingReceiver::new(tail.clone(), Some(capture));
    let bytes: Vec<u8> = "ok".encode_utf16().flat_map(u16::to_le_bytes).collect();
    tee.receive(CapturedStream::Stdout, &bytes[..3]);
    tee.end_of_stream();
    assert_eq!(tail.snapshot(), vec!["o\u{fffd}"]);
}

/// Without a dedicated capture store, the receiver enforces its own byte
/// ceiling and records the stop so a runaway producer terminates immediately.
#[test]
fn test_tailing_byte_limit_stops() {
    let tail = CommandTail::new();
    let tee = TailingReceiver::with_byte_limit(tail, None, 16);
    assert_eq!(
        tee.receive(CapturedStream::Stdout, &[b'a'; 12]),
        CaptureVerdict::Continue
    );
    assert!(tee.fallback_stop().is_none());
    let verdict = tee.receive(CapturedStream::Stderr, &[b'b'; 8]);
    let expected = CaptureStop {
        reason: CaptureStopReason::ByteBudget,
        stdout_bytes: 12,
        stderr_bytes: 8,
    };
    assert_eq!(verdict, CaptureVerdict::Stop(expected.clone()));
    assert_eq!(tee.fallback_stop(), Some(expected));
}

/// Dropping the guard is the one removal step, so every way the foreground
/// wait can end takes the row with it without a separate call.
#[test]
fn test_guard_drop_releases() {
    let fired = Arc::new(AtomicBool::new(false));
    let flag = fired.clone();
    let guard = ForegroundRowGuard::new(
        BackgroundTaskId(7),
        CancellationToken::new(),
        CancellationToken::new(),
        move || flag.store(true, Ordering::SeqCst),
    );
    assert_eq!(guard.id, BackgroundTaskId(7));
    assert!(!fired.load(Ordering::SeqCst), "held while the tool waits");
    drop(guard);
    assert!(fired.load(Ordering::SeqCst), "released on drop");
}
