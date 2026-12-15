//! Tests for this module.

use super::*;
use crate::turn_events::TurnStreamEvent;
use agent_event::{
    MemoryChangeCausality as AgentCausality, MemoryChangeOrigin as AgentOrigin,
    MemoryOperation as AgentOperation,
};
use houyicoder_context::MemoryChangeId;
use std::sync::mpsc::channel;
use std::thread::spawn;

fn line(text: &str) -> FrontendEvent {
    FrontendEvent::SystemLine {
        text: text.to_string(),
    }
}

fn durable(id: &str, payloads: Vec<FrontendEvent>) -> EntryPayloads {
    EntryPayloads {
        event_id: DurableEventId(id.to_string()),
        payloads,
    }
}

fn status(agent_id: &str, turn: u32) -> FrontendEvent {
    FrontendEvent::AgentStatus {
        agent_id: agent_id.to_string(),
        subagent_type: "explore".to_string(),
        description: String::new(),
        backend: None,
        turn,
        tokens: 0,
        tool_uses: 0,
        last_activity: None,
        completed: None,
        foreground: false,
    }
}

/// A batch of entries read from a position, reporting where they end.
fn batch(
    from: TrajectoryPosition,
    entries: Vec<EntryPayloads>,
    walk_finished: bool,
) -> DurableBatch {
    DurableBatch {
        next: TrajectoryPosition {
            index: from.index + entries.len(),
            byte_offset: None,
        },
        entries,
        walk_finished,
    }
}

/// A loaded batch that reports the log's end after the entries it carries.
fn loaded(from: TrajectoryPosition, entries: Vec<EntryPayloads>) -> DurableBatch {
    batch(from, entries, true)
}

/// Sequence one batch of a log that ends with it.
fn available(sequencer: &EventSequencer, entries: Vec<EntryPayloads>) -> Vec<EventEnvelope> {
    sequencer.sequence_available(|from| loaded(from, entries)).0
}

/// Replay a history delivered as one batch that reaches its end.
fn replay_all(
    sequencer: &EventSequencer,
    last: Option<EventSeq>,
    entries: Vec<EntryPayloads>,
) -> Vec<EventEnvelope> {
    let mut plan = sequencer.begin_replay(last, None);
    sequencer
        .next_replay_batch(&mut plan, |from| loaded(from, entries))
        .0
}

#[test]
fn test_durable_precedes_preview() {
    let sequencer = EventSequencer::new();
    sequencer.enqueue_ephemeral(line("delta"));

    let frames = available(
        &sequencer,
        vec![durable("e1", vec![line("user"), line("commit")])],
    );

    assert_eq!(frames[0].seq, EventSeq(0));
    assert_eq!(frames[1].seq, EventSeq(1));
    assert_eq!(frames[2].seq, EventSeq(2));
}

#[test]
fn test_identity_rides_envelope() {
    // Every payload one entry maps to carries that entry's
    // identity, while a runtime push with no log entry carries none,
    // so a consumer can tell durable rows from local ones.
    let sequencer = EventSequencer::new();
    let frames = available(
        &sequencer,
        vec![durable("e1", vec![line("user"), line("commit")])],
    );
    assert_eq!(
        frames[0].event_id.as_ref().map(|id| &id.0),
        Some(&"e1".to_string())
    );
    assert_eq!(frames[1].event_id, frames[0].event_id);

    sequencer.enqueue_reliable(line("notice"));
    let pending = sequencer.sequence_pending_for_test();
    assert_eq!(pending[0].event_id, None);
}

#[test]
fn test_replay_preserves_identity() {
    // A reconnect replays retained envelopes; the durable identity must
    // survive retention so the resumed consumer lands on the same rows.
    let sequencer = EventSequencer::new();
    available(&sequencer, vec![durable("e1", vec![line("user")])]);
    sequencer.enqueue_reliable(line("notice"));
    drop(sequencer.sequence_pending_for_test());

    let replay = sequencer.reliable_after(None);
    assert_eq!(replay.len(), 2);
    assert_eq!(
        replay[0].event_id.as_ref().map(|id| &id.0),
        Some(&"e1".to_string())
    );
    assert_eq!(replay[1].event_id, None);
}

/// The payload bytes of every frame the window tests push, chosen so a small
/// budget is reached in a few frames.
const PUSH_BYTES: usize = 400;

