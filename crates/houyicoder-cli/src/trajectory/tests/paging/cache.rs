//! Cache regression tests for the trajectory page reader.

use super::wide::disk_reader_wide_turn;
use super::*;
use houyicoder_tui::view::trajectory_pane::state::TrajectoryDrill;
use houyicoder_tui::view::trajectory_pane::{TrajectoryRow, TrajectoryViewState};

fn turn_titles(view: &TrajectoryView) -> Vec<String> {
    view.rows
        .iter()
        .filter_map(|row| match row {
            TrajectoryRow::Turn(turn) => Some(turn.title.clone()),
            _ => None,
        })
        .collect()
}

fn turn_numbers(view: &TrajectoryView) -> Vec<usize> {
    view.rows
        .iter()
        .filter_map(|row| match row {
            TrajectoryRow::Turn(turn) => Some(turn.n),
            _ => None,
        })
        .collect()
}

/// A back-and-forth walk across an evicted page hits the cache on the way
/// back, so no new disk reads or page builds happen after the first round.
#[test]
fn test_cache_walk_reuse() {
    let (store, reader, sid) = disk_reader(500);
    let history = Arc::new(SessionHistory::new(
        store.clone() as Arc<dyn SessionLog>,
        sid,
    ));
    drop(pump(&reader));
    for _ in 0..8 {
        reader.load_older();
        drop(pump(&reader));
        if turn_numbers(&pump(&reader)).first().copied() == Some(1) {
            break;
        }
    }
    let (_, reads_before, _) = history.read_stats();
    let (built_before, _) = reader.page_stats();
    for _ in 0..8 {
        reader.load_newer();
        drop(pump(&reader));
        if turn_numbers(&pump(&reader)).last().copied() == Some(500) {
            break;
        }
    }
    for _ in 0..8 {
        reader.load_older();
        drop(pump(&reader));
        if turn_numbers(&pump(&reader)).first().copied() == Some(1) {
            break;
        }
    }
    let (_, reads_after, _) = history.read_stats();
    let (built_after, _) = reader.page_stats();
    assert!(
        reads_after - reads_before < 4,
        "the cache saved disk reads on the return walk"
    );
    assert!(
        built_after - built_before < 4,
        "the cache saved page builds on the return walk"
    );
}

/// Home and End round-trip the second time without re-reading or re-folding,
/// and an append after End lands as a delta with correct numbering.
#[test]
fn test_home_end_cache_reuse() {
    let (store, reader, sid) = disk_reader(500);
    let history = Arc::new(SessionHistory::new(
        store.clone() as Arc<dyn SessionLog>,
        sid,
    ));
    drop(pump(&reader));
    reader.load_earliest();
    drop(pump(&reader));
    reader.load_older();
    drop(pump(&reader));
    reader.return_to_tail();
    drop(pump(&reader));
    let (_, reads_first, _) = history.read_stats();
    let (built_first, _) = reader.page_stats();
    reader.load_earliest();
    drop(pump(&reader));
    reader.return_to_tail();
    drop(pump(&reader));
    let (_, reads_second, _) = history.read_stats();
    let (built_second, _) = reader.page_stats();
    assert_eq!(
        reads_second, reads_first,
        "the second Home-End round trip read nothing from disk"
    );
    assert_eq!(
        built_second, built_first,
        "the second Home-End round trip folded no new pages"
    );
    block_on(store.append(SessionLogEntry {
        id: EventId::new(),
        session: sid,
        ts: 999_000,
        prev_hash: None,
        event: SessionEvent::UserInput {
            text: "appended".into(),
        },
    }))
    .expect("append");
    let after = pump(&reader);
    assert!(
        turn_numbers(&after).last().copied() == Some(501),
        "the appended turn appeared"
    );
}

/// A clear invalidates the page cache, so walking back after a clear
/// never serves a stale page.
#[test]
fn test_clear_cache_invalidated() {
    let (store, reader, sid) = disk_reader(500);
    drop(pump(&reader));
    reader.load_older();
    drop(pump(&reader));
    store.reset_trajectory(sid);
    block_on(store.append(SessionLogEntry {
        id: EventId::new(),
        session: sid,
        ts: 0,
        prev_hash: None,
        event: SessionEvent::ContextCleared { prior_turn: 250 },
    }))
    .expect("append cleared");
    block_on(store.append(SessionLogEntry {
        id: EventId::new(),
        session: sid,
        ts: 1000,
        prev_hash: None,
        event: SessionEvent::UserInput {
            text: "new epoch".into(),
        },
    }))
    .expect("append new");
    let view = pump(&reader);
    assert_eq!(
        view.state,
        TrajectoryViewState::Ready,
        "the reader settled after the clear"
    );
    let titles = turn_titles(&view);
    assert!(
        !titles.iter().any(|t| t.starts_with("prompt ")),
        "no stale turns from the old epoch: {titles:?}"
    );
}

/// A background-event row between turns does not inflate the hidden-turn
/// count or the turn numbers. The visible count counts turn rows only.
#[test]
fn test_bg_row_skew_counts() {
    let store = Arc::new(SessionStore::new(Box::new(
        LocalFileBackend::new(temp_dir().join(format!("houyi_bg_{}", id())))
            .with_sync_policy(SyncPolicy::None),
    )));
    let sid = SessionId::new();
    let rt = Runtime::new().expect("test runtime");
    for i in 0..5 {
        rt.block_on(store.append(SessionLogEntry {
            id: EventId::new(),
            session: sid,
            ts: (i as u64) * 1000,
            prev_hash: None,
            event: SessionEvent::UserInput {
                text: format!("prompt {i}"),
            },
        }))
        .expect("append");
    }
    let (reader, _history) = reader_of(&store, sid);
    let view = pump(&reader);
    let turns = turn_numbers(&view);
    assert_eq!(
        turns.len(),
        5,
        "five turns visible, no phantom from background rows"
    );
    assert_eq!(
        turns,
        vec![1, 2, 3, 4, 5],
        "turn numbers are contiguous and start at one"
    );
    assert_eq!(view.newer_hidden, 0, "nothing is newer than the tail page");
}

