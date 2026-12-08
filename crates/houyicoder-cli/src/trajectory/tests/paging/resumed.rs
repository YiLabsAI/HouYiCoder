//! A child resumed across the page boundary in the paged reader: the tail page
//! folds before the older one loads, so the insert-time baseline handoff is what
//! makes the newer page count only the growth.

use super::*;

/// A child resumed across the page boundary: its first leg is in the older
/// page, its second in the tail page. The tail page folds before the older one
/// loads, so on its own it counts the second leg as a fresh first leg (the
/// cumulative). Loading the older page gives the tail the first leg's baseline,
/// so the resumed child's tail turn counts only the growth. This drives the
/// real reader, so the insert-time baseline handoff is what is under test.
#[test]
fn test_page_resumed_child() {
    // A disk backend reads byte windows, so load older prepends a separate
    // older page instead of widening one in-memory page; that is the path a
    // cross-page resumed child takes. An in-memory store re-folds one page, so
    // it would never exercise the page boundary.
    let root = temp_dir().join(format!("houyi_paged_child_{}_{}", SessionId::new(), id()));
    create_dir_all(&root).expect("create temp root");
    let store = Arc::new(SessionStore::new(Box::new(
        LocalFileBackend::new(root).with_sync_policy(SyncPolicy::None),
    )));
    let rt = Runtime::new().expect("test runtime");
    let sid = SessionId::new();
    let append = |ts: u64, event: SessionEvent| {
        rt.block_on(store.append(SessionLogEntry {
            id: EventId::new(),
            session: sid,
            ts,
            prev_hash: None,
            event,
        }))
        .expect("append");
    };
    let spawn_event = || SessionEvent::SubagentSpawn {
        child_session_id: "child".into(),
        subagent_type: "worker".into(),
        prompt_summary: "go".into(),
        isolation: String::new(),
        policy: String::new(),
        trigger_source: String::new(),
        run_in_background: false,
    };
    let child_return = |calls: u32| SessionEvent::SubagentReturn {
        child_session_id: "child".into(),
        status: "completed".into(),
        summary: String::new(),
        result_ref: "child".into(),
        input_tokens: 0,
        output_tokens: 0,
        cache_read_input_tokens: 0,
        cache_write_input_tokens: 0,
        reasoning_tokens: 0,
        input_reported: false,
        cache_read_reported: false,
        cache_write_reported: false,
        tool_calls: calls,
        tool_failures: 1,
        duration_ms: 0,
        ledger_measured: true,
        orphaned: false,
        cut_axis: None,
        soft_wrapped: None,
        wrap_rescued: None,
        effective_tokens: None,
    };

    // Turn 1: the child's first leg, 16 calls cumulative.
    append(0, SessionEvent::UserInput { text: "t1".into() });
    append(10, spawn_event());
    append(20, child_return(16));
    // Filler turns push turn 1 into the older page.
    let mut ts = 1_000;
    for i in 1..TRAJECTORY_PAGE_TURNS {
        append(
            ts,
            SessionEvent::UserInput {
                text: format!("f{i}"),
            },
        );
        ts += 1_000;
    }
    // The last turn: the resumed child's second leg, 17 calls cumulative.
    append(
        ts,
        SessionEvent::UserInput {
            text: "last".into(),
        },
    );
    append(ts + 10, spawn_event());
    append(ts + 20, child_return(17));

    let (reader, _history) = reader_of(&store, sid);
    let tail_only = pump(&reader);
    let last_tool = |view: &TrajectoryView| {
        view.rows
            .iter()
            .filter_map(|row| match row {
                TrajectoryRow::Turn(turn) => Some(turn.tool_count),
                TrajectoryRow::Bg(_) => None,
            })
            .next_back()
            .expect("a turn row")
    };
    assert_eq!(
        last_tool(&tail_only),
        17,
        "the tail page alone has no first-leg baseline, so it counts the cumulative"
    );

    reader.load_older();
    let joined = pump(&reader);
    assert_eq!(
        last_tool(&joined),
        1,
        "loading the older page gives the tail the baseline so the resumed child counts the growth"
    );
}