/// The window budget those tests run with: two pushed frames fit it and a
/// third does not.
const TEST_WINDOW_BYTES: usize = 1024;

/// A sequencer whose window has already dropped its oldest frames, with no
/// client cursor: four durable entries were loaded, and their size left the
/// window holding the newest two. Every frame here traces back to the log, so
/// what the window dropped can be read out of the log again.
fn trimmed_sequencer() -> EventSequencer {
    let sequencer = EventSequencer::with_window(TEST_WINDOW_BYTES);
    available(
        &sequencer,
        (0..4)
            .map(|index| durable(&format!("e{index}"), vec![line(&"p".repeat(PUSH_BYTES))]))
            .collect(),
    );
    sequencer
}

#[test]
fn test_window_drops_oldest_frames() {
    // Retention is bounded by the bytes the frames carry, not by how many
    // were pushed: a session of any length keeps a window of the same size,
    // holding the newest frames.
    let sequencer = EventSequencer::with_window(TEST_WINDOW_BYTES);
    let mut pushed = Vec::new();
    for _ in 0..20 {
        pushed.push(sequencer.sequence_reliable(line(&"p".repeat(PUSH_BYTES))));
    }

    let retained = sequencer.reliable_after(None);
    assert_eq!(retained.len(), 2, "a window holds what fits its budget");
    assert_eq!(retained[1].seq, pushed[19].seq, "the newest frame is kept");
    assert_eq!(
        retained[0].seq, pushed[18].seq,
        "retention follows the tail"
    );
}

#[test]
fn test_window_keeps_oversized_frame() {
    // The newest frame stays whatever it holds, because the window exists to
    // answer a reconnect and an empty one answers nothing.
    let sequencer = EventSequencer::with_window(TEST_WINDOW_BYTES);
    let oversized = sequencer.sequence_reliable(line(&"p".repeat(4 * TEST_WINDOW_BYTES)));

    let retained = sequencer.reliable_after(None);
    assert_eq!(retained.len(), 1, "one frame outlives the budget it breaks");
    assert_eq!(retained[0].seq, oversized.seq);
}

#[test]
fn test_replay_sends_missed_frames() {
    // A cursor the window still covers is answered from memory. The durable
    // entry this round loads is the size of the frames pushed before it, so
    // adding it to the window evicts the oldest frame the cursor is missing:
    // a delta read back out of the window afterwards would lose that frame,
    // and taking it before the load is what keeps the reconnect whole.
    let sequencer = trimmed_sequencer();
    let filler = "p".repeat(PUSH_BYTES);
    let mut asked = None;
    let mut plan = sequencer.begin_replay(Some(EventSeq(1)), None);
    let (replay, _) = sequencer.next_replay_batch(&mut plan, |from| {
        asked = Some(from);
        loaded(from, vec![durable("e2", vec![line(&filler)])])
    });

    let seqs: Vec<u64> = replay.iter().map(|frame| frame.seq.0).collect();
    assert_eq!(
        asked.map(|position| position.index),
        Some(4),
        "the durable cursor is read where it stands"
    );
    assert_eq!(seqs, vec![2, 3, 4], "the delta plus the loaded entry");
}

#[test]
fn test_replay_rereads_below_window() {
    // A cursor below the window floor names a frame that was dropped, so the
    // delta cannot come from memory: the log is sequenced again from its
    // start, which is the history the window was trimmed against.
    let sequencer = trimmed_sequencer();
    let mut asked = None;
    let mut plan = sequencer.begin_replay(Some(EventSeq(0)), None);
    let (replay, _) = sequencer.next_replay_batch(&mut plan, |from| {
        asked = Some(from);
        loaded(
            from,
            vec![durable("e9", vec![line("from-log"), line("and-more")])],
        )
    });

    let seqs: Vec<u64> = replay.iter().map(|frame| frame.seq.0).collect();
    assert_eq!(
        asked.map(|position| position.index),
        Some(0),
        "the whole log is read again"
    );
    assert_eq!(seqs, vec![4, 5], "every entry comes back, in log order");
}

