//! Receipt backfill through the durable log: a legacy completion entry
//! without reasoning totals or finish times is completed by the mapper, and a
//! turn with nothing to restore keeps its think-time fallback.

use super::*;

fn legacy_receipt_log() -> (Vec<SessionLogEntry>, u64, u64) {
    let session = SessionId::new();
    let completed_at = 1_700_000_000_000u64;
    let next_completed_at = completed_at + 1_000;
    let at = |ts: u64, event: SessionEvent| SessionLogEntry {
        id: EventId::new(),
        session,
        ts,
        prev_hash: None,
        event,
    };
    let timing = |turn: u32, step: u32, reasoning_ms: u64| SessionEvent::ModelStepTiming {
        turn,
        step,
        total_ms: 500,
        ttft_ms: None,
        decode_ms: None,
        reasoning_ms: Some(reasoning_ms),
        response_ms: None,
        prepare_ms: None,
        headers_ms: None,
        request_bytes: None,
    };
    let events = vec![
        at(0, timing(0, 1, 9_000)),
        at(0, SessionEvent::UserInput { text: "go".into() }),
        at(0, timing(1, 1, 2_000)),
        at(
            0,
            SessionEvent::MidTurnInput {
                text: "more".into(),
                pending_input_id: None,
            },
        ),
        at(0, timing(1, 2, 3_000)),
        at(
            0,
            SessionEvent::Reasoning {
                text: "weighing".into(),
            },
        ),
        at(
            completed_at,
            SessionEvent::RunCompleted {
                ms: Some(34_000),
                outcome: None,
                reasoning_ms: None,
                completed_at_ms: None,
            },
        ),
        at(
            completed_at + 10,
            SessionEvent::UserInput {
                text: "next".into(),
            },
        ),
        at(completed_at + 10, timing(2, 1, 700)),
        at(
            next_completed_at,
            SessionEvent::RunCompleted {
                ms: Some(1_000),
                outcome: None,
                reasoning_ms: None,
                completed_at_ms: None,
            },
        ),
    ];
    (events, completed_at, next_completed_at)
}

fn receipt_facts(lines: &[TranscriptLine]) -> Vec<(Option<u64>, Option<u64>, Option<u64>)> {
    lines
        .iter()
        .filter_map(|line| match line {
            TranscriptLine::ThoughtFor {
                ms,
                turn_ms,
                completed_at_ms,
                ..
            } => Some((*ms, *turn_ms, *completed_at_ms)),
            _ => None,
        })
        .collect()
}

/// A legacy log without reasoning totals or finish times backfills both from
/// the preceding step timings and the entry timestamp. A window opening in the
/// middle of the turn reaches the same row as the whole-log read, and an
/// unfinished step from before the prompt does not leak into this turn.
#[test]
fn test_legacy_receipt_backfill() {
    let (events, completed_at, next_completed_at) = legacy_receipt_log();
    let (snap, _s, root) = bridge_with_log(&events);
    let mut steps = 0;
    while !snap.scan_chunk().done && steps < 1000 {
        steps += 1;
    }
    let whole = snap.load(1 << 20);
    assert_eq!(
        receipt_facts(whole.rows.lines()),
        vec![
            (Some(5_000), Some(34_000), Some(completed_at)),
            (Some(700), Some(1_000), Some(next_completed_at)),
        ],
        "the legacy totals and finish times are backfilled"
    );
    let done = clock_label(completed_at).expect("the clock formats");
    let receipt = whole
        .rows
        .lines()
        .iter()
        .find(|line| matches!(line, TranscriptLine::ThoughtFor { .. }))
        .expect("the first receipt exists")
        .render();
    assert!(
        receipt.contains(&format!(
            "Thought for 5s \u{00b7} worked for 34s \u{00b7} done {done}"
        )),
        "the single receipt names thought, work, and finish: {receipt}"
    );
    let anchor = snap.byte_at(4).expect("the second step is indexed");
    let window = snap.window(anchor, 1 << 20);
    assert_eq!(
        receipt_facts(window.rows.lines()),
        receipt_facts(whole.rows.lines()),
        "a window opening mid-turn agrees with the whole log"
    );
    remove_dir_all(&root).ok();
}

/// A legacy turn with no step timing recorded keeps its old shape through the
/// mapper: neither figure is derived, so the fold still labels the turn's work
/// as its thinking instead of dropping the receipt.
#[test]
fn test_legacy_fallback_receipt() {
    let session = SessionId::new();
    let completed_at = 1_700_000_000_000u64;
    let events = vec![
        SessionLogEntry {
            id: EventId::new(),
            session,
            ts: 0,
            prev_hash: None,
            event: SessionEvent::UserInput { text: "go".into() },
        },
        SessionLogEntry {
            id: EventId::new(),
            session,
            ts: completed_at,
            prev_hash: None,
            event: SessionEvent::RunCompleted {
                ms: Some(9_000),
                outcome: None,
                reasoning_ms: None,
                completed_at_ms: None,
            },
        },
    ];
    let (snap, _s, root) = bridge_with_log(&events);
    let whole = snap.load(1 << 20);
    assert_eq!(
        receipt_facts(whole.rows.lines()),
        vec![(Some(9_000), Some(9_000), None)],
        "the legacy turn keeps its think-time fallback"
    );
    let receipt = whole
        .rows
        .lines()
        .iter()
        .find(|line| matches!(line, TranscriptLine::ThoughtFor { .. }))
        .expect("the receipt exists")
        .render();
    assert!(
        receipt.contains("Thought for 9s"),
        "the receipt labels the turn's work as thinking: {receipt}"
    );
    remove_dir_all(&root).ok();
}
