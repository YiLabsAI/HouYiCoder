//! Mid-turn interjection tests: the host queueing a user message mid-run
//! (the runner picks it up after the current tool returns). Uses the parent
//! tests module's fixtures via the glob import.
use super::*;
use crate::provider::test_support::FakeProvider;
use houyicoder_api::provider::ModelProvider;
use houyicoder_api::provider::stream_from_response;
use houyicoder_async::PFut;
use houyicoder_context::{
    CheckpointId, CheckpointManifest, ContextBackend, ContextError, EventId, NotificationTopic,
    SessionEvent, SessionId, SessionLogEntry,
};
use houyicoder_memory::InMemoryBackend;
use houyicoder_protocol::frontend::QueuedInput;
use houyicoder_protocol::llm::InputItem;
use houyicoder_protocol::llm::LlmEvent;
use houyicoder_protocol::llm::ModelCapabilities;
use houyicoder_protocol::llm::OutputItem;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;

// A tool that enqueues a fixed string onto the runner's mid-turn queue when
// it executes, simulating the host queueing a user message mid-run (the host
// service would call enqueue_input on receiving the inject wire; the test
// calls it directly via a shared Arc<Runner> slot set after construction).
struct QueuingTool {
    slot: Arc<OnceLock<Arc<Runner>>>,
    msg: String,
}
impl QueuingTool {
    fn new(slot: Arc<OnceLock<Arc<Runner>>>, msg: &str) -> Self {
        Self {
            slot,
            msg: msg.into(),
        }
    }
}
impl Tool for QueuingTool {
    fn name(&self) -> &str {
        "queue_user"
    }
    fn description(&self) -> &str {
        "test tool: queues a user message"
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    fn execute(
        &self,
        _ctx: ToolCtx,
        _input: serde_json::Value,
    ) -> houyicoder_async::PFut<'_, Result<serde_json::Value, ToolError>> {
        if let Some(r) = self.slot.get() {
            r.enqueue_input(QueuedInput::new(self.msg.clone()));
        }
        Box::pin(async move { Ok(serde_json::json!({"queued": true})) })
    }
}

// A provider that records the assembled input of each call + returns a
// scripted response sequence. Call 1 emits the queueing tool call so the
// run continues (RunAgain); call 2 returns final text so the loop ends.
struct CaptureProvider {
    calls: Mutex<usize>,
    seen: Mutex<Vec<String>>,
    tool_name: String,
}
impl CaptureProvider {
    fn new() -> Self {
        Self {
            calls: Mutex::new(0),
            seen: Mutex::new(Vec::new()),
            tool_name: "queue_user".into(),
        }
    }
    fn with_tool(name: &str) -> Self {
        Self {
            calls: Mutex::new(0),
            seen: Mutex::new(Vec::new()),
            tool_name: name.into(),
        }
    }
    fn capture_input(&self, req: &CompletionRequest) {
        let input = serde_json::to_string(&req.input).unwrap_or_default();
        self.seen
            .lock()
            .expect("seen")
            .push(format!("{}\n{input}", req.instructions));
    }
    fn next_script(&self) -> CompletionResponse {
        let mut c = self.calls.lock().expect("calls");
        *c += 1;
        let n = *c;
        let tool_name = self.tool_name.clone();
        drop(c);
        scripted_capture(n, &tool_name)
    }
}
impl ModelProvider for CaptureProvider {
    fn complete(
        &self,
        req: CompletionRequest,
    ) -> houyicoder_async::PFut<'_, Result<CompletionResponse, ProviderError>> {
        self.capture_input(&req);
        let resp = self.next_script();
        Box::pin(async move { Ok(resp) })
    }
    fn stream(
        &self,
        req: CompletionRequest,
    ) -> houyicoder_async::PStream<'_, Result<LlmEvent, ProviderError>> {
        self.capture_input(&req);
        let resp = self.next_script();
        stream_from_response(resp)
    }
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
}
fn scripted_capture(n: usize, tool_name: &str) -> CompletionResponse {
    if n == 1 {
        CompletionResponse {
            output: vec![
                OutputItem::Text {
                    text: "running the task".into(),
                },
                OutputItem::ToolCall {
                    id: "q1".into(),
                    name: tool_name.into(),
                    input: serde_json::json!({}),
                },
            ],
            usage: Usage::default(),
            model: "test".into(),
            finish_reason: None,
        }
    } else {
        CompletionResponse {
            output: vec![OutputItem::Text {
                text: "done".into(),
            }],
            usage: Usage::default(),
            model: "test".into(),
            finish_reason: None,
        }
    }
}

