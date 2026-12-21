//! The frame buffer keeps every frame byte staged across the intermediate
//! flushes a draw issues and sends them with one write and one flush.

use std::io::Write;

use super::FrameBuffer;
use crate::test_harness::RecordingSink;

/// Multiple writes and intermediate flushes stay off the terminal until the
/// commit, which sends the whole frame as one batch and one flush.
#[test]
fn test_frame_buffer_commits_once() {
    let sink = RecordingSink::default();
    let buffer = FrameBuffer::new(sink.clone());
    let mut writer = buffer.clone();
    writer.write_all(b"begin").expect("first bytes stage");
    writer.write_all(b"body").expect("more bytes stage");
    writer.flush().expect("intermediate flush is deferred");
    assert!(
        sink.batches().is_empty(),
        "no byte reached the terminal yet"
    );
    assert_eq!(sink.flushes(), 0, "no flush reached the terminal yet");

    buffer.commit().expect("the frame commits");
    assert_eq!(
        sink.batches(),
        vec![b"beginbody".to_vec()],
        "one write carries the whole frame"
    );
    assert_eq!(sink.flushes(), 1, "one flush releases the frame");
}