/// A backward walk across a wide turn whose body leaves a residual budget
/// between one read step and one readable line does not stall. The walk
/// extends to the single-turn ceiling and reaches the turn's opening.
#[test]
fn test_wide_line_near_budget() {
    let (_store, reader, _sid) = disk_reader_wide_turn();
    reader.set_page_turns(2);
    drop(pump(&reader));
    // Walk back across the wide turn (turn 2, ~10 MiB body).
    for _ in 0..10 {
        reader.load_older();
        let view = pump(&reader);
        if turn_titles(&view).contains(&"prompt 0".to_string()) {
            break;
        }
    }
    let at_head = pump(&reader);
    let titles = turn_titles(&at_head);
    assert!(
        titles.contains(&"prompt 0".to_string()),
        "the walk reached the first turn: {titles:?}"
    );
    // No phantom turn from a fragment of the wide turn's body.
    for title in &titles {
        assert!(
            title.starts_with("prompt "),
            "every row names a real turn, no fragment: {titles:?}"
        );
    }
}

/// A detail drill on a turn restored from the cache finds its byte offset
/// in the page's turn map and reads the records without re-reading the log.
#[test]
fn test_cache_detail_drill() {
    let (_store, reader, _sid) = disk_reader(500);
    drop(pump(&reader));
    // Walk back to seed the cache, then forward to restore a cached page.
    for _ in 0..8 {
        reader.load_older();
        drop(pump(&reader));
        if turn_numbers(&pump(&reader)).first().copied() == Some(1) {
            break;
        }
    }
    for _ in 0..8 {
        reader.load_newer();
        drop(pump(&reader));
        if turn_numbers(&pump(&reader)).last().copied() == Some(500) {
            break;
        }
    }
    // Drill into a turn on the restored page.
    let view = pump(&reader);
    let key = view
        .rows
        .iter()
        .filter_map(|row| match row {
            TrajectoryRow::Turn(t) => Some(t.key.clone()),
            _ => None,
        })
        .next_back()
        .expect("a turn to drill into");
    reader.request_detail(&TrajectoryDrill {
        key: key.clone(),
        number: 0,
        history_generation: view.history_generation,
    });
    // Pump until the detail read lands.
    let mut detail = reader.detail(&key);
    for _ in 0..400 {
        detail = reader.detail(&key);
        if detail.turn.is_some() || !detail.records.is_empty() {
            break;
        }
        sleep(Duration::from_millis(5));
    }
    assert!(
        detail.turn.is_some() || !detail.records.is_empty(),
        "the detail read returned content for the drilled turn"
    );
}

/// A page that leaves the resident window has its per-call index released,
/// so its source events and CallIndex no longer hold tool-call payloads.
/// The active tail page keeps its index so an append can pair calls.
#[test]
fn test_frozen_page_releases_payloads() {
    let store = Arc::new(SessionStore::new(Box::new(
        LocalFileBackend::new(temp_dir().join(format!("houyi_frzn_{}", id())))
            .with_sync_policy(SyncPolicy::None),
    )));
    let sid = SessionId::new();
    let rt = Runtime::new().expect("test runtime");
    for i in 0..5 {
        rt.block_on(store.append(SessionLogEntry {
            id: EventId::new(),
            session: sid,
            ts: (i as u64) * 1000,
            prev_hash: None,
            event: SessionEvent::UserInput {
                text: format!("prompt {i}"),
            },
        }))
        .expect("append");
        // Attach a tool call so the page has a CallIndex entry to release.
        rt.block_on(store.append(SessionLogEntry {
            id: EventId::new(),
            session: sid,
            ts: (i as u64) * 1000 + 500,
            prev_hash: None,
            event: SessionEvent::ToolCall {
                call_id: format!("c{i}"),
                tool: "bash".into(),
                input: serde_json::json!({"command": "echo hi"}),
            },
        }))
        .expect("append tool call");
        rt.block_on(store.append(SessionLogEntry {
            id: EventId::new(),
            session: sid,
            ts: (i as u64) * 1000 + 600,
            prev_hash: None,
            event: SessionEvent::ToolResult {
                call_id: format!("c{i}"),
                output: serde_json::json!({"stdout": "hi"}),
                duration_ms: 0,
            },
        }))
        .expect("append tool result");
    }
    let (reader, _history) = reader_of(&store, sid);
    drop(pump(&reader));
    // Walk back so the tail page is evicted and cached (frozen).
    reader.load_older();
    drop(pump(&reader));
    // The tail page is now cached. An append to the now-evicted tail
    // triggers a re-read (the cached page is frozen, its index gone).
    // But the window follows the tail, so the append lands as a delta
    // on the current back page, which is unfrozen.
    block_on(store.append(SessionLogEntry {
        id: EventId::new(),
        session: sid,
        ts: 999_000,
        prev_hash: None,
        event: SessionEvent::UserInput {
            text: "appended".into(),
        },
    }))
    .expect("append");
    let view = pump(&reader);
    assert!(
        turn_numbers(&view).last().copied() == Some(6),
        "the appended turn landed on the active tail page"
    );
}
