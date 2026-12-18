//! Tests for one turn's records, read when the drill asks: what the read
//! returns, what it refuses, and what it serves from its cache.

use super::super::reader::SessionLogTrajectory;
use super::super::view::records_of;
use super::paging::{disk_reader, disk_reader_at, pump, reader_of};
use super::test_support::gated_range_backend;
use houyicoder_context::{
    CheckpointId, CheckpointManifest, ContextBackend, ContextError, LogRangeRead, ReverseRead,
};
use houyicoder_context::{EventId, SessionEvent, SessionId, SessionLogEntry};
use houyicoder_memory::InMemoryBackend;
use houyicoder_memory::{LocalFileBackend, SyncPolicy};
use houyicoder_session::SessionStore;
use houyicoder_tui::state::{TrajectoryDrill, TrajectoryTurnKey};
use houyicoder_tui::view::trajectory_pane::{
    RecordBodyRead, TrajectoryDetailState, TrajectoryDetailView, TrajectoryLog as _,
    TrajectoryRecordKind, TrajectoryRow, TrajectoryTurn, TrajectoryViewState,
};
use std::env::temp_dir;
use std::fs::{create_dir_all, read_to_string, remove_dir_all, write};
use std::pin::Pin;
use std::process::id;
use std::sync::Arc;
use std::thread::sleep;
use std::time::Duration;
use tokio::runtime::Runtime;
/// A drill reads the same records the list used to carry: the detail is the
/// turn's records, read from the bytes its key names.
#[test]
fn test_detail_matches_the_list() {
    let (store, reader, sid, _history, _root) = disk_reader_at(4);
    let view = pump(&reader);
    let turn = view
        .rows
        .iter()
        .find_map(|row| match row {
            TrajectoryRow::Turn(turn) => Some(turn.clone()),
            _ => None,
        })
        .expect("a turn row");

    reader.request_detail(&drill_of(&turn));
    let detail = pump_detail(&reader, &turn.key);
    assert_eq!(
        detail.state,
        TrajectoryDetailState::Ready,
        "the read landed"
    );

    let events = store.trajectory_tail(sid);
    let expected = records_of(&events, turn.n);
    assert!(!expected.is_empty(), "the turn has records to compare");
    assert_eq!(
        detail.records, expected,
        "the detail is the turn's records, field for field"
    );
}

/// A drill's read lands through the loop's poll, so an idle pane fills it
/// without waiting for the next key. The detail draw is never called before the
/// poll reports ready.
#[test]
fn test_detail_reports_ready() {
    let (_store, reader, _sid, _history, _root) = disk_reader_at(4);
    let view = pump(&reader);
    let turn = view
        .rows
        .iter()
        .find_map(|row| match row {
            TrajectoryRow::Turn(turn) => Some(turn.clone()),
            _ => None,
        })
        .expect("a turn row");

    reader.request_detail(&drill_of(&turn));
    let mut landed = false;
    for _ in 0..400 {
        if reader.poll_ready() {
            landed = true;
            break;
        }
        sleep(Duration::from_millis(5));
    }
    assert!(
        landed,
        "the detail read reports ready so the loop redraws the drill"
    );
    assert_eq!(
        reader.detail(&turn.key).state,
        TrajectoryDetailState::Ready,
        "the poll applied the records the draw then serves"
    );
}

/// The identity a drill holds for a turn of the window.
fn drill_of(turn: &TrajectoryTurn) -> TrajectoryDrill {
    TrajectoryDrill {
        key: turn.key.clone(),
        number: turn.n,
        history_generation: 1,
    }
}

/// A detail read in flight, or one the source answers at once, is polled the
/// way a draw polls it.
fn pump_detail(
    reader: &SessionLogTrajectory,
    key: &TrajectoryTurnKey,
) -> Arc<TrajectoryDetailView> {
    for _ in 0..400 {
        let detail = reader.detail(key);
        if detail.state != TrajectoryDetailState::Loading {
            return detail;
        }
        sleep(Duration::from_millis(5));
    }
    panic!("the detail never landed");
}

