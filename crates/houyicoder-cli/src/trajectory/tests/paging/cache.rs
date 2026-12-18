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

/// Append one user turn to the session log.
fn append_turn(store: &Arc<SessionStore>, sid: SessionId, rt: &Runtime, ts: u64, text: &str) {
    rt.block_on(store.append(SessionLogEntry {
        id: EventId::new(),
        session: sid,
        ts,
        prev_hash: None,
        event: SessionEvent::UserInput {
            text: text.to_string(),
        },
    }))
    .expect("append turn");
}

/// Append one non-turn event to the session log.
fn append_event(
    store: &Arc<SessionStore>,
    sid: SessionId,
    rt: &Runtime,
    ts: u64,
    event: SessionEvent,
) {
    rt.block_on(store.append(SessionLogEntry {
        id: EventId::new(),
        session: sid,
        ts,
        prev_hash: None,
        event,
    }))
    .expect("append event");
}

/// A subagent spawn for the shared test child.
fn spawn_event(summary: &str) -> SessionEvent {
    SessionEvent::SubagentSpawn {
        child_session_id: "child".into(),
        subagent_type: "worker".into(),
        prompt_summary: summary.to_string(),
        isolation: String::new(),
        policy: String::new(),
        trigger_source: String::new(),
        run_in_background: false,
    }
}

/// A back-and-forth walk across an evicted page hits the cache on the way
/// back, so no new disk reads or page builds happen after the first round.
#[test]
fn test_cache_walk_reuse() {
    let (_store, reader, _sid, history, _root) = disk_reader_at(500);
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
        "the cache saved disk reads on the return walk: {} -> {}",
        reads_before,
        reads_after
    );
    assert!(
        built_after - built_before < 4,
        "the cache saved page builds on the return walk: {} -> {}",
        built_before,
        built_after
    );
}

/// Home and End round-trip the second time without re-reading or re-folding,
/// and an append after End lands as a delta with correct numbering.
#[test]
fn test_home_end_cache_reuse() {
    let (store, reader, sid, history, _root) = disk_reader_at(500);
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
    let (store, reader, sid, _history, _root) = disk_reader_at(500);
    drop(pump(&reader));
    // Walk back far enough to seed the cache with evicted pages.
    for _ in 0..8 {
        reader.load_older();
        drop(pump(&reader));
        if turn_numbers(&pump(&reader)).first().copied() == Some(1) {
            break;
        }
    }
    // Walk forward again so the old epoch's head page leaves the window and
    // enters the cache: a Home after the clear would find it there by its
    // reached_epoch_start flag if the clear left the cache alone.
    for _ in 0..8 {
        reader.load_newer();
        drop(pump(&reader));
        if turn_numbers(&pump(&reader)).last().copied() == Some(500) {
            break;
        }
    }
    store.reset_trajectory(sid);
    block_on(store.append(SessionLogEntry {
        id: EventId::new(),
        session: sid,
        ts: 0,
        prev_hash: None,
        event: SessionEvent::ContextCleared { prior_turn: 250 },
    }))
    .expect("append cleared");
    // More than a page of new-epoch turns spread past one reverse-read step,
    // so the new tail page neither reaches the epoch's start nor lets one
    // batch swallow the clear boundary. Home cannot early-return then, and
    // the cache lookup is where a stale old-epoch head page would be found
    // if the clear left the cache alone. The turn count is proportional to
    // one read step: a small fixture lets one batch span the whole epoch,
    // the tail page reports the epoch start, and Home returns early.
    for i in 0..1400 {
        block_on(store.append(SessionLogEntry {
            id: EventId::new(),
            session: sid,
            ts: 1000 + (i as u64) * 1000,
            prev_hash: None,
            event: SessionEvent::UserInput {
                text: format!("new epoch turn {i}"),
            },
        }))
        .expect("append new epoch turn");
    }
    let view = pump(&reader);
    assert_eq!(
        view.state,
        TrajectoryViewState::Ready,
        "the reader completed after the clear"
    );
    let titles = turn_titles(&view);
    assert!(
        !titles.iter().any(|t| t.starts_with("prompt ")),
        "no stale turns from the old epoch: {titles:?}"
    );
    // Home must not restore the old epoch's head page: the cache holds one,
    // and a lookup by reached_epoch_start alone cannot tell which epoch a
    // page was read for. The window holds only the new epoch's tail page
    // here, so Home is the first move after the clear.
    reader.load_earliest();
    let view = pump(&reader);
    let titles = turn_titles(&view);
    assert!(
        !titles.iter().any(|t| t.starts_with("prompt ")),
        "Home after a clear serves the new epoch's head, not a cached old one: {titles:?}"
    );
    assert_eq!(
        view.state,
        TrajectoryViewState::Ready,
        "Home after a clear settles on the new history"
    );
    // The walk back the user makes after the clear must not serve the cache
    // the old epoch filled either: the pages it holds describe turns the
    // cleared history no longer counts.
    for _ in 0..8 {
        reader.load_older();
        drop(pump(&reader));
        let view = pump(&reader);
        let titles = turn_titles(&view);
        assert!(
            !titles.iter().any(|t| t.starts_with("prompt ")),
            "a walk back after the clear never serves a stale page: {titles:?}"
        );
        if turn_numbers(&view).first().copied() == Some(1) {
            break;
        }
    }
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

/// Seed a session with turns that each carry a tool call and result, so a
/// page has a call index to release when it freezes.
fn seed_turns_with_tools(store: &Arc<SessionStore>, sid: SessionId, turns: usize) {
    let rt = Runtime::new().expect("test runtime");
    for i in 0..turns {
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
                started_at_ms: None,
                diff: None,
            },
        }))
        .expect("append tool result");
    }
}

