//! Paging across a turn wider than one page: the backwards walk reaches the
//! wide turn's opening rather than stopping on a fragment, and the head keeps
//! whole turns only.

use super::*;

/// Seed a disk log with five turns, the third carrying tool results that
/// together span more than one page budget, so paging back across it exercises
/// the single-turn span. Returns the store, reader, and the session id.
pub(super) fn disk_reader_wide_turn() -> (Arc<SessionStore>, SessionLogTrajectory, SessionId) {
    let root = temp_dir().join(format!("houyi_wide_turn_{}_{}", SessionId::new(), id()));
    create_dir_all(&root).expect("create temp root");
    let store = Arc::new(SessionStore::new(Box::new(
        LocalFileBackend::new(root.clone()).with_sync_policy(SyncPolicy::None),
    )));
    let sid = SessionId::new();
    let rt = Runtime::new().expect("test runtime");
    let mut ts = 0u64;
    for i in 0..5u64 {
        rt.block_on(store.append(SessionLogEntry {
            id: EventId::new(),
            session: sid,
            ts,
            prev_hash: None,
            event: SessionEvent::UserInput {
                text: format!("prompt {i}"),
            },
        }))
        .expect("append user input");
        ts += 1000;
        // The third turn carries tool results that together span more than one
        // page budget, the shape of a real wide turn written as a few large
        // lines rather than many small ones (each line stays under the
        // one-mebibyte single-line read limit).
        if i == 2 {
            for k in 0..11u32 {
                // About 900 KiB per line, so eleven of them span roughly ten
                // mebibytes, well past the eight-mebibyte page budget, while
                // each line stays just under the one-mebibyte read limit.
                let chunk = format!("{k:0>6}").repeat(150_000);
                rt.block_on(store.append(SessionLogEntry {
                    id: EventId::new(),
                    session: sid,
                    ts,
                    prev_hash: None,
                    event: SessionEvent::ToolResult {
                        call_id: format!("big-{k}"),
                        output: serde_json::json!({ "stdout": chunk }),
                        duration_ms: 0,
                        started_at_ms: None,
                        diff: None,
                    },
                }))
                .expect("append wide tool result");
            }
            ts += 1000;
        }
    }
    let (reader, _history) = reader_of(&store, sid);
    (store, reader, sid)
}

/// Turn titles in the view, in window order.
fn turn_titles(view: &TrajectoryView) -> Vec<String> {
    view.rows
        .iter()
        .filter_map(|row| match row {
            TrajectoryRow::Turn(turn) => Some(turn.title.clone()),
            TrajectoryRow::Bg(_) => None,
        })
        .collect()
}

/// A turn wider than one page must not lock the window: paging back across a
/// wide turn loads the whole turn, then the turns before it, and never stalls
/// on an empty page. The old walk stopped mid-turn with no opening, returned no
/// anchor, and the window read that as the history's start, freezing every turn
/// behind it.
#[test]
fn test_wide_turn_pages_across() {
    let (_store, reader, _sid) = disk_reader_wide_turn();
    // Two turns per page, so a five-turn history pages and the wide turn sits
    // in the middle of the walk.
    reader.set_page_turns(2);

    // First screen: the newest turns are shown, older turns remain hidden.
    let first = pump(&reader);
    let first_titles = turn_titles(&first);
    assert!(
        first_titles.contains(&"prompt 4".to_string()),
        "the newest turn is on screen: {first_titles:?}"
    );
    assert!(
        first.hidden_turns > 0,
        "older turns sit behind the first screen"
    );

    // Walk back until the window reaches the first turn, across the wide turn.
    // The window slides (two resident pages), so older turns arrive and the
    // newest leave; what proves the fix is that the walk crosses the wide turn
    // and reaches the first turn instead of locking on it.
    let mut reached_first = false;
    let mut saw_turn_neighbors = false;
    for _ in 0..12 {
        reader.load_older();
        let view = pump(&reader);
        let titles = turn_titles(&view);
        // The turns on both sides of the wide turn show it was walked whole:
        // the turn before it (prompt 1) and after it (prompt 2) each appear at
        // some point in the sliding window.
        if titles.contains(&"prompt 1".to_string()) && titles.contains(&"prompt 2".to_string()) {
            saw_turn_neighbors = true;
        }
        if titles.contains(&"prompt 0".to_string()) {
            reached_first = true;
            break;
        }
    }
    assert!(
        reached_first,
        "paging back reaches the first turn across the wide turn, never locking"
    );
    assert!(
        saw_turn_neighbors,
        "the walk passed through the wide turn with its neighbors intact"
    );
}

/// Walking toward newer turns from a non-tail window reads the next page toward
/// the tail and reaches it, across the wide turn, with every row still naming
/// its own turn: the forward walk is the inverse of load_older and does not
/// split the wide turn into a phantom turn of its own.
#[test]
fn test_newer_returns_to_tail() {
    let (_store, reader, _sid) = disk_reader_wide_turn();
    reader.set_page_turns(2);

    // Open at the tail: the newest turn is on screen.
    let first = pump(&reader);
    assert!(
        turn_titles(&first).contains(&"prompt 4".to_string()),
        "opens at the tail"
    );

    // Walk back to the head so newer turns are hidden.
    for _ in 0..10 {
        reader.load_older();
        let view = pump(&reader);
        if turn_titles(&view).contains(&"prompt 0".to_string()) {
            break;
        }
    }
    let at_head = pump(&reader);
    assert!(
        at_head.newer_hidden > 0,
        "walking back leaves newer turns to come: {}",
        at_head.newer_hidden
    );

    // Walk forward toward the tail. Each step reads the next page; the window
    // slides toward the tail, so it holds a contiguous run of turns with no
    // phantom turn where the wide turn was split. Once the window follows the
    // tail (nothing newer) and its last row is the newest turn, the walk is
    // done.
    let mut reached_tail = false;
    for _ in 0..12 {
        reader.load_newer();
        let view = pump(&reader);
        let titles = turn_titles(&view);
        // Every row names a real turn, and the runs are consecutive: a split
        // wide turn would show its tail content as a bare fragment row.
        let numbers: Vec<usize> = titles
            .iter()
            .map(|title| {
                title
                    .strip_prefix("prompt ")
                    .and_then(|n| n.parse::<usize>().ok())
                    .unwrap_or_else(|| panic!("no phantom turn splits the wide turn: {titles:?}"))
            })
            .collect();
        for pair in numbers.windows(2) {
            assert_eq!(
                pair[1],
                pair[0] + 1,
                "the window holds a contiguous run of turns: {titles:?}"
            );
        }
        if view.newer_hidden == 0 && numbers.last().copied() == Some(4) {
            reached_tail = true;
            break;
        }
    }
    assert!(
        reached_tail,
        "walking toward newer turns reaches the tail, whole"
    );
}
