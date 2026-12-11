//! A session cleared while one of its reads is in flight: the read is
//! consumed and the poll reports it, so the loop redraws the new history.

use super::*;

/// A read that was in flight when the session was cleared is consumed on the
/// poll that finds it, and that poll reports ready. A consumed read that
/// reported nothing would stop the idle loop redrawing, so the pane would show
/// the old history until the next key.
#[test]
fn test_clear_reports_ready() {
    let (store, reader, sid, _history, entered, release) = gated_disk_reader(300, "clear");
    drop(pump(&reader));

    let rt = Runtime::new().expect("test runtime");
    rt.block_on(store.append(SessionLogEntry {
        id: EventId::new(),
        session: sid,
        ts: 900_000,
        prev_hash: None,
        event: SessionEvent::UserInput {
            text: "held".into(),
        },
    }))
    .expect("append");
    // The draw dispatches the delta read; the gate holds it open.
    drop(reader.trajectory());
    entered
        .recv_timeout(Duration::from_secs(5))
        .expect("the page read starts");

    // The session is cleared while the read is in flight, so the page no
    // longer describes the history the pane is on when it lands.
    store.reset_trajectory(sid);
    rt.block_on(store.append(SessionLogEntry {
        id: EventId::new(),
        session: sid,
        ts: 901_000,
        prev_hash: None,
        event: SessionEvent::ContextCleared { prior_turn: 300 },
    }))
    .expect("clear the session");
    release.send(()).ok();

    let mut ready = false;
    for _ in 0..400 {
        if reader.poll_ready() {
            ready = true;
            break;
        }
        sleep(Duration::from_millis(5));
    }
    assert!(
        ready,
        "the consumed read reports ready so the loop redraws the new history"
    );
}
