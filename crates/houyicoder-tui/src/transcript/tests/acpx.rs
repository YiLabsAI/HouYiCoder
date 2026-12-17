//! Acpx notification surfacing in the transcript.

use houyicoder_protocol::acpx::{AcpxMethod, AcpxNotification};
use houyicoder_protocol::frontend::run::ContentBlock;
use houyicoder_protocol::frontend::session_update::{ContentChunk, SessionUpdate};

use crate::records::TranscriptLine;
use crate::transcript::frame::TranscriptFrame;
use crate::transcript::transcript_from_frames;

fn user_msg(text: &str) -> TranscriptFrame {
    TranscriptFrame::Session(SessionUpdate::UserMessageChunk(ContentChunk::new(
        ContentBlock::Text { text: text.into() },
    )))
}

/// A compaction boundary and the summary that follows it are one event, so
/// they draw one row: the event's name with the summary folded into it as its
/// body. As two plain rows the checkpoint said nothing a reader needed and the
/// summary pasted the model's whole digest across the screen. The meta-user
/// nudge and the permission-decision audit still do not surface.
#[test]
fn test_compaction_one_row() {
    let frames = vec![
        user_msg("hi"),
        TranscriptFrame::Acpx(AcpxNotification::new(
            AcpxMethod::ContextCompactionBoundary,
            serde_json::json!({
                "checkpoint": "01J00000000000000000000000",
                "preTokens": 90000,
                "postTokens": 12000,
            }),
        )),
        TranscriptFrame::Acpx(AcpxNotification::new(
            AcpxMethod::ContextSummary,
            serde_json::json!({ "text": "prior turn condensed" }),
        )),
        TranscriptFrame::Acpx(AcpxNotification::new(
            AcpxMethod::ContextMetaUser,
            serde_json::json!({ "text": "nudge" }),
        )),
    ];
    let lines = transcript_from_frames(&frames, 0..frames.len(), false);
    // User + one compaction row; the summary folded in, the nudge dropped.
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(matches!(lines[0], TranscriptLine::User(_)));
    let TranscriptLine::Compaction { stats, summary, .. } = &lines[1] else {
        panic!("one compaction row: {:?}", lines[1]);
    };
    assert!(
        stats.contains("90k -> 12k tokens"),
        "the statistics the boundary reported are kept: {stats}"
    );
    assert_eq!(
        summary, "prior turn condensed",
        "the summary is the row's body, not a row of its own"
    );
}

/// A boundary that carries the compaction's measured duration keeps it on the
/// row; a boundary without one (an old log) leaves it absent.
#[test]
fn test_compaction_duration_carried() {
    let timed = vec![TranscriptFrame::Acpx(AcpxNotification::new(
        AcpxMethod::ContextCompactionBoundary,
        serde_json::json!({
            "checkpoint": "cp-timed",
            "preTokens": 433900,
            "postTokens": 21100,
            "durationMs": 8000,
        }),
    ))];
    let lines = transcript_from_frames(&timed, 0..timed.len(), false);
    let TranscriptLine::Compaction {
        stats, duration_ms, ..
    } = &lines[0]
    else {
        panic!("one compaction row: {lines:?}");
    };
    assert!(stats.contains("433.9k -> 21.1k tokens"), "{stats}");
    assert_eq!(*duration_ms, Some(8000), "the duration reaches the row");

    let old = vec![TranscriptFrame::Acpx(AcpxNotification::new(
        AcpxMethod::ContextCompactionBoundary,
        serde_json::json!({ "checkpoint": "cp-old", "preTokens": 90000, "postTokens": 12000 }),
    ))];
    let lines = transcript_from_frames(&old, 0..old.len(), false);
    let TranscriptLine::Compaction { duration_ms, .. } = &lines[0] else {
        panic!("one compaction row: {lines:?}");
    };
    assert_eq!(*duration_ms, None, "an old boundary carries no duration");
}

/// ATTACK by counterexample: boundary, boundary, summary, summary. Two
/// compactions in one window is rare but the wire permits it, and the join is
/// by append order alone. The second summary must not land on the same row as
/// the first, leaving one digest lost and one overwritten.
#[test]
fn test_paired_digests() {
    let frames = vec![
        user_msg("hi"),
        TranscriptFrame::Acpx(AcpxNotification::new(
            AcpxMethod::ContextCompactionBoundary,
            serde_json::json!({ "checkpoint": "cp-one" }),
        )),
        TranscriptFrame::Acpx(AcpxNotification::new(
            AcpxMethod::ContextCompactionBoundary,
            serde_json::json!({ "checkpoint": "cp-two" }),
        )),
        TranscriptFrame::Acpx(AcpxNotification::new(
            AcpxMethod::ContextSummary,
            serde_json::json!({ "text": "first digest" }),
        )),
        TranscriptFrame::Acpx(AcpxNotification::new(
            AcpxMethod::ContextSummary,
            serde_json::json!({ "text": "second digest" }),
        )),
    ];
    let lines = transcript_from_frames(&frames, 0..frames.len(), false);
    let compactions: Vec<&TranscriptLine> = lines
        .iter()
        .filter(|l| matches!(l, TranscriptLine::Compaction { .. }))
        .collect();
    assert_eq!(compactions.len(), 2, "one row per boundary: {lines:?}");
    let digests: Vec<String> = compactions
        .iter()
        .filter_map(|l| match l {
            TranscriptLine::Compaction { summary, .. } if !summary.is_empty() => {
                Some(summary.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        digests.len(),
        2,
        "both digests are kept, not one overwriting the other: {lines:?}"
    );
}
