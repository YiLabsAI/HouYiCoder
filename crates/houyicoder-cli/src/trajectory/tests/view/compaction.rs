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
                duration_ms: None,
                origin: None,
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
                reasoning_ms: None,
                completed_at_ms: None,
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
                reasoning_ms: None,
                completed_at_ms: None,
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

/// The record a summary folds into carries the checkpoint and the token
/// bracket of the compaction that preceded it, so the drill can state both.
/// Each record is numbered among the turn's folds.
#[test]
fn test_compaction_states_checkpoint() {
    let ck1 = CheckpointId::new();
    let ck2 = CheckpointId::new();
    let checkpoint_1 = ck1.to_string();
    let events = vec![
        ev(
            100,
            SessionEvent::UserInput {
                text: "survey".into(),
            },
        ),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        ev(
            120,
            SessionEvent::CompactionBoundary {
                checkpoint: ck1,
                pre_tokens: 408_300,
                post_tokens: 3_100,
                duration_ms: None,
                origin: None,
            },
        ),
        ev(
            121,
            SessionEvent::Summary {
                text: "first pass".into(),
            },
        ),
        ev(
            130,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 1,
            },
        ),
        ev(
            150,
            SessionEvent::CompactionBoundary {
                checkpoint: ck2,
                pre_tokens: 415_200,
                post_tokens: 3_300,
                duration_ms: None,
                origin: None,
            },
        ),
        ev(
            151,
            SessionEvent::Summary {
                text: "second pass".into(),
            },
        ),
    ];
    let (_, records) = fold_rows(&events, 1, FoldMode::Records);
    let compactions: Vec<&TrajectoryRecord> = records
        .iter()
        .flat_map(|(_, records)| records)
        .filter(|r| r.kind == TrajectoryRecordKind::Compaction)
        .collect();
    assert_eq!(compactions.len(), 2, "one record per fold");
    let first = compactions[0];
    assert_eq!(first.ordinal, 1, "the first fold is compact 1");
    assert!(
        first
            .summary
            .starts_with("408.3k → 3.1k (-99.2%) · first pass"),
        "the row states the bracket and the summary: {}",
        first.summary
    );
    let output = first.output.as_deref().unwrap_or_default();
    assert!(
        output.starts_with(&format!("checkpoint {checkpoint_1} · 408.3k → 3.1k")),
        "the drill states the checkpoint and the bracket: {output}"
    );
    assert!(
        output.ends_with("\n\nfirst pass"),
        "the full summary follows the checkpoint: {output}"
    );
    assert_eq!(compactions[1].ordinal, 2, "the second fold is compact 2");
}

/// A summary from a log that never recorded its boundary stands alone: no
/// bracket, no number, and the detail body is the text itself.
#[test]
fn test_summary_without_boundary() {
    let events = vec![
        ev(
            100,
            SessionEvent::UserInput {
                text: "survey".into(),
            },
        ),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        ev(
            121,
            SessionEvent::Summary {
                text: "orphan text".into(),
            },
        ),
    ];
    let (_, records) = fold_rows(&events, 1, FoldMode::Records);
    let record = records
        .iter()
        .flat_map(|(_, records)| records)
        .find(|r| r.kind == TrajectoryRecordKind::Compaction)
        .expect("the summary folds into a compaction record");
    assert_eq!(record.ordinal, 0, "no fold count to number it against");
    assert_eq!(record.summary, "orphan text");
    assert_eq!(record.output.as_deref(), Some("orphan text"));
}

/// A between-turn compaction's summary is not numbered among the turn's folds
/// (the row's compact count states the folds that ran inside the turn), while
/// its drill body still carries the full checkpoint id and token bracket.
#[test]
fn test_manual_compaction_unnumbered() {
    let checkpoint = CheckpointId::new();
    let checkpoint_id = checkpoint.to_string();
    let boundary = ev(
        120,
        SessionEvent::CompactionBoundary {
            checkpoint,
            pre_tokens: 300_000,
            post_tokens: 9_000,
            duration_ms: None,
            origin: None,
        },
    );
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
                reasoning_ms: None,
                completed_at_ms: None,
            },
        ),
        boundary,
        ev(
            121,
            SessionEvent::Summary {
                text: "manual pass".into(),
            },
        ),
        ev(200, SessionEvent::UserInput { text: "t2".into() }),
    ];
    let (_, records) = fold_rows(&events, 1, FoldMode::Records);
    let record = records
        .iter()
        .flat_map(|(_, records)| records)
        .find(|r| r.kind == TrajectoryRecordKind::Compaction)
        .expect("the summary folds into a compaction record");
    assert_eq!(record.ordinal, 0, "a manual compaction is not numbered");
    assert_eq!(record.summary, "300k → 9k (-97.0%) · manual pass");
    let output = record.output.as_deref().unwrap_or_default();
    assert_eq!(
        output,
        format!("checkpoint {checkpoint_id} · 300k → 9k (-97.0%)\n\nmanual pass")
    );
}