#[test]
fn test_replay_starts_at_base() {
    // A client with no cursor has seen nothing, so the walk begins at the
    // oldest record the session holds in memory: the records below it reach the
    // client from its own read of the log, and pushing them would send rows it
    // releases as they arrive.
    let sequencer = trimmed_sequencer();
    let mut asked = None;
    let mut plan = sequencer.begin_replay(None, Some(6));
    let (replay, _) = sequencer.next_replay_batch(&mut plan, |from| {
        asked = Some(from);
        loaded(from, vec![durable("e9", vec![line("from-log")])])
    });

    assert_eq!(
        asked.map(|position| position.index),
        Some(6),
        "the walk starts at the base the caller named"
    );
    assert_eq!(replay.len(), 1);
    assert_eq!(replay[0].seq, EventSeq(4));

    // A base nothing can name -- a session with no record, a log that could not
    // be read -- starts the walk at the head, which is the only position left
    // that the walk can resolve on its own.
    let sequencer = trimmed_sequencer();
    let mut asked = None;
    let mut plan = sequencer.begin_replay(None, None);
    sequencer.next_replay_batch(&mut plan, |from| {
        asked = Some(from);
        loaded(from, vec![durable("e9", vec![line("from-log")])])
    });

    assert_eq!(
        asked.map(|position| position.index),
        Some(0),
        "an unnamed base falls back to the head of the history"
    );
}

#[test]
fn test_replay_orders_batches() {
    // A history longer than one batch is walked in further batches: each
    // batch's frames come back before the next batch is read, and the frames
    // only memory holds are sequenced after the log's last batch, so a client
    // reading along never sees a runtime frame ahead of the log it followed.
    let sequencer = EventSequencer::new();
    sequencer.sequence_reliable(line("notice"));
    let mut plan = sequencer.begin_replay(None, None);
    let mut batches = [
        (vec![durable("e1", vec![line("first")])], false),
        (vec![durable("e2", vec![line("second")])], true),
    ]
    .into_iter();

    let (first, complete) = sequencer.next_replay_batch(&mut plan, |from| {
        let (entries, walk_finished) = batches.next().expect("a batch");
        batch(from, entries, walk_finished)
    });
    assert!(!complete, "a batch short of the history's end leaves more");
    let seqs: Vec<u64> = first.iter().map(|frame| frame.seq.0).collect();
    assert_eq!(seqs, vec![1], "the batch alone, the held frame held back");

    let (second, complete) = sequencer.next_replay_batch(&mut plan, |from| {
        let (entries, walk_finished) = batches.next().expect("a batch");
        batch(from, entries, walk_finished)
    });
    assert!(complete, "the history's last batch ends the replay");
    let seqs: Vec<u64> = second.iter().map(|frame| frame.seq.0).collect();
    assert_eq!(seqs, vec![2, 3], "the last entry, then the held frame");
}

#[test]
fn test_batches_resume_reported_position() {
    // A history longer than one batch is walked in rounds, and a round starts
    // where the round before it stopped. Both readers of the durable log take
    // that position from the batch: it carries the byte position the log was
    // read to, so the next round seeks there instead of counting records from
    // the epoch's start for every round of the walk.
    let after_first = TrajectoryPosition {
        index: 1,
        byte_offset: Some(2048),
    };
    let after_last = TrajectoryPosition {
        index: 2,
        byte_offset: Some(4096),
    };

    let sequencer = EventSequencer::new();
    let mut asked = Vec::new();
    let mut rounds = positioned_batches().into_iter();
    let (_, walk_finished) = sequencer.sequence_available(|from| {
        asked.push(from);
        rounds.next().expect("a batch")
    });
    assert!(
        !walk_finished,
        "a batch short of the end leaves more rounds"
    );
    let (_, walk_finished) = sequencer.sequence_available(|from| {
        asked.push(from);
        rounds.next().expect("a batch")
    });
    assert!(walk_finished);
    // A read after the walk starts where the finished batch stopped, so a
    // later flush reads what arrived since rather than the history again.
    sequencer.sequence_available(|from| {
        asked.push(from);
        batch(from, Vec::new(), true)
    });
    assert_eq!(
        asked,
        vec![TrajectoryPosition::start(), after_first, after_last],
        "each round resumes where the batch before it stopped"
    );

    let mut asked = Vec::new();
    let mut rounds = positioned_batches().into_iter();
    let mut plan = sequencer.begin_replay(None, None);
    let (_, complete) = sequencer.next_replay_batch(&mut plan, |from| {
        asked.push(from);
        rounds.next().expect("a batch")
    });
    assert!(!complete, "a batch short of the end leaves more rounds");
    let (_, complete) = sequencer.next_replay_batch(&mut plan, |from| {
        asked.push(from);
        rounds.next().expect("a batch")
    });
    assert!(complete);
    assert_eq!(
        asked,
        vec![TrajectoryPosition::start(), after_first],
        "a replay resumes where its batch stopped too"
    );
}

