//! A turn opened by background endings alone may answer with silence: the
//! reply leaves no assistant message and skips the epilogue a spoken reply
//! pays for. Anything else the model says, and any turn someone wrote to, is
//! kept exactly as before.
use super::*;
use crate::provider::test_support::FakeProvider;
use houyicoder_api::provider::ModelProvider;
use houyicoder_context::NotificationTopic;
use houyicoder_context::SessionEvent;
use houyicoder_context::SessionId;
use houyicoder_protocol::frontend::{PendingInputId, QueuedInput};
use houyicoder_protocol::llm::OutputItem;
use std::sync::Arc;

fn runner_replying(text: &str) -> Arc<Runner> {
    Arc::new(runner_with(
        Arc::new(FakeProvider::text(text)) as Arc<dyn ModelProvider>,
        ToolRegistry::new(),
    ))
}

fn queue_ending(runner: &Runner) {
    runner.enqueue_notification(
        "task-1".into(),
        NotificationTopic::Task,
        "make check finished, exit 0".into(),
        None,
    );
}

async fn count(runner: &Runner, session: SessionId, pick: fn(&SessionEvent) -> bool) -> usize {
    let log = runner.store().replay(session).await.expect("read the log");
    log.iter().filter(|entry| pick(&entry.event)).count()
}

/// The durable reply. Streamed fragments are display-only and never reach
/// the replay, so the message is what tells a reply was kept.
fn is_reply(event: &SessionEvent) -> bool {
    matches!(event, SessionEvent::AssistantMessage { .. })
}

fn is_run_completed(event: &SessionEvent) -> bool {
    matches!(event, SessionEvent::RunCompleted { .. })
}

fn is_notification(event: &SessionEvent) -> bool {
    matches!(event, SessionEvent::NotificationInjected { .. })
}

/// The silent reply to a turn the endings opened writes no reply, and the run
/// ends on one call with an empty final output. The turn's boundary record is
/// still written.
#[tokio::test]
async fn test_silent_notification_turn() {
    let runner = runner_replying("<silent/>");
    let session = SessionId::new();
    queue_ending(&runner);
    let result = runner
        .run_notification_turn(session)
        .await
        .expect("notification turn");
    assert!(
        matches!(&result.outcome, RunOutcome::FinalOutput(text) if text.is_empty()),
        "a silent turn ends with nothing to show: {:?}",
        result.outcome
    );
    assert_eq!(result.turns, 1, "the silent turn spends exactly one call");
    assert_eq!(count(&runner, session, is_reply).await, 0, "no reply lands");
    assert_eq!(count(&runner, session, is_notification).await, 1);
    assert_eq!(count(&runner, session, is_run_completed).await, 1);
}

/// A notification turn that has something to say says it, through the same
/// stream and log a reply always used.
#[tokio::test]
async fn test_notification_reply_kept() {
    let runner = runner_replying("make check failed in the permission crate");
    let session = SessionId::new();
    queue_ending(&runner);
    let result = runner
        .run_notification_turn(session)
        .await
        .expect("notification turn");
    assert!(
        matches!(&result.outcome, RunOutcome::FinalOutput(text) if text.contains("failed")),
        "the spoken reply is the turn's output"
    );
    assert_eq!(
        count(&runner, session, is_reply).await,
        1,
        "the reply is recorded"
    );
}

/// A turn someone wrote to is never silent: the same reply text in a user
/// turn is an ordinary reply and is shown.
#[tokio::test]
async fn test_user_turn_never_silent() {
    let runner = runner_replying("<silent/>");
    let session = SessionId::new();
    let result = runner
        .run(session, "hello".into())
        .await
        .expect("user turn");
    assert!(
        matches!(&result.outcome, RunOutcome::FinalOutput(text) if text == "<silent/>"),
        "a user turn keeps the text"
    );
    assert!(count(&runner, session, is_reply).await >= 1);
}

