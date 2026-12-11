//! A compaction seen while a model step runs is carried by the turn it
//! folded. One seen with no step running is a separator between turns. The
//! distinction turns on whether a step is active, not on the turn being
//! open. A completed turn stays open until the next prompt, a delegation
//! wake reopens the same turn's step, and a run that ends without a
//! measured span or aborts also ends the step.

use super::*;

/// A compaction inside a running step is carried by the turn before the one
/// it sits above, even across a RunCompleted that a delegation wake reopens,
/// and whether the run ended with a measured span, with none, or by
/// aborting. A manual compaction after the step ended is a separator above
/// the next turn. The fixture mirrors the writer: a CompactionBoundary is
/// always immediately followed by its Summary.
#[expect(
    clippy::too_many_lines,
    reason = "the event fixture is the behavior, kept whole"
)]
#[test]
fn test_step_compaction_attributed() {
    let ck1 = CheckpointId::new();
    let ck2 = CheckpointId::new();
    let ck3 = CheckpointId::new();
    let ck4 = CheckpointId::new();
    let boundary = |ts, checkpoint, pre_tokens, post_tokens| {
        ev(
            ts,
            SessionEvent::CompactionBoundary {
                checkpoint,
                pre_tokens,
                post_tokens,
            },
        )
    };
    let summary = |ts, text: &str| ev(ts, SessionEvent::Summary { text: text.into() });
    let events = vec![
        ev(
            100,
            SessionEvent::UserInput {
                text: "survey the tree".into(),
            },
        ),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        // A compaction inside the first step: a step is active.
        boundary(120, ck1, 408_300, 3_100),
        summary(121, "first pass"),
        ev(
            130,
            SessionEvent::RunCompleted {
                ms: Some(5_000),
                outcome: None,
            },
        ),
        // A delegation finishes and wakes the same turn with a fresh step.
        ev(
            131,
            SessionEvent::NotificationInjected {
                child_session_id: "child".into(),
                turn: 0,
                order: 0,
                topic: "child_completion".into(),
                summary: String::new(),
                capture: None,
            },
        ),
        ev(
            140,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 1,
            },
        ),
        // The second compaction runs inside the reopened step.
        boundary(150, ck2, 415_200, 3_300),
        summary(151, "second pass"),
        // A run that ends without a measured span still ends the step.
        ev(
            160,
            SessionEvent::RunCompleted {
                ms: None,
                outcome: None,
            },
        ),
        boundary(170, ck3, 5_000, 1_000),
        summary(171, "manual after an unmeasured run"),
        // A step that aborts also ends: the compaction that follows is between
        // turns.
        ev(
            175,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 2,
            },
        ),
        ev(
            176,
            SessionEvent::TurnAborted {
                reason: "interrupted".into(),
            },
        ),
        boundary(180, ck4, 4_000, 900),
        summary(181, "manual after an abort"),
        ev(
            190,
            SessionEvent::UserInput {
                text: "next".into(),
            },
        ),
        ev(
            195,
            SessionEvent::TurnStarted {
                turn: 2,
                call_in_turn: 0,
            },
        ),
    ];

    let view = build_view(&events, "model", 0);
    let first = view
        .rows
        .iter()
        .find_map(|row| match row {
            TrajectoryRow::Turn(t) if t.n == 1 => Some(t),
            _ => None,
        })
        .expect("the turn the in-step compactions ran inside");
    assert_eq!(
        first.compactions.len(),
        2,
        "the two in-step compactions are carried by the turn they folded"
    );
    assert_eq!(first.compactions[0].pre_tokens, 408_300);
    assert_eq!(first.compactions[1].pre_tokens, 415_200);

    let next = view
        .rows
        .iter()
        .find_map(|row| match row {
            TrajectoryRow::Turn(t) if t.n == 2 => Some(t),
            _ => None,
        })
        .expect("the turn after the between-turn compactions");
    let between: Vec<&CompactedBoundary> = next
        .boundary_before
        .iter()
        .filter_map(|b| match b {
            TurnBoundary::Compacted(c) => Some(c.as_ref()),
            _ => None,
        })
        .collect();
    assert_eq!(
        between.len(),
        2,
        "the two between-turn compactions are separators above the next turn"
    );
    assert_eq!(between[0].pre_tokens, 5_000);
    assert_eq!(between[1].pre_tokens, 4_000);
}