/// A user message enqueued during turn 1 (the tool's execute) is drained at
/// the turn-2 boundary + appended as a user message, so the model's second
/// call sees the interjection in its assembled input. This is the
/// turn-boundary injection — finer than the run-boundary queue.
#[tokio::test]
async fn test_turn_injects_between_turns() {
    let slot = Arc::new(OnceLock::<Arc<Runner>>::new());
    let provider = Arc::new(CaptureProvider::new());
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(QueuingTool::new(
        Arc::clone(&slot),
        "wait, also check the logs",
    )));
    let runner = Arc::new(runner_with(
        Arc::clone(&provider) as Arc<dyn ModelProvider>,
        tools,
    ));
    slot.set(Arc::clone(&runner)).ok();
    let session = SessionId::new();
    let result = runner
        .run(session, "do the task".into())
        .await
        .expect("run");
    assert!(matches!(result.outcome, RunOutcome::FinalOutput(t) if t == "done"));
    let seen = provider.seen.lock().expect("seen");
    assert_eq!(seen.len(), 2, "two model calls");
    assert!(
        seen[1].contains("wait, also check the logs"),
        "turn-2 input must carry the queued interjection: {}",
        seen[1]
    );
    assert!(
        seen[1].contains("Continue your current task"),
        "turn-2 input must carry the mid-turn framing (continue + address): {}",
        seen[1]
    );
}

/// Enqueue + remove before the drain: a removed id is not injected, so the
/// model's turn-2 input must not carry the removed text. Covers the
/// overlay-delete wire path (remove_input by id, no-op when already gone).
#[tokio::test]
async fn test_removed_input_not_injected() {
    let slot = Arc::new(OnceLock::<Arc<Runner>>::new());
    let provider = Arc::new(CaptureProvider::new());
    let mut tools = ToolRegistry::new();
    // The tool enqueues the message then immediately removes it before the
    // drive loop can drain at the next turn boundary.
    tools.register(Arc::new(RemoveAfterEnqueueTool::new(
        Arc::clone(&slot),
        "wait, also check the logs",
    )));
    let runner = Arc::new(runner_with(
        Arc::clone(&provider) as Arc<dyn ModelProvider>,
        tools,
    ));
    slot.set(Arc::clone(&runner)).ok();
    let session = SessionId::new();
    let result = runner
        .run(session, "do the task".into())
        .await
        .expect("run");
    assert!(matches!(result.outcome, RunOutcome::FinalOutput(t) if t == "done"));
    let seen = provider.seen.lock().expect("seen");
    assert_eq!(seen.len(), 2, "two model calls");
    assert!(
        !seen[1].contains("wait, also check the logs"),
        "turn-2 input must not carry the removed interjection: {}",
        seen[1]
    );
}

struct RemoveAfterEnqueueTool {
    slot: Arc<OnceLock<Arc<Runner>>>,
    msg: String,
}
impl RemoveAfterEnqueueTool {
    fn new(slot: Arc<OnceLock<Arc<Runner>>>, msg: &str) -> Self {
        Self {
            slot,
            msg: msg.into(),
        }
    }
}
impl Tool for RemoveAfterEnqueueTool {
    fn name(&self) -> &str {
        "enqueue_then_remove"
    }
    fn description(&self) -> &str {
        "test tool: enqueues then removes a user message"
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    fn execute(
        &self,
        _ctx: ToolCtx,
        _input: serde_json::Value,
    ) -> houyicoder_async::PFut<'_, Result<serde_json::Value, ToolError>> {
        if let Some(r) = self.slot.get() {
            let input = QueuedInput::new(self.msg.clone());
            r.enqueue_input(input.clone());
            r.remove_input(input.id);
        }
        Box::pin(async move { Ok(serde_json::json!({"queued": true})) })
    }
}