/// The two batches of a history last read at a byte position, which the round
/// after them resumes from.
fn positioned_batches() -> [DurableBatch; 2] {
    [
        DurableBatch {
            entries: vec![durable("e1", vec![line("first")])],
            next: TrajectoryPosition {
                index: 1,
                byte_offset: Some(2048),
            },
            walk_finished: false,
        },
        DurableBatch {
            entries: vec![durable("e2", vec![line("second")])],
            next: TrajectoryPosition {
                index: 2,
                byte_offset: Some(4096),
            },
            walk_finished: true,
        },
    ]
}

#[test]
fn test_sequence_defers_pending() {
    // A producer's event pushed while the log is still being walked waits
    // behind it: the batch that does not end the walk sequences nothing
    // pending, so a log's records keep their order ahead of what a producer
    // pushed at runtime.
    let sequencer = EventSequencer::new();
    sequencer.enqueue_reliable(line("notice"));
    let (first, walk_finished) = sequencer
        .sequence_available(|from| batch(from, vec![durable("e1", vec![line("first")])], false));
    assert_eq!(first.len(), 1, "the batch's own record alone");
    assert!(!walk_finished);

    let (second, walk_finished) =
        sequencer.sequence_available(|from| batch(from, Vec::new(), true));
    assert!(walk_finished);
    assert!(matches!(
        &second[0].payload,
        FrontendEvent::SystemLine { text } if text == "notice"
    ));
}

/// A notice, a memory change and a live status are pushed by producers at
/// runtime, so no log entry produced them and a client attaching without a
/// cursor cannot be answered from the log alone. Sequencing that log fills the
/// window, so a frame lifted after it has been dropped is a frame no one
/// receives.
#[test]
fn test_replay_keeps_runtime_frames() {
    let sequencer = EventSequencer::with_window(TEST_WINDOW_BYTES);
    sequencer.sequence_reliable(line("notice"));
    let change_id = MemoryChangeId::new();
    EventHandler::<MemoryChangedEvent>::handle(
        &sequencer,
        MemoryChangedEvent {
            id: change_id,
            origin: AgentOrigin::AutoMemory,
            causality: AgentCausality::ThisTurn,
            changes: Vec::new(),
        },
    );
    drop(sequencer.sequence_pending_for_test());
    sequencer.sequence_reliable(status("child", 1));

    let replay = replay_all(
        &sequencer,
        None,
        vec![durable(
            "e1",
            vec![line(&"p".repeat(4 * TEST_WINDOW_BYTES))],
        )],
    );

    assert!(
        replay.iter().any(
            |frame| matches!(&frame.payload, FrontendEvent::SystemLine { text } if text == "notice")
        ),
        "a runtime notice is held here and nowhere else"
    );
    assert!(
        replay
            .iter()
            .any(|frame| matches!(&frame.payload, FrontendEvent::MemoryChanged { id, .. } if id.0 == change_id.to_string())),
        "a memory change notice is held here and nowhere else"
    );
    assert!(
        replay
            .iter()
            .any(|frame| matches!(&frame.payload, FrontendEvent::AgentStatus { agent_id, .. } if agent_id == "child")),
        "the newest status of an agent outlives the window"
    );
    assert_eq!(replay.len(), 4, "the log entry and the three held frames");
}

/// The same log entry read twice carries the same identity, so a window that
/// kept the first copy beside the second would hold that entry twice and spend
/// the budget of a frame it already has.
#[test]
fn test_reread_replaces_retained_frames() {
    let sequencer = EventSequencer::with_window(TEST_WINDOW_BYTES);
    available(&sequencer, vec![durable("e1", vec![line("first")])]);
    replay_all(&sequencer, None, vec![durable("e1", vec![line("first")])]);

    let retained = sequencer.reliable_after(None);
    let identities: Vec<&str> = retained
        .iter()
        .filter_map(|frame| frame.event_id.as_ref().map(|id| id.0.as_str()))
        .collect();
    assert_eq!(identities, vec!["e1"], "the re-read replaces the copy");
}