/// Two adjacent between-turn compactions merge into one separator that
/// counts both folds. A step that opens and closes between them keeps each
/// its own line, because the two are not adjacent in the log.
#[test]
fn test_adjacent_compactions_merge() {
    let ck1 = CheckpointId::new();
    let ck2 = CheckpointId::new();
    let boundary = |ts, checkpoint, pre, post| {
        ev(
            ts,
            SessionEvent::CompactionBoundary {
                checkpoint,
                pre_tokens: pre,
                post_tokens: post,
            },
        )
    };
    let summary = |ts, text: &str| ev(ts, SessionEvent::Summary { text: text.into() });
    let events = vec![
        ev(100, SessionEvent::UserInput { text: "t1".into() }),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        ev(
            110,
            SessionEvent::RunCompleted {
                ms: Some(5_000),
                outcome: None,
            },
        ),
        // Two adjacent manual compacts in one gap.
        boundary(120, ck1, 300_000, 9_000),
        summary(121, "first"),
        boundary(122, ck2, 310_000, 8_000),
        summary(123, "second"),
        ev(200, SessionEvent::UserInput { text: "t2".into() }),
        ev(
            205,
            SessionEvent::TurnStarted {
                turn: 2,
                call_in_turn: 0,
            },
        ),
    ];
    let view = build_view(&events, "model", 0);
    let second = view
        .rows
        .iter()
        .find_map(|row| match row {
            TrajectoryRow::Turn(t) if t.n == 2 => Some(t),
            _ => None,
        })
        .expect("the turn after the gap");
    let merged: Vec<&CompactedBoundary> = second
        .boundary_before
        .iter()
        .filter_map(|b| match b {
            TurnBoundary::Compacted(c) => Some(c.as_ref()),
            _ => None,
        })
        .collect();
    assert_eq!(merged.len(), 1, "adjacent compacts fold into one line");
    assert_eq!(merged[0].count, 2, "the merged line counts both folds");
    assert_eq!(
        merged[0].pre_tokens, 300_000,
        "the first fold's pre-count is kept"
    );
    assert_eq!(
        merged[0].post_tokens, 8_000,
        "the last fold's post-count is kept"
    );
}

/// A step that opens and closes between two between-turn compactions keeps
/// them apart, because they are not adjacent in the log.
#[test]
fn test_split_compactions_stay_apart() {
    let ck1 = CheckpointId::new();
    let ck3 = CheckpointId::new();
    let boundary = |ts, checkpoint, pre, post| {
        ev(
            ts,
            SessionEvent::CompactionBoundary {
                checkpoint,
                pre_tokens: pre,
                post_tokens: post,
            },
        )
    };
    let summary = |ts, text: &str| ev(ts, SessionEvent::Summary { text: text.into() });
    let events = vec![
        ev(100, SessionEvent::UserInput { text: "t1".into() }),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        ev(
            110,
            SessionEvent::RunCompleted {
                ms: Some(5_000),
                outcome: None,
            },
        ),
        boundary(120, ck1, 300_000, 9_000),
        summary(121, "first"),
        ev(
            130,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 3,
            },
        ),
        ev(
            131,
            SessionEvent::TurnAborted {
                reason: "interrupted".into(),
            },
        ),
        boundary(140, ck3, 320_000, 7_000),
        summary(141, "third"),
        ev(200, SessionEvent::UserInput { text: "t2".into() }),
        ev(
            205,
            SessionEvent::TurnStarted {
                turn: 2,
                call_in_turn: 0,
            },
        ),
    ];
    let view = build_view(&events, "model", 0);
    let second = view
        .rows
        .iter()
        .find_map(|row| match row {
            TrajectoryRow::Turn(t) if t.n == 2 => Some(t),
            _ => None,
        })
        .expect("the turn after the gap");
    let separate = second
        .boundary_before
        .iter()
        .filter(|b| matches!(b, TurnBoundary::Compacted(_)))
        .count();
    assert_eq!(
        separate, 2,
        "a step between the compactions keeps each its own line"
    );
}
