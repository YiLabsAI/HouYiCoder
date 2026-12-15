//! Tests for this module.

use super::{QueuedInput, Runner};
use crate::agent::ToolRegistry;
use crate::agent::runner_config::RunnerConfig;
use crate::agent::{RunError, RunOutcome, RunResult};
use crate::provider::test_support::FakeProvider;
use futures::FutureExt;
use houyicoder_api::agent_event::{AgentEventHandlers, NotificationQueueEvent};
use houyicoder_async::PFut;
use houyicoder_context::{
    CheckpointId, CheckpointManifest, ContextBackend, ContextError, EventId, NotificationTopic,
    SessionId, SessionLogEntry,
};
use houyicoder_memory::InMemoryBackend;
use houyicoder_protocol::llm::Usage;
use houyicoder_session::SessionStore;
use std::future::pending;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// One reported queue level: the transition fingerprint and the depth it left.
type ReportedLevel = (u64, u32);

/// The levels a runner reported, shared with the handler that records them.
type ReportedLevels = Arc<Mutex<Vec<ReportedLevel>>>;

fn bare_runner() -> Runner {
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    Runner::new(
        store,
        Arc::new(FakeProvider::text("ok")),
        ToolRegistry::new(),
        RunnerConfig {
            model: "test".into(),
            instructions: "test".into(),
            max_turns: 5,
            max_output_tokens: 8_000,
            ..RunnerConfig::default()
        },
    )
}

/// Removing one duplicate targets its identity and leaves the other copy.
#[test]
fn test_remove_exact_id() {
    let r = bare_runner();
    let first = QueuedInput::new("same");
    let second = QueuedInput::new("same");
    r.enqueue_input(first.clone());
    r.enqueue_input(second.clone());
    r.remove_input(second.id);
    assert_eq!(r.queued_input_snapshot(), vec![first.text]);
}

/// Collect the stamps and counts the runner reports on its queue handler.
fn counting_runner() -> (Runner, ReportedLevels) {
    let mut r = bare_runner();
    let seen: ReportedLevels = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    let mut events = AgentEventHandlers::default();
    events.set_notification_queue(Arc::new(move |event: NotificationQueueEvent| {
        sink.lock()
            .expect("levels lock")
            .push((event.generation, event.count));
    }));
    r.set_event_handlers(events);
    (r, seen)
}

/// The depths a runner reported, in the order it reported them.
fn reported_depths(seen: &ReportedLevels) -> Vec<u32> {
    seen.lock()
        .expect("levels lock")
        .iter()
        .map(|(_, count)| *count)
        .collect()
}

/// A finished background command must report a non-zero level, because that
/// frame is the only thing that wakes an idle client. A producer that enqueues
/// and says nothing leaves the client at zero, so it never wakes.
#[test]
fn test_enqueue_notification_reports_level() {
    let (r, seen) = counting_runner();
    r.enqueue_notification(
        "bash-1".into(),
        NotificationTopic::Task,
        "done".into(),
        None,
    );
    assert_eq!(reported_depths(&seen), vec![1]);
}

/// Consuming a notification must report the level that is left, not silence.
/// A client that kept the old positive count wakes an empty turn once the run
/// finishes, which burns one auto-wake turn for nothing.
#[tokio::test]
async fn test_drain_reports_remaining_level() {
    let (r, seen) = counting_runner();
    r.enqueue_notification(
        "bash-1".into(),
        NotificationTopic::Task,
        "done".into(),
        None,
    );
    r.drain_turn_boundary(SessionId::new())
        .await
        .expect("drain");
    assert_eq!(reported_depths(&seen), vec![1, 0]);
}

/// The level a reader attaches with carries a fingerprint taken under the queue
/// lock, so it orders against the producers' reports. A drain that lands
/// after that reading must carry a newer fingerprint: the older reading cannot
/// resurrect a count the queue has already left, which would wake the client
/// for an empty queue.
#[tokio::test]
async fn test_attach_report_is_ordered() {
    let (r, seen) = counting_runner();
    r.enqueue_notification(
        "bash-1".into(),
        NotificationTopic::Task,
        "done".into(),
        None,
    );
    let attach = r.queued_notification_level();
    assert_eq!(
        attach.map(|(_, count)| count),
        Some(1),
        "the fingerprint carries the queue depth"
    );
    let attach_generation = attach.expect("a non-empty queue reports").0;
    r.drain_turn_boundary(SessionId::new())
        .await
        .expect("drain");
    let stamps: Vec<u64> = seen
        .lock()
        .expect("levels lock")
        .iter()
        .map(|(generation, _)| *generation)
        .collect();
    assert!(
        stamps
            .last()
            .is_some_and(|newest| *newest > attach_generation),
        "the report after the attach reading is newer: {stamps:?} vs {attach_generation}"
    );
    assert_eq!(
        seen.lock().expect("levels lock").last().map(|(_, c)| *c),
        Some(0),
        "the drain's report is the newest, so the client ends at zero"
    );
}

