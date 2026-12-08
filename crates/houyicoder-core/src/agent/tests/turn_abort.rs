//! Per-turn abort: the viewed-child Esc path cancels the in-flight model
//! fetch without killing the run. The drive loop appends a TurnAborted
//! marker + starts the next turn with a fresh token (non-terminal).

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use houyicoder_api::provider::ModelProvider;
use houyicoder_async::{PFut, PStream};
use houyicoder_context::{SessionEvent, SessionId};
use houyicoder_protocol::llm::{
    CompletionRequest, CompletionResponse, LlmEvent, ModelCapabilities, OutputItem, ProviderError,
    Usage,
};
use tokio::sync::Notify;

use super::{TailCancel, runner_with};
use crate::agent::{RunError, RunOutcome, Runner, ToolRegistry};
use crate::provider::test_support::FakeProvider;
use futures::StreamExt;
use futures::stream::iter;
use futures::stream::pending;
use futures::stream::unfold;
use std::time::Duration;
use tokio::time::timeout;

/// A provider whose first stream call never yields (the model fetch is
/// waiting) so a per-turn cancel can race the stream select. Later calls
/// delegate to a real fake response so the run can finish.
struct StallOnceProvider {
    inner: Arc<FakeProvider>,
    calls: AtomicU32,
    tail: TailCancel,
}

impl StallOnceProvider {
    fn new(inner: Arc<FakeProvider>) -> Self {
        Self {
            inner,
            calls: AtomicU32::new(0),
            tail: TailCancel::new(),
        }
    }

    /// Cancel the first turn once its model call is waiting for an item.
    fn cancel_turn_at_tail(&self, runner: &Arc<Runner>) {
        self.tail.cancel_turn_at_tail(runner);
    }
}

impl ModelProvider for StallOnceProvider {
    fn complete(
        &self,
        req: CompletionRequest,
    ) -> PFut<'_, Result<CompletionResponse, ProviderError>> {
        self.inner.complete(req)
    }
    fn stream(&self, req: CompletionRequest) -> PStream<'_, Result<LlmEvent, ProviderError>> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            // The first model call stalls forever so the per-turn cancel
            // can fire while the stream select waits on stream.next().
            Box::pin(self.tail.tail())
        } else {
            self.inner.stream(req)
        }
    }
    fn capabilities(&self) -> ModelCapabilities {
        self.inner.capabilities()
    }
}

