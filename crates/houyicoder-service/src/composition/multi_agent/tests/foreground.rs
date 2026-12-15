//! The foreground delegation path: the call returns at the terminal boundary
//! and the parent log records the pair replay needs.

use super::*;
use futures::StreamExt;
use futures::stream::{iter, once};
use std::future::pending;
use tokio::sync::Semaphore;
use tokio::sync::mpsc::{self, UnboundedSender};

/// Signals every model call and holds it until the test grants a permit, so a
/// test can hold one child inside its run while another waits behind it. A
/// permit added before the call is not lost, so the release needs no timing
/// window against the child reaching the semaphore.
struct LatchProvider {
    entered: UnboundedSender<()>,
    release: Arc<Semaphore>,
}

impl ModelProvider for LatchProvider {
    fn complete(
        &self,
        _req: CompletionRequest,
    ) -> PFut<'_, Result<CompletionResponse, ProviderError>> {
        Box::pin(pending())
    }

    fn stream(&self, _req: CompletionRequest) -> PStream<'_, Result<LlmEvent, ProviderError>> {
        let _ = self.entered.send(());
        let release = Arc::clone(&self.release);
        let events = once(async move {
            let _permit = release
                .acquire()
                .await
                .expect("the release semaphore stays open");
            Ok(LlmEvent::StepStart { index: 0 })
        })
        .chain(iter([
            Ok(LlmEvent::TextStart { id: "t0".into() }),
            Ok(LlmEvent::TextDelta {
                id: "t0".into(),
                text: "the edit".into(),
            }),
            Ok(LlmEvent::TextEnd { id: "t0".into() }),
            Ok(LlmEvent::StepFinish {
                index: 0,
                reason: "stop".into(),
                usage: None,
            }),
            Ok(LlmEvent::Finish {
                reason: "stop".into(),
                usage: None,
            }),
        ]));
        Box::pin(events)
    }

    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
}

/// Wait until the runtime reports one wait queued on the shared-tree write
/// slot, yielding so the queued spawn can advance without a timer.
async fn wait_for_queued_writer(runtime: &MultiAgentRuntime) {
    for _ in 0..200 {
        if runtime.shared_tree_gate.queued_count() == 1 {
            return;
        }
        yield_now().await;
    }
    assert_eq!(
        runtime.shared_tree_gate.queued_count(),
        1,
        "the second writer must be waiting on the write slot"
    );
}

#[tokio::test]
async fn test_foreground_spawn_reaches_terminal() {
    let (runtime, store, parent_sid) = runtime_with_text_child("child answer");
    let ctx = ToolCtx::new("c1").with_session(parent_sid);
    let args = SpawnArgs::new("explore", "find the auth module", "find auth");
    let outcome = runtime.spawn(&ctx, args).await.expect("spawn");
    assert_eq!(outcome.status.as_deref(), Some("completed"));
    assert_eq!(outcome.summary.as_deref(), Some("child answer"));
    // The parent log carries the durable spawn + return boundary pair so
    // replay reconstructs the delegation.
    let events = store.trajectory_tail(parent_sid);
    assert!(
        events
            .iter()
            .any(|e| matches!(e.event, SessionEvent::SubagentSpawn { .. })),
        "parent log must record the SubagentSpawn boundary",
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e.event, SessionEvent::SubagentReturn { .. })),
        "parent log must record the SubagentReturn boundary",
    );
}

/// A child that can write into the shared tree is refused in the background:
/// no caller watches its edits, so it could race the parent unnoticed.
#[tokio::test]
async fn test_background_writer_refused() {
    let (runtime, _store, parent_sid) = runtime_with_text_child("child answer");
    let ctx = ToolCtx::new("c1").with_session(parent_sid);
    let mut args = SpawnArgs::new("general-purpose", "edit the config", "edit config");
    args.run_in_background = true;
    let err = runtime
        .spawn(&ctx, args)
        .await
        .expect_err("a shared-tree writer cannot run in the background");
    assert_eq!(err, SpawnFailure::SharedTreeWriter);
}