/// How a scripted append misbehaves at its Nth durable call.
enum AppendFault {
    /// The call returns an error instead of writing.
    Fail(usize),
    /// The call never resolves, so a drop of the drain is a cancellation.
    Pending(usize),
}

/// An event log that delegates to an in-memory store but scripts one append to
/// fail or hang. A drain that removes a queue entry before its append is
/// durable loses that entry on the fault, so the tests prove the queue keeps
/// the entries from the faulted append onward.
struct ScriptedAppendBackend {
    inner: InMemoryBackend,
    appended: AtomicUsize,
    fault: AppendFault,
}

impl ContextBackend for ScriptedAppendBackend {
    fn append(&self, event: SessionLogEntry) -> PFut<'_, Result<EventId, ContextError>> {
        let ordinal = self.appended.fetch_add(1, Ordering::SeqCst) + 1;
        match self.fault {
            AppendFault::Fail(at) if ordinal == at => Box::pin(async { Err(ContextError::Io) }),
            AppendFault::Pending(at) if ordinal == at => Box::pin(pending()),
            _ => self.inner.append(event),
        }
    }

    fn read_range(
        &self,
        session: SessionId,
        from: Option<EventId>,
        to: Option<EventId>,
    ) -> PFut<'_, Result<Vec<SessionLogEntry>, ContextError>> {
        self.inner.read_range(session, from, to)
    }

    fn replay(&self, session: SessionId) -> PFut<'_, Result<Vec<SessionLogEntry>, ContextError>> {
        self.inner.replay(session)
    }

    fn write_checkpoint(
        &self,
        manifest: CheckpointManifest,
    ) -> PFut<'_, Result<CheckpointId, ContextError>> {
        self.inner.write_checkpoint(manifest)
    }

    fn read_checkpoint(
        &self,
        id: CheckpointId,
    ) -> PFut<'_, Result<CheckpointManifest, ContextError>> {
        self.inner.read_checkpoint(id)
    }

    fn list_checkpoints(
        &self,
        session: SessionId,
    ) -> PFut<'_, Result<Vec<CheckpointId>, ContextError>> {
        self.inner.list_checkpoints(session)
    }
}

/// A runner over a supplied backend, so a test can drive its failures.
fn runner_over(backend: Box<dyn ContextBackend>) -> Runner {
    let store = Arc::new(SessionStore::new(backend));
    Runner::new(
        store,
        Arc::new(FakeProvider::text("ok")),
        ToolRegistry::new(),
        RunnerConfig {
            model: "test".into(),
            instructions: "test".into(),
            max_turns: 5,
            max_output_tokens: 8_000,
            ..RunnerConfig::default()
        },
    )
}

/// A failed append must not take the queued text with it: the entry whose
/// append committed leaves the queue, and the failed entry plus every entry
/// after it stay, in order, for the next boundary. The same holds for
/// notifications, whose reported level must then reflect the entries still
/// queued.
#[tokio::test]
async fn test_failed_append_keeps_queued() {
    let backend = ScriptedAppendBackend {
        inner: InMemoryBackend::new(),
        appended: AtomicUsize::new(0),
        fault: AppendFault::Fail(2),
    };
    let runner = runner_over(Box::new(backend));
    for text in ["one", "two", "three"] {
        runner.enqueue_input(QueuedInput::new(text));
    }
    let session = SessionId::new();
    let drained = runner.drain_turn_boundary(session).await;
    assert!(drained.is_err(), "the failed append returns an error");
    assert_eq!(
        runner.queued_input_snapshot(),
        vec!["two".to_string(), "three".to_string()],
        "the appended entry left, the failed entry and its tail stay queued"
    );

    let backend = ScriptedAppendBackend {
        inner: InMemoryBackend::new(),
        appended: AtomicUsize::new(0),
        fault: AppendFault::Fail(2),
    };
    let (runner, seen) = {
        let runner = runner_over(Box::new(backend));
        let seen: ReportedLevels = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let mut events = AgentEventHandlers::default();
        events.set_notification_queue(Arc::new(move |event: NotificationQueueEvent| {
            sink.lock()
                .expect("levels lock")
                .push((event.generation, event.count));
        }));
        let mut runner = runner;
        runner.set_event_handlers(events);
        (runner, seen)
    };
    for text in ["n1", "n2", "n3"] {
        runner.enqueue_notification("child".into(), NotificationTopic::Task, text.into(), None);
    }
    let drained = runner.drain_turn_boundary(session).await;
    assert!(drained.is_err(), "the failed notification append errors");
    assert_eq!(
        runner.queued_notifications_snapshot(),
        vec!["n2".to_string(), "n3".to_string()],
        "the appended notification left, the failed one and its tail stay queued"
    );
    assert_eq!(
        reported_depths(&seen).last().copied(),
        Some(2),
        "the remaining waking entries are still reported"
    );
}