/// A per-turn cancel on a stalled model fetch aborts the turn without
/// killing the run: the drive loop appends a TurnAborted marker + starts
/// the next turn, which finishes (FinalOutput). The run resolves
/// FinalOutput, not Interrupted (the lifecycle token was never cancelled).
#[tokio::test]
async fn test_per_turn_abort_continues() {
    let finish = CompletionResponse {
        output: vec![OutputItem::Text {
            text: "done".into(),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let inner = Arc::new(FakeProvider::new(vec![finish]));
    let provider = Arc::new(StallOnceProvider::new(inner));
    let runner = Arc::new(runner_with(provider.clone(), ToolRegistry::new()));
    provider.cancel_turn_at_tail(&runner);
    let session = SessionId::new();
    let r = runner.clone();
    let task = tokio::spawn(async move { r.run(session, "hi".into()).await });
    let result = timeout(Duration::from_secs(3), task)
        .await
        .expect("run resolved within 3s after the per-turn abort")
        .expect("run task")
        .expect("run ok");
    assert!(
        matches!(result.outcome, RunOutcome::FinalOutput { .. }),
        "per-turn abort is non-terminal; the run should finish, got {:?}",
        result.outcome
    );
    let events = runner.store().replay(session).await.expect("replay");
    let aborted = events
        .iter()
        .filter(|e| matches!(e.event, SessionEvent::TurnAborted { .. }))
        .count();
    assert!(
        aborted >= 1,
        "a TurnAborted marker lands for the interrupted turn"
    );
}

/// cancel_turn is a no-op when no turn is in flight (the token is cleared
/// between turns). A runner at idle cancels nothing + does not panic.
#[tokio::test]
async fn test_cancel_turn_idle_noop() {
    let inner = Arc::new(FakeProvider::text("ok"));
    let runner = runner_with(
        Arc::new(StallOnceProvider::new(inner)) as Arc<dyn ModelProvider>,
        ToolRegistry::new(),
    );
    // No run in flight: the turn-cancel slot is empty, so cancel_turn
    // finds no token + returns. No panic, no state change.
    runner.cancel_turn();
}

/// A provider that emits the first stream event then stalls forever, so a
/// per-turn cancel lands mid-stream (past the pre-first-event select).
struct StallMidStreamProvider {
    finish: Arc<FakeProvider>,
    calls: AtomicU32,
    tail: TailCancel,
}

impl StallMidStreamProvider {
    fn new(finish: Arc<FakeProvider>) -> Self {
        Self {
            finish,
            calls: AtomicU32::new(0),
            tail: TailCancel::new(),
        }
    }

    /// Cancel the first turn once its stream stalls after the first event.
    fn cancel_turn_at_tail(&self, runner: &Arc<Runner>) {
        self.tail.cancel_turn_at_tail(runner);
    }
}

impl ModelProvider for StallMidStreamProvider {
    fn complete(
        &self,
        req: CompletionRequest,
    ) -> PFut<'_, Result<CompletionResponse, ProviderError>> {
        self.finish.complete(req)
    }
    fn stream(&self, req: CompletionRequest) -> PStream<'_, Result<LlmEvent, ProviderError>> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            // Emit the first event of the real stream, then stall forever
            // so the drive loop is mid-stream when cancel_turn fires.
            let first = self.finish.stream(req);
            Box::pin(first.take(1).chain(self.tail.tail()))
        } else {
            self.finish.stream(req)
        }
    }
    fn capabilities(&self) -> ModelCapabilities {
        self.finish.capabilities()
    }
}

/// A per-turn cancel mid-stream (after the first event, while stream.next()
/// stalls) aborts the turn without killing the run: the drive loop appends a
/// TurnAborted marker + the next turn finishes. Covers the mid-stream
/// select! turn_token branch the pre-first-event test does not reach.
#[tokio::test]
async fn test_mid_stream_abort() {
    let finish = CompletionResponse {
        output: vec![OutputItem::Text {
            text: "done".into(),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let inner = Arc::new(FakeProvider::new(vec![finish]));
    let provider = Arc::new(StallMidStreamProvider::new(inner));
    let runner = Arc::new(runner_with(provider.clone(), ToolRegistry::new()));
    provider.cancel_turn_at_tail(&runner);
    let session = SessionId::new();
    let r = runner.clone();
    let task = tokio::spawn(async move { r.run(session, "hi".into()).await });
    let result = timeout(Duration::from_secs(3), task)
        .await
        .expect("run resolved within 3s after the mid-stream abort")
        .expect("run task")
        .expect("run ok");
    assert!(
        matches!(result.outcome, RunOutcome::FinalOutput { .. }),
        "mid-stream per-turn abort is non-terminal; the run should finish, got {:?}",
        result.outcome
    );
    let events = runner.store().replay(session).await.expect("replay");
    assert!(
        events
            .iter()
            .any(|e| matches!(e.event, SessionEvent::TurnAborted { .. })),
        "a TurnAborted marker lands for the mid-stream-interrupted turn"
    );
}

/// A provider whose stream never yields — every call stalls forever. Used
/// to exercise the stream_idle_timeout path: the idle timeout fires, retries
/// exhaust, and the run fails with ProviderFatal(Network).
struct AlwaysStallProvider;

impl ModelProvider for AlwaysStallProvider {
    fn complete(
        &self,
        _req: CompletionRequest,
    ) -> PFut<'_, Result<CompletionResponse, ProviderError>> {
        Box::pin(async { Err(ProviderError::Network) })
    }
    fn stream(&self, _req: CompletionRequest) -> PStream<'_, Result<LlmEvent, ProviderError>> {
        Box::pin(pending())
    }
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
}

/// The stream_idle_timeout (50ms in test) fires when the provider stalls,
/// retries exhaust, and the run fails with ProviderFatal(Network). A
/// perpetually stalling provider must fail, not hang the run indefinitely.
#[tokio::test]
async fn test_idle_timeout_to_fatal() {
    let provider: Arc<dyn ModelProvider> = Arc::new(AlwaysStallProvider);
    let runner = Arc::new(runner_with(provider, ToolRegistry::new()));
    let session = SessionId::new();
    let r = runner.clone();
    let task = tokio::spawn(async move { r.run(session, "hi".into()).await });
    let result = timeout(Duration::from_secs(10), task)
        .await
        .expect("run resolved within 10s (idle timeout retries)")
        .expect("run task");
    assert!(
        result.is_err(),
        "a perpetually stalling provider must fail, not hang"
    );
    match result {
        Err(RunError::ProviderFatal(ProviderError::Network)) => {}
        other => panic!("expected ProviderFatal(Network) from idle timeout, got {other:?}"),
    }
}

/// A provider whose first stream call emits a scripted prefix, then parks
/// forever so the mid-stream idle timeout fires; every later call returns the
/// programmed response so the recovery can complete the step. Lets a test drive
/// a specific stall shape (reasoning-only, or a partial visible body).
struct PrefixThenStallProvider {
    prefix: Vec<Result<LlmEvent, ProviderError>>,
    finish: Arc<FakeProvider>,
    calls: AtomicU32,
}

impl PrefixThenStallProvider {
    fn new(prefix: Vec<Result<LlmEvent, ProviderError>>, finish: Arc<FakeProvider>) -> Self {
        Self {
            prefix,
            finish,
            calls: AtomicU32::new(0),
        }
    }
}

impl ModelProvider for PrefixThenStallProvider {
    fn complete(
        &self,
        req: CompletionRequest,
    ) -> PFut<'_, Result<CompletionResponse, ProviderError>> {
        self.finish.complete(req)
    }
    fn stream(&self, req: CompletionRequest) -> PStream<'_, Result<LlmEvent, ProviderError>> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            Box::pin(iter(self.prefix.clone()).chain(pending()))
        } else {
            self.finish.stream(req)
        }
    }
    fn capabilities(&self) -> ModelCapabilities {
        self.finish.capabilities()
    }
}