#[test]
fn test_replay_resumes_after_seq() {
    let sequencer = EventSequencer::new();
    let first = sequencer.sequence_reliable(line("first"));
    let second = sequencer.sequence_reliable(line("second"));
    let replay = sequencer.reliable_after(Some(first.seq));

    assert_eq!(replay.len(), 1);
    assert_eq!(replay[0].seq, second.seq);
}

#[test]
fn test_memory_event_carries_fields() {
    let sequencer = EventSequencer::new();
    let id = MemoryChangeId::new();
    EventHandler::<MemoryChangedEvent>::handle(
        &sequencer,
        MemoryChangedEvent {
            id,
            origin: AgentOrigin::AutoDream,
            causality: AgentCausality::PreviousTurn,
            changes: vec![
                agent_event::MemoryChange {
                    key: "build-gate".into(),
                    operation: AgentOperation::Promoted,
                    scope: MemoryScope::Project,
                },
                agent_event::MemoryChange {
                    key: "tone".into(),
                    operation: AgentOperation::Updated,
                    scope: MemoryScope::User,
                },
                agent_event::MemoryChange {
                    key: "ledger".into(),
                    operation: AgentOperation::Created,
                    scope: MemoryScope::Auto,
                },
            ],
        },
    );
    let pending = sequencer.sequence_pending_for_test();
    assert!(matches!(
        &pending[0].payload,
        FrontendEvent::MemoryChanged { id: changed_id, origin: MemoryChangeOrigin::AutoDream, causality, changes }
            if changed_id.0 == id.to_string()
                && *causality == MemoryChangeCausality::PreviousTurn
                && changes[0].operation == MemoryOperation::Promoted
                && changes[0].scope == MemoryChangeScope::Project
                && changes[1].scope == MemoryChangeScope::User
                && changes[2].scope == MemoryChangeScope::Auto
    ));
}

#[test]
fn test_tool_event_carries_progress() {
    let sequencer = EventSequencer::new();
    EventHandler::<ToolExecutionEvent>::handle(
        &sequencer,
        ToolExecutionEvent::Progress {
            call_id: "call-1".into(),
            elapsed_secs: 3,
            timeout_secs: Some(120),
            tail: vec!["3 of 50".into()],
        },
    );
    let pending = sequencer.sequence_pending_for_test();
    assert!(matches!(
        &pending[0].payload,
        FrontendEvent::Acpx { notification }
            if notification.method == AcpxMethod::ToolProgress
                && notification.params.get("timeout_secs") == Some(&serde_json::json!(120))
                && notification.params.get("tail") == Some(&serde_json::json!(["3 of 50"]))
    ));
}

#[test]
fn test_notice_event_carries_line() {
    let sequencer = EventSequencer::new();
    EventHandler::<UserNoticeEvent>::handle(
        &sequencer,
        UserNoticeEvent {
            message: "check config".into(),
        },
    );
    let pending = sequencer.sequence_pending_for_test();
    assert!(matches!(
        &pending[0].payload,
        FrontendEvent::SystemLine { text } if text == "check config"
    ));
}

/// An attach connection subscribed to the live stream receives every domain
/// the rich frontend sees, in the order the run produced them.
#[test]
fn test_live_domains_keep_order() {
    let sequencer = EventSequencer::new();
    let mut rx = sequencer.subscribe_live();
    EventHandler::<ToolExecutionEvent>::handle(
        &sequencer,
        ToolExecutionEvent::Progress {
            call_id: "call-1".into(),
            elapsed_secs: 2,
            timeout_secs: None,
            tail: vec!["half".into()],
        },
    );
    EventHandler::<UserNoticeEvent>::handle(
        &sequencer,
        UserNoticeEvent {
            message: "heads up".into(),
        },
    );

    assert!(matches!(
        rx.try_recv(),
        Ok(TurnStreamEvent::ToolProgress(
            ToolExecutionEvent::Progress { ref call_id, .. }
        )) if call_id == "call-1"
    ));
    assert_eq!(
        rx.try_recv().expect("notice reaches subscribers"),
        TurnStreamEvent::Notice(UserNoticeEvent {
            message: "heads up".into()
        })
    );
}