/// Asking for another turn's records never serves the one before: a draw while
/// the new read is in flight shows the turn it asked for, or that it is still
/// reading, but not the previous turn's output under the new turn's header.
#[test]
fn test_detail_switch_keeps_none() {
    let (_store, reader, _sid, _history, _root) = disk_reader_at(4);
    let view = pump(&reader);
    let turns: Vec<TrajectoryTurn> = view
        .rows
        .iter()
        .filter_map(|row| match row {
            TrajectoryRow::Turn(turn) => Some(turn.clone()),
            _ => None,
        })
        .collect();
    assert!(turns.len() >= 2, "the window holds turns to switch between");
    let (first, second) = (turns[0].clone(), turns[1].clone());

    reader.request_detail(&drill_of(&first));
    let ready = pump_detail(&reader, &first.key);
    assert_eq!(ready.state, TrajectoryDetailState::Ready);
    assert_eq!(ready.turn.as_ref().map(|turn| turn.n), Some(first.n));

    reader.request_detail(&drill_of(&second));
    let switched = reader.detail(&second.key);
    if let Some(turn) = switched.turn.as_ref() {
        assert_eq!(
            turn.n, second.n,
            "a view for the turn before is never served for this one"
        );
    }
    let landed = pump_detail(&reader, &second.key);
    assert_eq!(
        landed.turn.as_ref().map(|turn| turn.n),
        Some(second.n),
        "and the read lands on the turn that was asked for"
    );
}

/// A turn whose opening event is wider than one detail read can hold is a
/// failed read, not a key that names nothing: saying stale would blame the key
/// for the size of the event.
#[test]
fn test_detail_wide_opening_fails() {
    let (store, reader, sid) = disk_reader(3);
    let rt = Runtime::new().expect("test runtime");
    let wide_id = EventId::new();
    rt.block_on(store.append(SessionLogEntry {
        id: wide_id,
        session: sid,
        ts: 0,
        prev_hash: None,
        event: SessionEvent::UserInput {
            text: "x".repeat(1100 * 1024),
        },
    }))
    .expect("append a wide opening event");
    drop(pump(&reader));

    let view = reader.trajectory();
    let wide = view
        .rows
        .iter()
        .filter_map(|row| match row {
            TrajectoryRow::Turn(turn) => Some(turn.clone()),
            _ => None,
        })
        .find(|turn| turn.key.as_str() == wide_id.to_string())
        .expect("the wide turn is in the window");
    reader.request_detail(&drill_of(&wide));
    let detail = pump_detail(&reader, &wide.key);
    assert_eq!(
        detail.state,
        TrajectoryDetailState::Failed,
        "an unreadable opening event is a failed read: {:?}",
        detail.state
    );
}

/// A reader whose page reads work and whose detail reads panic: the window
/// loads, and a drill's worker dies without answering.
fn detail_panicking_reader() -> SessionLogTrajectory {
    type PFut<'a, T> = Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

    struct PanicDetail(LocalFileBackend);

    impl ContextBackend for PanicDetail {
        fn append(&self, event: SessionLogEntry) -> PFut<'_, Result<EventId, ContextError>> {
            self.0.append(event)
        }
        fn read_range(
            &self,
            session: SessionId,
            from: Option<EventId>,
            to: Option<EventId>,
        ) -> PFut<'_, Result<Vec<SessionLogEntry>, ContextError>> {
            self.0.read_range(session, from, to)
        }
        fn replay(
            &self,
            session: SessionId,
        ) -> PFut<'_, Result<Vec<SessionLogEntry>, ContextError>> {
            self.0.replay(session)
        }
        fn write_checkpoint(
            &self,
            manifest: CheckpointManifest,
        ) -> PFut<'_, Result<CheckpointId, ContextError>> {
            self.0.write_checkpoint(manifest)
        }
        fn read_checkpoint(
            &self,
            id: CheckpointId,
        ) -> PFut<'_, Result<CheckpointManifest, ContextError>> {
            self.0.read_checkpoint(id)
        }
        fn list_checkpoints(
            &self,
            session: SessionId,
        ) -> PFut<'_, Result<Vec<CheckpointId>, ContextError>> {
            self.0.list_checkpoints(session)
        }
        fn supports_log_windows(&self) -> bool {
            true
        }
        fn log_size(&self, session: SessionId) -> u64 {
            self.0.log_size(session)
        }
        fn read_lines_reverse(
            &self,
            session: SessionId,
            from: u64,
            max: u64,
        ) -> Result<ReverseRead, ContextError> {
            self.0.read_lines_reverse(session, from, max)
        }
        fn read_log_range(&self, _session: SessionId, _from: u64, _max: u64) -> LogRangeRead {
            panic!("this detail read is broken")
        }
    }

    let root = temp_dir().join(format!("houyi_detail_panic_{}_{}", SessionId::new(), id()));
    create_dir_all(&root).expect("create temp root");
    let store = Arc::new(SessionStore::new(Box::new(PanicDetail(
        LocalFileBackend::new(root).with_sync_policy(SyncPolicy::None),
    ))));
    let sid = SessionId::new();
    let rt = Runtime::new().expect("test runtime");
    for i in 0..3u64 {
        rt.block_on(store.append(SessionLogEntry {
            id: EventId::new(),
            session: sid,
            ts: i * 1000,
            prev_hash: None,
            event: SessionEvent::UserInput {
                text: format!("prompt {i}"),
            },
        }))
        .expect("append");
    }
    let (reader, _history) = reader_of(&store, sid);
    reader
}