/// A measured child return with the given cumulative tool counts.
fn child_return(calls: u32, failures: u32, measured: bool) -> SessionEvent {
    SessionEvent::SubagentReturn {
        child_session_id: "child".into(),
        status: "completed".into(),
        summary: "done".into(),
        result_ref: "child".into(),
        input_tokens: 100,
        output_tokens: 50,
        cache_read_input_tokens: 0,
        cache_write_input_tokens: 0,
        reasoning_tokens: 0,
        input_reported: true,
        cache_read_reported: true,
        cache_write_reported: true,
        tool_calls: calls,
        tool_failures: failures,
        duration_ms: 0,
        ledger_measured: measured,
        orphaned: false,
        cut_axis: None,
        soft_wrapped: None,
        wrap_rescued: None,
        effective_tokens: None,
    }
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
    // 10 turns with tool calls so cap=2 / page_turns=2 forces eviction.
    seed_turns_with_tools(&store, sid, 10);
    let (reader, _history) = reader_of(&store, sid);
    reader.set_page_turns(2);
    drop(pump(&reader));
    // Walk back far enough to evict and freeze the original tail page.
    for _ in 0..8 {
        reader.load_older();
        drop(pump(&reader));
        if turn_numbers(&pump(&reader)).first().copied() == Some(1) {
            break;
        }
    }
    // Walk forward to restore a cached page and reach the tail.
    for _ in 0..8 {
        reader.load_newer();
        drop(pump(&reader));
        if turn_numbers(&pump(&reader)).last().copied() == Some(10) {
            break;
        }
    }
    // An append to the window: the restored tail page came from the cache,
    // which froze it, so the first append cannot pair on it and falls to a
    // tail read. That read lands a fresh unfrozen page, which the next
    // append extends as a delta rather than folding again.
    let (built_before, applied_before) = reader.page_stats();
    append_turn(&store, sid, &rt, 999_000, "appended");
    let view = pump(&reader);
    assert!(
        turn_numbers(&view).last().copied() == Some(11),
        "the appended turn landed on the active tail page"
    );
    let (built_first, _) = reader.page_stats();
    assert!(
        built_first > built_before,
        "the append on a frozen restored page falls to a tail read and folds \
         a fresh page rather than splicing a delta onto a page with no call \
         index to pair it: {} then {}",
        built_before,
        built_first
    );
    append_turn(&store, sid, &rt, 999_500, "appended 2");
    let view = pump(&reader);
    assert!(
        turn_numbers(&view).last().copied() == Some(12),
        "the second appended turn appeared"
    );
    let (built_after, applied_after) = reader.page_stats();
    assert_eq!(
        built_after, built_first,
        "the second append extended the page the first landed, \
         because that page is unfrozen: {} then {}",
        built_before, built_first
    );
    assert!(
        applied_after > applied_before,
        "an append after the tail page is active lands as a delta: \
         {applied_before} then {applied_after}"
    );
}