/// A stall mid-stream while only reasoning has arrived (no visible body) is
/// recovered by re-opening the stream, not failed: the step completes on the
/// second call. Before the idle branch shared the recovery contract this
/// returned ProviderFatal(Network).
#[tokio::test]
async fn test_stall_reasoning_retries() {
    let prefix = vec![
        Ok(LlmEvent::ReasoningStart { id: "r".into() }),
        Ok(LlmEvent::ReasoningDelta {
            id: "r".into(),
            text: "thinking...".into(),
        }),
    ];
    let inner = Arc::new(FakeProvider::new(vec![CompletionResponse {
        output: vec![OutputItem::Text {
            text: "done".into(),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    }]));
    let provider = Arc::new(PrefixThenStallProvider::new(prefix, inner));
    let runner = Arc::new(runner_with(provider, ToolRegistry::new()));
    let session = SessionId::new();
    let r = runner.clone();
    let task = tokio::spawn(async move { r.run(session, "hi".into()).await });
    let result = timeout(Duration::from_secs(10), task)
        .await
        .expect("run resolved in time")
        .expect("run task")
        .expect("run ok: a reasoning-only stall reconnects and completes");
    match result.outcome {
        RunOutcome::FinalOutput(t) => assert_eq!(
            t, "done",
            "the run completes on the reconnected stream, not failing fatally"
        ),
        other => panic!("expected final output from the reconnected stream, got {other:?}"),
    }
}

/// A stall mid-stream after part of the visible body streamed out cannot be
/// retracted: the step is resumed as a length cut, the partial text is kept,
/// and the outer loop continues from it. Asserts the first half survives.
#[tokio::test]
async fn test_stall_partial_resumes() {
    let prefix = vec![
        Ok(LlmEvent::TextStart { id: "t".into() }),
        Ok(LlmEvent::TextDelta {
            id: "t".into(),
            text: "first half ".into(),
        }),
    ];
    let inner = Arc::new(FakeProvider::new(vec![CompletionResponse {
        output: vec![OutputItem::Text {
            text: "second half".into(),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    }]));
    let provider = Arc::new(PrefixThenStallProvider::new(prefix, inner));
    let runner = Arc::new(runner_with(provider, ToolRegistry::new()));
    let session = SessionId::new();
    let r = runner.clone();
    let task = tokio::spawn(async move { r.run(session, "hi".into()).await });
    let result = timeout(Duration::from_secs(10), task)
        .await
        .expect("run resolved in time")
        .expect("run task")
        .expect("run ok: a partial-body stall resumes as a length cut");
    assert!(
        matches!(result.outcome, RunOutcome::FinalOutput(_)),
        "the run completes via the length resume, got {:?}",
        result.outcome
    );
    // The partial body is persisted before the continuation is requested, so
    // the first half survives in the durable log rather than being lost when
    // the stream died mid-reply.
    let events = runner.store().replay(session).await.expect("replay");
    let kept_first_half = events.iter().any(|e| {
        matches!(&e.event, SessionEvent::AssistantMessage { text, .. } if text.contains("first half"))
    });
    assert!(
        kept_first_half,
        "the streamed first half is kept in the session log"
    );
}

/// A retryable transport error after part of the body streamed out takes the
/// same resume path the idle timeout does: the partial is kept and the step
/// continues as a length cut, so the error branch and the idle branch agree.
#[tokio::test]
async fn test_error_partial_resumes() {
    let prefix = vec![
        Ok(LlmEvent::TextStart { id: "t".into() }),
        Ok(LlmEvent::TextDelta {
            id: "t".into(),
            text: "first half ".into(),
        }),
        Err(ProviderError::Network),
    ];
    let inner = Arc::new(FakeProvider::new(vec![CompletionResponse {
        output: vec![OutputItem::Text {
            text: "second half".into(),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    }]));
    let provider = Arc::new(PrefixThenStallProvider::new(prefix, inner));
    let runner = Arc::new(runner_with(provider, ToolRegistry::new()));
    let session = SessionId::new();
    let r = runner.clone();
    let task = tokio::spawn(async move { r.run(session, "hi".into()).await });
    let result = timeout(Duration::from_secs(10), task)
        .await
        .expect("run resolved in time")
        .expect("run task")
        .expect("run ok: a body-present transport error resumes as a length cut");
    assert!(
        matches!(result.outcome, RunOutcome::FinalOutput(_)),
        "the run completes via the length resume, got {:?}",
        result.outcome
    );
    let events = runner.store().replay(session).await.expect("replay");
    let kept_first_half = events.iter().any(|e| {
        matches!(&e.event, SessionEvent::AssistantMessage { text, .. } if text.contains("first half"))
    });
    assert!(
        kept_first_half,
        "the streamed first half is kept in the session log"
    );
}

/// A provider that emits one reasoning event on every call then stalls forever,
/// so a reasoning-only stall never produces a body: the idle recovery keeps
/// re-opening until transport attempts are spent, then fails rather than hang.
struct ReasoningThenStallProvider;

impl ModelProvider for ReasoningThenStallProvider {
    fn complete(
        &self,
        _req: CompletionRequest,
    ) -> PFut<'_, Result<CompletionResponse, ProviderError>> {
        Box::pin(async { Err(ProviderError::Network) })
    }
    fn stream(&self, _req: CompletionRequest) -> PStream<'_, Result<LlmEvent, ProviderError>> {
        let prefix = vec![Ok(LlmEvent::ReasoningDelta {
            id: "r".into(),
            text: "thinking...".into(),
        })];
        Box::pin(iter(prefix).chain(pending()))
    }
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
}

/// A reasoning-only stall on every attempt re-opens until transport retries
/// are spent, then fails with ProviderFatal(Network): the recovery is bounded,
/// not an infinite reconnect loop.
#[tokio::test]
async fn test_stall_no_body_fatal() {
    let provider: Arc<dyn ModelProvider> = Arc::new(ReasoningThenStallProvider);
    let runner = Arc::new(runner_with(provider, ToolRegistry::new()));
    let session = SessionId::new();
    let r = runner.clone();
    let task = tokio::spawn(async move { r.run(session, "hi".into()).await });
    let result = timeout(Duration::from_secs(10), task)
        .await
        .expect("run resolved in time (idle retries)")
        .expect("run task");
    match result {
        Err(RunError::ProviderFatal(ProviderError::Network)) => {}
        other => panic!("expected ProviderFatal(Network) once retries are spent, got {other:?}"),
    }
}

/// A provider whose first stream call yields one event, then parks at a
/// test-controlled gate before draining the rest, so a test can make the
/// mid-stream select's cancel branch and stream branch ready at once and
/// let the select's priority — not polling luck — decide.
struct RaceMidStreamProvider {
    finish: Arc<FakeProvider>,
    at_gate: Arc<Notify>,
    release: Arc<Notify>,
    calls: AtomicU32,
}

impl RaceMidStreamProvider {
    fn new(finish: Arc<FakeProvider>) -> Self {
        Self {
            finish,
            at_gate: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
            calls: AtomicU32::new(0),
        }
    }
}

/// The gated stream's position: yield the first event, hold at the gate,
/// then drain the remainder.
enum GateStep {
    First,
    Gated,
    Rest,
}

impl ModelProvider for RaceMidStreamProvider {
    fn complete(
        &self,
        req: CompletionRequest,
    ) -> PFut<'_, Result<CompletionResponse, ProviderError>> {
        self.finish.complete(req)
    }
    fn stream(&self, req: CompletionRequest) -> PStream<'_, Result<LlmEvent, ProviderError>> {
        if self.calls.fetch_add(1, Ordering::SeqCst) != 0 {
            return self.finish.stream(req);
        }
        let inner = self.finish.stream(req);
        let at_gate = self.at_gate.clone();
        let release = self.release.clone();
        Box::pin(unfold(
            (inner, at_gate, release, GateStep::First),
            |(mut inner, at_gate, release, step)| async move {
                match step {
                    GateStep::First => {
                        let ev = inner.next().await?;
                        Some((ev, (inner, at_gate, release, GateStep::Gated)))
                    }
                    GateStep::Gated => {
                        at_gate.notify_one();
                        release.notified().await;
                        let ev = inner.next().await?;
                        Some((ev, (inner, at_gate, release, GateStep::Rest)))
                    }
                    GateStep::Rest => {
                        let ev = inner.next().await?;
                        Some((ev, (inner, at_gate, release, GateStep::Rest)))
                    }
                }
            },
        ))
    }
    fn capabilities(&self) -> ModelCapabilities {
        self.finish.capabilities()
    }
}

/// A lifecycle abort landing while the run parks in the mid-stream select,
/// with the stream simultaneously ready, must resolve to Interrupted. The
/// biased priority puts cancel first; without it the ready stream branch
/// wins about half the time. Looped so polling-order luck cannot hide.
#[tokio::test]
async fn test_lifecycle_abort_wins_race() {
    for _ in 0..25 {
        let provider = Arc::new(RaceMidStreamProvider::new(Arc::new(FakeProvider::text(
            "done",
        ))));
        let at_gate = provider.at_gate.clone();
        let release = provider.release.clone();
        let runner = Arc::new(runner_with(
            provider as Arc<dyn ModelProvider>,
            ToolRegistry::new(),
        ));
        let session = SessionId::new();
        let r = runner.clone();
        let task = tokio::spawn(async move { r.run(session, "hi".into()).await });
        // Wait until the run parks at the gate inside the mid-stream select.
        at_gate.notified().await;
        // Cancel the lifecycle token and release the stream with no await
        // between, so both select branches are ready in the same re-poll.
        runner.abort();
        release.notify_one();
        let result = timeout(Duration::from_secs(3), task)
            .await
            .expect("run resolved within 3s of the lifecycle abort")
            .expect("run task")
            .expect("run ok");
        assert!(
            matches!(result.outcome, RunOutcome::Interrupted(_)),
            "lifecycle abort must win the mid-stream race, got {:?}",
            result.outcome
        );
    }
}

/// A provider whose first stream emits a reasoning chunk and then drops with a
/// transient network error; the second stream finishes cleanly.
struct MidStreamDropProvider {
    inner: Arc<FakeProvider>,
    calls: AtomicU32,
}

impl ModelProvider for MidStreamDropProvider {
    fn complete(
        &self,
        req: CompletionRequest,
    ) -> PFut<'_, Result<CompletionResponse, ProviderError>> {
        self.inner.complete(req)
    }

    fn stream(&self, req: CompletionRequest) -> PStream<'_, Result<LlmEvent, ProviderError>> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            let items = vec![
                Ok(LlmEvent::ReasoningDelta {
                    id: "r1".into(),
                    text: "thinking...".into(),
                }),
                Err(ProviderError::Network),
            ];
            Box::pin(iter(items))
        } else {
            self.inner.stream(req)
        }
    }

    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
}