/// A detail read whose worker dies is asked for again, and a run of them is
/// reported: a pane that kept serving the loading view of a read that never
/// arrived would stay on it for the rest of the session.
#[test]
fn test_detail_broken_read_fails() {
    let reader = detail_panicking_reader();
    let view = pump(&reader);
    let turn = view
        .rows
        .iter()
        .find_map(|row| match row {
            TrajectoryRow::Turn(turn) => Some(turn.clone()),
            _ => None,
        })
        .expect("a turn row");
    reader.request_detail(&drill_of(&turn));
    let detail = pump_detail(&reader, &turn.key);
    assert_eq!(
        detail.state,
        TrajectoryDetailState::Failed,
        "a run of dead workers is reported: {:?}",
        detail.state
    );
}

/// A detail read that was in flight when the history was cleared is dropped:
/// the records describe a turn this session no longer has.
#[test]
fn test_detail_stale_after_clear() {
    let (store, reader, sid, _history, _root) = disk_reader_at(4);
    let view = pump(&reader);
    let turn = view
        .rows
        .iter()
        .find_map(|row| match row {
            TrajectoryRow::Turn(turn) => Some(turn.clone()),
            _ => None,
        })
        .expect("a turn row");
    reader.request_detail(&drill_of(&turn));
    drop(pump_detail(&reader, &turn.key));

    let rt = Runtime::new().expect("test runtime");
    let before = store.trajectory_head(sid).revision.epoch_event_id;
    // A clear is a log state reset followed by the boundary event, which is what
    // makes the boundary the new epoch's first durable event.
    store.reset_trajectory(sid);
    rt.block_on(store.append(SessionLogEntry {
        id: EventId::new(),
        session: sid,
        ts: 9_000,
        prev_hash: None,
        event: SessionEvent::ContextCleared { prior_turn: 4 },
    }))
    .expect("clear the session");
    let after = store.trajectory_head(sid).revision.epoch_event_id;
    assert_ne!(before, after, "a clear starts a new epoch");
    // The window reloads, so the history it holds is the new one.
    reader.load_earliest();
    drop(pump(&reader));

    // The window reloads a frame or two behind the clear, so the pane notices
    // the new history the way it does in a session: on a later draw.
    let mut seen = TrajectoryDetailState::Ready;
    for _ in 0..400 {
        seen = reader.detail(&turn.key).state;
        if seen == TrajectoryDetailState::Stale {
            break;
        }
        sleep(Duration::from_millis(5));
    }
    assert_eq!(
        seen,
        TrajectoryDetailState::Stale,
        "a detail read in another history is not this session's"
    );
}