/// A cancelled drain must keep the tail: the entry whose append committed
/// leaves the queue, and the entry the drain was blocked on plus every entry
/// after it stay, in order, for the next boundary.
#[tokio::test]
async fn test_cancelled_drain_keeps_tail() {
    let backend = ScriptedAppendBackend {
        inner: InMemoryBackend::new(),
        appended: AtomicUsize::new(0),
        fault: AppendFault::Pending(2),
    };
    let runner = runner_over(Box::new(backend));
    for text in ["one", "two", "three"] {
        runner.enqueue_input(QueuedInput::new(text));
    }
    let session = SessionId::new();
    let pending = runner.drain_turn_boundary(session).boxed();
    assert!(
        pending.now_or_never().is_none(),
        "the blocked append keeps the drain from finishing"
    );
    assert_eq!(
        runner.queued_input_snapshot(),
        vec!["two".to_string(), "three".to_string()],
        "the appended entry left, the blocked entry and its tail stay queued"
    );
}

/// A failed run keeps the unpersisted input queue: the drive-loop wrapper runs
/// finalize on an Err, and a failure may have aborted a drain whose append
/// never committed, so the user text must survive to the next boundary. A
/// clean final answer does clear it, and an interruption keeps it to resume.
#[test]
fn test_finalize_keeps_failed_input() {
    let runner = bare_runner();
    runner.enqueue_input(QueuedInput::new("keep me"));

    // A failure leaves the queue intact.
    runner.finalize_input_buffer(&Err(RunError::Busy));
    assert_eq!(
        runner.queued_input_snapshot(),
        vec!["keep me".to_string()],
        "an error keeps the unpersisted input"
    );

    // A paused run (Interruption) keeps it, because the run resumes.
    runner.finalize_input_buffer(&Ok(RunResult {
        outcome: RunOutcome::Interruption(Vec::new()),
        turns: 1,
        usage: Usage::default(),
    }));
    assert_eq!(
        runner.queued_input_snapshot(),
        vec!["keep me".to_string()],
        "an interruption keeps the input for the resume"
    );

    // A clean final answer clears it.
    runner.finalize_input_buffer(&Ok(RunResult {
        outcome: RunOutcome::FinalOutput("done".to_string()),
        turns: 1,
        usage: Usage::default(),
    }));
    assert!(
        runner.queued_input_snapshot().is_empty(),
        "a completed run clears the input"
    );
}

#[test]
fn test_normalize_source_variants() {
    assert_eq!(super::normalize_source("#117"), "task-117");
    assert_eq!(super::normalize_source("task-117"), "task-117");
    assert_eq!(super::normalize_source("117"), "task-117");
    let uuid = "8f14e45f-ceea-467f-a1a1-000000000000";
    assert_eq!(super::normalize_source(uuid), uuid);
}

/// A completion the model already read must not stay queued for the next turn.
#[test]
fn test_read_removes_queued() {
    let runner = bare_runner();
    runner.enqueue_notification(
        "task-7".into(),
        NotificationTopic::Task,
        "done".into(),
        None,
    );
    assert_eq!(runner.queued_notification_count(), 1);
    runner.record_task_read("#7");
    assert_eq!(runner.queued_notification_count(), 0);
}

/// A read that arrives before the notification still drops the later enqueue.
#[test]
fn test_late_enqueue_dropped() {
    let runner = bare_runner();
    runner.record_task_read("117");
    runner.enqueue_notification(
        "task-117".into(),
        NotificationTopic::Task,
        "done".into(),
        None,
    );
    assert_eq!(runner.queued_notification_count(), 0);
}

/// A restarted task clears its read record, so its next completion still
/// arrives.
#[test]
fn test_restart_keeps_later() {
    let runner = bare_runner();
    runner.record_task_read("#9");
    runner.clear_task_read("task-9");
    runner.enqueue_notification(
        "task-9".into(),
        NotificationTopic::Task,
        "again".into(),
        None,
    );
    assert_eq!(runner.queued_notification_count(), 1);
}

/// Recorded reads are bounded, so the oldest ages out and stops suppressing.
#[test]
fn test_read_sources_age_out() {
    let runner = bare_runner();
    for n in 0..super::READ_SOURCE_CAP + 1 {
        runner.record_task_read(&format!("{n}"));
    }
    runner.enqueue_notification(
        "task-0".into(),
        NotificationTopic::Task,
        "done".into(),
        None,
    );
    assert_eq!(runner.queued_notification_count(), 1);
    runner.enqueue_notification(
        format!("task-{}", super::READ_SOURCE_CAP),
        NotificationTopic::Task,
        "done".into(),
        None,
    );
    assert_eq!(runner.queued_notification_count(), 1);
}

/// A repeated read of one source keeps a single record, so two completions of
/// that source still leave one in the queue.
#[test]
fn test_repeat_read_keeps_one() {
    let runner = bare_runner();
    runner.record_task_read("task-8");
    runner.record_task_read("#8");
    for _ in 0..2 {
        runner.enqueue_notification(
            "task-8".into(),
            NotificationTopic::Task,
            "done".into(),
            None,
        );
    }
    assert_eq!(runner.queued_notification_count(), 1);
}