/// An in-step boundary with no recorded counts states the bracket as unknown
/// rather than as zero, and still names its checkpoint.
#[test]
fn test_compaction_unknown_bracket() {
    let checkpoint = CheckpointId::new();
    let checkpoint_id = checkpoint.to_string();
    let events = vec![
        ev(
            100,
            SessionEvent::UserInput {
                text: "survey".into(),
            },
        ),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        ev(
            120,
            SessionEvent::CompactionBoundary {
                checkpoint,
                pre_tokens: 0,
                post_tokens: 0,
                duration_ms: None,
                origin: None,
            },
        ),
        ev(
            121,
            SessionEvent::Summary {
                text: "folded".into(),
            },
        ),
    ];
    let (_, records) = fold_rows(&events, 1, FoldMode::Records);
    let record = records
        .iter()
        .flat_map(|(_, records)| records)
        .find(|r| r.kind == TrajectoryRecordKind::Compaction)
        .expect("the summary folds into a compaction record");
    assert!(
        record.summary.starts_with("? · folded"),
        "the row states the bracket as unknown: {}",
        record.summary
    );
    let output = record.output.as_deref().unwrap_or_default();
    assert!(
        output.starts_with(&format!("checkpoint {checkpoint_id} · ?")),
        "the drill states the checkpoint and the unknown bracket: {output}"
    );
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
                duration_ms: None,
                origin: None,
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
                reasoning_ms: None,
                completed_at_ms: None,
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

/// An idle compaction between turns carries its origin into the boundary
/// facts the separator reads.
#[test]
fn test_idle_origin_boundary() {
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
                reasoning_ms: None,
                completed_at_ms: None,
            },
        ),
        ev(
            120,
            SessionEvent::CompactionBoundary {
                checkpoint: CheckpointId::new(),
                pre_tokens: 300_000,
                post_tokens: 9_000,
                duration_ms: None,
                origin: Some(CompactionOrigin::Idle),
            },
        ),
        ev(
            121,
            SessionEvent::Summary {
                text: "idle pass".into(),
            },
        ),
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
        .expect("the turn after the idle pass");
    let compacted: Vec<&CompactedBoundary> = second
        .boundary_before
        .iter()
        .filter_map(|b| match b {
            TurnBoundary::Compacted(c) => Some(c.as_ref()),
            _ => None,
        })
        .collect();
    assert_eq!(compacted.len(), 1, "one idle boundary reaches the turn");
    assert!(compacted[0].idle, "the idle origin is kept on the boundary");
}

/// Adjacent between-turn compactions merge only when every pass was idle; a
/// manual pass in the same gap keeps the separator as a context compaction.
#[test]
fn test_idle_gap_needs_all() {
    let merge = |first: CompactionOrigin, second: CompactionOrigin| -> bool {
        let boundary = |ts, origin| {
            ev(
                ts,
                SessionEvent::CompactionBoundary {
                    checkpoint: CheckpointId::new(),
                    pre_tokens: 0,
                    post_tokens: 0,
                    duration_ms: None,
                    origin: Some(origin),
                },
            )
        };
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
                    reasoning_ms: None,
                    completed_at_ms: None,
                },
            ),
            boundary(120, first),
            ev(
                121,
                SessionEvent::Summary {
                    text: "first".into(),
                },
            ),
            boundary(122, second),
            ev(
                123,
                SessionEvent::Summary {
                    text: "second".into(),
                },
            ),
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
        assert_eq!(merged.len(), 1, "the adjacent passes merge");
        assert_eq!(merged[0].count, 2, "the merged boundary counts both");
        merged[0].idle
    };
    assert!(
        merge(CompactionOrigin::Idle, CompactionOrigin::Idle),
        "two idle passes keep the idle label"
    );
    assert!(
        !merge(CompactionOrigin::Idle, CompactionOrigin::Manual),
        "a manual pass in the gap clears the idle label"
    );
}