/// A turn wider than one 1 MiB chunk streams completely in summary mode and
/// hydrates individual records on demand for level 2 instead of truncating at
/// the first megabyte.
#[test]
fn test_long_turn_streams_whole() {
    let (store, reader, sid, _, root) = disk_reader_at(1);
    let rt = Runtime::new().expect("test runtime");
    let call_ids = [
        EventId::new(),
        EventId::new(),
        EventId::new(),
        EventId::new(),
    ];
    for i in 0..4u64 {
        let call_id = format!("c{i}");
        rt.block_on(store.append(SessionLogEntry {
            id: call_ids[i as usize],
            session: sid,
            ts: 1000 + i * 2,
            prev_hash: None,
            event: SessionEvent::ToolCall {
                call_id: call_id.clone(),
                tool: "read".into(),
                input: serde_json::json!({ "path": format!("f{i}.rs") }),
            },
        }))
        .expect("append call");
        rt.block_on(store.append(SessionLogEntry {
            id: EventId::new(),
            session: sid,
            ts: 1001 + i * 2,
            prev_hash: None,
            event: SessionEvent::ToolResult {
                call_id,
                output: serde_json::json!({ "text": format!("payload-{i}:{}", "y".repeat(400 * 1024)) }),
                duration_ms: 5,
                started_at_ms: None,
                diff: None,
            },
        }))
        .expect("append result");
    }
    drop(pump(&reader));

    let view = reader.trajectory();
    let turn = view
        .rows
        .iter()
        .find_map(|row| match row {
            TrajectoryRow::Turn(turn) => Some(turn.clone()),
            _ => None,
        })
        .expect("a turn row");
    reader.request_detail(&drill_of(&turn));
    let detail = pump_detail(&reader, &turn.key);
    assert_eq!(detail.state, TrajectoryDetailState::Ready);
    assert!(
        !detail.truncated,
        "long turn loads past 1 MiB without cutting"
    );
    assert_eq!(detail.records.len(), 5, "user input + 4 tool calls loaded");
    assert!(
        detail
            .records
            .iter()
            .all(|r| r.body_deferred && r.output.is_none()),
        "level-1 summary fold drops heavy bodies"
    );

    reader.request_record(&turn.key, 3);
    let mut hydrated = None;
    for _ in 0..200 {
        reader.poll_ready();
        if let RecordBodyRead::Ready(rec) = reader.record(&turn.key, 3) {
            hydrated = Some(rec);
            break;
        }
        sleep(Duration::from_millis(10));
    }
    let hydrated = hydrated.expect("deferred record hydrated on demand");
    assert!(!hydrated.body_deferred);
    assert!(
        hydrated
            .output
            .as_deref()
            .is_some_and(|s| s.contains("payload-2:")),
        "level-2 record hydration restores the full output: {:?}",
        hydrated.output
    );

    // Keep the turn's opening id and all byte offsets, but replace the
    // opening event id for a different row with the same tool name.
    let path = root.join(sid.to_string()).join("log.jsonl");
    let log = read_to_string(&path).expect("read log");
    let changed = log.replace(&call_ids[1].to_string(), &EventId::new().to_string());
    assert_ne!(log, changed);
    assert_eq!(log.len(), changed.len());
    write(path, changed).expect("rewrite one record anchor");
    reader.request_record(&turn.key, 2);
    let missing = (0..200).any(|_| {
        sleep(Duration::from_millis(10));
        match reader.record(&turn.key, 2) {
            RecordBodyRead::Pending => false,
            RecordBodyRead::Unavailable => true,
            RecordBodyRead::Ready(_) => panic!("changed anchor returned another record"),
        }
    });
    assert!(missing, "the read must settle as unavailable");
}

#[test]
fn test_deferred_model_keeps_reply() {
    let (store, reader, sid) = disk_reader(1);
    let rt = Runtime::new().expect("test runtime");
    for (index, event) in [
        SessionEvent::TurnStarted {
            turn: 1,
            call_in_turn: 0,
        },
        SessionEvent::Reasoning {
            text: "a".repeat(400 * 1024),
        },
        SessionEvent::Reasoning {
            text: "b".repeat(400 * 1024),
        },
        SessionEvent::AssistantMessage {
            text: "the middle contains the reply".into(),
            thinking: Some("c".repeat(300 * 1024)),
        },
        SessionEvent::ModelStepTiming {
            turn: 1,
            step: 0,
            total_ms: 9_000,
            ttft_ms: None,
            decode_ms: None,
            reasoning_ms: None,
            response_ms: None,
            prepare_ms: None,
            headers_ms: None,
            request_bytes: None,
        },
    ]
    .into_iter()
    .enumerate()
    {
        rt.block_on(store.append(SessionLogEntry {
            id: EventId::new(),
            session: sid,
            ts: 1000 + index as u64,
            prev_hash: None,
            event,
        }))
        .expect("append");
    }
    let view = pump(&reader);
    let turn = view
        .rows
        .iter()
        .find_map(|row| match row {
            TrajectoryRow::Turn(turn) => Some(turn),
            _ => None,
        })
        .expect("a turn row");
    reader.request_detail(&drill_of(turn));
    let detail = pump_detail(&reader, &turn.key);
    let (index, record) = detail
        .records
        .iter()
        .enumerate()
        .find(|(_, record)| record.kind == TrajectoryRecordKind::Model)
        .expect("a model call");
    assert!(record.body_deferred);
    reader.request_record(&turn.key, index);
    let resolved = (0..200)
        .find_map(|_| {
            sleep(Duration::from_millis(10));
            match reader.record(&turn.key, index) {
                RecordBodyRead::Pending => None,
                RecordBodyRead::Ready(record) => Some(record),
                RecordBodyRead::Unavailable => panic!("the record body must be readable"),
            }
        })
        .expect("deferred model record");
    assert_eq!(
        resolved.output.as_deref(),
        Some("the middle contains the reply")
    );
}