/// A child resumed across the page boundary in the FORWARD direction: its first
/// leg sits in one page, its second in the page right after. Walking toward the
/// tail pushes the later page after the earlier one, so the earlier page's
/// trailing baseline seeds the later page and the resumed child counts only the
/// growth. This drives load newer against the real reader.
#[test]
fn test_newer_page_resumed_child() {
    let root = temp_dir().join(format!("houyi_newer_child_{}_{}", SessionId::new(), id()));
    create_dir_all(&root).expect("create temp root");
    let store = Arc::new(SessionStore::new(Box::new(
        LocalFileBackend::new(root).with_sync_policy(SyncPolicy::None),
    )));
    let rt = Runtime::new().expect("test runtime");
    let sid = SessionId::new();
    let append = |ts: u64, event: SessionEvent| {
        rt.block_on(store.append(SessionLogEntry {
            id: EventId::new(),
            session: sid,
            ts,
            prev_hash: None,
            event,
        }))
        .expect("append");
    };
    let spawn_event = || SessionEvent::SubagentSpawn {
        child_session_id: "child".into(),
        subagent_type: "worker".into(),
        prompt_summary: "go".into(),
        isolation: String::new(),
        policy: String::new(),
        trigger_source: String::new(),
        run_in_background: false,
    };
    let child_return = |calls: u32| SessionEvent::SubagentReturn {
        child_session_id: "child".into(),
        status: "completed".into(),
        summary: String::new(),
        result_ref: "child".into(),
        input_tokens: 0,
        output_tokens: 0,
        cache_read_input_tokens: 0,
        cache_write_input_tokens: 0,
        reasoning_tokens: 0,
        input_reported: false,
        cache_read_reported: false,
        cache_write_reported: false,
        tool_calls: calls,
        tool_failures: 1,
        duration_ms: 0,
        ledger_measured: true,
        orphaned: false,
        cut_axis: None,
        soft_wrapped: None,
        wrap_rescued: None,
        effective_tokens: None,
    };

    // Three hundred turns split into three pages of TRAJECTORY_PAGE_TURNS. The
    // first leg lands on the last turn of the middle page, the second on the
    // first turn of the last page.
    let leg1_turn = TRAJECTORY_PAGE_TURNS * 2;
    let leg2_turn = leg1_turn + 1;
    let mut ts = 0;
    for turn in 1..=TRAJECTORY_PAGE_TURNS * 3 {
        append(
            ts,
            SessionEvent::UserInput {
                text: format!("prompt {turn}"),
            },
        );
        ts += 1;
        if turn == leg1_turn {
            append(ts, spawn_event());
            ts += 1;
            append(ts, child_return(16));
            ts += 1;
        } else if turn == leg2_turn {
            append(ts, spawn_event());
            ts += 1;
            append(ts, child_return(17));
            ts += 1;
        }
    }

    let (reader, _history) = reader_of(&store, sid);
    let tool_at = |view: &TrajectoryView, want: usize| -> Option<usize> {
        view.rows.iter().find_map(|row| match row {
            TrajectoryRow::Turn(turn) if turn.n == want => Some(turn.tool_count),
            _ => None,
        })
    };
    // Walk back two pages so the middle page (holding the first leg) is the
    // newest resident page and the last page has been dropped.
    drop(pump(&reader));
    for _ in 0..2 {
        reader.load_older();
        drop(pump(&reader));
    }
    let back = pump(&reader);
    assert!(
        tool_at(&back, leg2_turn).is_none(),
        "the last page is dropped, so the second leg is not in the window yet"
    );

    reader.load_newer();
    let forward = pump(&reader);
    assert_eq!(
        tool_at(&forward, leg2_turn),
        Some(1),
        "the forward page is seeded with the middle page's baseline, so the resumed child counts the growth"
    );
}

/// A forward slide that passes the window's capacity drops the front page, so
/// the page that was second becomes the window's first and no longer has a
/// resident predecessor. A child resumed from that page then counts its own
/// total rather than growth past a page no one sees.
#[test]
fn test_newer_drop_counts_total() {
    let root = temp_dir().join(format!("houyi_newer_drop_{}_{}", SessionId::new(), id()));
    create_dir_all(&root).expect("create temp root");
    let store = Arc::new(SessionStore::new(Box::new(
        LocalFileBackend::new(root).with_sync_policy(SyncPolicy::None),
    )));
    let rt = Runtime::new().expect("test runtime");
    let sid = SessionId::new();
    let append = |ts: u64, event: SessionEvent| {
        rt.block_on(store.append(SessionLogEntry {
            id: EventId::new(),
            session: sid,
            ts,
            prev_hash: None,
            event,
        }))
        .expect("append");
    };
    let spawn_event = || SessionEvent::SubagentSpawn {
        child_session_id: "child".into(),
        subagent_type: "worker".into(),
        prompt_summary: "go".into(),
        isolation: String::new(),
        policy: String::new(),
        trigger_source: String::new(),
        run_in_background: false,
    };
    let child_return = |calls: u32| SessionEvent::SubagentReturn {
        child_session_id: "child".into(),
        status: "completed".into(),
        summary: String::new(),
        result_ref: "child".into(),
        input_tokens: 0,
        output_tokens: 0,
        cache_read_input_tokens: 0,
        cache_write_input_tokens: 0,
        reasoning_tokens: 0,
        input_reported: false,
        cache_read_reported: false,
        cache_write_reported: false,
        tool_calls: calls,
        tool_failures: 1,
        duration_ms: 0,
        ledger_measured: true,
        orphaned: false,
        cut_axis: None,
        soft_wrapped: None,
        wrap_rescued: None,
        effective_tokens: None,
    };

    // The child's first leg ends the first page, its second leg ends the second;
    // the third page carries neither.
    let leg1_turn = TRAJECTORY_PAGE_TURNS;
    let leg2_turn = TRAJECTORY_PAGE_TURNS * 2;
    let mut ts = 0;
    for turn in 1..=TRAJECTORY_PAGE_TURNS * 3 {
        append(
            ts,
            SessionEvent::UserInput {
                text: format!("prompt {turn}"),
            },
        );
        ts += 1;
        if turn == leg1_turn {
            append(ts, spawn_event());
            ts += 1;
            append(ts, child_return(10));
            ts += 1;
        } else if turn == leg2_turn {
            append(ts, spawn_event());
            ts += 1;
            append(ts, child_return(16));
            ts += 1;
        }
    }

    let (reader, _history) = reader_of(&store, sid);
    let tool_at = |view: &TrajectoryView, want: usize| -> Option<usize> {
        view.rows.iter().find_map(|row| match row {
            TrajectoryRow::Turn(turn) if turn.n == want => Some(turn.tool_count),
            _ => None,
        })
    };
    // Walk back so the first two pages are resident and the third is dropped.
    drop(pump(&reader));
    for _ in 0..2 {
        reader.load_older();
        drop(pump(&reader));
    }
    let two = pump(&reader);
    assert_eq!(
        tool_at(&two, leg2_turn),
        Some(6),
        "with the first page resident, the second leg counts only the growth past it"
    );

    reader.load_newer();
    let forward = pump(&reader);
    assert_eq!(
        tool_at(&forward, leg2_turn),
        Some(16),
        "dropping the first page makes the second a window first, so it counts the child's total"
    );
}