/// The same writer runs in the foreground under the shared-tree slot, and a
/// read-only child still runs in the background without waiting on it.
#[tokio::test]
async fn test_writer_foreground_runs() {
    let (runtime, _store, parent_sid) = runtime_with_text_child("child answer");
    let ctx = ToolCtx::new("c1").with_session(parent_sid);
    let args = SpawnArgs::new("general-purpose", "edit the config", "edit config");
    let outcome = runtime.spawn(&ctx, args).await.expect("writer spawn");
    assert_eq!(outcome.status.as_deref(), Some("completed"));

    let mut reader = SpawnArgs::new("explore", "find the auth module", "find auth");
    reader.run_in_background = true;
    let started = runtime.spawn(&ctx, reader).await.expect("reader spawn");
    assert!(
        started.background.is_some(),
        "a read-only child still starts in the background: {started:?}"
    );
}

/// Two writers never run at once: the second child is not announced, let
/// alone begun, until the first finishes and returns the write slot. Its
/// edits therefore cannot interleave with the first's.
#[tokio::test]
async fn test_writers_serialize() {
    let (entered, mut entered_rx) = mpsc::unbounded_channel();
    let provider = Arc::new(LatchProvider {
        entered,
        release: Arc::new(Semaphore::new(0)),
    });
    let release = Arc::clone(&provider.release);
    let (runtime, _store, parent_sid) = runtime_with(provider, None, ToolRegistry::new());

    let first = {
        let runtime = runtime.clone();
        let ctx = ToolCtx::new("c1").with_session(parent_sid);
        tokio::spawn(async move {
            runtime
                .spawn(
                    &ctx,
                    SpawnArgs::new("general-purpose", "edit one", "edit one"),
                )
                .await
        })
    };
    entered_rx.recv().await.expect("the first writer begins");
    let second = {
        let runtime = runtime.clone();
        let ctx = ToolCtx::new("c1").with_session(parent_sid);
        tokio::spawn(async move {
            runtime
                .spawn(
                    &ctx,
                    SpawnArgs::new("general-purpose", "edit two", "edit two"),
                )
                .await
        })
    };
    wait_for_queued_writer(&runtime).await;
    assert!(
        timeout(Duration::from_millis(100), entered_rx.recv())
            .await
            .is_err(),
        "the second writer must not begin while the first holds the tree"
    );

    release.add_permits(1);
    let first_outcome = first.await.expect("join the first spawn");
    assert_eq!(
        first_outcome
            .expect("the first writer runs")
            .status
            .as_deref(),
        Some("completed"),
        "the first writer finishes its own turn"
    );
    entered_rx
        .recv()
        .await
        .expect("the second writer begins once the slot returns");
    release.add_permits(1);
    let second_outcome = second.await.expect("join the second spawn");
    assert_eq!(
        second_outcome
            .expect("the second writer runs")
            .status
            .as_deref(),
        Some("completed"),
        "the second writer finishes after the first"
    );
}