/// A window that moves past the drilled turn does not take the records with it:
/// the detail was read from the bytes the drill captured.
#[test]
fn test_detail_survives_disk_eviction() {
    let (_store, reader, _sid, _history, _root) = disk_reader_at(400);
    let view = pump(&reader);
    let oldest = view
        .rows
        .iter()
        .find_map(|row| match row {
            TrajectoryRow::Turn(turn) => Some(turn.clone()),
            _ => None,
        })
        .expect("a turn row");
    reader.request_detail(&drill_of(&oldest));
    let ready = pump_detail(&reader, &oldest.key);
    assert_eq!(ready.state, TrajectoryDetailState::Ready);

    for _ in 0..3 {
        reader.load_older();
        drop(pump(&reader));
    }
    let after = reader.detail(&oldest.key);
    assert_eq!(
        after.state,
        TrajectoryDetailState::Ready,
        "the records are still in hand after the window moved: {:?}",
        after.state
    );
    assert_eq!(after.turn.as_ref().map(|turn| turn.n), Some(oldest.n));
}

/// A resident reader answers a drill from the history it holds, and keeps
/// answering it: the same request is not re-read on every draw, and the view it
/// answers with is the one it built rather than a fresh fold.
#[test]
fn test_detail_keeps_its_answer() {
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let sid = SessionId::new();
    let rt = Runtime::new().expect("test runtime");
    for i in 0..3u64 {
        rt.block_on(store.append(SessionLogEntry {
            id: EventId::new(),
            session: sid,
            ts: i * 1000,
            prev_hash: None,
            event: SessionEvent::UserInput {
                text: format!("prompt {i}"),
            },
        }))
        .expect("append");
    }
    let (reader, history) = reader_of(&store, sid);
    let view = pump(&reader);
    let turn = view
        .rows
        .iter()
        .find_map(|row| match row {
            TrajectoryRow::Turn(turn) => Some(turn.clone()),
            _ => None,
        })
        .expect("a turn row");

    let (_, _, reads_before) = history.read_stats();
    reader.request_detail(&drill_of(&turn));
    let first = reader.detail(&turn.key);
    assert_eq!(first.state, TrajectoryDetailState::Ready);
    let (_, _, reads_after_first) = history.read_stats();

    for _ in 0..50 {
        reader.request_detail(&drill_of(&turn));
        let detail = reader.detail(&turn.key);
        assert_eq!(
            detail.state,
            TrajectoryDetailState::Ready,
            "a resident detail stays ready rather than being reported stale"
        );
        assert_eq!(detail.turn.as_ref().map(|turn| turn.n), Some(turn.n));
        assert!(
            Arc::ptr_eq(&first, &detail),
            "the cached view is served, not folded again"
        );
    }
    let (_, _, reads_after) = history.read_stats();
    assert_eq!(
        reads_after_first, reads_after,
        "and answering it reads nothing"
    );
    let _ = reads_before;
}

/// A draw serves the detail it holds: once the records are in hand, asking for
/// them again reads nothing, however many frames go by.
#[test]
fn test_detail_draw_reads_nothing() {
    let (_store, reader, _sid, history, _root) = disk_reader_at(4);
    let view = pump(&reader);
    let turn = view
        .rows
        .iter()
        .find_map(|row| match row {
            TrajectoryRow::Turn(turn) => Some(turn.clone()),
            _ => None,
        })
        .expect("a turn row");
    reader.request_detail(&drill_of(&turn));
    drop(pump_detail(&reader, &turn.key));

    let (_, reads_before, bytes_before) = history.read_stats();
    for _ in 0..1000 {
        reader.request_detail(&drill_of(&turn));
        drop(reader.detail(&turn.key));
    }
    let (_, reads_after, bytes_after) = history.read_stats();
    assert_eq!(
        (reads_before, bytes_before),
        (reads_after, bytes_after),
        "a completed detail is served from the cache, not read again"
    );
}