/// A hard crash can leave an orphan ToolCall (logged, no ToolResult). On the
/// next run(), the entry reconcile appends an interrupted ToolResult before
/// this turn's user input so build_request_body ships role:"tool" right after
/// the assistant turn that issued the call — else the provider 400s. Assert on
/// the assembly (END: model input legal), not on event existence (MEANS):
/// every Assistant with tool_calls must be immediately followed by ToolResult
/// items whose call_id set equals the tool_call id set. Order-sensitive —
/// no-fix red, wrapper-site red, run-entry green.
#[tokio::test]
async fn test_run_repairs_orphan_call() {
    let runner = Arc::new(runner_with(
        Arc::new(FakeProvider::new(vec![CompletionResponse {
            output: vec![OutputItem::Text {
                text: "done".into(),
            }],
            usage: Usage::default(),
            model: "test".into(),
            finish_reason: None,
        }])),
        ToolRegistry::new(),
    ));
    let session = SessionId::new();
    // Simulate a crash that logged a ToolCall but not its ToolResult.
    runner
        .store()
        .append(new_event(
            session,
            SessionEvent::AssistantMessage {
                text: String::new(),
                thinking: None,
            },
        ))
        .await
        .expect("append assistant");
    runner
        .store()
        .append(new_event(
            session,
            SessionEvent::ToolCall {
                call_id: "c1".into(),
                tool: "echo".into(),
                input: serde_json::json!({}),
            },
        ))
        .await
        .expect("append tool call");
    let result = runner.run(session, "follow-up".into()).await.expect("run");
    assert!(
        matches!(result.outcome, RunOutcome::FinalOutput(ref t) if t == "done"),
        "run completes after reconcile repairs the orphan: {:?}",
        result.outcome
    );
    let events = runner.store().replay(session).await.expect("replay");
    let items = assemble_model_input(&events, None);
    let mut checked = 0;
    let mut i = 0;
    while i < items.len() {
        if let InputItem::Assistant { tool_calls, .. } = &items[i]
            && !tool_calls.is_empty()
        {
            checked += 1;
            let expected: HashSet<&str> = tool_calls.iter().map(|c| c.id.as_str()).collect();
            let mut got = HashSet::new();
            let mut j = i + 1;
            while j < items.len() {
                match &items[j] {
                    InputItem::ToolResult { call_id, .. } => {
                        got.insert(call_id.as_str());
                        j += 1;
                    }
                    _ => break,
                }
            }
            assert_eq!(
                got, expected,
                "assistant turn with tool_calls must be immediately followed by \
                 ToolResult items covering exactly those ids; got {got:?}",
            );
        }
        i += 1;
    }
    assert_eq!(
        checked, 1,
        "exactly one assistant turn with tool_calls (the orphan) was checked"
    );
}

/// A notification (an async child completed) enqueued at the same instant as
/// a user interjection must defer: the user message lands in the turn-2 input,
/// the notification stays queued. A notification never jumps ahead of pending
/// user input.
#[tokio::test]
async fn test_notification_defers_to_user() {
    let slot = Arc::new(OnceLock::<Arc<Runner>>::new());
    let provider = Arc::new(CaptureProvider::with_tool("enqueue_both"));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(EnqueueBothTool::new(
        Arc::clone(&slot),
        "user interjection",
        "child finished working",
    )));
    let runner = Arc::new(runner_with(
        Arc::clone(&provider) as Arc<dyn ModelProvider>,
        tools,
    ));
    slot.set(Arc::clone(&runner)).ok();
    let session = SessionId::new();
    let result = runner
        .run(session, "do the task".into())
        .await
        .expect("run");
    assert!(matches!(result.outcome, RunOutcome::FinalOutput(t) if t == "done"));
    let seen = provider.seen.lock().expect("seen");
    assert!(
        seen[1].contains("user interjection"),
        "turn-2 input carries the queued user message: {}",
        seen[1]
    );
    assert!(
        !seen[1].contains("child finished working"),
        "turn-2 input must NOT carry the deferred notification: {}",
        seen[1]
    );
    // The notification is still pending — it waits for an idle boundary.
    assert_eq!(
        runner.queued_notifications_snapshot(),
        vec!["child finished working".to_string()],
        "notification stays queued while user input was pending"
    );
}

