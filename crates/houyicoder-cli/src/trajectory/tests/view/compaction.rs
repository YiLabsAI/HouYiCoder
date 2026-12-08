//! A compaction seen while a model step runs is a fold inside that step; one
//! seen with no step running is between turns. The distinction turns on whether
//! a step is active, not on the turn being open: a completed turn stays open
//! until the next prompt, a delegation wake reopens the same turn's step, and a
//! run that ends without a measured span or aborts also ends the step.

use super::*;

/// A compaction inside a running step is attributed to the turn before the one
/// it sits above, even across a RunCompleted that a delegation wake reopens, and
/// whether the run ended with a measured span, with none, or by aborting; a
/// manual compaction after the step ended names no turn. The fixture mirrors the
/// writer: a CompactionBoundary is always immediately followed by its Summary.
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
    let next = view
        .rows
        .iter()
        .find_map(|row| match row {
            TrajectoryRow::Turn(t) if t.n == 2 => Some(t),
            _ => None,
        })
        .expect("the turn after the compactions");
    let during: Vec<bool> = next
        .boundary_before
        .iter()
        .filter_map(|b| match b {
            TurnBoundary::Compacted(c) => Some(c.during_previous),
            _ => None,
        })
        .collect();
    assert_eq!(
        during,
        vec![true, true, false, false],
        "the in-step compactions name the turn; those after an unmeasured run or an abort name none"
    );
}