/// An anchor whose bytes no longer hold the event the key names is refused: a
/// log rewritten under the drill must not answer with another turn's records.
#[test]
fn test_detail_stale_anchor_refused() {
    let (store, reader, sid, _history, root) = disk_reader_at(4);
    let view = pump(&reader);
    let turn = view
        .rows
        .iter()
        .find_map(|row| match row {
            TrajectoryRow::Turn(turn) => Some(turn.clone()),
            _ => None,
        })
        .expect("a turn row");

    // The log is replaced under the anchor the drill would capture: same shape,
    // different events.
    let mut body = String::new();
    for i in 0..4u64 {
        let entry = SessionLogEntry {
            id: EventId::new(),
            session: sid,
            ts: i * 1000,
            prev_hash: None,
            event: SessionEvent::UserInput {
                text: format!("other {i}"),
            },
        };
        body.push_str(&serde_json::to_string(&entry).expect("serialize"));
        body.push('\n');
    }
    write(root.join(sid.to_string()).join("log.jsonl"), body).expect("rewrite the log");
    store.reset_trajectory(sid);

    reader.request_detail(&drill_of(&turn));
    let detail = pump_detail(&reader, &turn.key);
    assert_eq!(
        detail.state,
        TrajectoryDetailState::Stale,
        "the bytes no longer describe the turn the key names"
    );
    assert!(
        detail.records.is_empty(),
        "and no other turn's records are served"
    );
}

/// A window that moves while a detail read is in flight does not affect it: the
/// bytes were captured when the drill asked, and the answer carries the turn
/// the drill named.
#[test]
fn test_detail_in_flight_eviction() {
    let root = temp_dir().join(format!("houyi_detail_gate_{}_{}", SessionId::new(), id()));
    create_dir_all(&root).expect("create temp root");
    let (backend, entered_rx, release_tx) = gated_range_backend(root);
    let store = Arc::new(SessionStore::new(Box::new(backend)));
    let sid = SessionId::new();
    let rt = Runtime::new().expect("test runtime");
    for i in 0..300u64 {
        rt.block_on(store.append(SessionLogEntry {
            id: EventId::new(),
            session: sid,
            ts: i * 1000,
            prev_hash: None,
            event: SessionEvent::UserInput {
                text: format!("prompt {i}"),
            },
        }))
        .expect("append");
    }
    let (reader, _history) = reader_of(&store, sid);
    let view = pump(&reader);
    let oldest = view
        .rows
        .iter()
        .find_map(|row| match row {
            TrajectoryRow::Turn(turn) => Some(turn.clone()),
            _ => None,
        })
        .expect("a turn row");

    reader.request_detail(&drill_of(&oldest));
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the detail read starts");
    // The window walks away while the read is in flight.
    reader.load_older();
    drop(pump(&reader));
    drop(release_tx);

    let detail = pump_detail(&reader, &oldest.key);
    assert_eq!(
        detail.state,
        TrajectoryDetailState::Ready,
        "the read finishes against the bytes it captured"
    );
    assert_eq!(
        detail.turn.as_ref().map(|turn| turn.n),
        Some(oldest.n),
        "and answers for the turn the drill named"
    );
}

fn nested_return_ev(id: &SessionId, summary: &str, calls: u32) -> SessionEvent {
    SessionEvent::SubagentReturn {
        child_session_id: id.to_string(),
        status: "completed".into(),
        summary: summary.into(),
        result_ref: id.to_string(),
        input_tokens: 0,
        output_tokens: 0,
        cache_read_input_tokens: 0,
        cache_write_input_tokens: 0,
        reasoning_tokens: 0,
        input_reported: false,
        cache_read_reported: false,
        cache_write_reported: false,
        tool_calls: calls,
        tool_failures: 0,
        duration_ms: 100,
        ledger_measured: true,
        orphaned: false,
        cut_axis: None,
        soft_wrapped: None,
        wrap_rescued: None,
        effective_tokens: None,
    }
}