/// A writer queued behind another does not start after a shutdown that
/// already stopped it: the wait on the write slot ends on the child's own
/// cancel token rather than running a spawn the shutdown would not join.
#[tokio::test]
async fn test_writer_queue_stops_shutdown() {
    let (entered, mut entered_rx) = mpsc::unbounded_channel();
    let provider = Arc::new(LatchProvider {
        entered,
        release: Arc::new(Semaphore::new(0)),
    });
    let (runtime, _store, parent_sid) = runtime_with(provider, None, ToolRegistry::new());

    let first = {
        let runtime = runtime.clone();
        let ctx = ToolCtx::new("c1").with_session(parent_sid);
        tokio::spawn(async move {
            runtime
                .spawn(
                    &ctx,
                    SpawnArgs::new("general-purpose", "edit one", "edit one"),
                )
                .await
        })
    };
    entered_rx.recv().await.expect("the first writer begins");
    let second = {
        let runtime = runtime.clone();
        let ctx = ToolCtx::new("c1").with_session(parent_sid);
        tokio::spawn(async move {
            runtime
                .spawn(
                    &ctx,
                    SpawnArgs::new("general-purpose", "edit two", "edit two"),
                )
                .await
        })
    };
    wait_for_queued_writer(&runtime).await;

    runtime.join_children().await;

    let queued = second.await.expect("join the queued spawn");
    assert!(
        matches!(queued, Err(SpawnFailure::ShuttingDown)),
        "the queued writer stops with the shutdown instead of spawning: {queued:?}"
    );
    drop(first.await);
}

/// A running writer cannot be handed to the background, by the user or by an
/// elapsed wait budget: detaching it would leave its edits unwatched, the same
/// reason a background writer is refused when its request is built.
#[tokio::test]
async fn test_writer_stays_foreground() {
    let bus = Arc::new(AgentBus::new());
    let (entered, mut entered_rx) = mpsc::unbounded_channel();
    let provider = Arc::new(LatchProvider {
        entered,
        release: Arc::new(Semaphore::new(0)),
    });
    let release = Arc::clone(&provider.release);
    let (runtime, _store, parent_sid) =
        runtime_with(provider, Some(Arc::clone(&bus)), ToolRegistry::new());
    let runtime = runtime.with_delegation_wait_ms(50);
    let mut spawned = bus.subscribe(spawned_topic());

    let mut run = {
        let runtime = runtime.clone();
        let ctx = ToolCtx::new("c1").with_session(parent_sid);
        tokio::spawn(async move {
            runtime
                .spawn(
                    &ctx,
                    SpawnArgs::new("general-purpose", "edit the tree", "edit tree"),
                )
                .await
        })
    };
    let child = match spawned.recv().await {
        Ok(BusMessage::Spawned { child }) => child.agent_id,
        other => panic!("the writer must be announced: {other:?}"),
    };
    entered_rx.recv().await.expect("the writer begins");

    assert!(
        !runtime.background_child(&child),
        "a writer must not be handed to the background"
    );
    assert!(
        timeout(Duration::from_millis(100), &mut run).await.is_err(),
        "the writer waits out its run instead of the wait budget"
    );

    release.add_permits(1);
    let outcome = run
        .await
        .expect("join the writer spawn")
        .expect("the writer runs");
    assert_eq!(
        outcome.status.as_deref(),
        Some("completed"),
        "the writer stays foreground to its own terminal"
    );
}

/// A resume takes the writer classification from the agent definition it
/// continues: a read-only child may still be resumed in the background, and a
/// writing one is refused there like any other background writer.
#[tokio::test]
async fn test_resume_classifies_writer() {
    let (runtime, _store, parent_sid) = runtime_with_text_child("done");
    let ctx = ToolCtx::new("c1").with_session(parent_sid);
    let first = runtime
        .spawn(&ctx, SpawnArgs::new("explore", "task", "task"))
        .await
        .expect("the first delegation runs");

    let mut reader = SpawnArgs::new("explore", "more", "more");
    reader.resume = Some(first.child_session_id.clone());
    reader.run_in_background = true;
    let started = runtime
        .spawn(&ctx, reader)
        .await
        .expect("a read-only resume may run in the background");
    assert!(
        started.background.is_some(),
        "the read-only resume runs detached: {started:?}"
    );

    let mut writer = SpawnArgs::new("general-purpose", "edit", "edit");
    writer.resume = Some(first.child_session_id.clone());
    writer.run_in_background = true;
    let err = runtime
        .spawn(&ctx, writer)
        .await
        .expect_err("a writing resume cannot run in the background");
    assert_eq!(err, SpawnFailure::SharedTreeWriter);
}