#[tokio::test]
async fn test_mid_stream_drop_recovers() {
    let provider: Arc<dyn ModelProvider> = Arc::new(MidStreamDropProvider {
        inner: Arc::new(FakeProvider::text("recovered answer")),
        calls: AtomicU32::new(0),
    });
    let runner = runner_with(provider, ToolRegistry::new());
    let session = SessionId::new();
    let result = runner
        .run(session, "hi".into())
        .await
        .expect("mid-stream network drop recovers automatically");
    assert!(
        matches!(result.outcome, RunOutcome::FinalOutput(ref s) if s == "recovered answer"),
        "expected recovered answer, got {:?}",
        result.outcome
    );
}

/// A provider that streams a distinct visible body on every call, then fails
/// with a retryable transport error, never succeeding, so the resume-as-length-
/// cut recovery exhausts and fails.
struct BodyThenErrorProvider {
    calls: AtomicU32,
}

impl ModelProvider for BodyThenErrorProvider {
    fn complete(
        &self,
        _req: CompletionRequest,
    ) -> PFut<'_, Result<CompletionResponse, ProviderError>> {
        Box::pin(async { Err(ProviderError::Network) })
    }
    fn stream(&self, _req: CompletionRequest) -> PStream<'_, Result<LlmEvent, ProviderError>> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let items = vec![
            Ok(LlmEvent::TextStart { id: "t".into() }),
            Ok(LlmEvent::TextDelta {
                id: "t".into(),
                text: format!("body-round-{n}"),
            }),
            Ok(LlmEvent::TextEnd { id: "t".into() }),
            Err(ProviderError::Network),
        ];
        Box::pin(iter(items))
    }
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
}