/// A notification enqueued with no pending user input drains at the next turn
/// boundary, so the model learns the child finished. Notifications are not
/// starved indefinitely, only deferred behind user input.
#[tokio::test]
async fn test_notification_drains_when_idle() {
    let slot = Arc::new(OnceLock::<Arc<Runner>>::new());
    let provider = Arc::new(CaptureProvider::with_tool("enqueue_notification"));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(EnqueueNotificationTool::new(
        Arc::clone(&slot),
        "child finished working",
    )));
    let runner = Arc::new(runner_with(
        Arc::clone(&provider) as Arc<dyn ModelProvider>,
        tools,
    ));
    slot.set(Arc::clone(&runner)).ok();
    let session = SessionId::new();
    let result = runner
        .run(session, "do the task".into())
        .await
        .expect("run");
    assert!(matches!(result.outcome, RunOutcome::FinalOutput(t) if t == "done"));
    let seen = provider.seen.lock().expect("seen");
    assert!(
        seen[1].contains("child finished working"),
        "turn-2 input carries the drained notification: {}",
        seen[1]
    );
    assert!(
        runner.queued_notifications_snapshot().is_empty(),
        "notification drained, queue is empty"
    );
}

/// The log can already report the ending the queue holds: a reconciliation
/// pass writes the notice for a return the parent never drained. The drained
/// completion must not append a second report of that one ending.
#[tokio::test]
async fn test_notification_skips_delivered_ending() {
    let slot = Arc::new(OnceLock::<Arc<Runner>>::new());
    let provider = Arc::new(CaptureProvider::with_tool("enqueue_notification"));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(EnqueueNotificationTool::new(
        Arc::clone(&slot),
        "child finished working",
    )));
    let runner = Arc::new(runner_with(
        Arc::clone(&provider) as Arc<dyn ModelProvider>,
        tools,
    ));
    slot.set(Arc::clone(&runner)).ok();
    let session = SessionId::new();
    let returned = SessionEvent::SubagentReturn {
        child_session_id: "test-child".into(),
        status: "completed".into(),
        summary: "the answer".into(),
        result_ref: "test-child".into(),
        input_tokens: 0,
        output_tokens: 0,
        cache_read_input_tokens: 0,
        cache_write_input_tokens: 0,
        reasoning_tokens: 0,
        input_reported: false,
        cache_read_reported: false,
        cache_write_reported: false,
        tool_calls: 0,
        tool_failures: 0,
        duration_ms: 0,
        ledger_measured: true,
        orphaned: false,
        cut_axis: None,
        soft_wrapped: None,
        wrap_rescued: None,
        effective_tokens: None,
    };
    let notified = SessionEvent::NotificationInjected {
        child_session_id: "test-child".into(),
        turn: 0,
        order: 0,
        topic: "completion".into(),
        summary: "from the reconciliation pass".into(),
        capture: None,
    };
    for event in [returned, notified] {
        runner
            .store()
            .append(new_event(session, event))
            .await
            .expect("seed the delivered ending");
    }
    let result = runner
        .run(session, "do the task".into())
        .await
        .expect("run");
    assert!(matches!(result.outcome, RunOutcome::FinalOutput(t) if t == "done"));
    let log = runner.store().replay(session).await.expect("read the log");
    let notices = log
        .iter()
        .filter(|entry| {
            matches!(
                &entry.event,
                SessionEvent::NotificationInjected { child_session_id, .. }
                    if child_session_id == "test-child"
            )
        })
        .count();
    assert_eq!(
        notices, 1,
        "one ending produces one completion notice, whichever writer reaches it"
    );
}