/// A notification turn that takes in a queued message at its boundary has a
/// reader waiting, so the window closes and the reply is kept.
#[tokio::test]
async fn test_queued_input_closes_window() {
    let runner = runner_replying("<silent/>");
    let session = SessionId::new();
    queue_ending(&runner);
    runner.enqueue_input(QueuedInput {
        id: PendingInputId(7),
        text: "what happened?".into(),
    });
    runner
        .run_notification_turn(session)
        .await
        .expect("notification turn");
    assert!(
        count(&runner, session, is_reply).await >= 1,
        "a turn with a written message answers it"
    );
}

/// A passive ending opens no turn of its own, but the next turn that does
/// open carries it to the model.
#[tokio::test]
async fn test_passive_ending_rides_along() {
    let runner = runner_replying("ok");
    let session = SessionId::new();
    runner.enqueue_passive_notification(
        "task-2".into(),
        NotificationTopic::Task,
        "task 2 was stopped".into(),
        None,
    );
    assert_eq!(
        runner.queued_notification_count(),
        0,
        "a passive ending is no reason to wake"
    );
    let idle = runner
        .run_notification_turn(session)
        .await
        .expect("idle notification turn");
    assert_eq!(idle.turns, 0, "a passive ending alone drives no leg");
    runner.run(session, "next".into()).await.expect("user turn");
    assert_eq!(
        count(&runner, session, is_notification).await,
        1,
        "the next turn delivers the passive ending"
    );
}

fn runner_answering(per_call: Vec<Vec<OutputItem>>) -> Arc<Runner> {
    let responses = per_call
        .into_iter()
        .map(|output| CompletionResponse {
            output,
            usage: Usage::default(),
            model: "test".into(),
            finish_reason: None,
        })
        .collect();
    Arc::new(runner_with(
        Arc::new(FakeProvider::new(responses)) as Arc<dyn ModelProvider>,
        ToolRegistry::new(),
    ))
}

fn is_reasoning(event: &SessionEvent) -> bool {
    matches!(event, SessionEvent::Reasoning { .. })
}

fn is_tool_call(event: &SessionEvent) -> bool {
    matches!(event, SessionEvent::ToolCall { .. })
}

/// A model that reasons before choosing silence leaves no thinking behind
/// either: nothing of the silent call reaches the log.
#[tokio::test]
async fn test_reasoning_then_silent() {
    let runner = runner_answering(vec![vec![
        OutputItem::Reasoning {
            text: "the build already passed".into(),
        },
        OutputItem::Text {
            text: "<silent/>".into(),
        },
    ]]);
    let session = SessionId::new();
    queue_ending(&runner);
    runner
        .run_notification_turn(session)
        .await
        .expect("notification turn");
    assert_eq!(count(&runner, session, is_reasoning).await, 0);
    assert_eq!(count(&runner, session, is_reply).await, 0);
}

/// Reasoning held while the call might be silent is kept once the reply
/// turns out to be real.
#[tokio::test]
async fn test_reasoning_then_reply_kept() {
    let runner = runner_answering(vec![vec![
        OutputItem::Reasoning {
            text: "the test failed".into(),
        },
        OutputItem::Text {
            text: "the permission test failed".into(),
        },
    ]]);
    let session = SessionId::new();
    queue_ending(&runner);
    runner
        .run_notification_turn(session)
        .await
        .expect("notification turn");
    assert_eq!(count(&runner, session, is_reasoning).await, 1);
    assert_eq!(count(&runner, session, is_reply).await, 1);
}

/// A notification turn that acts runs as an ordinary turn: the tool call is
/// kept, and the reply after it is shown, since only the first call may be
/// silent.
#[tokio::test]
async fn test_tool_call_turn_kept() {
    let runner = runner_answering(vec![
        vec![OutputItem::ToolCall {
            id: "c1".into(),
            name: "no_such_tool".into(),
            input: serde_json::json!({}),
        }],
        vec![OutputItem::Text {
            text: "<silent/>".into(),
        }],
    ]);
    let session = SessionId::new();
    queue_ending(&runner);
    let result = runner
        .run_notification_turn(session)
        .await
        .expect("notification turn");
    assert_eq!(count(&runner, session, is_tool_call).await, 1);
    assert!(
        matches!(&result.outcome, RunOutcome::FinalOutput(text) if text == "<silent/>"),
        "a reply after tool work is not silent: {:?}",
        result.outcome
    );
}