/// Every resume-as-length-cut attempt streams a body and then fails on a
/// retryable transport error, so recovery exhausts and the run fails. The
/// final round's body must be flushed before the fatal verdict, not dropped,
/// so a user never loses text the model already produced.
#[tokio::test]
async fn test_transport_error_flushes_body() {
    let provider: Arc<dyn ModelProvider> = Arc::new(BodyThenErrorProvider {
        calls: AtomicU32::new(0),
    });
    let runner = Arc::new(runner_with(provider, ToolRegistry::new()));
    let session = SessionId::new();
    let r = runner.clone();
    let task = tokio::spawn(async move { r.run(session, "hi".into()).await });
    let result = timeout(Duration::from_secs(10), task)
        .await
        .expect("run resolved in time")
        .expect("run task");
    assert!(
        matches!(result, Err(RunError::ProviderFatal(ProviderError::Network))),
        "recovery-exhausted transport error fails with Network: {result:?}"
    );
    let events = runner.store().replay(session).await.expect("replay");
    // The last call is the one that exhausts recovery, so its body is the one
    // the old fatal path dropped. Count the bodies flushed to prove the final
    // partial survived.
    let flushed: Vec<String> = events
        .iter()
        .filter_map(|e| match &e.event {
            SessionEvent::AssistantMessage { text, .. } if text.starts_with("body-round-") => {
                Some(text.clone())
            }
            _ => None,
        })
        .collect();
    assert!(
        flushed.iter().any(|t| t == "body-round-4"),
        "the final round body flushes before the fatal verdict, got {flushed:?}"
    );
}
