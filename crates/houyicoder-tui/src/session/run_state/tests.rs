use super::ToolRuntime;
use crate::state::BashProgress;

/// A tick the runtime tracks moves the revision. The slot cache keys on it,
/// so a revision that stayed put would leave the previous chip text on
/// screen.
#[test]
fn test_tick_moves_revision() {
    let mut tools = ToolRuntime::default();
    tools.begin("c1".into());
    let before = tools.revision();

    tools.note_tick(
        "c1".into(),
        BashProgress {
            elapsed_secs: 3,
            ..Default::default()
        },
    );
    assert_eq!(tools.revision(), before + 1);
    assert_eq!(tools.tick("c1").map(|p| p.elapsed_secs), Some(3));

    tools.note_tick(
        "c1".into(),
        BashProgress {
            elapsed_secs: 4,
            tail: vec!["built 2 targets".into()],
            ..Default::default()
        },
    );
    assert_eq!(tools.revision(), before + 2);
    assert_eq!(
        tools.tick("c1").map(|p| p.tail.clone()),
        Some(vec!["built 2 targets".to_string()]),
        "the later tick replaces the earlier one"
    );
}

/// A tick for a call the runtime no longer tracks is dropped rather than
/// stored, so an out-of-order frame cannot resurrect a finished chip or
/// force a rebuild of rows it would not change.
#[test]
fn test_untracked_tick_dropped() {
    let mut tools = ToolRuntime::default();
    let before = tools.revision();

    tools.note_tick(
        "gone".into(),
        BashProgress {
            elapsed_secs: 9,
            ..Default::default()
        },
    );

    assert!(tools.tick("gone").is_none());
    assert_eq!(tools.revision(), before, "a dropped tick is not a change");
}

/// Finishing a call drops its ticker and moves the revision; finishing one
/// that was never running is not a change, so a duplicate result frame
/// cannot force a rebuild.
#[test]
fn test_finish_moves_revision() {
    let mut tools = ToolRuntime::default();
    tools.begin("c1".into());
    tools.note_tick(
        "c1".into(),
        BashProgress {
            elapsed_secs: 3,
            ..Default::default()
        },
    );
    let ticked = tools.revision();

    assert!(tools.finish("c1"), "the call was running");
    assert_eq!(tools.revision(), ticked + 1);
    assert!(tools.tick("c1").is_none());
    assert!(!tools.any_running());

    assert!(!tools.finish("c1"), "already finished");
    assert_eq!(
        tools.revision(),
        ticked + 1,
        "a duplicate result is not a change"
    );
}

/// A tick before the report threshold draws no progress row, so two of them in
/// a row change nothing on screen and must not move the revision. The first
/// tick that reaches the threshold does change the row, so it moves.
#[test]
fn test_early_tick_skips_revision() {
    let mut tools = ToolRuntime::default();
    tools.begin("c1".into());
    let before = tools.revision();

    tools.note_tick(
        "c1".into(),
        BashProgress {
            elapsed_secs: 0,
            ..Default::default()
        },
    );
    tools.note_tick(
        "c1".into(),
        BashProgress {
            elapsed_secs: 1,
            ..Default::default()
        },
    );
    assert_eq!(
        tools.revision(),
        before,
        "ticks under the report threshold draw no row, so no rebuild"
    );

    tools.note_tick(
        "c1".into(),
        BashProgress {
            elapsed_secs: 2,
            ..Default::default()
        },
    );
    assert_eq!(
        tools.revision(),
        before + 1,
        "the first reporting tick moves the row, so it rebuilds"
    );
}

/// The preview shows the non-blank tail lines; a tick that only appends a blank
/// line to the tail draws the same preview, so the row is identical and the
/// revision stays put even though the stored tail grew. This exercises the
/// signature comparison, not whole-struct equality.
#[test]
fn test_unchanged_tail_skips_revision() {
    let mut tools = ToolRuntime::default();
    tools.begin("c1".into());
    tools.note_tick(
        "c1".into(),
        BashProgress {
            elapsed_secs: 5,
            tail: vec!["one".into(), "two".into()],
            ..Default::default()
        },
    );
    let after_first = tools.revision();

    tools.note_tick(
        "c1".into(),
        BashProgress {
            elapsed_secs: 5,
            tail: vec!["one".into(), "two".into(), "   ".into()],
            ..Default::default()
        },
    );
    assert_eq!(
        tools.revision(),
        after_first,
        "a blank tail line is not in the preview, so the row is unchanged"
    );
}

/// A call that ends before the report threshold never showed a progress row, so
/// its removal changes nothing on screen and must not move the revision.
#[test]
fn test_early_finish_skips_revision() {
    let mut tools = ToolRuntime::default();
    tools.begin("c1".into());
    tools.note_tick(
        "c1".into(),
        BashProgress {
            elapsed_secs: 1,
            ..Default::default()
        },
    );
    let before = tools.revision();

    assert!(tools.finish("c1"), "the call was running");
    assert_eq!(
        tools.revision(),
        before,
        "a call that ended before the report threshold had no visible row"
    );
}