fn seed_nested_sessions(
    store: &Arc<SessionStore>,
    parent_sid: SessionId,
    child_sid: SessionId,
    grandchild_sid: SessionId,
) {
    let rt = Runtime::new().expect("test runtime");
    let append = |sid: SessionId, ts: u64, event: SessionEvent| {
        rt.block_on(store.append(SessionLogEntry {
            id: EventId::new(),
            session: sid,
            ts,
            prev_hash: None,
            event,
        }))
        .expect("append");
    };
    let spawn_ev = |id: &SessionId, summary: &str| SessionEvent::SubagentSpawn {
        child_session_id: id.to_string(),
        subagent_type: "explore".into(),
        prompt_summary: summary.into(),
        isolation: String::new(),
        policy: String::new(),
        trigger_source: String::new(),
        run_in_background: false,
    };

    append(
        parent_sid,
        10,
        SessionEvent::UserInput {
            text: "root".into(),
        },
    );
    append(parent_sid, 20, spawn_ev(&child_sid, "first pass"));
    append(parent_sid, 30, nested_return_ev(&child_sid, "first ok", 1));
    append(parent_sid, 40, spawn_ev(&child_sid, "send_message"));
    append(parent_sid, 50, nested_return_ev(&child_sid, "second ok", 2));

    append(
        child_sid,
        22,
        SessionEvent::UserInput {
            text: "leg one".into(),
        },
    );
    append(
        child_sid,
        24,
        SessionEvent::ToolCall {
            call_id: "c1".into(),
            tool: "read".into(),
            input: serde_json::json!({"path": "a.rs"}),
        },
    );
    append(
        child_sid,
        26,
        SessionEvent::tool_result("c1", serde_json::json!({"output": "child leg one"})),
    );
    append(
        child_sid,
        42,
        SessionEvent::UserInput {
            text: "leg two".into(),
        },
    );
    append(child_sid, 44, spawn_ev(&grandchild_sid, "nested check"));
    append(
        child_sid,
        48,
        nested_return_ev(&grandchild_sid, "nested ok", 1),
    );

    append(
        grandchild_sid,
        45,
        SessionEvent::UserInput {
            text: "grandchild task".into(),
        },
    );
    append(
        grandchild_sid,
        46,
        SessionEvent::ToolCall {
            call_id: "gc1".into(),
            tool: "bash".into(),
            input: serde_json::json!({"command": "echo hi"}),
        },
    );
    append(
        grandchild_sid,
        47,
        SessionEvent::tool_result("gc1", serde_json::json!({"stdout": "grandchild ok"})),
    );
}

#[test]
fn test_child_drill_reads_nested() {
    let (store, reader, parent_sid, _history, root) = disk_reader_at(0);
    let child_sid = SessionId::new();
    let grandchild_sid = SessionId::new();
    seed_nested_sessions(&store, parent_sid, child_sid, grandchild_sid);

    let parent_view = pump(&reader);
    let parent_turn = match &parent_view.rows[0] {
        TrajectoryRow::Turn(turn) => turn.clone(),
        _ => panic!("expected parent turn"),
    };
    reader.request_detail(&drill_of(&parent_turn));
    let parent_detail = pump_detail(&reader, &parent_turn.key);
    let agents: Vec<_> = parent_detail
        .records
        .iter()
        .filter(|r| r.kind == TrajectoryRecordKind::Agent)
        .collect();
    assert_eq!(agents.len(), 2);
    let d1 = agents[0]
        .child_delegation
        .as_ref()
        .expect("first delegation");
    let d2 = agents[1]
        .child_delegation
        .as_ref()
        .expect("second delegation");
    assert_eq!(d1.turn_number, 1);
    assert_eq!(d2.turn_number, 2);

    assert!(
        reader
            .child_trajectory(&SessionId::new().to_string())
            .is_none()
    );
    let child_log = reader
        .child_trajectory(&d2.session_id)
        .expect("child trajectory opens");
    for _ in 0..400 {
        if child_log.trajectory().state == TrajectoryViewState::Ready {
            break;
        }
        reader.poll_ready();
        sleep(Duration::from_millis(5));
    }
    let child_view = child_log.trajectory();
    assert_eq!(child_view.rows.len(), 2);
    let child_t2 = match &child_view.rows[1] {
        TrajectoryRow::Turn(turn) => turn.clone(),
        _ => panic!("expected child turn 2"),
    };
    let child_drill = TrajectoryDrill {
        key: child_t2.key.clone(),
        number: child_t2.n,
        history_generation: child_view.history_generation,
    };
    child_log.request_detail(&child_drill);
    for _ in 0..400 {
        if child_log.detail(&child_t2.key).state == TrajectoryDetailState::Ready {
            break;
        }
        reader.poll_ready();
        sleep(Duration::from_millis(5));
    }
    let child_detail = child_log.detail(&child_t2.key);
    let gc_agent = child_detail
        .records
        .iter()
        .find(|r| r.kind == TrajectoryRecordKind::Agent)
        .expect("nested grandchild row");
    let gc_id = gc_agent
        .child_delegation
        .as_ref()
        .expect("nested delegation")
        .session_id
        .clone();
    let gc_log = child_log
        .child_trajectory(&gc_id)
        .expect("grandchild trajectory opens");
    for _ in 0..400 {
        if gc_log.trajectory().state == TrajectoryViewState::Ready {
            break;
        }
        reader.poll_ready();
        sleep(Duration::from_millis(5));
    }
    let gc_view = gc_log.trajectory();
    assert_eq!(gc_view.rows.len(), 1);
    drop(remove_dir_all(root));
}