#[test]
fn test_runner_events_defer_sequence() {
    let sequencer = EventSequencer::new();
    EventHandler::<ResponseStreamEvent>::handle(
        &sequencer,
        ResponseStreamEvent::AssistantTextDelta {
            text: "next".into(),
        },
    );

    assert_eq!(sequencer.next_seq(), 0);
    let pending = sequencer.sequence_pending_for_test();
    assert_eq!(pending[0].seq, EventSeq(0));
}

#[test]
fn test_status_replay_keeps_latest() {
    let sequencer = EventSequencer::new();
    sequencer.enqueue_reliable(status("child", 1));
    sequencer.enqueue_reliable(status("child", 2));
    let pending = sequencer.sequence_pending_for_test();
    assert_eq!(pending.len(), 1);
    assert!(matches!(
        pending[0].payload,
        FrontendEvent::AgentStatus { turn: 2, .. }
    ));

    sequencer.enqueue_reliable(status("child", 3));
    drop(sequencer.sequence_pending_for_test());
    let replay = sequencer.reliable_after(None);
    assert_eq!(replay.len(), 1);
    assert!(matches!(
        replay[0].payload,
        FrontendEvent::AgentStatus { turn: 3, .. }
    ));
}

#[test]
fn test_status_coalescing_preserves_order() {
    let sequencer = EventSequencer::new();
    sequencer.enqueue_reliable(status("first", 1));
    sequencer.enqueue_reliable(line("middle"));
    sequencer.enqueue_reliable(status("first", 2));
    sequencer.enqueue_reliable(status("second", 1));

    let pending = sequencer.sequence_pending_for_test();
    assert!(matches!(
        &pending[0].payload,
        FrontendEvent::SystemLine { text } if text == "middle"
    ));
    assert!(matches!(
        &pending[1].payload,
        FrontendEvent::AgentStatus { agent_id, turn: 2, .. } if agent_id == "first"
    ));
    assert!(matches!(
        &pending[2].payload,
        FrontendEvent::AgentStatus { agent_id, turn: 1, .. } if agent_id == "second"
    ));
}

#[test]
fn test_snapshot_blocks_causal_delta() {
    let sequencer = EventSequencer::new();
    let sequencer_for_load = sequencer.clone();
    let (snapshot_tx, snapshot_rx) = channel();
    let (release_tx, release_rx) = channel();
    let sequencing = spawn(move || {
        sequencer_for_load.sequence_available(|from| {
            snapshot_tx.send(()).expect("snapshot entered");
            release_rx.recv().expect("snapshot released");
            loaded(
                from,
                vec![durable("e1", vec![line("user"), line("commit")])],
            )
        })
    });
    snapshot_rx.recv().expect("snapshot started");

    let producer = sequencer.clone();
    let (attempt_tx, attempt_rx) = channel();
    let enqueue = spawn(move || {
        attempt_tx.send(()).expect("enqueue attempted");
        producer.enqueue_ephemeral(line("delta"));
    });
    attempt_rx.recv().expect("producer started");
    release_tx.send(()).expect("release snapshot");

    let (durable, _) = sequencing.join().expect("sequencing thread");
    enqueue.join().expect("producer thread");
    let pending = sequencer.sequence_pending_for_test();
    assert_eq!(durable[0].seq, EventSeq(0));
    assert_eq!(durable[1].seq, EventSeq(1));
    assert_eq!(pending[0].seq, EventSeq(2));
}

/// A tool call's argument fragments ride the same ephemeral channel as text
/// and reasoning deltas, under their own method, so a live view can tell the
/// model is writing rather than stalled.
#[test]
fn test_tool_input_delta_maps() {
    let sequencer = EventSequencer::new();
    EventHandler::<ResponseStreamEvent>::handle(
        &sequencer,
        ResponseStreamEvent::ToolInputDelta {
            text: "{\"path\":".into(),
        },
    );
    let pending = sequencer.sequence_pending_for_test();
    assert_eq!(pending.len(), 1, "one notification is queued");
    match &pending[0].payload {
        FrontendEvent::Acpx { notification } => {
            assert_eq!(notification.method, AcpxMethod::LlmToolInputDelta);
            assert_eq!(notification.params["text"], "{\"path\":");
        }
        other => panic!("expected an acpx notification, got {other:?}"),
    }
}

