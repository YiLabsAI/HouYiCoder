//! Unit tests for foreground wait and handover races.

use std::sync::Arc;
use std::time::Duration;

use houyicoder_api::spawn::{BackgroundLaunch, SpawnFailure, SpawnOutcome};
use houyicoder_async::CancellationToken;
use houyicoder_core::agent::multi_agent::bus_types::ChildRunMode;
use houyicoder_core::agent::multi_agent::completion_route::CompletionRoute;
use houyicoder_protocol::llm::Usage;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use super::{ParentCancelLink, wait_or_handover};

#[tokio::test]
async fn test_handover_replaces_answer() {
    let route = Arc::new(CompletionRoute::new(ChildRunMode::Foreground));
    assert!(
        route.route_to_notification(),
        "the reader handed the child over"
    );
    let mut run: JoinHandle<Result<SpawnOutcome, SpawnFailure>> = tokio::spawn(async {
        Ok(SpawnOutcome::foreground(
            "c1",
            "completed",
            "the answer",
            Usage::default(),
        ))
    });
    let outcome = wait_or_handover(
        &mut run,
        &Notify::new(),
        ParentCancelLink::new(None, CancellationToken::new()),
        Arc::clone(&route),
        None,
        "c1".to_string(),
    )
    .await
    .expect("the wait resolves");
    assert_eq!(
        outcome.background,
        Some(BackgroundLaunch::HandedOver),
        "the queued notification carries the completion, so the turn must not also return it"
    );
    assert!(
        outcome.summary.is_none(),
        "the answer belongs to the notification, not to the turn"
    );
}

#[tokio::test]
async fn test_budget_handover_replaces_answer() {
    let route = Arc::new(CompletionRoute::new(ChildRunMode::Foreground));
    assert!(
        route.route_to_notification(),
        "the reader handed the child over"
    );
    let mut run: JoinHandle<Result<SpawnOutcome, SpawnFailure>> = tokio::spawn(async {
        Ok(SpawnOutcome::foreground(
            "c1",
            "completed",
            "the answer",
            Usage::default(),
        ))
    });
    let outcome = wait_or_handover(
        &mut run,
        &Notify::new(),
        ParentCancelLink::new(None, CancellationToken::new()),
        Arc::clone(&route),
        Some(Duration::from_secs(30)),
        "c1".to_string(),
    )
    .await
    .expect("the wait resolves");
    assert_eq!(
        outcome.background,
        Some(BackgroundLaunch::HandedOver),
        "the budget did not fire, so only the route transition explains the launch"
    );
}

#[test]
fn test_handover_spares_child() {
    let route = Arc::new(CompletionRoute::new(ChildRunMode::Foreground));
    assert!(
        route.route_to_notification(),
        "the reader handed the child over"
    );
    let child = CancellationToken::new();
    let link = ParentCancelLink::new(None, child.clone());
    link.completion_route().set(Arc::clone(&route));
    drop(link);
    assert!(
        !child.is_cancelled(),
        "the handed-over child keeps running on its own token"
    );
}

#[tokio::test]
async fn test_turn_stop_spares_handover() {
    let route = Arc::new(CompletionRoute::new(ChildRunMode::Foreground));
    assert!(
        route.route_to_notification(),
        "the reader handed the child over"
    );
    let parent = CancellationToken::new();
    let child = CancellationToken::new();
    let mut link = ParentCancelLink::new(Some(parent.clone()), child.clone());
    link.completion_route().set(Arc::clone(&route));
    parent.cancel();
    link.forward_task()
        .expect("the turn's token is linked")
        .await
        .expect("the forwarding task ends when the turn stops");
    assert!(
        !child.is_cancelled(),
        "a stop after the handover must not reach the detached child"
    );
}

#[tokio::test]
async fn test_turn_stop_stops_child() {
    let parent = CancellationToken::new();
    let child = CancellationToken::new();
    let mut link = ParentCancelLink::new(Some(parent.clone()), child.clone());
    parent.cancel();
    link.forward_task()
        .expect("the turn's token is linked")
        .await
        .expect("the forwarding task ends when the turn stops");
    assert!(
        child.is_cancelled(),
        "a turn that stops still stops the child it was waiting on"
    );
}

#[test]
fn test_dropped_link_stops_child() {
    let child = CancellationToken::new();
    drop(ParentCancelLink::new(None, child.clone()));
    assert!(
        child.is_cancelled(),
        "a turn that stops still stops the child it was waiting on"
    );
}