/// Two manual compacts split across two appends merge into one separator, the
/// same as a whole-page replay. An append must fold a gap the way the page
/// fold would, or the live pane and a reopened pane disagree.
#[test]
fn test_append_merges_manual_compactions() {
    let ck1 = CheckpointId::new();
    let ck2 = CheckpointId::new();
    let first = vec![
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
                reasoning_ms: None,
                completed_at_ms: None,
            },
        ),
        ev(
            120,
            SessionEvent::CompactionBoundary {
                checkpoint: ck1,
                pre_tokens: 300_000,
                post_tokens: 9_000,
                duration_ms: None,
                origin: None,
            },
        ),
        ev(
            121,
            SessionEvent::Summary {
                text: "first".into(),
            },
        ),
    ];
    let second = vec![
        ev(
            122,
            SessionEvent::CompactionBoundary {
                checkpoint: ck2,
                pre_tokens: 310_000,
                post_tokens: 8_000,
                duration_ms: None,
                origin: None,
            },
        ),
        ev(
            123,
            SessionEvent::Summary {
                text: "second".into(),
            },
        ),
        ev(200, SessionEvent::UserInput { text: "t2".into() }),
        ev(
            205,
            SessionEvent::TurnStarted {
                turn: 2,
                call_in_turn: 0,
            },
        ),
    ];
    let mut appended = PageAccumulator::from_events(&first, 1, FoldMode::Summary);
    appended.apply(&second);
    let appended_rows = appended.finish();
    let mut all = first;
    all.extend(second);
    let replay_rows = build_rows(&all, 1);
    let separators = |rows: &[TrajectoryRow]| -> Vec<(u32, u64, u64)> {
        rows.iter()
            .find_map(|row| match row {
                TrajectoryRow::Turn(t) if t.n == 2 => Some(
                    t.boundary_before
                        .iter()
                        .filter_map(|b| match b {
                            TurnBoundary::Compacted(c) => {
                                Some((c.count, c.pre_tokens, c.post_tokens))
                            }
                            _ => None,
                        })
                        .collect(),
                ),
                _ => None,
            })
            .unwrap_or_default()
    };
    assert_eq!(
        separators(&appended_rows).len(),
        1,
        "two adjacent manual compacts stay one separator across an append"
    );
    assert_eq!(
        separators(&appended_rows),
        separators(&replay_rows),
        "an append folds the gap like a whole-page replay"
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
                duration_ms: None,
                origin: None,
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
                reasoning_ms: None,
                completed_at_ms: None,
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

/// A compaction whose boundary measured its own pass draws that span, even
/// when the log has other events between the last one and the summary.
#[test]
fn test_compaction_row_uses_duration() {
    let checkpoint = CheckpointId::new();
    let events = vec![
        ev(1_000, SessionEvent::UserInput { text: "go".into() }),
        ev(
            2_000,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        ev(
            90_000,
            SessionEvent::CompactionBoundary {
                checkpoint,
                pre_tokens: 300_000,
                post_tokens: 9_000,
                duration_ms: Some(2_500),
                origin: None,
            },
        ),
        ev(
            90_000,
            SessionEvent::Summary {
                text: "folded".into(),
            },
        ),
    ];
    let record = records_of(&events, 1)
        .into_iter()
        .find(|r| r.kind == TrajectoryRecordKind::Compaction)
        .expect("a compaction record");
    assert_eq!(record.duration_ms, 2_500);
    assert_eq!(
        record.start_ms,
        90_000 - 2_500 - 1_000,
        "the bar starts at the boundary minus its measured pass, relative to the turn"
    );
}

/// A compaction summary row shows its first sentence and only claims a
/// reclaimed share when the pass actually shrank the context.
#[test]
fn test_compaction_row_summary() {
    let checkpoint = CheckpointId::new();
    let events = vec![
        ev(1_000, SessionEvent::UserInput { text: "go".into() }),
        ev(
            2_000,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        ev(
            3_000,
            SessionEvent::CompactionBoundary {
                checkpoint,
                pre_tokens: 9_000,
                post_tokens: 9_000,
                duration_ms: None,
                origin: None,
            },
        ),
        ev(
            3_000,
            SessionEvent::Summary {
                text: "First sentence. Second sentence follows.".into(),
            },
        ),
    ];
    let record = records_of(&events, 1)
        .into_iter()
        .find(|r| r.kind == TrajectoryRecordKind::Compaction)
        .expect("a compaction record");
    assert_eq!(record.summary, "9k → 9k · First sentence.");
}

/// A compaction pass takes the time between the last logged event and its
/// boundary, and its row carries that span, so a slow compaction shows on the
/// timeline and among the slow rows instead of reading as an instant.
#[test]
fn test_compaction_row_spans_pass() {
    let events = vec![
        ev(1_000, SessionEvent::UserInput { text: "go".into() }),
        ev(
            2_000,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        ev(
            71_000,
            SessionEvent::CompactionBoundary {
                checkpoint: CheckpointId::new(),
                pre_tokens: 402_285,
                post_tokens: 8_902,
                duration_ms: None,
                origin: None,
            },
        ),
        ev(
            71_000,
            SessionEvent::Summary {
                text: "folded".into(),
            },
        ),
    ];
    let records = records_of(&events, 1);
    let compaction = records
        .iter()
        .find(|r| r.kind == TrajectoryRecordKind::Compaction)
        .expect("a compaction row");
    assert_eq!(compaction.duration_ms, 69_000, "the pass took 69s");
    assert_eq!(
        compaction.start_ms, 1_000,
        "it started when the step opened"
    );
}