struct EnqueueBothTool {
    slot: Arc<OnceLock<Arc<Runner>>>,
    user_msg: String,
    notification: String,
}
impl EnqueueBothTool {
    fn new(slot: Arc<OnceLock<Arc<Runner>>>, user_msg: &str, notification: &str) -> Self {
        Self {
            slot,
            user_msg: user_msg.into(),
            notification: notification.into(),
        }
    }
}
impl Tool for EnqueueBothTool {
    fn name(&self) -> &str {
        "enqueue_both"
    }
    fn description(&self) -> &str {
        "test tool: enqueues a user message + a notification"
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    fn execute(
        &self,
        _ctx: ToolCtx,
        _input: serde_json::Value,
    ) -> houyicoder_async::PFut<'_, Result<serde_json::Value, ToolError>> {
        if let Some(r) = self.slot.get() {
            r.enqueue_input(QueuedInput::new(self.user_msg.clone()));
            r.enqueue_notification(
                "test-child".into(),
                NotificationTopic::ChildCompletion,
                self.notification.clone(),
                None,
            );
        }
        Box::pin(async move { Ok(serde_json::json!({"queued": true})) })
    }
}

struct EnqueueNotificationTool {
    slot: Arc<OnceLock<Arc<Runner>>>,
    notification: String,
}
impl EnqueueNotificationTool {
    fn new(slot: Arc<OnceLock<Arc<Runner>>>, notification: &str) -> Self {
        Self {
            slot,
            notification: notification.into(),
        }
    }
}
impl Tool for EnqueueNotificationTool {
    fn name(&self) -> &str {
        "enqueue_notification"
    }
    fn description(&self) -> &str {
        "test tool: enqueues a notification"
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    fn execute(
        &self,
        _ctx: ToolCtx,
        _input: serde_json::Value,
    ) -> houyicoder_async::PFut<'_, Result<serde_json::Value, ToolError>> {
        if let Some(r) = self.slot.get() {
            r.enqueue_notification(
                "test-child".into(),
                NotificationTopic::ChildCompletion,
                self.notification.clone(),
                None,
            );
        }
        Box::pin(async move { Ok(serde_json::json!({"queued": true})) })
    }
}

/// The notification turn consumes what the queue holds without a user input:
/// the notification is the turn's material, the log records it as the
/// injected completion it is, and the model answers from it. A second call
/// with nothing queued drives no leg at all — a wake the queue does not back
/// must not cost a paid no-op turn.
#[tokio::test]
async fn test_notification_turn_consumes_queue() {
    let runner = Arc::new(runner_with(
        Arc::new(FakeProvider::text("noted")) as Arc<dyn ModelProvider>,
        ToolRegistry::new(),
    ));
    let session = SessionId::new();
    runner.enqueue_notification(
        "test-child".into(),
        NotificationTopic::ChildCompletion,
        "the child finished".into(),
        None,
    );
    let result = runner
        .run_notification_turn(session)
        .await
        .expect("notification turn");
    assert!(
        matches!(result.outcome, RunOutcome::FinalOutput(t) if t == "noted"),
        "the model answers the drained ending"
    );
    let log = runner.store().replay(session).await.expect("read the log");
    let notices = log
        .iter()
        .filter(|entry| {
            matches!(
                &entry.event,
                SessionEvent::NotificationInjected { child_session_id, .. }
                    if child_session_id == "test-child"
            )
        })
        .count();
    assert_eq!(
        notices, 1,
        "the queued ending lands as the turn's opening material"
    );
    let user_inputs = log
        .iter()
        .filter(|entry| matches!(entry.event, SessionEvent::UserInput { .. }))
        .count();
    assert_eq!(
        user_inputs, 0,
        "a notification turn writes no user input of its own"
    );
    assert!(
        runner.queued_notifications_snapshot().is_empty(),
        "the turn consumed the queue"
    );
    // Nothing is queued now: the call is an immediate empty result, not
    // another provider round trip.
    let idle = runner
        .run_notification_turn(session)
        .await
        .expect("idle notification turn");
    assert_eq!(idle.turns, 0, "an empty queue drives no leg");
}

/// A notification turn refuses to start under a live drive: the wake runs
/// only at idle, and the Busy error is the same contract a user turn gets.
#[tokio::test]
async fn test_notification_turn_refuses_busy() {
    let runner = Arc::new(runner_with(
        Arc::new(FakeProvider::text("noted")) as Arc<dyn ModelProvider>,
        ToolRegistry::new(),
    ));
    let session = SessionId::new();
    runner.enqueue_notification(
        "test-child".into(),
        NotificationTopic::ChildCompletion,
        "the child finished".into(),
        None,
    );
    let held = runner.begin_drive().expect("hold the drive");
    let refused = runner.run_notification_turn(session).await;
    drop(held);
    assert!(
        matches!(refused, Err(RunError::Busy)),
        "a busy runner refuses the notification turn"
    );
}