/// Reopening children keeps at most eight readers: the least recently opened
/// is dropped first, and reopening a cached child moves it to the newest end
/// instead of building a second reader for it.
#[test]
fn test_child_readers_stay_bounded() {
    let (store, reader, _parent, _history, root) = disk_reader_at(0);
    let rt = Runtime::new().expect("test runtime");
    let children: Vec<SessionId> = (0..9).map(|_| SessionId::new()).collect();
    for (i, child) in children.iter().enumerate() {
        rt.block_on(store.append(SessionLogEntry {
            id: EventId::new(),
            session: *child,
            ts: i as u64,
            prev_hash: None,
            event: SessionEvent::UserInput {
                text: format!("child {i}"),
            },
        }))
        .expect("append");
    }
    let ids: Vec<String> = children.iter().map(ToString::to_string).collect();
    let first = reader.child_trajectory(&ids[0]).expect("first child opens");
    for id in &ids[1..8] {
        assert!(reader.child_trajectory(id).is_some());
    }
    let again = reader.child_trajectory(&ids[0]).expect("reopened");
    assert!(Arc::ptr_eq(&first, &again), "a cached child is reused");
    assert!(reader.child_trajectory(&ids[8]).is_some());
    let cached = reader.cached_children();
    assert_eq!(cached.len(), 8, "the cache holds eight readers");
    assert!(!cached.contains(&ids[1]), "the least recently opened left");
    assert_eq!(cached.last(), Some(&ids[8]), "the newest is last");
    assert!(cached.contains(&ids[0]), "the reopened child stayed");
    drop(remove_dir_all(root));
}

/// A child session this process never loaded opens numbered from its first
/// prompt. Its log begins with the record naming the parent, which belongs to
/// no turn: counting it made the head claim one more turn than the page held,
/// so the window reported a hidden turn before its first row and the child's
/// first turn could never be found.
#[test]
fn test_unloaded_child_numbers_turns() {
    let (store, _reader, parent_sid, _history, root) = disk_reader_at(0);
    let child_sid = SessionId::new();
    let rt = Runtime::new().expect("test runtime");
    let append = |sid: SessionId, ts: u64, event: SessionEvent| {
        rt.block_on(store.append(SessionLogEntry {
            id: EventId::new(),
            session: sid,
            ts,
            prev_hash: None,
            event,
        }))
        .expect("append");
    };
    append(
        parent_sid,
        10,
        SessionEvent::UserInput {
            text: "root".into(),
        },
    );
    append(parent_sid, 30, nested_return_ev(&child_sid, "done", 1));
    append(
        child_sid,
        20,
        SessionEvent::ChildDelegated {
            parent_session_id: parent_sid.to_string(),
            subagent_type: "general-purpose".into(),
        },
    );
    for (ts, text) in [(21, "leg one"), (25, "leg two")] {
        append(child_sid, ts, SessionEvent::UserInput { text: text.into() });
    }
    drop(store);

    let reopened = Arc::new(SessionStore::new(Box::new(
        LocalFileBackend::new(root.clone()).with_sync_policy(SyncPolicy::None),
    )));
    rt.block_on(reopened.restore_trajectory(parent_sid))
        .expect("restore the parent");
    let (reader, _history) = reader_of(&reopened, parent_sid);
    let child_log = reader
        .child_trajectory(&child_sid.to_string())
        .expect("child trajectory opens");
    for _ in 0..400 {
        if child_log.trajectory().state == TrajectoryViewState::Ready {
            break;
        }
        child_log.poll_ready();
        sleep(Duration::from_millis(5));
    }
    let view = child_log.trajectory();
    let numbers: Vec<usize> = view
        .rows
        .iter()
        .filter_map(|row| match row {
            TrajectoryRow::Turn(turn) => Some(turn.n),
            _ => None,
        })
        .collect();
    assert_eq!(numbers, vec![1, 2], "the child's prompts are its turns");
    assert_eq!(view.total_turns, 2);
    assert_eq!(view.hidden_turns, 0, "nothing sits before the first turn");
    drop(remove_dir_all(root));
}
