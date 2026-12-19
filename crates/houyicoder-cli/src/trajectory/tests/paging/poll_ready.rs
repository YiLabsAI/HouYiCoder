//! Background reads report readiness: the event loop polls the reader so a
//! page that loads while the agent is idle redraws without a timer tick.

use super::*;

/// A page read in flight reports not ready, and once it loads the reader
/// reports ready so the loop redraws immediately.
#[test]
fn test_poll_reports_loaded_page() {
    let root = temp_dir().join(format!("houyi_poll_ready_{}_{}", SessionId::new(), id()));
    create_dir_all(&root).expect("create temp root");
    let store = Arc::new(SessionStore::new(Box::new(
        LocalFileBackend::new(root.clone()).with_sync_policy(SyncPolicy::None),
    )));
    let sid = SessionId::new();
    append_blocking(store.append(SessionLogEntry {
        id: EventId::new(),
        session: sid,
        ts: 0,
        prev_hash: None,
        event: SessionEvent::UserInput {
            text: "hello".into(),
        },
    }));
    let (reader, _history) = reader_of(&store, sid);
    // The first draw dispatches the tail read; the worker needs a moment to
    // load it, so the poll waits for the same signal the loop would.
    drop(reader.trajectory());
    let mut loaded = false;
    for _ in 0..200 {
        if reader.poll_ready() {
            loaded = true;
            break;
        }
        sleep(Duration::from_millis(5));
    }
    assert!(
        loaded,
        "the loaded tail page reports ready so the loop redraws"
    );
    assert!(
        !reader.poll_ready(),
        "the page is consumed once, so a second poll finds nothing new"
    );
    assert!(
        reader.trajectory().rows.len() == 1,
        "the draw after the poll serves the page the poll applied"
    );
}

/// Run one append on a scratch runtime.
fn append_blocking(
    append: impl std::future::Future<
        Output = Result<houyicoder_context::EventId, houyicoder_context::ContextError>,
    >,
) -> houyicoder_context::EventId {
    Runtime::new()
        .expect("test runtime")
        .block_on(append)
        .expect("append")
}