/// A clean log (every ToolCall has a matching ToolResult) must not gain any
/// extra ToolResult from the entry reconcile — it is a no-op. Pins idempotence
/// so a healthy session is not mutated.
#[tokio::test]
async fn test_reconcile_noop_clean_log() {
    let runner = Arc::new(runner_with(
        Arc::new(FakeProvider::new(vec![CompletionResponse {
            output: vec![OutputItem::Text {
                text: "done".into(),
            }],
            usage: Usage::default(),
            model: "test".into(),
            finish_reason: None,
        }])),
        ToolRegistry::new(),
    ));
    let session = SessionId::new();
    // A clean prefix: assistant turn + tool call + its matching result.
    runner
        .store()
        .append(new_event(
            session,
            SessionEvent::AssistantMessage {
                text: "let me echo".into(),
                thinking: None,
            },
        ))
        .await
        .expect("append assistant");
    runner
        .store()
        .append(new_event(
            session,
            SessionEvent::ToolCall {
                call_id: "c1".into(),
                tool: "echo".into(),
                input: serde_json::json!({}),
            },
        ))
        .await
        .expect("append tool call");
    runner
        .store()
        .append(new_event(
            session,
            SessionEvent::tool_result("c1", serde_json::json!({"ok": true})),
        ))
        .await
        .expect("append tool result");
    let before = runner.store().replay(session).await.expect("replay");
    let results_before = before
        .iter()
        .filter(|e| matches!(e.event, SessionEvent::ToolResult { .. }))
        .count();
    runner.run(session, "next".into()).await.expect("run");
    let after = runner.store().replay(session).await.expect("replay");
    let results_after = after
        .iter()
        .filter(|e| matches!(e.event, SessionEvent::ToolResult { .. }))
        .count();
    assert_eq!(
        results_after, results_before,
        "reconcile must not append any ToolResult on a clean log"
    );
}

/// An event log that delegates to an in-memory store but fails any append of a
/// mid-turn user input, so a run whose drain cannot persist the queued text
/// returns an error through the real drive loop.
struct FailMidTurnBackend {
    inner: InMemoryBackend,
}

impl ContextBackend for FailMidTurnBackend {
    fn append(&self, event: SessionLogEntry) -> PFut<'_, Result<EventId, ContextError>> {
        if matches!(&event.event, SessionEvent::MidTurnInput { .. }) {
            return Box::pin(async { Err(ContextError::Io) });
        }
        self.inner.append(event)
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

/// A run whose mid-turn drain cannot persist the queued text returns an error
/// through the real drive loop, and the queued text survives that failure
/// instead of being cleared. The tool enqueues one message; the backend fails
/// the append that would consume it, so the run errs and the message must
/// still be waiting.
#[tokio::test]
async fn test_run_keeps_queued_input() {
    let slot = Arc::new(OnceLock::<Arc<Runner>>::new());
    let provider = Arc::new(CaptureProvider::new());
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(QueuingTool::new(Arc::clone(&slot), "keep me")));
    let store = Arc::new(SessionStore::new(Box::new(FailMidTurnBackend {
        inner: InMemoryBackend::new(),
    })));
    let runner = Arc::new(Runner::new(
        store,
        Arc::clone(&provider) as Arc<dyn ModelProvider>,
        tools,
        RunnerConfig {
            model: "test".into(),
            instructions: "you are a test agent".into(),
            max_turns: 5,
            max_output_tokens: 8_000,
            ..RunnerConfig::default()
        },
    ));
    slot.set(Arc::clone(&runner)).ok();
    let session = SessionId::new();
    let result = runner.run(session, "do the task".into()).await;
    assert!(result.is_err(), "the failed append returns a run error");
    assert_eq!(
        runner.queued_input_snapshot(),
        vec!["keep me".to_string()],
        "the failed run must keep the unpersisted queued text"
    );
}