/// The queue handler forwards every level as a reliable frame. Reliable is the
/// point: this frame is the only signal that wakes an idle session, so a
/// producer under backpressure that dropped it as a preview would leave the
/// notification with no later event to recover it.
#[test]
fn test_queue_level_is_reliable() {
    let sequencer = EventSequencer::new();
    sequencer.handle(NotificationQueueEvent {
        count: 3,
        generation: 1,
    });
    sequencer.handle(NotificationQueueEvent {
        count: 0,
        generation: 2,
    });
    let frames = sequencer.sequence_pending_for_test();
    let levels: Vec<u32> = frames
        .iter()
        .filter_map(|envelope| match &envelope.payload {
            FrontendEvent::NotificationsPending { count } => Some(*count),
            _ => None,
        })
        .collect();
    assert_eq!(levels, vec![3, 0], "every level reaches the frame stream");
    // A reliable frame is retained for a reconnect; an ephemeral preview is
    // not. Replaying from the start reads back both levels, which is only true
    // when neither was enqueued as a preview.
    let replayed = replay_all(&sequencer, None, Vec::new());
    let retained: Vec<u32> = replayed
        .into_iter()
        .filter_map(|envelope| match envelope.payload {
            FrontendEvent::NotificationsPending { count } => Some(count),
            _ => None,
        })
        .collect();
    assert_eq!(retained, vec![3, 0], "both levels survive for a reconnect");
}

/// A report older than one already applied is dropped, so a stale count can
/// never land after a fresh one. The count is read under the queue lock and
/// delivered after it is released, so the deeper level can arrive first; the
/// client must keep that one rather than the older zero that follows.
#[test]
fn test_queue_level_drops_stale() {
    let sequencer = EventSequencer::new();
    sequencer.handle(NotificationQueueEvent {
        count: 1,
        generation: 2,
    });
    sequencer.handle(NotificationQueueEvent {
        count: 0,
        generation: 1,
    });
    let frames = sequencer.sequence_pending_for_test();
    let levels: Vec<u32> = frames
        .iter()
        .filter_map(|envelope| match &envelope.payload {
            FrontendEvent::NotificationsPending { count } => Some(*count),
            _ => None,
        })
        .collect();
    assert_eq!(
        levels,
        vec![1],
        "the older report is dropped, leaving the fresh level in place"
    );
}

/// The stamp check and the append are one critical section, so any report that
/// arrives while another is being appended waits for the whole section rather
/// than slipping between a check and its append.
///
/// This is a structural assertion, not a race reproduction: the window is too
/// narrow to hit from a test, so pinning it by timing would pass whether or not
/// the two steps are separate. The handler instead holds one guard across both,
/// and a second acquisition would have to appear in review, not in a flaky test.
#[test]
fn test_queue_level_rejects_repeat() {
    let sequencer = EventSequencer::new();
    // A lower stamp arriving first is dropped, and the higher one appends once.
    sequencer.handle(NotificationQueueEvent {
        count: 0,
        generation: 1,
    });
    sequencer.handle(NotificationQueueEvent {
        count: 1,
        generation: 2,
    });
    sequencer.handle(NotificationQueueEvent {
        count: 0,
        generation: 1,
    });
    let frames = sequencer.sequence_pending_for_test();
    let levels: Vec<u32> = frames
        .iter()
        .filter_map(|envelope| match &envelope.payload {
            FrontendEvent::NotificationsPending { count } => Some(*count),
            _ => None,
        })
        .collect();
    assert_eq!(
        levels,
        vec![0, 1],
        "reports append in stamp order, and the repeated stamp is dropped"
    );
}

/// A subscriber to the live broadcast receives the same delta the sequencer
/// enqueues, and a dropped receiver auto-unsubscribes so the sequencer never
/// blocks on a stale subscriber.
#[tokio::test]
async fn test_broadcast_delivers_delta() {
    let sequencer = EventSequencer::new();
    let mut rx = sequencer.subscribe_live();
    sequencer.handle(ResponseStreamEvent::AssistantTextDelta { text: "hi".into() });
    let event = rx.recv().await.expect("delta delivered");
    assert_eq!(
        event,
        TurnStreamEvent::Response(ResponseStreamEvent::AssistantTextDelta { text: "hi".into() })
    );
    drop(rx);
    // A second delta with no subscriber is a no-op, not an error.
    sequencer.handle(ResponseStreamEvent::AssistantTextDelta { text: "lo".into() });
}