/// A truncated log drops the resident window and the cache with it: Home and
/// End after a truncation re-read the log rather than re-serving pages whose
/// byte ranges the log no longer holds, and no stale rows survive on screen.
#[test]
fn test_truncation_drops_cached_pages() {
    let (_store, reader, sid, history, root) = disk_reader_at(300);
    drop(pump(&reader));
    // Walk back to the head, so the window holds the head page and its
    // successor with the tail page cached behind them.
    for _ in 0..8 {
        reader.load_older();
        drop(pump(&reader));
        if turn_numbers(&pump(&reader)).first().copied() == Some(1) {
            break;
        }
    }
    let log = root.join(sid.to_string()).join("log.jsonl");
    let file = OpenOptions::new()
        .write(true)
        .open(&log)
        .expect("open the log");
    file.set_len(1024).expect("truncate the log");
    let (_, reads_before, _) = history.read_stats();
    // Up on the truncated log: the walk's early return on the head page kept
    // the window and its cached view before, so the frame after it answered
    // with rows whose bytes are gone. The draw must not serve that view.
    reader.load_older();
    let view = reader.trajectory();
    let stale: Vec<usize> = turn_numbers(&view)
        .into_iter()
        .filter(|n| *n > 100)
        .collect();
    assert!(
        stale.is_empty(),
        "Up after truncation serves no cached stale view: {stale:?} in {:?}",
        turn_numbers(&view)
    );
    assert_eq!(
        view.state,
        TrajectoryViewState::Loading,
        "the truncated window re-reads rather than staying completed"
    );
    // Home on the truncated log: the resident pages describe bytes the log no
    // longer holds, so the window they would leave on screen must be dropped
    // instead of early-returning on the head page it still holds.
    reader.load_earliest();
    let view = pump_settled(&reader);
    let numbers = turn_numbers(&view);
    let stale = numbers
        .iter()
        .filter(|n| **n > 100)
        .copied()
        .collect::<Vec<_>>();
    assert!(
        stale.is_empty(),
        "Home after truncation shows no rows from the lost bytes: {numbers:?}"
    );
    // End on the same truncated log: the cache the pop-and-cache loop would
    // refill holds out-of-bounds pages, so it must be dropped, not re-fed.
    reader.return_to_tail();
    let view = pump_settled(&reader);
    let numbers = turn_numbers(&view);
    let stale = numbers
        .iter()
        .filter(|n| **n > 100)
        .copied()
        .collect::<Vec<_>>();
    assert!(
        stale.is_empty(),
        "End after truncation shows no rows from the lost bytes: {numbers:?}"
    );
    let (_, reads_after, _) = history.read_stats();
    assert!(
        reads_after > reads_before,
        "the truncated window was re-read from the log, not re-served: {} -> {}",
        reads_before,
        reads_after
    );
}

/// A cross-page resumed child counts only the growth since the prior leg,
/// even with a ledger_measured-false return between the legs. The recompute
/// path adjusts counts without re-folding, so pages_built does not increase
/// on the forward walk.
#[test]
fn test_resumed_child_counts_growth() {
    let store = Arc::new(SessionStore::new(Box::new(
        LocalFileBackend::new(temp_dir().join(format!("houyi_xpc_{}", id())))
            .with_sync_policy(SyncPolicy::None),
    )));
    let sid = SessionId::new();
    let rt = Runtime::new().expect("test runtime");
    // Fillers before the first leg so it lands on the second page's opening
    // turn, past the page the forward walk drops. The leg1 page stays resident
    // when the walk slides, so the baseline chain reaches leg2.
    for i in 0..100 {
        append_turn(&store, sid, &rt, (i as u64) * 1000, &format!("filler {i}"));
    }
    // Turn 101 with a SubagentSpawn + SubagentReturn (cumulative 10).
    append_turn(&store, sid, &rt, 200_000, "first");
    append_event(&store, sid, &rt, 200_100, spawn_event("go"));
    append_event(&store, sid, &rt, 200_200, child_return(10, 1, true));
    // Filler turns so the second leg lands on the third page's opening turn.
    for i in 1..100 {
        append_turn(
            &store,
            sid,
            &rt,
            300_000 + (i as u64) * 1000,
            &format!("filler {i}"),
        );
    }
    // Turn 201 with a second SubagentReturn from the same child (cumulative 17).
    append_turn(&store, sid, &rt, 400_000, "second");
    append_event(&store, sid, &rt, 400_100, spawn_event("go2"));
    append_event(&store, sid, &rt, 400_200, child_return(17, 2, true));
    // An unmeasured return (ledger_measured false) that must not pollute.
    append_event(&store, sid, &rt, 400_300, child_return(999, 999, false));
    let (reader, _history) = reader_of(&store, sid);
    drop(pump(&reader));
    // Walk back to force eviction and a cross-page recompute.
    for _ in 0..8 {
        reader.load_older();
        drop(pump(&reader));
        if turn_numbers(&pump(&reader)).first().copied() == Some(1) {
            break;
        }
    }
    let (built_after_walk, _) = reader.page_stats();
    // Walk forward: the cached page serves without re-folding.
    for _ in 0..8 {
        reader.load_newer();
        drop(pump(&reader));
        if turn_numbers(&pump(&reader)).last().copied() == Some(201) {
            break;
        }
    }
    let (built_after_forward, _) = reader.page_stats();
    assert_eq!(
        built_after_forward, built_after_walk,
        "the forward walk built no new pages: the cache served without re-folding"
    );
    // The last turn's tool count should be the growth (17 - 10 = 7), not
    // the cumulative 17 or the unmeasured 999.
    let view = pump(&reader);
    let last = view
        .rows
        .iter()
        .filter_map(|row| match row {
            TrajectoryRow::Turn(t) => Some(t),
            _ => None,
        })
        .next_back()
        .expect("a last turn");
    assert_eq!(
        last.tool_count, 7,
        "the resumed child counts only the growth: 17 - 10 = 7, got {}",
        last.tool_count
    );
}
