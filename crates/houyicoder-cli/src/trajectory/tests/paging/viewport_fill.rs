//! The auto-fill chain: a window that ends at the tail but holds too few
//! turns to fill a viewport reads older pages until it does, keeps the tail
//! pinned, and resumes when the user returns to the tail.

use super::*;

/// Seed a disk log whose tail page is filled by a few wide turns, so the
/// first read holds fewer than the minimum and auto-fill must chain back.
fn seed_wide_tail(store: &Arc<SessionStore>, sid: SessionId) {
    let rt = Runtime::new().expect("test runtime");
    let mut ts = 0u64;
    for i in 0..14u64 {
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
        // Two turns are wide enough to fill a page on their own.
        if i == 10 || i == 12 {
            for k in 0..11u32 {
                let chunk = format!("{k:0>6}").repeat(150_000);
                rt.block_on(store.append(SessionLogEntry {
                    id: EventId::new(),
                    session: sid,
                    ts,
                    prev_hash: None,
                    event: SessionEvent::ToolResult {
                        call_id: format!("big-{i}-{k}"),
                        output: serde_json::json!({ "stdout": chunk }),
                        duration_ms: 0,
                        started_at_ms: None,
                        diff: None,
                    },
                }))
                .expect("append wide result");
            }
            ts += 1000;
        }
    }
}

/// A reader with the production page cap, so the auto-fill chain can add
/// pages without hitting the two-page eviction window tests use elsewhere.
fn viewport_reader(store: &Arc<SessionStore>, sid: SessionId) -> SessionLogTrajectory {
    let log: Arc<dyn SessionLog> = store.clone();
    let history = Arc::new(SessionHistory::new(log.clone(), sid));
    SessionLogTrajectory::with_history(history, log, sid, "test".into())
}

/// Opening a session whose tail page holds only a few wide turns fills the
/// window with older pages, and the tail turn stays on screen. The chain
/// stops at the read cap rather than walking the whole history.
#[test]
fn test_open_fills_wide_tail() {
    let root = temp_dir().join(format!("houyi_viewport_fill_{}_{}", SessionId::new(), id()));
    create_dir_all(&root).expect("create temp root");
    let store = Arc::new(SessionStore::new(Box::new(
        LocalFileBackend::new(root.clone()).with_sync_policy(SyncPolicy::None),
    )));
    let sid = SessionId::new();
    seed_wide_tail(&store, sid);
    let reader = viewport_reader(&store, sid);
    reader.set_page_turns(2);
    let view = pump_settled(&reader);
    let numbers = turn_numbers(&view);
    assert!(
        numbers.len() > 3,
        "auto-fill grew the window past the tail page's few turns: {numbers:?}"
    );
    assert!(
        numbers.contains(&14),
        "the tail turn stays on screen: {numbers:?}"
    );
}

/// Returning to the tail resumes the auto-fill budget, so a later visit can
/// still grow the window after the reads from the first visit were spent.
#[test]
fn test_tail_return_resumes_fill() {
    let root = temp_dir().join(format!(
        "houyi_viewport_fill_resume_{}_{}",
        SessionId::new(),
        id()
    ));
    create_dir_all(&root).expect("create temp root");
    let store = Arc::new(SessionStore::new(Box::new(
        LocalFileBackend::new(root.clone()).with_sync_policy(SyncPolicy::None),
    )));
    let sid = SessionId::new();
    seed_wide_tail(&store, sid);
    let reader = viewport_reader(&store, sid);
    reader.set_page_turns(2);
    let first = pump_settled(&reader);
    let after_first = turn_numbers(&first).len();
    assert!(
        after_first >= 7,
        "the first visit's fill grew the window: {after_first}"
    );
    assert!(
        reader.auto_fill_reads() > 0,
        "the first visit spent fill reads"
    );
    reader.load_earliest();
    let _earliest = pump_settled(&reader);
    reader.return_to_tail();
    assert_eq!(
        reader.auto_fill_reads(),
        0,
        "returning to the tail resumes the fill budget"
    );
    // Keep drawing so the resumed chain can dispatch one fill after another.
    let mut back = reader.trajectory();
    for _ in 0..200 {
        back = reader.trajectory();
        sleep(Duration::from_millis(5));
    }
    let numbers = turn_numbers(&back);
    assert!(
        numbers.contains(&14),
        "the tail is on screen after the return: {numbers:?}"
    );
    assert!(
        reader.auto_fill_reads() > 0,
        "the resumed fill runs again after the return"
    );
}
